//! One trial, start to finish: agent sandbox, live stream, snapshot, separate verifier.
//!
//! The scheduler owns the queue, `trial.json`, metrics and the initial/terminal events.
//! This module owns everything between: it fills in the [`TrialRecord`] and writes the
//! logs, trajectory, diff and artifacts next to it.
//!
//! Credentials reach the agent process only, as environment at spawn or as files on a
//! host tmpfs mounted read-only. Both are gone before the verifier starts, and every
//! persisted or broadcast byte passes through the [`Redactor`] first.

mod launch;
mod live;
pub(crate) mod redact;
#[cfg(test)]
mod tests;
mod workspace;

use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use tb_core::{
    AtifStep, DaemonEvent, GraderKind, GraderSpec, LogStream, RunRecord, StepKind, TaskSpec,
    TrialLayout, TrialRecord, TrialStatus,
};
use tb_engines::{
    ExecRequest, NetworkPolicy, SandboxEngine, SandboxHandle, SandboxPhase, SandboxRequest,
};
use tb_graders::{GradeContext, GraderRegistry};
use tb_harnesses::{HarnessLayer, ResolvedModBundle, lookup};
use tokio_util::sync::CancellationToken;

use crate::AppState;
use launch::Launch;
use live::Live;
use redact::Redactor;
use workspace::Scratch;

const DEFAULT_AGENT_SECS: u64 = 900;
const TEARDOWN_LIMIT: Duration = Duration::from_secs(60);
/// Longest text handed to the search index per file.
const INDEX_BYTES: usize = 4 << 20;

/// OpenCode emits an empty pending turn before the provider accepts a request.
pub(crate) fn no_progress(steps: &[AtifStep]) -> Option<&str> {
    let mut reason = "no output";
    for step in steps {
        match step.kind() {
            StepKind::System | StepKind::User => {}
            StepKind::Error => reason = step.output().unwrap_or(reason),
            StepKind::Assistant if step.message == "" => {}
            _ => return None,
        }
    }
    Some(reason)
}

/// Runs `trial` and leaves it in a terminal status with `ended_at` set.
///
/// Agent, sandbox and verifier problems are outcomes, recorded in `status` and `error`.
/// `Err` means the trial directory itself could not be written.
pub async fn execute(
    state: AppState,
    run: &RunRecord,
    trial: &mut TrialRecord,
    task: &TaskSpec,
    layout: &TrialLayout,
    bundle: Option<&ResolvedModBundle>,
    token: CancellationToken,
) -> Result<()> {
    *trial = TrialRecord {
        trial_id: trial.trial_id.clone(),
        run_id: trial.run_id.clone(),
        task_id: trial.task_id.clone(),
        model: trial.model.clone(),
        harness: trial.harness.clone(),
        mod_name: trial.mod_name.clone(),
        mod_digest: trial.mod_digest.clone(),
        engine_kind: trial.engine_kind.clone(),
        attempt: trial.attempt,
        started_at: trial.started_at.take().or_else(|| Some(now())),
        ..Default::default()
    };
    let files = layout.clone();
    blocking(move || workspace::reset(&files)).await?;

    let mut redactor = Redactor::default();
    let job = Job {
        state: &state,
        run,
        task,
        layout,
        bundle,
        token: &token,
    };
    let result = job.drive(trial, &mut redactor).await;
    if let Err(error) = result {
        if token.is_cancelled() {
            trial.status = TrialStatus::Cancelled;
            trial.error = Some("cancelled".into());
        } else {
            trial.status = TrialStatus::Errored;
            trial.error = Some(redactor.text(&format!("{error:#}")).into_owned());
        }
    }
    trial.ended_at = Some(now());
    Ok(())
}

/// The agent-phase request without per-trial secrets. The scheduler can warm a Docker
/// container with it; the later `prepare` matches unless the mods stage secret files.
pub(crate) fn agent_request(
    run: &RunRecord,
    trial: &TrialRecord,
    task: &TaskSpec,
    layer: Option<&HarnessLayer>,
) -> SandboxRequest {
    let mut request = SandboxRequest::new(
        &trial.run_id,
        &trial.trial_id,
        task.clone(),
        SandboxPhase::Agent,
    );
    let limit = run.spec.timeout_secs.or(request.resources.timeout_secs);
    request.resources.timeout_secs = Some(limit.unwrap_or(DEFAULT_AGENT_SECS).max(1));
    request.mounts.extend(layer.map(launch::layer_mount));
    request
}

struct Job<'a> {
    state: &'a AppState,
    run: &'a RunRecord,
    task: &'a TaskSpec,
    layout: &'a TrialLayout,
    bundle: Option<&'a ResolvedModBundle>,
    token: &'a CancellationToken,
}

struct AgentExit {
    code: i32,
    timed_out: bool,
}

impl Job<'_> {
    async fn drive(&self, trial: &mut TrialRecord, redactor: &mut Redactor) -> Result<()> {
        let started = Instant::now();
        // `begin` has already indexed this phase before emitting trial.started.
        trial.status = TrialStatus::Preparing;
        ensure!(
            self.task.config.steps.is_empty(),
            "multi-step tasks are not supported"
        );
        let engine = self.state.engines.get(&trial.engine_kind)?;
        check_engine(&engine).await?;
        // Before the agent spends anything.
        let grader = GraderRegistry::for_task(self.task)?;
        let harness = lookup(&trial.harness)?;
        ensure!(
            harness.package().is_none()
                || agent_request(self.run, trial, self.task, None).network != NetworkPolicy::None,
            "task {} gives the agent no network, so {} cannot reach its model; set `network_mode` \
             under [agent] in task.toml to allow it",
            self.task.id,
            harness.name()
        );

        let launch = self
            .cancellable(launch::prepare(
                self.state,
                self.run,
                trial,
                self.task,
                self.bundle,
            ))
            .await?;
        *redactor = launch.redactor(self.bundle);
        let mut request = agent_request(self.run, trial, self.task, launch.layer.as_ref());
        launch.check_reachable(engine.kind())?;
        request.mounts.extend(launch.secret_mount(engine.kind())?);
        let limit = request.resources.timeout_secs;

        let scratch = Scratch::new(&self.state.config.paths.cache_dir)?;
        let mut live = Live::open(self.state, trial, self.layout, redactor.clone()).await?;
        let sandbox = self
            .cancellable(engine.prepare(request))
            .await
            .context("cannot prepare the agent sandbox")?;
        let worked = self
            .cancellable(self.work(
                trial, &*sandbox, &engine, &launch, &scratch, &mut live, limit, started,
            ))
            .await;
        // A cancelled work future may leave a blocking SQLite write in flight.
        live.flush_update().await;
        if engine.kind() == "docker" && launch.has_credentials() {
            sandbox
                .destroy_and_wait()
                .await
                .context("remove credentialed agent")?;
        } else {
            teardown(sandbox).await;
        }
        // Unmounted now, so nothing of the credentials outlives the agent phase.
        drop(launch);

        // A partial trajectory is worth keeping, whatever ended the agent.
        let recorded = live.finish(trial, self.layout, scratch.path()).await;
        let exit = worked?;
        let steps = recorded?;
        if harness.package().is_some()
            && !exit.timed_out
            && trial.tokens_out == 0
            && let Some(reason) = no_progress(&steps)
        {
            bail!(
                "{} exited with {} before doing any work: {reason}",
                harness.name(),
                exit.code
            );
        }

        live.phase(trial, TrialStatus::Grading).await;
        drop(live);
        let verifier = self.verifier_engine(&engine)?;
        // Docker uploads an immutable snapshot. Only judges need the patch
        // before grading, so overlap Git and verifier startup for other tasks.
        let parallel =
            verifier.kind() == "docker" && !reads_diff(&self.task.config.effective_grader());
        let mut context = GradeContext {
            run_id: &trial.run_id,
            trial_id: &trial.trial_id,
            task: self.task,
            workspace_dir: &scratch.after(),
            diff: "",
            engine: verifier,
            timeout_secs: self.task.config.verifier.timeout_sec.ceil().max(1.) as u64,
            extra_env: Default::default(),
        };
        let patch = self.diff(&scratch, redactor);
        let outcome = if parallel {
            let (written, result) = tokio::join!(patch, self.cancellable(grader.grade(&context)));
            written?;
            result
        } else {
            let diff = patch.await?;
            context.diff = &diff;
            self.cancellable(grader.grade(&context)).await
        }
        .context("grading failed")?;

        trial.verify_ms = outcome.verify_ms;
        self.verifier_log(trial, redactor.text(&outcome.verifier_log).into_owned())
            .await?;
        let reward = redactor.reward(outcome.reward);
        trial.status = match (reward.passed, exit.timed_out) {
            (true, _) => TrialStatus::Passed,
            (false, true) => TrialStatus::TimedOut,
            (false, false) => TrialStatus::Failed,
        };
        if !reward.passed {
            let broken = reward
                .gates
                .iter()
                .find(|(name, _)| name.ends_with("verifier_error"))
                .and_then(|(_, gate)| gate.message.clone());
            trial.error = if exit.timed_out {
                Some(format!(
                    "agent timed out after {}s",
                    limit.unwrap_or_default()
                ))
            } else if exit.code != 0 {
                Some(format!("agent exited with {}", exit.code))
            } else {
                broken
            };
        }
        trial.reward = Some(reward);
        Ok(())
    }

    /// Everything that needs the agent's sandbox.
    #[allow(clippy::too_many_arguments)]
    async fn work(
        &self,
        trial: &mut TrialRecord,
        sandbox: &dyn SandboxHandle,
        engine: &Arc<dyn SandboxEngine>,
        launch: &Launch,
        scratch: &Scratch,
        live: &mut Live,
        limit: Option<u64>,
        started: Instant,
    ) -> Result<AgentExit> {
        let place = workspace::locate(engine.kind(), sandbox, self.task).await?;
        let staging = scratch.path().join("stage");
        let command = launch.command(&place, self.task, self.bundle, &staging)?;
        let before = scratch.before();
        tokio::try_join!(
            async {
                for (source, target) in &command.copies {
                    sandbox.copy_in(source, target).await?;
                }
                anyhow::Ok(())
            },
            async {
                sandbox
                    .copy_out(&place.workdir, &before)
                    .await
                    .context("cannot snapshot the initial workspace")
            },
        )?;

        let mut exec = command.exec;
        exec.timeout_secs = limit;
        let workspace = blocking(move || crate::preamble::Workspace::scan(&before)).await?;
        let preamble = crate::preamble::Capture {
            trial,
            task: self.task,
            model: &command.model,
            workdir: &place.workdir,
            argv: &exec.argv,
            timeout_secs: limit,
            bundle: self.bundle,
            overlay: command.overlay.as_deref(),
            workspace,
        }
        .steps(|s| live.redactor().text(s).into_owned())?;
        trial.setup_ms = (started.elapsed().as_millis() as u64).max(1);
        live.phase(trial, TrialStatus::RunningAgent).await;
        live.start(preamble);
        let began = Instant::now();
        let output = live.run(sandbox, exec, trial, began).await;
        trial.agent_ms = (began.elapsed().as_millis() as u64).max(1);
        let output = output.context("agent process")?;
        trial.exit_code = Some(output.exit_code);

        if trial.harness == "codex" {
            // Usage of a killed run is only in Codex's own session file.
            let sessions = format!("{}/sessions", launch::CONFIG_ROOT);
            let copied = sandbox
                .copy_out(&sessions, &scratch.path().join("extra/sessions"))
                .await;
            if let Err(error) = copied {
                tracing::debug!(trial = trial.trial_id, "no codex sessions: {error:#}");
            }
        }
        for hook in &self.task.config.verifier.collect {
            ensure!(
                hook.service == "main",
                "collect hooks in other services are not supported"
            );
            let mut exec = ExecRequest::shell(&hook.command);
            exec.workdir = Some(place.workdir.clone());
            exec.timeout_secs = Some(hook.timeout_sec.ceil().max(1.) as u64);
            let output = sandbox.exec(exec).await.context("collect hook")?;
            if output.exit_code != 0 {
                tracing::warn!(
                    trial = trial.trial_id,
                    code = output.exit_code,
                    "collect hook failed"
                );
            }
        }
        let after = scratch.after();
        let snapshot = sandbox.copy_out(&place.workdir, &after);
        let artifacts = workspace::artifacts(
            sandbox,
            &place,
            self.task,
            self.layout,
            scratch,
            live.redactor(),
        );
        let (copied, ()) = tokio::join!(snapshot, artifacts);
        copied.context("cannot snapshot the final workspace")?;
        Ok(AgentExit {
            code: output.exit_code,
            timed_out: output.timed_out,
        })
    }

    async fn diff(&self, scratch: &Scratch, redactor: &Redactor) -> Result<String> {
        let root = scratch.path().to_owned();
        let diff = match blocking(move || workspace::diff(&root)).await {
            Ok(diff) => redactor.text(&diff).into_owned(),
            // Only a judge reads the diff; other graders see the workspace itself.
            Err(error) if !reads_diff(&self.task.config.effective_grader()) => {
                tracing::warn!(
                    trial = self.layout.trial_id(),
                    "no workspace diff: {error:#}"
                );
                return Ok(String::new());
            }
            Err(error) => return Err(error.context("cannot diff the workspace")),
        };
        let (layout, patch) = (self.layout.clone(), diff.clone());
        blocking(move || Ok(layout.write_diff(patch.as_bytes())?)).await?;
        Ok(diff)
    }

    /// Verifiers run without network, which ssh hosts cannot enforce. Those workspaces
    /// are graded on this machine instead.
    fn verifier_engine(&self, agent: &Arc<dyn SandboxEngine>) -> Result<Arc<dyn SandboxEngine>> {
        if agent.kind() != "ssh" {
            return Ok(agent.clone());
        }
        let config = &self.task.config;
        let image = config.environment.docker_image.is_some()
            || config
                .verifier
                .environment
                .as_ref()
                .is_some_and(|env| env.docker_image.is_some())
            || ["tests", "environment"]
                .iter()
                .any(|dir| self.task.path.join(dir).join("Dockerfile").is_file());
        self.state
            .engines
            .get(if image { "docker" } else { "local-ns" })
    }

    async fn verifier_log(&self, trial: &TrialRecord, log: String) -> Result<()> {
        for line in log.lines() {
            self.state.emit(DaemonEvent::TrialLog {
                run_id: trial.run_id.clone(),
                trial_id: trial.trial_id.clone(),
                stream: LogStream::Verifier,
                line: live::clip(line, live::EVENT_BYTES).into(),
            });
        }
        tokio::fs::write(self.layout.verifier_log(), &log).await?;
        let (state, trial, patch) = (self.state.clone(), trial.clone(), self.layout.diff_patch());
        index(move || {
            state
                .db
                .index_text(&trial, "verifier.log", clip_tail(&log, INDEX_BYTES))?;
            if let Ok(diff) = std::fs::read_to_string(patch) {
                state
                    .db
                    .index_text(&trial, "diff.patch", live::clip(&diff, INDEX_BYTES))?;
            }
            Ok(())
        })
        .await;
        Ok(())
    }

    /// Dropping the work is safe: engines kill commands and remove sandboxes on drop.
    async fn cancellable<T>(&self, work: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::select! {
            biased;
            () = self.token.cancelled() => bail!("cancelled"),
            result = work => result,
        }
    }
}

async fn check_engine(engine: &Arc<dyn SandboxEngine>) -> Result<()> {
    match engine.kind() {
        "modal" => bail!("modal trials run as detached batches, not one at a time"),
        "local-ns" => {
            let health = engine.health().await?;
            ensure!(
                health.capabilities.iter().any(|name| name == "namespaces"),
                "refusing to run an agent unisolated: {}",
                health.error.as_deref().unwrap_or("namespaces unavailable")
            );
        }
        _ => {}
    }
    Ok(())
}

async fn teardown(sandbox: Box<dyn SandboxHandle>) {
    let id = sandbox.id().to_owned();
    match tokio::time::timeout(TEARDOWN_LIMIT, sandbox.destroy()).await {
        Ok(Ok(())) => {}
        // Dropping the handle retries, and `cancel_run` finds what is left.
        Ok(Err(error)) => tracing::warn!(id, "agent sandbox cleanup failed: {error:#}"),
        Err(_) => tracing::warn!(id, "agent sandbox cleanup timed out"),
    }
}

fn reads_diff(grader: &GraderSpec) -> bool {
    grader.kind == GraderKind::LlmJudge || grader.graders.iter().any(reads_diff)
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// The end of a log says more than its start.
fn clip_tail(text: &str, limit: usize) -> &str {
    let mut start = text.len().saturating_sub(limit);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work).await?
}

/// The index can be rebuilt from the files, so it never decides a trial's outcome.
async fn index(work: impl FnOnce() -> Result<()> + Send + 'static) {
    if let Err(error) = blocking(work).await {
        tracing::warn!("trial index update failed: {error:#}");
    }
}

/// Private host tmpfs for credential files.
fn tmpfs() -> Result<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let base = runtime
        .into_iter()
        .chain([PathBuf::from("/dev/shm")])
        .find(|dir| dir.is_absolute() && dir.is_dir())
        .context("no tmpfs for credentials: neither XDG_RUNTIME_DIR nor /dev/shm exists")?;
    // `/dev/shm` is shared, so the name has to be ours alone.
    let user = std::fs::metadata("/proc/self")?.uid();
    process_dir(&base.join(format!("tetrabench-trials-{user}")))
}

/// A private directory under `base` for this process. Also removes those of processes
/// that died before they could clean up after themselves.
fn process_dir(base: &Path) -> Result<PathBuf> {
    let private = |dir: &Path| -> Result<()> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let info = dir.symlink_metadata()?;
        ensure!(
            info.is_dir()
                && info.uid() == std::fs::metadata("/proc/self")?.uid()
                && info.mode() & 0o077 == 0,
            "{} is not a private directory",
            dir.display()
        );
        Ok(())
    };
    private(base)?;
    for entry in std::fs::read_dir(base)?.flatten() {
        let name = entry.file_name();
        let pid = name.to_str().and_then(|name| name.parse::<u32>().ok());
        if pid.is_some_and(|pid| !Path::new(&format!("/proc/{pid}")).exists()) {
            workspace::remove(&entry.path());
        }
    }
    let dir = base.join(std::process::id().to_string());
    private(&dir)?;
    Ok(dir)
}
