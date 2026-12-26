//! Drives a run as detached Modal batches: submit, poll, pull artifacts, import results.
//!
//! The worker owns every sandbox, so `trial::execute` is not involved. Batches are
//! recorded in the run's `modal.json` before they are submitted. A restarted daemon can
//! then pick up a batch that is still running, or finished meanwhile, without paying for
//! it twice.
//!
//! The worker decides parallelism, so `RunSpec::concurrency` has no effect here.

use std::{
    collections::{BTreeMap, HashMap},
    fs, io,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tb_core::{
    AtifStep, GateResult, GraderKind, NetworkMode, RunSpec, TaskSpec, TbConfig, TrialLayout,
    TrialRecord, TrialStatus, atomic_write_json, read_json,
};
use tb_engines::{
    ModalBatch, ModalEngine, ModalHarness, ModalRunState, ModalStatus, ModalTrial,
    modal::{MAX_BATCH, NotDeployed},
};
use tb_harnesses::{HarnessRunContext, Provider, ResolvedModBundle, lookup, split_model};
use tokio::task::spawn_blocking;

use super::{Bundles, Job, Outcome, Pending};

// Paths in the worker's sandboxes. Uploaded files can only go under the agent's HOME.
const HOME: &str = "/home/trial";
const WORKDIR: &str = "/workspace";
pub(super) const CONFIG_ROOT: &str = "/home/trial/.tb/config";
pub(super) const SECRET_ROOT: &str = "/home/trial/.tb/secrets";
const SCRIPT: &str = ".tb/run.sh";
const INSTRUCTION: &str = ".tb/instruction.md";
const SOLUTION: &str = ".tb/solution";

/// Programs in the worker's image that a task may list in `local_ns.requires`.
const PROGRAMS: [&str; 8] = [
    "bash", "env", "git", "node", "npm", "python3", "sh", "timeout",
];
const DEFAULT_AGENT_SECS: u64 = 900;
const TIMEOUT_EXIT_CODE: i32 = 124;

const LEDGER_FILE: &str = "modal.json";
const PREAMBLE: &str = "modal-preamble.json";
const POLL: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 5000 });
/// Every pull downloads the whole batch again, so partial ones are spaced out.
const PULL_EVERY: Duration = Duration::from_secs(30);
/// Consecutive failures, about a minute apart at most, before giving up on a batch.
const MAX_ERRORS: u32 = 10;
/// How long an accepted batch may stay unseen before it counts as lost.
const START_LIMIT: Duration = Duration::from_secs(15 * 60);
/// The same after a failed submission, which has probably not reached Modal.
const DOUBTFUL_LIMIT: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 60_000 });
/// Lets trials that were just stopped upload what they have.
const CANCEL_SETTLE: Duration = POLL;

// ---------------------------------------------------------------------------
// Ledger
// ---------------------------------------------------------------------------

#[derive(Default, Serialize, Deserialize)]
struct Ledger {
    batches: Vec<Batch>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Batch {
    id: String,
    trials: Vec<String>,
    /// Its results are imported, or it is known to have none.
    settled: bool,
}

/// State shared by the batches of one run.
struct Batches<'a> {
    job: &'a Arc<Job>,
    engine: &'a ModalEngine,
    path: PathBuf,
    ledger: Mutex<Ledger>,
    /// Trials without an imported result.
    open: Mutex<BTreeMap<String, Pending>>,
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) async fn drive(
    job: &Arc<Job>,
    engine: &ModalEngine,
    pending: Vec<Pending>,
) -> Result<Outcome> {
    let path = job.writer.layout().dir().join(LEDGER_FILE);
    let ledger: Ledger = if path.try_exists()? {
        read_json(&path)?
    } else {
        Ledger::default()
    };
    let batches = Batches {
        job,
        engine,
        path,
        ledger: Mutex::new(ledger),
        open: Mutex::new(
            pending
                .into_iter()
                .map(|item| (item.trial.trial_id.clone(), item))
                .collect(),
        ),
    };

    // What an earlier daemon left behind. Trials it cannot account for are submitted again.
    let left: Vec<Batch> = locked(&batches.ledger)
        .batches
        .iter()
        .filter(|batch| !batch.settled)
        .cloned()
        .collect();
    let followed = join_all(left.iter().map(|batch| batches.follow(batch, START_LIMIT))).await;
    for result in followed {
        // An unreachable batch may still be running, so its trials must not run twice.
        if result? == Outcome::Detached {
            return Ok(Outcome::Detached);
        }
    }

    if !job.token.is_cancelled() {
        let fresh = batches.plan()?;
        let results = join_all(fresh.iter().map(|batch| batches.launch(batch))).await;
        let mut detached = false;
        for (batch, result) in fresh.iter().zip(results) {
            match result {
                Ok(outcome) => detached |= outcome == Outcome::Detached,
                Err(error) => batches.fail(batch, &error).await,
            }
        }
        if detached {
            return Ok(Outcome::Detached);
        }
    }

    let rest = std::mem::take(&mut *locked(&batches.open));
    for (_, item) in rest {
        if job.token.is_cancelled() {
            job.skip(item).await;
        } else {
            let mut trial = item.trial;
            job.conclude(&mut trial, Err(anyhow!("the Modal batch has no result")));
            job.finish(trial).await;
        }
    }
    Ok(Outcome::Settled)
}

impl Batches<'_> {
    /// Assigns every open trial to a new batch. The worker rejects a batch ID it has seen,
    /// so a resumed run continues the numbering.
    fn plan(&self) -> Result<Vec<Batch>> {
        let open: Vec<String> = locked(&self.open).keys().cloned().collect();
        let mut ledger = locked(&self.ledger);
        let first = ledger.batches.len();
        let fresh: Vec<Batch> = open
            .chunks(MAX_BATCH)
            .enumerate()
            .map(|(index, trials)| Batch {
                id: format!("{}-m{}", self.job.run.run_id, first + index + 1),
                trials: trials.to_vec(),
                settled: false,
            })
            .collect();
        ledger.batches.extend(fresh.iter().cloned());
        atomic_write_json(&self.path, &*ledger)?;
        Ok(fresh)
    }

    fn settle(&self, id: &str) -> Result<()> {
        let mut ledger = locked(&self.ledger);
        for batch in ledger.batches.iter_mut().filter(|batch| batch.id == id) {
            batch.settled = true;
        }
        atomic_write_json(&self.path, &*ledger)?;
        Ok(())
    }

    async fn launch(&self, batch: &Batch) -> Result<Outcome> {
        let job = self.job;
        let mut specs = Vec::with_capacity(batch.trials.len());
        for id in &batch.trials {
            let Some(mut trial) = locked(&self.open).get(id).map(|item| item.trial.clone()) else {
                continue;
            };
            let spec = {
                let (job, trial) = (job.clone(), trial.clone());
                spawn_blocking(move || {
                    let task = job
                        .tasks
                        .get(&trial.task_id)
                        .context("task is not loaded")?;
                    let bundle = job.bundles.get(&trial.mod_name, &trial.harness);
                    build(&job.config, &job.run.spec, &trial, task, bundle.as_deref())
                })
                .await?
            };
            let (spec, preamble) = spec.with_context(|| format!("trial {id}"))?;
            specs.push(spec);
            job.begin(&mut trial).await?;
            // A detached batch may be imported by a different daemon after a restart.
            let path = job.writer.layout().trial(id)?.dir().join(PREAMBLE);
            spawn_blocking(move || atomic_write_json(&path, &preamble)).await??;
            // From here on the previous attempt's files are gone.
            let started = Pending {
                trial,
                prior: false,
            };
            locked(&self.open).insert(id.clone(), started);
        }
        if job.token.is_cancelled() {
            self.settle(&batch.id)?;
            return Ok(Outcome::Settled);
        }

        let request = ModalBatch {
            run_id: batch.id.clone(),
            trials: specs,
        };
        match self.engine.dispatch_batch(&request).await {
            Ok(_) => self.follow(batch, START_LIMIT).await,
            Err(error) if error.is::<NotDeployed>() => {
                // Nothing was submitted, so a resume must not wait for this batch.
                self.settle(&batch.id)?;
                Err(error)
            }
            Err(error) => {
                // The request may have got through, so look for the batch before giving up.
                tracing::warn!(batch = batch.id, "submission failed: {error:#}");
                let outcome = self.follow(batch, DOUBTFUL_LIMIT).await;
                let lost = batch
                    .trials
                    .iter()
                    .all(|id| locked(&self.open).contains_key(id));
                match outcome {
                    Ok(Outcome::Detached) => Ok(Outcome::Detached),
                    Ok(Outcome::Settled) if !lost || job.token.is_cancelled() => {
                        Ok(Outcome::Settled)
                    }
                    _ => Err(error),
                }
            }
        }
    }

    /// Records `error` for every trial of `batch` that has no result.
    async fn fail(&self, batch: &Batch, error: &anyhow::Error) {
        tracing::error!(batch = batch.id, "Modal batch failed: {error:#}");
        for id in &batch.trials {
            let Some(item) = locked(&self.open).remove(id) else {
                continue;
            };
            let mut trial = item.trial;
            self.job
                .conclude(&mut trial, Err(anyhow!("Modal batch failed: {error:#}")));
            self.job.finish(trial).await;
        }
    }

    /// Polls until the batch is over and its results are imported. An error leaves the
    /// batch unsettled, so that a later resume looks at it again.
    async fn follow(&self, batch: &Batch, unseen_limit: Duration) -> Result<Outcome> {
        let job = self.job;
        let started = Instant::now();
        let mut errors = 0;
        let mut cancelled = false;
        let mut imported = 0;
        let mut last_pull = Instant::now();
        let mut pull_gap = PULL_EVERY;
        let status = loop {
            if job.state.shutdown.is_cancelled() && !job.token.is_cancelled() {
                return Ok(Outcome::Detached);
            }
            let reply = if job.token.is_cancelled() && !cancelled {
                self.engine.cancel(&batch.id).await
            } else {
                self.engine.status(&batch.id).await
            };
            match reply {
                Ok(status) => {
                    errors = 0;
                    cancelled |= job.token.is_cancelled();
                    match status.status {
                        ModalRunState::Completed
                        | ModalRunState::Failed
                        | ModalRunState::Cancelled => break status,
                        ModalRunState::Unknown if started.elapsed() > unseen_limit => {
                            // Also makes the worker refuse the batch if it starts later.
                            break self.engine.cancel(&batch.id).await?;
                        }
                        ModalRunState::Running
                            if status.completed > imported && last_pull.elapsed() > pull_gap =>
                        {
                            let pulling = Instant::now();
                            match self.import(batch).await {
                                Ok(()) => imported = status.completed,
                                Err(error) => {
                                    tracing::warn!(batch = batch.id, "partial pull: {error:#}");
                                }
                            }
                            last_pull = Instant::now();
                            pull_gap = PULL_EVERY.max(pulling.elapsed() * 4);
                        }
                        _ => {}
                    }
                }
                Err(error) if error.is::<NotDeployed>() => return Err(error),
                Err(error) => {
                    errors += 1;
                    tracing::warn!(batch = batch.id, errors, "Modal is unreachable: {error:#}");
                    if errors >= MAX_ERRORS {
                        return Err(error.context("lost contact with Modal"));
                    }
                }
            }
            let delay = POLL * 2_u32.pow(errors.min(3));
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = job.token.cancelled(), if !cancelled && errors == 0 => {}
                _ = job.state.shutdown.cancelled(), if !job.token.is_cancelled() => {}
            }
        };
        self.collect(batch, &status).await
    }

    async fn collect(&self, batch: &Batch, status: &ModalStatus) -> Result<Outcome> {
        if status.status == ModalRunState::Cancelled {
            tokio::time::sleep(CANCEL_SETTLE).await;
        }
        let mut attempt = 0;
        while let Err(error) = self.import(batch).await {
            // A batch that never started has nothing to pull.
            if status.total == 0 {
                break;
            }
            attempt += 1;
            if attempt == 4 {
                return Err(error.context("cannot download the results; resume to try again"));
            }
            tokio::time::sleep(POLL * attempt).await;
        }
        self.settle(&batch.id)?;
        let staging = self.staging().join(&batch.id);
        if let Err(error) = tokio::fs::remove_dir_all(&staging).await
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(
                batch = batch.id,
                "cannot remove {}: {error}",
                staging.display()
            );
        }
        if status.status == ModalRunState::Failed
            && let Some(error) = &status.error
        {
            // Imported trials are already closed. Preserve the worker's cause
            // for the others instead of reporting a generic missing result.
            self.fail(batch, &anyhow!("worker reported {error}")).await;
        }
        Ok(Outcome::Settled)
    }

    fn staging(&self) -> PathBuf {
        self.job.state.config.paths.cache_dir.join("modal")
    }

    /// Pulls the batch and stores each result that has arrived since the last pull.
    async fn import(&self, batch: &Batch) -> Result<()> {
        let staging = self.staging();
        tokio::fs::create_dir_all(&staging).await?;
        self.engine.pull(&batch.id, &staging).await?;
        for id in &batch.trials {
            let dir = staging.join(&batch.id).join("trials").join(id);
            // The worker uploads trial.json last.
            if !tokio::fs::try_exists(dir.join("trial.json")).await? {
                continue;
            }
            let Some(mut item) = locked(&self.open).remove(id) else {
                continue;
            };
            let Some(task) = self.job.tasks.get(&item.trial.task_id).cloned() else {
                // Without the task its gates are unknown, so the score cannot be trusted.
                locked(&self.open).insert(id.clone(), item);
                continue;
            };
            let job = self.job.clone();
            let (trial, result) = spawn_blocking(move || {
                let result = import_trial(&job, &mut item.trial, &task, &dir);
                (item.trial, result)
            })
            .await?;
            let mut trial = trial;
            self.job.conclude(
                &mut trial,
                result.context("cannot import the result from Modal"),
            );
            self.job.finish(trial).await;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Results
// ---------------------------------------------------------------------------

fn import_trial(job: &Job, trial: &mut TrialRecord, task: &TaskSpec, dir: &Path) -> Result<()> {
    let layout = job.writer.layout().trial(&trial.trial_id)?;
    layout.create()?;
    copy_artifacts(&layout, dir)?;
    let log = String::from_utf8_lossy(&fs::read(layout.agent_log())?).into_owned();
    let (mut trajectory, usage) = lookup(&trial.harness)?.finalize_trajectory(&log, dir)?;
    trajectory.session_id = trial.trial_id.clone();
    let verdict: Value = read_json(&dir.join("trial.json"))?;
    let path = layout.dir().join(PREAMBLE);
    if path.try_exists()? {
        let mut preamble: Vec<AtifStep> = read_json(&path)?;
        let started = verdict["started_at"]
            .as_str()
            .or(trial.started_at.as_deref());
        for step in &mut preamble {
            step.timestamp = started.map(str::to_owned);
        }
        trajectory.prepend_steps(preamble);
    }
    trajectory.validate()?;
    layout.write_trajectory(&trajectory)?;
    apply_verdict(trial, task, verdict)?;

    trial.tokens_in = usage.tokens_in;
    trial.tokens_out = usage.tokens_out;
    trial.tokens_cache_read = usage.tokens_cache_read;
    trial.tokens_reasoning = usage.tokens_reasoning;
    trial.cost_usd = usage.cost_usd;
    trial.cost_source = usage.cost_source;
    if trial.status == TrialStatus::Failed
        && trial.tokens_out == 0
        && lookup(&trial.harness)?.package().is_some()
        && let Some(reason) = crate::trial::no_progress(&trajectory.steps)
    {
        // Most often a missing key. That says nothing about the model.
        trial.status = TrialStatus::Errored;
        trial.error = Some(format!("the agent did no work: {reason}"));
        trial.reward = None;
    }

    let db = &job.state.db;
    // Steps and text hang off the trial's row.
    db.upsert_trial(trial)?;
    db.index_steps(trial, &trajectory.steps)?;
    for (source, path) in [
        ("agent.log", layout.agent_log()),
        ("verifier.log", layout.verifier_log()),
        ("diff.patch", layout.diff_patch()),
    ] {
        db.index_text(trial, source, &String::from_utf8_lossy(&fs::read(path)?))?;
    }
    let _ = fs::remove_file(path);
    Ok(())
}

fn copy_artifacts(layout: &TrialLayout, dir: &Path) -> Result<()> {
    for dest in [
        layout.agent_log(),
        layout.verifier_log(),
        layout.diff_patch(),
    ] {
        let name = dest.file_name().context("artifact has no name")?;
        fs::copy(dir.join(name), &dest).with_context(|| format!("copy {}", name.display()))?;
    }
    Ok(())
}

/// Applies the worker's record the way the local script grader would. The worker only
/// runs `test.sh`; its exit status and the task's performance gates are judged here.
fn apply_verdict(trial: &mut TrialRecord, task: &TaskSpec, raw: Value) -> Result<()> {
    let verifier_exit = raw["verifier_exit"].as_i64();
    let remote: TrialRecord = serde_json::from_value(raw).context("invalid trial.json")?;
    trial.started_at = remote.started_at.or(trial.started_at.take());
    trial.ended_at = remote.ended_at;
    trial.setup_ms = remote.setup_ms;
    trial.agent_ms = remote.agent_ms;
    trial.verify_ms = remote.verify_ms;
    trial.exit_code = remote.exit_code;
    trial.error = remote.error;
    trial.status = remote.status;
    if !matches!(remote.status, TrialStatus::Passed | TrialStatus::Failed) {
        // The worker fills in a zero reward even when nothing was graded.
        return Ok(());
    }

    let mut reward = remote.reward.context("the worker sent no reward")?;
    reward.grader_kind = "script".into();
    if let Some(code) = verifier_exit.filter(|code| *code != 0) {
        let gate = GateResult {
            message: Some(format!("test.sh exited with status {code}")),
            ..Default::default()
        };
        reward.gates.insert("verifier_error".into(), gate);
        reward.reward = 0.;
        reward.passed = false;
    }
    tb_graders::perf::apply_gates(&mut reward, &task.config.effective_grader().perf_gates);
    trial.status = if reward.passed {
        TrialStatus::Passed
    } else if trial.exit_code == Some(TIMEOUT_EXIT_CODE) {
        TrialStatus::TimedOut
    } else {
        TrialStatus::Failed
    };
    trial.reward = Some(reward);
    Ok(())
}

// ---------------------------------------------------------------------------
// Submissions
// ---------------------------------------------------------------------------

/// Rejects a run the worker cannot reproduce faithfully before anything is written.
pub(super) fn check(
    config: &TbConfig,
    spec: &RunSpec,
    trials: &[TrialRecord],
    tasks: &HashMap<String, Arc<TaskSpec>>,
    bundles: &Bundles,
) -> Result<()> {
    // Attempts only differ in number.
    for trial in trials.iter().filter(|trial| trial.attempt == 1) {
        let task = tasks.get(&trial.task_id).context("task is not loaded")?;
        let bundle = bundles.get(&trial.mod_name, &trial.harness);
        let context = || format!("{} with {} on Modal", trial.task_id, trial.harness);
        let (built, _) =
            build(config, spec, trial, task, bundle.as_deref()).with_context(context)?;
        ModalBatch {
            run_id: "check".into(),
            trials: vec![built],
        }
        .validate()
        .with_context(context)?;
    }
    Ok(())
}

fn build(
    config: &TbConfig,
    spec: &RunSpec,
    trial: &TrialRecord,
    task: &TaskSpec,
    bundle: Option<&ResolvedModBundle>,
) -> Result<(ModalTrial, Vec<AtifStep>)> {
    let harness = lookup(&trial.harness)?;
    let oracle = trial.harness == "oracle";
    ensure_supported(task, oracle)?;
    let settings = config
        .harnesses
        .get(&trial.harness)
        .cloned()
        .unwrap_or_default();
    ensure!(
        settings.reasoning_effort.is_none(),
        "reasoning_effort is not supported on Modal"
    );

    let mut ctx = HarnessRunContext {
        model: trial.model.clone(),
        instruction: task.instruction.clone(),
        instruction_file: Path::new(HOME).join(INSTRUCTION),
        workdir: WORKDIR.into(),
        config_root: Some(CONFIG_ROOT.into()),
        env: task.config.environment.env.clone(),
        extra_args: settings.args.unwrap_or_default(),
        ..Default::default()
    };
    let mut keys: Vec<String> = settings.secrets.into_keys().collect();
    if let Some(bundle) = bundle {
        ensure!(
            bundle.secrets.files().is_empty(),
            "mods with {{file:...}} or {{opa:...}} secrets are not supported on Modal; \
             disable them or use strip-missing-secrets"
        );
        ctx.config_files = bundle.files.clone();
        ctx.env.extend(bundle.env.clone());
        keys.extend(bundle.secrets.env.keys().cloned());
    }
    ctx.env.extend(settings.env);

    // Lines that need a secret's value, which only exists inside the sandbox.
    let mut late = String::new();
    if trial.harness == "custom" {
        ensure!(
            !ctx.extra_args.is_empty(),
            "set harnesses.custom.args to the command to run"
        );
        ctx.custom_command = Some(ctx.extra_args.remove(0));
    } else if !oracle && let Some(provider) = Provider::from_id(split_model(&trial.model).0) {
        if let Some(name) = match provider {
            Provider::LiteLlm => Some("LITELLM_BASE_URL"),
            Provider::Llama => Some("LLAMA_BASE_URL"),
            _ => None,
        } {
            let url = settings.base_url.or_else(|| std::env::var(name).ok());
            let url = url.unwrap_or_else(|| provider.default_base_url().into());
            ensure!(!is_loopback(&url), "Modal cannot reach {url}");
            ctx.env.insert(name.into(), url);
        }
        if let Some(key) = provider.key_env() {
            keys.push(key.into());
            if trial.harness == "codex" && provider == Provider::OpenAi {
                // Codex ignores OPENAI_API_KEY.
                late = format!("export CODEX_API_KEY=\"${key}\"\n");
            }
        }
    }
    keys.sort();
    keys.dedup();

    let mut overlay = BTreeMap::new();
    if oracle {
        ctx.env.extend(task.config.solution.env.clone());
        for (name, text) in text_tree(&task.path.join("solution"))?.files {
            overlay.insert(format!("{SOLUTION}/{name}"), text);
        }
    } else {
        overlay.insert(INSTRUCTION.into(), task.instruction.clone());
    }

    let mut run = harness.build_invocation(&ctx)?;
    if oracle {
        // The sandbox user cannot create /solution.
        for arg in &mut run.argv {
            if let Some(rest) = arg.strip_prefix("/solution/") {
                *arg = format!("{HOME}/{SOLUTION}/{rest}");
            }
        }
    }
    let instructions = crate::preamble::overlay(&run.files, Path::new(CONFIG_ROOT), &trial.harness)
        .map(|bytes| String::from_utf8_lossy(bytes).into_owned());
    for (path, bytes) in run.files {
        let relative = path
            .strip_prefix(HOME)
            .with_context(|| format!("{} is outside HOME", path.display()))?;
        overlay.insert(utf8(relative)?.to_owned(), text(bytes, &path)?);
    }

    let workspace = seed(task)?;
    // Uploads lose file modes. Restoring them here records the mode change in the diff,
    // which is also how the verifier's fresh copy gets it back.
    let mut executable: Vec<String> = workspace
        .executable
        .iter()
        .map(|name| format!("{WORKDIR}/{name}"))
        .collect();
    for path in bundle.iter().flat_map(|bundle| &bundle.executable) {
        executable.push(format!("{CONFIG_ROOT}/{}", utf8(path)?));
    }

    let agent_secs = spec
        .timeout_secs
        .or(task.config.agent.timeout_sec.map(|secs| secs.ceil() as u64))
        .unwrap_or(DEFAULT_AGENT_SECS);
    // The worker has one limit for both phases, so the script enforces the agent's.
    let limit = (agent_secs + 30).max(task.config.verifier.timeout_sec.ceil() as u64);
    run.env.retain(|name, _| !keys.contains(name));
    let script = script(&run.env, &late, &executable, agent_secs, &run.argv)?;
    overlay.insert(SCRIPT.into(), script);
    let redactor = crate::trial::redact::Redactor::with_providers(
        bundle
            .into_iter()
            .flat_map(|b| b.secrets.env.values())
            .map(|v| v.expose()),
    );
    let mut files = crate::preamble::Workspace::default();
    for name in workspace.files.keys() {
        files.add(name.clone());
    }
    let preamble = crate::preamble::Capture {
        trial,
        task,
        model: &ctx.model,
        workdir: WORKDIR,
        argv: &run.argv,
        timeout_secs: Some(agent_secs),
        bundle,
        overlay: instructions.as_deref(),
        workspace: files,
    }
    .steps(|s| redactor.text(s).into_owned())?;

    let mut out = ModalTrial::new(
        &trial.trial_id,
        serde_json::from_value::<ModalHarness>(trial.harness.as_str().into())?,
        ["bash".to_owned(), format!("{HOME}/{SCRIPT}")],
    );
    out.workspace = workspace.files;
    out.tests = text_tree(&task.path.join("tests"))?.files;
    out.overlay = overlay;
    out.secret_keys = keys;
    out.timeout = u32::try_from(limit)?;
    out.task_id = trial.task_id.clone();
    out.model = trial.model.clone();
    out.mod_name = trial.mod_name.clone();
    out.mod_digest = trial.mod_digest.clone();
    out.attempt = trial.attempt;
    Ok((out, preamble))
}

/// The worker has one image, no per-task setup and only the script grader. Running a task
/// that needs more would produce a wrong score instead of an error.
fn ensure_supported(task: &TaskSpec, oracle: bool) -> Result<()> {
    let config = &task.config;
    ensure!(
        config.steps.is_empty(),
        "multi-step tasks are not supported"
    );
    let grader = config.effective_grader();
    ensure!(
        grader.kind == GraderKind::Script,
        "only the script grader is supported"
    );
    ensure!(
        grader.env.is_empty() && config.verifier.env.is_empty(),
        "verifier environment variables are not supported"
    );
    ensure!(
        config.verifier_environment(None).is_none_or(|separate| {
            separate.docker_image.is_none() && !task.path.join("tests/Dockerfile").is_file()
        }),
        "a separate verifier image is not supported"
    );
    let environment = &config.environment;
    ensure!(
        environment.gpus.unwrap_or(0) == 0 && environment.tpu.is_none(),
        "accelerators are not supported"
    );
    ensure!(
        environment
            .workdir
            .as_deref()
            .is_none_or(|dir| dir == WORKDIR),
        "the working directory must be {WORKDIR}"
    );
    // A scripted solution calls no model, so an open network cannot help it cheat.
    let network = config
        .agent
        .network_mode
        .unwrap_or_else(|| environment.network());
    ensure!(
        oracle || network == NetworkMode::Public,
        "the worker cannot restrict the agent's network, which this task requires"
    );

    match config.local_ns.as_ref().filter(|local| local.enabled) {
        // The task says it runs without its image, given these programs.
        Some(local) => {
            ensure!(
                local.setup.is_empty() && local.rootfs.is_none() && local.ro_binds.is_empty(),
                "local_ns setup, rootfs and ro_binds are not supported"
            );
            ensure!(
                local.workdir.as_deref().is_none_or(|dir| dir == WORKDIR),
                "the working directory must be {WORKDIR}"
            );
            if let Some(program) = local
                .requires
                .iter()
                .find(|program| !PROGRAMS.contains(&program.as_str()))
            {
                bail!("the worker image has no {program}");
            }
        }
        None => ensure!(
            environment.docker_image.is_none()
                && !task.path.join("environment/Dockerfile").is_file(),
            "the task needs its own image"
        ),
    }
    Ok(())
}

fn script(
    env: &BTreeMap<String, String>,
    late: &str,
    executable: &[String],
    secs: u64,
    argv: &[String],
) -> Result<String> {
    let mut out = String::from("set -eu\n");
    for (name, value) in env {
        ensure!(
            !name.is_empty()
                && !name.starts_with(|c: char| c.is_ascii_digit())
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "invalid environment variable name {name:?}"
        );
        out.push_str(&format!("export {name}={}\n", quote(value)?));
    }
    out.push_str(late);
    for path in executable {
        out.push_str(&format!("chmod +x -- {}\n", quote(path)?));
    }
    out.push_str(&format!("cd {WORKDIR}\nexec timeout -k 5 {secs}"));
    for arg in argv {
        out.push(' ');
        out.push_str(&quote(arg)?);
    }
    out.push('\n');
    Ok(out)
}

fn quote(value: &str) -> Result<String> {
    ensure!(!value.contains('\0'), "NUL byte in a command or variable");
    Ok(format!("'{}'", value.replace('\'', r"'\''")))
}

#[derive(Default)]
struct TextTree {
    files: BTreeMap<String, String>,
    executable: Vec<String>,
}

fn seed(task: &TaskSpec) -> Result<TextTree> {
    let declared = task
        .config
        .local_ns
        .as_ref()
        .and_then(|local| local.workspace.as_deref());
    let dir = task.path.join(declared.unwrap_or("environment/workspace"));
    if declared.is_none() && !dir.is_dir() {
        return Ok(TextTree::default());
    }
    text_tree(&dir)
}

/// Reads a directory for the worker's text-only format, refusing what it would mangle.
fn text_tree(root: &Path) -> Result<TextTree> {
    fn walk(root: &Path, dir: &Path, out: &mut TextTree) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                if entry.file_name() != "__pycache__" {
                    walk(root, &path, out)?;
                }
                continue;
            }
            ensure!(
                kind.is_file(),
                "{} is not a regular file, which Modal uploads cannot represent",
                path.display()
            );
            let name = utf8(path.strip_prefix(root)?)?.to_owned();
            if entry.metadata()?.permissions().mode() & 0o111 != 0 {
                out.executable.push(name.clone());
            }
            out.files.insert(name, text(fs::read(&path)?, &path)?);
        }
        Ok(())
    }
    let mut out = TextTree::default();
    walk(root, root, &mut out)?;
    out.executable.sort();
    Ok(out)
}

fn text(bytes: Vec<u8>, path: &Path) -> Result<String> {
    String::from_utf8(bytes).map_err(|_| {
        anyhow!(
            "{} is not UTF-8 text, which Modal uploads require",
            path.display()
        )
    })
}

fn utf8(path: &Path) -> Result<&str> {
    ensure!(
        path.components()
            .all(|part| matches!(part, Component::Normal(_))),
        "unsafe path {}",
        path.display()
    );
    path.to_str()
        .with_context(|| format!("path is not UTF-8: {}", path.display()))
}

fn is_loopback(url: &str) -> bool {
    match url::Url::parse(url) {
        Ok(url) => match url.host() {
            Some(url::Host::Domain(name)) => name == "localhost" || name.ends_with(".localhost"),
            Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_unspecified(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback() || ip.is_unspecified(),
            None => true,
        },
        Err(_) => true,
    }
}

#[cfg(test)]
mod tests;
