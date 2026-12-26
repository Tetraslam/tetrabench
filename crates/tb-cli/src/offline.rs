//! Runs a matrix in this process, without the daemon, into the standard run directory.
//!
//! Everything that can be rejected up front (tasks, credentials, layers, mods) is resolved
//! before the run directory is written. Each trial then gets an agent sandbox and a separate
//! verifier sandbox. Secrets reach only the agent, and every persisted byte that came out of
//! a sandbox passes through one [`Rewriter`] that removes them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use tb_core::{
    AggregateStats, AtifAgent, AtifStep, AtifTrajectory, Digest, HarnessConfig, MatrixCell,
    RunDiff, RunLayout, RunRecord, RunSpec, RunStatus, RunWriter, SecretRef, StepKind, TaskSpec,
    TbConfig, TrialLayout, TrialRecord, TrialStatus,
};
use tb_engines::{
    EngineRegistry, ExecRequest, MountSpec, SandboxEngine, SandboxHandle, SandboxPhase,
    SandboxRequest, StreamChunk,
};
use tb_graders::{GradeContext, GraderRegistry};
use tb_harnesses::{
    AgentHarness, AuthResolver, HarnessLayer, HarnessLayerCache, HarnessRunContext, LAYER_MOUNT,
    Provider, ProviderAuth, ResolvedModBundle, SecretStaging, SecretString, TokenUsage,
};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::timeout;

const CANCEL_FLAG: &str = "cancel.requested";
const CANCEL_POLL: Duration = Duration::from_millis(200);
const CANCEL_GRACE: Duration = Duration::from_secs(60);
/// Slack for an engine to enforce its own deadline before we give up on it.
const ENGINE_GRACE: Duration = Duration::from_secs(60);
const DEFAULT_AGENT_SECS: u64 = 900;
const BOOTSTRAP_RESAMPLES: usize = 10_000;

/// Where our files live inside a sandbox. Adapters and mods are built against their
/// canonical roots below and relocated here: `/opt` is a read-only host mount in local-ns.
const ROOT: &str = "/tb-agent";
const CONFIG_ROOT: &str = "/opt/tb-config";
const SECRET_ROOT: &str = "/run/tb-secrets";

/// Prints `$TB_SANDBOX_ROOT` (engines without a private `/`) and the working directory.
const PROBE: &str = r#"root=${TB_SANDBOX_ROOT:-}
dir=$1
[ -n "$dir" ] || dir=$(pwd)
[ "$dir" != / ] || dir=/workspace
mkdir -p -- "$root$dir" || exit 1
printf '%s\n%s' "$root" "$dir""#;

/// Runs `spec` to completion and returns its summary. `spec.tasks` are task directories.
///
/// An existing `run.json` is resumed in place: trials that passed are kept, the rest run
/// again. `budget` is in USD and covers all attempts recorded for the run. It stops new
/// trials from starting, so trials already in flight can still exceed it.
///
/// Creating `<run>/cancel.requested` cancels the run. Clear it before resuming.
pub async fn execute(
    spec: RunSpec,
    runs_dir: &Path,
    json: bool,
    run_id: &str,
    budget: Option<f64>,
) -> Result<Value> {
    let mut config = TbConfig::load(Some(&std::env::current_dir()?))?;
    if let Some(profile) = &spec.profile {
        config = config.with_profile(profile)?;
    }
    execute_with(spec, runs_dir, json, run_id, budget, config).await
}

async fn execute_with(
    spec: RunSpec,
    runs_dir: &Path,
    json: bool,
    run_id: &str,
    budget: Option<f64>,
    config: TbConfig,
) -> Result<Value> {
    ensure!(
        budget.is_none_or(|usd| usd.is_finite() && usd > 0.0),
        "budget must be finite and positive"
    );
    ensure!(
        spec.engine != "modal",
        "modal runs detached batches, which need the daemon: start tbd, then retry without --offline or --budget"
    );
    spec.expand(run_id)?;
    let runs_dir = std::path::absolute(runs_dir)?;
    let layout = RunLayout::new(&runs_dir, run_id)?;

    let engine = EngineRegistry::default().get(&spec.engine)?;
    let health = engine.health().await?;
    let reason = health.error.as_deref().unwrap_or("no reason given");
    ensure!(health.available, "{} is unavailable: {reason}", spec.engine);
    // Verifiers must be offline, which un-namespaced local-ns cannot provide.
    ensure!(
        engine.kind() != "local-ns" || health.error.is_none(),
        "local-ns cannot isolate trials: {reason}"
    );

    let plan = blocking(move || Plan::build(spec, config, engine)).await?;
    let spec = plan.spec.clone();
    let resuming = layout.run_json().try_exists()?;
    let pins_path = layout.dir().join("tasks.json");
    let pins = spec
        .tasks
        .iter()
        .map(|path| {
            let task = &plan.tasks[path];
            let digest = tb_core::hash_task_dir(&task.path)?;
            Ok(json!({"id":task.id,"path":task.path,"digest":digest}))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut run = if resuming {
        let original: Vec<Value> = tb_core::read_json(&pins_path)?;
        ensure!(
            pins == original,
            "task files changed since this run was created; start a new run"
        );
        layout.read_run()?
    } else {
        RunRecord {
            run_id: run_id.into(),
            started_at: Some(now()),
            git_sha: git_sha(),
            host: fs::read_to_string("/proc/sys/kernel/hostname")
                .map(|name| name.trim().to_owned())
                .unwrap_or_default(),
            ..Default::default()
        }
    };
    run.spec = spec.clone();
    run.status = RunStatus::Running;
    run.ended_at = None;
    let writer = if resuming {
        RunWriter::resume(&runs_dir, &run)?
    } else {
        let writer = RunWriter::create(&runs_dir, &run)?;
        tb_core::atomic_write_json(&pins_path, &pins)?;
        writer
    };

    let mut done = Vec::new();
    let mut queue = Vec::new();
    let mut order = HashMap::new();
    for (index, record) in spec.expand(run_id)?.enumerate() {
        order.insert(record.trial_id.clone(), index);
        let trial = layout.trial(&record.trial_id)?;
        if resuming && trial.trial_json().try_exists()? {
            let previous = trial.read_record()?;
            if previous.status == TrialStatus::Passed {
                done.push(previous);
                continue;
            }
        }
        queue.push(plan.work(record));
    }
    let total = order.len();
    let spent = if resuming {
        recorded_cost(&layout)?
    } else {
        0.0
    };

    let job = Arc::new(Job {
        plan,
        writer,
        stop: watch::Sender::new(Stop::Run),
    });
    if resuming {
        // A crashed worker may have left sandboxes behind.
        job.cancel_sandboxes(run_id).await;
    }

    let flag = layout.dir().join(CANCEL_FLAG);
    let watcher = async {
        let requested = async {
            while !flag.exists() {
                tokio::time::sleep(CANCEL_POLL).await;
            }
        };
        tokio::select! {
            ()=requested=>{},
            Ok(())=tokio::signal::ctrl_c()=>{},
        }
        job.stop.send_replace(Stop::Requested);
        job.cancel_sandboxes(run_id).await;
        job.stop.send_replace(Stop::Forced);
        std::future::pending::<()>().await
    };
    let limits = Limits {
        concurrency: spec
            .concurrency
            .unwrap_or(job.plan.config.defaults.concurrency) as usize,
        budget,
        total,
        json,
    };
    let driven = tokio::select! {
        biased;
        () = watcher => unreachable!("the cancel watcher never returns"),
        driven = drive(&job, queue, &mut done, spent, &limits) => driven,
    };

    run.ended_at = Some(now());
    let finished = driven.and_then(|driven| {
        done.sort_by_key(|trial| order.get(&trial.trial_id).copied());
        tb_core::write_trials_parquet(layout.results_parquet(), &done)?;
        Ok(driven)
    });
    let driven = match finished {
        Ok(driven) => driven,
        Err(error) => {
            run.status = RunStatus::Failed;
            job.writer.update_meta(&run)?;
            return Err(error);
        }
    };
    run.status = if driven.stopped.is_some() {
        RunStatus::Cancelled
    } else if done.iter().any(|t| t.status == TrialStatus::Errored) {
        RunStatus::Failed
    } else {
        RunStatus::Completed
    };
    job.writer.update_meta(&run)?;

    let cells = cells(run_id, &spec, &done);
    let stats = aggregate(&done, spec.k);
    if spec.notify
        && let Err(error) = notify(&job.plan.config, &run, &stats, total).await
    {
        eprintln!("tb: could not send the notification: {error:#}");
    }
    Ok(json!({
        "run_id": run_id,
        "status": run.status,
        "stop_reason": driven.stopped,
        "dir": layout.dir(),
        "total": total,
        "finished": done.len(),
        "spent_usd": driven.spent,
        // Their cost is a lower bound, so a budget cannot fully account for them.
        "unpriced_trials": done.iter().filter(|t| is_unpriced(t)).count(),
        "stats": stats,
        "cells": cells.iter().map(Cell::to_json).collect::<Result<Vec<_>>>()?,
        "comparison": compare(&cells),
    }))
}

// ---------------------------------------------------------------------------
// Planning
// ---------------------------------------------------------------------------

struct Harness {
    adapter: &'static dyn AgentHarness,
    /// Only for `custom`.
    command: Option<String>,
    args: Vec<String>,
    layer: Option<HarnessLayer>,
    config: HarnessConfig,
    secrets: BTreeMap<String, SecretString>,
    /// Credential file of an isolated login, by its name in the config root.
    login: Option<(&'static str, SecretString)>,
}

impl Harness {
    fn build(name: &str, config: HarnessConfig, auth: &AuthResolver, cache: &Path) -> Result<Self> {
        let adapter = tb_harnesses::lookup(name)?;
        let mut args = config.args.clone().unwrap_or_default();
        let mut command = None;
        if name == "custom" {
            ensure!(
                !args.is_empty(),
                "the custom harness needs a shell command in harnesses.custom.args"
            );
            command = Some(args.remove(0));
        }
        let mut secrets = BTreeMap::new();
        for (key, reference) in &config.secrets {
            secrets.insert(key.clone(), auth.resolve(reference)?);
        }
        let mut login = None;
        if let Some(reference @ SecretRef::NativeProfile(_)) = &config.auth {
            let secret = auth.resolve(reference)?;
            match (name, secret.expose().starts_with('{')) {
                ("claude-code", true) => login = Some((".credentials.json", secret)),
                ("claude-code", false) => {
                    secrets.insert("CLAUDE_CODE_OAUTH_TOKEN".into(), secret);
                }
                ("codex" | "pi", true) => login = Some(("auth.json", secret)),
                _ => bail!("{name} cannot use this native login profile"),
            }
        }
        let layer = match adapter.package() {
            Some(_) => {
                let layers = HarnessLayerCache::with_root(cache.join("layers"));
                Some(layers.ensure_layer_blocking(name, None)?)
            }
            None => None,
        };
        Ok(Self {
            adapter,
            command,
            args,
            layer,
            config,
            secrets,
            login,
        })
    }

    fn is_agent(&self) -> bool {
        self.adapter.package().is_some()
    }

    fn route(
        &self,
        model: &str,
        engine: &str,
        auth: &AuthResolver,
    ) -> Result<Option<ProviderAuth>> {
        let explicit = match &self.config.auth {
            Some(SecretRef::NativeProfile(_)) => return Ok(None),
            explicit => explicit.as_ref(),
        };
        let (provider, _) = tb_harnesses::split_model(model);
        if explicit.is_none() && Provider::from_id(provider).is_none() {
            // The harness's own catalog; credentials come from its `secrets`.
            return Ok(None);
        }
        let route = auth.provider(model, explicit, self.config.base_url.as_deref())?;
        let loopback = ["127.0.0.1", "localhost", "[::1]"]
            .iter()
            .any(|host| route.base_url.contains(host));
        ensure!(
            !(loopback && matches!(engine, "docker" | "ssh")),
            "{} is not reachable from {engine} sandboxes; set harnesses.{}.base_url",
            route.base_url,
            self.adapter.name()
        );
        Ok(Some(route))
    }
}

/// Everything trials share, resolved once.
struct Plan {
    spec: RunSpec,
    config: TbConfig,
    engine: Arc<dyn SandboxEngine>,
    tasks: HashMap<String, Arc<TaskSpec>>,
    harnesses: HashMap<String, Harness>,
    /// By harness, then model.
    routes: HashMap<(String, String), ProviderAuth>,
    /// By harness, then mod stack.
    bundles: HashMap<(String, String), Arc<ResolvedModBundle>>,
    redact: Rewriter,
    scratch: PathBuf,
}

impl Plan {
    /// Blocks on disk, 1Password and layer builds.
    fn build(mut spec: RunSpec, config: TbConfig, engine: Arc<dyn SandboxEngine>) -> Result<Self> {
        let mut tasks = HashMap::new();
        let mut ids = HashSet::new();
        for path in &spec.tasks {
            let task = load_task(path, engine.kind())?;
            ensure!(
                ids.insert(task.id.clone()),
                "two tasks share the id {}",
                task.id
            );
            tasks.insert(path.clone(), Arc::new(task));
        }

        let auth = AuthResolver::default();
        let mut harnesses = HashMap::new();
        let mut routes = HashMap::new();
        let mut bundles = HashMap::new();
        let mut secrets = Vec::new();
        for name in &spec.harnesses {
            let settings = config.harnesses.get(name).cloned().unwrap_or_default();
            let harness = Harness::build(name, settings, &auth, &config.paths.cache_dir)
                .with_context(|| format!("cannot set up {name}"))?;
            secrets.extend(harness.secrets.values().cloned());
            secrets.extend(harness.login.iter().map(|(_, secret)| secret.clone()));
            if harness.is_agent() {
                ensure!(!spec.models.is_empty(), "{name} needs a model");
                for model in &spec.models {
                    if let Some(route) = harness.route(model, engine.kind(), &auth)? {
                        secrets.extend(route.api_key.clone());
                        routes.insert((name.clone(), model.clone()), route);
                    }
                }
            }
            for stack in spec.mods.iter().filter(|stack| !is_bare(stack)) {
                ensure!(harness.is_agent(), "{name} does not support mods");
                let bundle = crate::launch::resolve_mod(stack, name)
                    .with_context(|| format!("cannot resolve mod for {name}"))?;
                secrets.extend(bundle.secrets.env.values().cloned());
                secrets.extend(bundle.secrets.files().values().cloned());
                bundles.insert((name.clone(), stack.clone()), Arc::new(bundle));
            }
            harnesses.insert(name.clone(), harness);
        }
        spec.mod_digests = mod_digests(&spec, &bundles)?;

        let scratch = config.paths.cache_dir.join("offline");
        fs::create_dir_all(&scratch)
            .with_context(|| format!("cannot create {}", scratch.display()))?;
        let redact = Rewriter::redacting(secrets.iter().map(SecretString::expose));
        ensure!(
            !redact.contains(&serde_json::to_vec(&spec)?),
            "run metadata contains a resolved credential"
        );
        Ok(Self {
            redact,
            spec,
            config,
            engine,
            tasks,
            harnesses,
            routes,
            bundles,
            scratch,
        })
    }

    /// Replaces the matrix's task path and mod digest with the task's id and the digest
    /// for this harness. The trial id is already fixed.
    fn work(&self, mut record: TrialRecord) -> Work {
        let task = self.tasks[&record.task_id].clone();
        record.task_id = task.id.clone();
        if let Some(bundle) = self.bundle(&record) {
            record.mod_digest = bundle.mod_digest.clone();
        }
        Work { record, task }
    }

    fn bundle(&self, record: &TrialRecord) -> Option<&Arc<ResolvedModBundle>> {
        self.bundles
            .get(&(record.harness.clone(), record.mod_name.clone()))
    }
}

fn load_task(path: &str, engine: &str) -> Result<TaskSpec> {
    let task = TaskSpec::load(path)?;
    let report = task.validate();
    if !report.valid {
        let errors: Vec<_> = report.errors.iter().map(ToString::to_string).collect();
        bail!("invalid task {}: {}", task.id, errors.join("; "));
    }
    ensure!(
        task.config.steps.is_empty(),
        "{}: multi-step tasks are not supported in-process",
        task.id
    );
    let supported: Vec<_> = report
        .supported_engines
        .iter()
        .map(|kind| kind.as_str())
        .collect();
    ensure!(
        matches!(engine, "plugin" | "harbor") || supported.contains(&engine),
        "{} does not support {engine}; use {}",
        task.id,
        supported.join(", ")
    );
    GraderRegistry::for_task(&task).with_context(|| format!("invalid grader in {}", task.id))?;
    Ok(task)
}

fn is_bare(stack: &str) -> bool {
    stack.is_empty() || stack == "none"
}

/// `RunSpec` has one digest per stack, but a bundle's digest depends on its harness. With
/// several harnesses the entry covers all of them; each trial records its own.
fn mod_digests(
    spec: &RunSpec,
    bundles: &HashMap<(String, String), Arc<ResolvedModBundle>>,
) -> Result<BTreeMap<String, String>> {
    let mut digests = BTreeMap::new();
    for stack in spec.mods.iter().filter(|stack| !is_bare(stack)) {
        let parts: BTreeMap<&str, &str> = spec
            .harnesses
            .iter()
            .filter_map(|name| {
                let bundle = bundles.get(&(name.clone(), stack.clone()))?;
                Some((name.as_str(), bundle.mod_digest.as_str()))
            })
            .collect();
        let digest = match parts.first_key_value() {
            Some((_, digest)) if parts.len() == 1 => (*digest).to_owned(),
            // The daemon combines them the same way.
            _ => Digest::of(&serde_json::to_vec(&parts)?).to_string(),
        };
        digests.insert(stack.clone(), digest);
    }
    Ok(digests)
}

// ---------------------------------------------------------------------------
// Scheduling
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
    Run,
    /// Start nothing new; the engine is tearing sandboxes down.
    Requested,
    /// Abandon whatever is still running.
    Forced,
}

struct Job {
    plan: Plan,
    writer: RunWriter,
    stop: watch::Sender<Stop>,
}

impl Job {
    fn stopping(&self) -> bool {
        *self.stop.borrow() != Stop::Run
    }

    async fn cancel_sandboxes(&self, run_id: &str) {
        match timeout(CANCEL_GRACE, self.plan.engine.cancel_run(run_id)).await {
            Ok(Ok(report)) => {
                for error in report.errors {
                    tracing::warn!("sandbox cleanup: {error}");
                }
            }
            Ok(Err(error)) => tracing::warn!("sandbox cleanup failed: {error:#}"),
            Err(_) => tracing::warn!("sandbox cleanup timed out"),
        }
    }
}

#[derive(Clone)]
struct Work {
    record: TrialRecord,
    task: Arc<TaskSpec>,
}

struct Limits {
    concurrency: usize,
    budget: Option<f64>,
    total: usize,
    json: bool,
}

struct Driven {
    /// Why trials were left unfinished, if any were.
    stopped: Option<&'static str>,
    spent: f64,
}

/// Runs the queue. Fails only when results cannot be stored.
async fn drive(
    job: &Arc<Job>,
    queue: Vec<Work>,
    done: &mut Vec<TrialRecord>,
    mut spent: f64,
    limits: &Limits,
) -> Result<Driven> {
    let mut queue = queue.into_iter();
    // Dropping the set aborts its trials, and dropping those releases their sandboxes.
    let mut active = JoinSet::new();
    let mut started = HashMap::new();
    let mut stopped = None;
    loop {
        while active.len() < limits.concurrency && stopped.is_none() && !queue.as_slice().is_empty()
        {
            if job.stopping() {
                stopped = Some("cancelled");
            } else if limits.budget.is_some_and(|budget| spent >= budget) {
                stopped = Some("budget");
            } else if let Some(work) = queue.next() {
                let handle = active.spawn(trial(job.clone(), work.clone()));
                started.insert(handle.id(), work.record);
            }
        }
        let Some(joined) = active.join_next_with_id().await else {
            break;
        };
        let record = match joined {
            Ok((id, result)) => {
                started.remove(&id);
                result?
            }
            Err(error) => {
                let mut record = started
                    .remove(&error.id())
                    .context("lost track of a trial")?;
                record.status = TrialStatus::Errored;
                record.error = Some("the trial task panicked".into());
                record.ended_at = Some(now());
                job.writer.finish_trial(&record)?;
                record
            }
        };
        spent += record.cost_usd;
        done.push(record);
        if let (false, Some(record)) = (limits.json, done.last()) {
            progress(record, done.len(), limits.total);
        }
    }
    if done.iter().any(|t| t.status == TrialStatus::Cancelled) {
        stopped = Some("cancelled");
    }
    Ok(Driven { stopped, spent })
}

fn progress(record: &TrialRecord, finished: usize, total: usize) {
    let wall = Duration::from_millis(record.setup_ms + record.agent_ms + record.verify_ms);
    let labels: Vec<_> = [
        &record.task_id,
        &record.model,
        &record.harness,
        &record.mod_name,
    ]
    .into_iter()
    .filter(|label| !label.is_empty())
    .map(String::as_str)
    .collect();
    eprintln!(
        "[{finished}/{total}] {:<9} {} #{}  {:.1}s  ${:.4}{}",
        record.status.as_str(),
        labels.join(" "),
        record.attempt,
        wall.as_secs_f64(),
        record.cost_usd,
        record
            .error
            .as_ref()
            .map(|error| format!("\n    {error}"))
            .unwrap_or_default()
    );
}

/// Everything spent so far, including on attempts that a retry has since replaced.
fn recorded_cost(layout: &RunLayout) -> Result<f64> {
    let text = fs::read(layout.metrics_jsonl())?;
    Ok(text
        .split(|&byte| byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok()?["cost_usd"].as_f64())
        .sum())
}

// ---------------------------------------------------------------------------
// One trial
// ---------------------------------------------------------------------------

/// Runs and records one trial. Its own failures end up in the record.
async fn trial(job: Arc<Job>, work: Work) -> Result<TrialRecord> {
    let Work { mut record, task } = work;
    let layout = job.writer.layout().trial(&record.trial_id)?;
    // Leftovers of the attempt this one replaces.
    match fs::remove_dir_all(layout.dir()) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    record.started_at = Some(now());
    record.status = TrialStatus::Preparing;
    record.cost_source = tb_harnesses::COST_UNKNOWN.into();
    layout.write_record(&record)?;

    let mut stop = job.stop.subscribe();
    let forced = async {
        let _ = stop.wait_for(|stop| *stop == Stop::Forced).await;
    };
    let result = tokio::select! {
        biased;
        () = forced => Err(anyhow!("run cancelled")),
        result = attempt(&job, &task, &layout, &mut record) => result,
    };
    if let Err(error) = result {
        record.status = if job.stopping() {
            TrialStatus::Cancelled
        } else {
            TrialStatus::Errored
        };
        record.error = Some(format!("{error:#}"));
    }
    record.ended_at = Some(now());
    blocking(move || {
        // Only rewrite untrusted fields. A short token can also occur in a
        // generated trial ID or a status enum, which must remain unchanged.
        record.error = record.error.map(|s| job.plan.redact.text(&s));
        if let Some(reward) = record.reward.take() {
            let mut value = serde_json::to_value(reward)?;
            job.plan.redact.json(&mut value);
            record.reward = Some(serde_json::from_value(value)?);
        }
        job.writer.finish_trial(&record)?;
        Ok(record)
    })
    .await
}

async fn attempt(
    job: &Arc<Job>,
    task: &Arc<TaskSpec>,
    layout: &TrialLayout,
    record: &mut TrialRecord,
) -> Result<()> {
    let plan = &job.plan;
    let scratch = Scratch::new(&plan.scratch)?;
    let diff = agent_phase(job, task, layout, record, &scratch).await?;
    if record.status == TrialStatus::TimedOut {
        return Ok(());
    }

    record.status = TrialStatus::Grading;
    layout.write_record(record)?;
    let workspace = scratch.join("after");
    let outcome = GraderRegistry::for_task(task)?
        .grade(&GradeContext {
            run_id: &record.run_id,
            trial_id: &record.trial_id,
            task,
            workspace_dir: &workspace,
            diff: &diff,
            engine: plan.engine.clone(),
            timeout_secs: task.config.verifier.timeout_sec.ceil() as u64,
            extra_env: BTreeMap::new(),
        })
        .await
        .context("grading failed")?;
    tb_core::atomic_write(
        &layout.verifier_log(),
        &plan.redact.apply(outcome.verifier_log.as_bytes()),
    )?;
    record.verify_ms = outcome.verify_ms;
    let broken = outcome
        .reward
        .gates
        .iter()
        .find(|(name, gate)| !gate.passed && name.rsplit('.').next() == Some("verifier_error"));
    if let Some((_, gate)) = broken {
        let reason = gate.message.as_deref().unwrap_or("no usable output");
        record.status = TrialStatus::Errored;
        record.error = Some(format!("the verifier gave no verdict: {reason}"));
    } else if outcome.reward.passed {
        record.status = TrialStatus::Passed;
    } else {
        record.status = TrialStatus::Failed;
    }
    record.reward = Some(outcome.reward);
    Ok(())
}

/// Runs the agent, stores its artifacts, and leaves its workspace in `scratch/after`.
/// Returns the redacted diff. The sandbox and its secrets are gone when this returns.
async fn agent_phase(
    job: &Arc<Job>,
    task: &Arc<TaskSpec>,
    layout: &TrialLayout,
    record: &mut TrialRecord,
    scratch: &Scratch,
) -> Result<String> {
    let begun = Instant::now();
    let plan = &job.plan;
    let harness = &plan.harnesses[&record.harness];
    let limit = plan
        .spec
        .timeout_secs
        .or_else(|| task.config.agent.timeout_sec.map(|secs| secs.ceil() as u64))
        .unwrap_or(DEFAULT_AGENT_SECS);
    let build = task.config.environment.build_timeout_sec.ceil() as u64;

    let mut request = SandboxRequest::new(
        &record.run_id,
        &record.trial_id,
        TaskSpec::clone(task),
        SandboxPhase::Agent,
    );
    // Also caps setup and copies, which a short agent budget must not cut off.
    request.resources.timeout_secs = Some(limit.max(build));
    let mut mount = |src: PathBuf, dst: String, secret: bool| {
        request.mounts.push(MountSpec {
            src,
            dst,
            read_only: true,
            secret,
        });
    };
    if let Some(layer) = &harness.layer {
        mount(layer.rootfs(), format!("{ROOT}/harness"), false);
    }
    let bundle = plan.bundle(record);
    let staged = match bundle.filter(|bundle| !bundle.secrets.files().is_empty()) {
        Some(bundle) => {
            let dir = bundle.secrets.stage(&private_memory()?)?;
            mount(dir.path().into(), format!("{ROOT}/secrets"), true);
            Some(dir)
        }
        None => None,
    };
    let login = match &harness.login {
        Some((name, secret)) => {
            let dir = Scratch::new(&private_memory()?)?;
            let path = dir.join(name);
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?
                .write_all(secret.expose().as_bytes())?;
            mount(path, format!("{ROOT}/config/{name}"), true);
            Some(dir)
        }
        None => None,
    };

    let sandbox = timeout(
        Duration::from_secs(build) + ENGINE_GRACE,
        plan.engine.prepare(request),
    )
    .await
    .context("preparing the sandbox timed out")?
    .context("cannot prepare the sandbox")?;
    let agent = AgentRun {
        job,
        task,
        layout,
        scratch,
        sandbox: &*sandbox,
        limit,
        begun,
    };
    let produced = agent.run(record).await;
    let destroyed = sandbox.destroy().await;
    drop((staged, login));
    let diff = produced?;
    destroyed.context("cannot destroy the agent sandbox")?;
    Ok(diff)
}

struct AgentRun<'a> {
    job: &'a Arc<Job>,
    task: &'a Arc<TaskSpec>,
    layout: &'a TrialLayout,
    scratch: &'a Scratch,
    sandbox: &'a dyn SandboxHandle,
    limit: u64,
    begun: Instant,
}

impl AgentRun<'_> {
    async fn run(&self, record: &mut TrialRecord) -> Result<String> {
        let plan = &self.job.plan;
        let harness = &plan.harnesses[&record.harness];
        let (root, workdir) = self.probe().await?;
        if plan.engine.kind() == "ssh" {
            // This engine starts from an empty tree.
            let initial = self.task.path.join("environment/workspace");
            if initial.is_dir() {
                self.sandbox.copy_in(&initial, &workdir).await?;
            }
        }
        self.sandbox
            .copy_out(&workdir, &self.scratch.join("before"))
            .await
            .context("cannot snapshot the initial workspace")?;
        let (mut command, preamble) = self.invoke(record, &root, &workdir).await?;
        record.setup_ms = self.begun.elapsed().as_millis() as u64;
        record.status = TrialStatus::RunningAgent;
        self.layout.write_record(record)?;

        let (stream, chunks) = mpsc::channel(256);
        command.stream = Some(stream);
        let running = async {
            tokio::join!(
                self.sandbox.exec(command),
                record_log(chunks, self.layout.agent_log(), &plan.redact)
            )
        };
        let (output, log) = timeout(Duration::from_secs(self.limit) + ENGINE_GRACE, running)
            .await
            .context("the engine did not enforce the agent timeout")?;
        let output = output.context("cannot run the agent")?;
        record.agent_ms = output.duration_ms;
        record.exit_code = Some(output.exit_code);
        self.trajectory(record, log?, preamble).await?;

        let collected = self.collect(&workdir).await;
        if output.timed_out {
            record.status = TrialStatus::TimedOut;
            record.error = Some(format!("the agent exceeded its {}s budget", self.limit));
            // The sandbox may not have survived the kill.
            if let Err(error) = collected {
                tracing::warn!(trial = record.trial_id, "partial artifacts: {error:#}");
            }
            return Ok(String::new());
        }
        // Grading an untouched workspace would blame the model for a bad key or crash.
        ensure!(
            !harness.is_agent() || output.exit_code == 0 || record.tokens_out > 0,
            "the agent exited with {} before responding; see agent.log",
            output.exit_code
        );
        collected
    }

    async fn probe(&self) -> Result<(String, String)> {
        let config = &self.task.config;
        let engine = self.job.plan.engine.kind();
        let local = config
            .local_ns
            .as_ref()
            .filter(|_| engine == "local-ns")
            .and_then(|spec| spec.workdir.as_deref());
        // Must agree with where the graders put the workspace. Empty: the image decides.
        let wanted = local
            .or(config.environment.workdir.as_deref())
            .unwrap_or(match engine {
                "local-ns" | "ssh" => "/workspace",
                _ => "",
            });
        let output = self
            .sandbox
            .exec(ExecRequest::new(["sh", "-c", PROBE, "sh", wanted]))
            .await?;
        ensure!(
            output.exit_code == 0 && !output.timed_out,
            "cannot enter the workspace: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        let text = String::from_utf8(output.stdout)?;
        let (root, workdir) = text.split_once('\n').context("unexpected probe output")?;
        ensure!(workdir.starts_with('/'), "unexpected workspace {workdir:?}");
        Ok((root.into(), workdir.into()))
    }

    /// Copies the harness's files in and returns the command that starts it.
    async fn invoke(
        &self,
        record: &TrialRecord,
        root: &str,
        workdir: &str,
    ) -> Result<(ExecRequest, Vec<AtifStep>)> {
        let plan = &self.job.plan;
        let harness = &plan.harnesses[&record.harness];
        let oracle = harness.adapter.name() == "oracle";
        let bundle = plan.bundle(record).cloned();

        let mut ctx = HarnessRunContext {
            model: record.model.clone(),
            instruction: self.task.instruction.clone(),
            instruction_file: format!("{root}{ROOT}/instruction.md").into(),
            workdir: format!("{root}{workdir}").into(),
            custom_command: harness.command.clone(),
            binary: harness.layer.as_ref().map(|l| l.sandbox_binary().into()),
            config_root: harness.is_agent().then(|| CONFIG_ROOT.into()),
            extra_args: harness.args.clone(),
            ..Default::default()
        };
        let mut secrets = BTreeMap::new();
        if let Some(bundle) = &bundle {
            ctx.config_files = bundle.files.clone();
            ctx.env.extend(bundle.env.clone());
            secrets.extend(bundle.secrets.env.clone());
        }
        ctx.env.extend(harness.config.env.clone());
        if oracle {
            ctx.env.extend(self.task.config.solution.env.clone());
            ctx.env
                .insert("TB_WORKSPACE".into(), format!("{root}{workdir}"));
        }
        let route = (record.harness.clone(), record.model.clone());
        if let Some(route) = plan.routes.get(&route) {
            let mut staging = SecretStaging::default();
            ctx.bind_provider(harness.adapter, route, &mut staging)?;
            secrets.extend(staging.env);
        }
        secrets.extend(harness.secrets.clone());
        // Adapters translate the suffix to their CLI's effort flag. An
        // explicit matrix variant takes precedence over the config default.
        if harness.is_agent()
            && let Some(effort) = &harness.config.reasoning_effort
            && !ctx.model.contains('#')
        {
            ctx.model = format!("{}#{effort}", ctx.model);
        }
        let invocation = harness.adapter.build_invocation(&ctx)?;

        let relocate = Rewriter::new(
            [
                (LAYER_MOUNT, "harness"),
                (CONFIG_ROOT, "config"),
                (SECRET_ROOT, "secrets"),
            ]
            .map(|(from, to)| (from.into(), format!("{root}{ROOT}/{to}").into())),
        );
        if oracle {
            let solution = self.task.path.join("solution");
            ensure!(
                solution.join("solve.sh").is_file(),
                "the task has no solution/solve.sh"
            );
            self.sandbox.copy_in(&solution, "/solution").await?;
        } else {
            let stage = self.scratch.join("stage");
            let files: Vec<_> = invocation
                .files
                .iter()
                .map(|(path, bytes)| {
                    let name = path.strip_prefix(CONFIG_ROOT)?.to_owned();
                    let run = bundle
                        .as_ref()
                        .is_some_and(|bundle| bundle.executable.contains(&name));
                    Ok((name, relocate.apply(bytes), run))
                })
                .collect::<Result<_>>()?;
            let (instruction, agent) = (self.task.instruction.clone(), harness.is_agent());
            let source = stage.clone();
            blocking(move || {
                fs::create_dir(&stage)?;
                fs::write(stage.join("instruction.md"), instruction)?;
                if agent {
                    // Codex refuses to start when its config root is missing.
                    fs::create_dir(stage.join("config"))?;
                }
                for (name, bytes, run) in files {
                    let path = stage.join("config").join(name);
                    fs::create_dir_all(path.parent().context("config file has no parent")?)?;
                    fs::write(&path, bytes)?;
                    if run {
                        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
                    }
                }
                Ok(())
            })
            .await?;
            self.sandbox
                .copy_in(&source, ROOT)
                .await
                .context("cannot copy the harness configuration in")?;
        }

        let argv = invocation.argv.iter().map(|arg| {
            if oracle && arg == "/solution/solve.sh" {
                format!("{root}{arg}")
            } else if *arg == self.task.instruction {
                arg.clone()
            } else {
                relocate.text(arg)
            }
        });
        let mut command = ExecRequest::new(argv);
        command.workdir = Some(workdir.into());
        command.timeout_secs = Some(self.limit);
        for (key, value) in &invocation.env {
            command.env.insert(key.clone(), relocate.text(value));
        }
        for (key, secret) in secrets {
            command.env.insert(key, secret.expose().into());
        }
        let before = self.scratch.join("before");
        let workspace = blocking(move || crate::preamble::Workspace::scan(&before)).await?;
        let overlay =
            crate::preamble::overlay(&invocation.files, Path::new(CONFIG_ROOT), &record.harness)
                .map(|bytes| relocate.text(&String::from_utf8_lossy(bytes)));
        let preamble = crate::preamble::Capture {
            trial: record,
            task: self.task,
            model: &ctx.model,
            workdir,
            argv: &command.argv,
            timeout_secs: command.timeout_secs,
            bundle: bundle.as_deref(),
            overlay: overlay.as_deref(),
            workspace,
        }
        .steps(|s| crate::credentials().text(&plan.redact.text(s)))?;
        Ok((command, preamble))
    }

    async fn trajectory(
        &self,
        record: &mut TrialRecord,
        log: String,
        preamble: Vec<AtifStep>,
    ) -> Result<()> {
        let harness = &self.job.plan.harnesses[&record.harness];
        let extra = self.scratch.join("extra");
        fs::create_dir(&extra)?;
        fs::write(
            extra.join("trial.json"),
            serde_json::to_vec(&json!({"model": record.model}))?,
        )?;
        if harness.adapter.name() == "codex" {
            // Usage of a killed run is only in its rollout, which may not exist either.
            let sessions = format!("{ROOT}/config/sessions");
            if let Err(error) = self
                .sandbox
                .copy_out(&sessions, &extra.join("sessions"))
                .await
            {
                tracing::debug!("no codex rollout: {error:#}");
            }
        }
        let (job, layout) = (self.job.clone(), self.layout.clone());
        let adapter = harness.adapter;
        let (session, model) = (record.trial_id.clone(), record.model.clone());
        let usage = blocking(move || {
            let parsed = adapter.finalize_trajectory(&log, &extra);
            let (mut trajectory, usage) = parsed.unwrap_or_else(|error| {
                tracing::warn!(trial = session, "unusable trajectory");
                let message = format!("The agent log could not be parsed: {error:#}");
                let trajectory = AtifTrajectory {
                    session_id: session,
                    agent: AtifAgent {
                        name: adapter.name().into(),
                        version: adapter.default_version().into(),
                        ..Default::default()
                    },
                    steps: vec![AtifStep::new(1, StepKind::Error, message)],
                    ..Default::default()
                };
                (trajectory, TokenUsage::default())
            });
            if trajectory.agent.model_name.is_none() && !model.is_empty() {
                trajectory.agent.model_name = Some(model);
            }
            trajectory.prepend_steps(preamble);
            trajectory.validate()?;
            let mut value = serde_json::to_value(&trajectory)?;
            job.plan.redact.json(&mut value);
            layout.write_trajectory(&value)?;
            Ok(usage)
        })
        .await?;
        record.tokens_in = usage.tokens_in;
        record.tokens_out = usage.tokens_out;
        record.tokens_cache_read = usage.tokens_cache_read;
        record.tokens_reasoning = usage.tokens_reasoning;
        record.cost_usd = usage.cost_usd;
        record.cost_source = usage.cost_source;
        Ok(())
    }

    /// Collect hooks, declared artifacts, the final workspace, and its diff.
    async fn collect(&self, workdir: &str) -> Result<String> {
        let config = &self.task.config;
        for hook in &config.verifier.collect {
            let mut command = ExecRequest::shell(&hook.command);
            command.workdir = Some(workdir.into());
            command.timeout_secs = Some(hook.timeout_sec.ceil() as u64);
            let output = self.sandbox.exec(command).await?;
            if output.exit_code != 0 {
                tracing::warn!(task = self.task.id, "collect hook failed: {}", hook.command);
            }
        }
        for (index, artifact) in config.artifacts.iter().enumerate() {
            let source = if artifact.source.starts_with('/') {
                artifact.source.clone()
            } else {
                format!("{}/{}", workdir.trim_end_matches('/'), artifact.source)
            };
            let held = self.scratch.join(format!("artifact-{index}"));
            // Like Harbor, a missing artifact does not fail the trial.
            if let Err(error) = self.sandbox.copy_out(&source, &held).await {
                tracing::warn!(task = self.task.id, "artifact {source}: {error:#}");
                continue;
            }
            let destination = artifact
                .destination
                .clone()
                .filter(|destination| !destination.is_empty())
                .unwrap_or_else(|| artifact.source.trim_start_matches('/').into());
            let (job, layout) = (self.job.clone(), self.layout.clone());
            let exclude = artifact.exclude.clone();
            blocking(move || {
                let destination = Path::new(&destination);
                store_artifact(&layout, &held, destination, &exclude, &job.plan.redact)
            })
            .await
            .with_context(|| format!("cannot store artifact {source}"))?;
        }

        self.sandbox
            .copy_out(workdir, &self.scratch.join("after"))
            .await
            .context("cannot copy the workspace out")?;
        let (job, layout) = (self.job.clone(), self.layout.clone());
        let scratch = self.scratch.0.clone();
        blocking(move || {
            let diff =
                workspace_diff(&scratch, &job.plan.redact).context("cannot diff the workspace")?;
            layout.write_diff(&diff)?;
            Ok(String::from_utf8_lossy(&diff).into_owned())
        })
        .await
    }
}

/// Appends output to `path` as whole redacted lines, so a secret split across chunks is
/// still caught, and returns everything written. The two streams never share a line.
async fn record_log(
    mut chunks: mpsc::Receiver<StreamChunk>,
    path: PathBuf,
    redact: &Rewriter,
) -> Result<String> {
    let mut file = tokio::fs::File::create(&path).await?;
    let mut partial = [Vec::new(), Vec::new()];
    let mut log = Vec::new();
    while let Some(chunk) = chunks.recv().await {
        let pending = &mut partial[usize::from(chunk.stderr)];
        let end = chunk.data.iter().rposition(|&byte| byte == b'\n');
        let (lines, rest) = chunk.data.split_at(end.map_or(0, |at| at + 1));
        if !lines.is_empty() {
            pending.extend_from_slice(lines);
            let clean = redact.apply(pending);
            pending.clear();
            file.write_all(&clean).await?;
            file.flush().await?;
            log.extend_from_slice(&clean);
        }
        pending.extend_from_slice(rest);
    }
    for pending in partial.iter().filter(|pending| !pending.is_empty()) {
        let mut clean = redact.apply(pending);
        clean.push(b'\n');
        file.write_all(&clean).await?;
        log.extend_from_slice(&clean);
    }
    file.flush().await?;
    Ok(String::from_utf8_lossy(&log).into_owned())
}

fn store_artifact(
    layout: &TrialLayout,
    source: &Path,
    name: &Path,
    exclude: &[String],
    redact: &Rewriter,
) -> Result<()> {
    let path = name.to_string_lossy();
    let base = name.file_name().unwrap_or_default().to_string_lossy();
    let excluded = |pattern: &String| {
        glob(pattern.as_bytes(), path.as_bytes()) || glob(pattern.as_bytes(), base.as_bytes())
    };
    if exclude.iter().any(excluded) || redact.contains(name.as_os_str().as_encoded_bytes()) {
        return Ok(());
    }
    let kind = fs::symlink_metadata(source)?.file_type();
    if kind.is_dir() {
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            let name = name.join(entry.file_name());
            store_artifact(layout, &entry.path(), &name, exclude, redact)?;
        }
    } else if kind.is_file() {
        layout.write_artifact(name, &redact.apply(&fs::read(source)?))?;
    }
    Ok(())
}

/// `*` and `?`, both of which cross `/` as in `tar --exclude`.
fn glob(pattern: &[u8], text: &[u8]) -> bool {
    match (pattern.split_first(), text.split_first()) {
        (None, None) => true,
        (Some((b'*', rest)), _) => {
            glob(rest, text)
                || text
                    .split_first()
                    .is_some_and(|(_, text)| glob(pattern, text))
        }
        (Some((p, pattern)), Some((t, text))) => (*p == b'?' || p == t) && glob(pattern, text),
        _ => false,
    }
}

/// Diffs `before` and `after` on the host with a private repository, so neither the image
/// nor the agent's own repository matters.
fn workspace_diff(scratch: &Path, redact: &Rewriter) -> Result<Vec<u8>> {
    let (before, after) = (scratch.join("before"), scratch.join("after"));
    let git = |tree: &Path, args: &[&str], stdin: &[u8]| -> Result<Output> {
        let mut child = Command::new("git")
            .args(args)
            .current_dir(tree)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_DIR", scratch.join("diff.git"))
            .env("GIT_WORK_TREE", tree)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("cannot start git")?;
        child
            .stdin
            .take()
            .context("git has no stdin")?
            .write_all(stdin)?;
        Ok(child.wait_with_output()?)
    };
    let run = |tree: &Path, args: &[&str]| -> Result<Vec<u8>> {
        let output = git(tree, args, b"")?;
        ensure!(
            output.status.success(),
            "git {} failed: {}",
            args[0],
            redact.text(String::from_utf8_lossy(&output.stderr).trim())
        );
        Ok(output.stdout)
    };
    run(&before, &["init", "-q"])?;
    run(&before, &["add", "-A", "--", "."])?;
    let base = String::from_utf8(run(&before, &["write-tree"])?)?;
    run(&after, &["add", "-A", "--", "."])?;

    let mut args = vec!["diff", "--cached", "--no-ext-diff", "--no-textconv"];
    let patterns = redact.patterns();
    // Binary hunks are compressed, which would carry a secret past the redaction. Exit
    // code 1 is git's "no match".
    let leaked = !patterns.is_empty()
        && git(&after, &["grep", "--cached", "-aFq", "-f", "-"], &patterns)?
            .status
            .code()
            != Some(1);
    if !leaked {
        args.push("--binary");
    }
    args.extend([base.trim(), "--", "."]);
    Ok(redact.apply(&run(&after, &args)?))
}

// ---------------------------------------------------------------------------
// Rewriting and scratch space
// ---------------------------------------------------------------------------

/// Replaces fixed byte strings, longest first.
pub(crate) struct Rewriter {
    pairs: Vec<(Vec<u8>, Vec<u8>)>,
    first: [bool; 256],
}

impl Rewriter {
    pub(crate) fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    pub(crate) fn provider_env() -> Self {
        let keys = [
            Provider::OpenRouter,
            Provider::Anthropic,
            Provider::OpenAi,
            Provider::LiteLlm,
        ]
        .into_iter()
        .filter_map(Provider::key_env)
        .filter_map(|name| std::env::var(name).ok())
        .collect::<Vec<_>>();
        // A short placeholder such as "x" must not rewrite JSON field names
        // or make commands containing that character impossible to invoke.
        Self::redacting(
            keys.iter()
                .map(String::as_str)
                .filter(|v| v.trim().len() >= 8),
        )
    }

    pub(crate) fn contains(&self, data: &[u8]) -> bool {
        !self.pairs.is_empty()
            && data.iter().enumerate().any(|(at, &byte)| {
                self.first[usize::from(byte)]
                    && self
                        .pairs
                        .iter()
                        .any(|(from, _)| data[at..].starts_with(from))
            })
    }

    fn new(pairs: impl IntoIterator<Item = (Vec<u8>, Vec<u8>)>) -> Self {
        let mut pairs: Vec<_> = pairs
            .into_iter()
            .filter(|(from, _)| !from.is_empty())
            .collect();
        pairs.sort_by(|(a, _), (b, _)| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        pairs.dedup();
        let mut first = [false; 256];
        for (from, _) in &pairs {
            first[usize::from(from[0])] = true;
        }
        Self { pairs, first }
    }

    /// Covers each secret as it is, JSON-escaped and URL-encoded. For credential files it
    /// also covers the parts an agent would print separately.
    pub(crate) fn redacting<'a>(secrets: impl IntoIterator<Item = &'a str>) -> Self {
        fn leaves(value: &Value, out: &mut Vec<String>) {
            match value {
                // Long enough to be a token rather than a setting.
                Value::String(text)
                    if text.len() >= 16
                        && !text.contains("://")
                        && !text.contains(char::is_whitespace) =>
                {
                    out.push(text.clone());
                }
                Value::Array(items) => items.iter().for_each(|item| leaves(item, out)),
                Value::Object(map) => map.values().for_each(|item| leaves(item, out)),
                _ => {}
            }
        }
        let mut values = Vec::new();
        for secret in secrets.into_iter().map(str::trim) {
            values.push(secret.to_owned());
            match serde_json::from_str::<Value>(secret) {
                Ok(value) if value.is_object() || value.is_array() => leaves(&value, &mut values),
                _ => {}
            }
            // Lines flush independently, even when a credential spans chunks.
            if secret.contains('\n') {
                values.extend(
                    secret
                        .lines()
                        .map(str::trim)
                        .filter(|s| {
                            !s.is_empty() && !matches!(*s, "{" | "}" | "[" | "]" | "}," | "],")
                        })
                        .map(str::to_owned),
                );
            }
        }
        Self::new(values.into_iter().flat_map(|value| {
            let quoted = Value::from(value.as_str()).to_string();
            let escaped = quoted[1..quoted.len() - 1].to_owned();
            let encoded = urlencoding::encode(&value).into_owned();
            [value, escaped, encoded].map(|from| (from.into_bytes(), b"[REDACTED]".to_vec()))
        }))
    }

    fn apply(&self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len());
        let (mut at, mut kept) = (0, 0);
        while at < data.len() {
            let hit = self.first[usize::from(data[at])]
                .then(|| {
                    self.pairs
                        .iter()
                        .find(|(from, _)| data[at..].starts_with(from))
                })
                .flatten();
            if let Some((from, to)) = hit {
                out.extend_from_slice(&data[kept..at]);
                out.extend_from_slice(to);
                at += from.len();
                kept = at;
            } else {
                at += 1;
            }
        }
        out.extend_from_slice(&data[kept..]);
        out
    }

    pub(crate) fn text(&self, text: &str) -> String {
        if self.pairs.is_empty() {
            return text.to_owned();
        }
        String::from_utf8_lossy(&self.apply(text.as_bytes())).into_owned()
    }

    /// Tool arguments and reward gate names can contain user-controlled keys.
    pub(crate) fn json(&self, value: &mut Value) {
        if self.pairs.is_empty() {
            return;
        }
        match value {
            Value::String(text) => *text = self.text(text),
            Value::Array(items) => items.iter_mut().for_each(|item| self.json(item)),
            Value::Object(map) => {
                map.values_mut().for_each(|item| self.json(item));
                if map.keys().any(|key| self.contains(key.as_bytes())) {
                    *map = std::mem::take(map)
                        .into_iter()
                        .map(|(k, v)| (self.text(&k), v))
                        .collect();
                }
            }
            _ => {}
        }
    }

    /// One pattern per line, for `git grep -F`. Multi-line values are covered by their lines.
    fn patterns(&self) -> Vec<u8> {
        let single = self.pairs.iter().filter(|(from, _)| !from.contains(&b'\n'));
        single
            .flat_map(|(from, _)| from.iter().copied().chain(*b"\n"))
            .collect()
    }
}

/// A private directory, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(parent: &Path) -> Result<Self> {
        let path = parent.join(format!("tb-{}", uuid::Uuid::now_v7().simple()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .with_context(|| format!("cannot create {}", path.display()))?;
        Ok(Self(path))
    }

    fn join(&self, name: impl AsRef<Path>) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        /// Agents leave read-only directories behind (Go's module cache, for one).
        fn unlock(dir: &Path) -> std::io::Result<()> {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    unlock(&entry.path())?;
                }
            }
            Ok(())
        }
        if fs::remove_dir_all(&self.0).is_err()
            && let Err(error) = unlock(&self.0).and_then(|()| fs::remove_dir_all(&self.0))
        {
            tracing::warn!("cannot remove {}: {error}", self.0.display());
        }
    }
}

/// A tmpfs for credential files, so they never reach a disk.
fn private_memory() -> Result<PathBuf> {
    dirs::runtime_dir()
        .into_iter()
        .chain([PathBuf::from("/dev/shm")])
        .find(|dir| dir.is_dir())
        .context("no tmpfs for credential files; set XDG_RUNTIME_DIR")
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work).await?
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn git_sha() -> Option<String> {
    let output = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    let sha = String::from_utf8(output.stdout).ok()?;
    output.status.success().then(|| sha.trim().to_owned())
}

// ---------------------------------------------------------------------------
// Results
// ---------------------------------------------------------------------------

struct Cell {
    mod_name: String,
    matrix: MatrixCell,
    trials: Vec<TrialRecord>,
}

impl Cell {
    fn to_json(&self) -> Result<Value> {
        let mut value = serde_json::to_value(&self.matrix)?;
        value["mod_name"] = json!(self.mod_name);
        Ok(value)
    }

    fn labels(&self) -> [(&'static str, &str); 3] {
        [
            ("model", self.matrix.model.as_str()),
            ("harness", self.matrix.harness.as_str()),
            ("mod", self.mod_name.as_str()),
        ]
    }
}

fn is_unpriced(trial: &TrialRecord) -> bool {
    trial.tokens_in + trial.tokens_out > 0 && trial.cost_source == tb_harnesses::COST_UNKNOWN
}

/// Cancelled trials have no outcome, so they count towards cost and time only. pass@k and
/// pass^k are averaged over the task and cell groups that have at least `k` outcomes.
fn aggregate(trials: &[TrialRecord], k: u32) -> AggregateStats {
    let mut stats = AggregateStats::default();
    let mut groups: BTreeMap<_, (u64, u64)> = BTreeMap::new();
    for trial in trials {
        stats.cost_usd += trial.cost_usd;
        stats.duration_ms += trial.setup_ms + trial.agent_ms + trial.verify_ms;
        if trial.status == TrialStatus::Cancelled || !trial.status.is_terminal() {
            continue;
        }
        let passed = u64::from(trial.status == TrialStatus::Passed);
        stats.trials += 1;
        stats.passed += passed;
        let key = (
            &trial.task_id,
            &trial.model,
            &trial.harness,
            &trial.mod_name,
        );
        let group = groups.entry(key).or_default();
        group.0 += 1;
        group.1 += passed;
    }
    let mean = |estimate: fn(u64, u64, u64) -> Option<f64>| {
        let rates: Vec<f64> = groups
            .values()
            .filter_map(|&(n, passed)| estimate(n, passed, k.into()))
            .collect();
        // An empty float sum is -0.0.
        (0.0 + rates.iter().sum::<f64>()) / rates.len().max(1) as f64
    };
    stats.pass_at_k = mean(tb_core::pass_at_k);
    stats.pass_pow_k = mean(tb_core::pass_pow_k);
    let interval = tb_core::wilson_ci_95(stats.passed, stats.trials);
    stats.wilson_ci = [interval.low, interval.high];
    stats
}

/// One cell per model, harness and mod, in the order the spec lists them.
fn cells(run_id: &str, spec: &RunSpec, trials: &[TrialRecord]) -> Vec<Cell> {
    fn axis(values: &[String]) -> Vec<&str> {
        if values.is_empty() {
            vec![""]
        } else {
            values.iter().map(String::as_str).collect()
        }
    }
    let mut cells = Vec::new();
    for model in axis(&spec.models) {
        for harness in axis(&spec.harnesses) {
            for mod_name in axis(&spec.mods) {
                let trials: Vec<_> = trials
                    .iter()
                    .filter(|t| t.model == model && t.harness == harness && t.mod_name == mod_name)
                    .cloned()
                    .collect();
                cells.push(Cell {
                    mod_name: mod_name.into(),
                    matrix: MatrixCell {
                        run_id: run_id.into(),
                        model: model.into(),
                        harness: harness.into(),
                        mod_digest: trials
                            .first()
                            .map(|trial| trial.mod_digest.clone())
                            .unwrap_or_default(),
                        stats: aggregate(&trials, spec.k),
                    },
                    trials,
                });
            }
        }
    }
    cells
}

/// Compares every cell with the first one, the baseline. `changed` names the axes that
/// differ, since a crossed sweep changes several at once.
fn compare(cells: &[Cell]) -> Vec<Value> {
    let Some((baseline, variants)) = cells.split_first() else {
        return Vec::new();
    };
    let describe = |cell: &Cell| -> Value {
        cell.labels()
            .iter()
            .map(|(axis, value)| ((*axis).to_owned(), json!(value)))
            .collect::<serde_json::Map<_, _>>()
            .into()
    };
    variants
        .iter()
        .map(|variant| {
            let changed: Vec<_> = baseline
                .labels()
                .iter()
                .zip(variant.labels())
                .filter(|(a, b)| a.1 != b.1)
                .map(|(a, _)| a.0)
                .collect();
            json!({
                "baseline": describe(baseline),
                "variant": describe(variant),
                "changed": changed,
                "diff": RunDiff::compute(&baseline.trials, &variant.trials, BOOTSTRAP_RESAMPLES, 0),
            })
        })
        .collect()
}

/// Uses the configured ntfy topic, or the `notify` command and its own configuration.
async fn notify(
    config: &TbConfig,
    run: &RunRecord,
    stats: &AggregateStats,
    total: usize,
) -> Result<()> {
    const LIMIT: Duration = Duration::from_secs(20);
    let name = if run.spec.name.is_empty() {
        &run.run_id
    } else {
        &run.spec.name
    };
    let title = format!("tetrabench: {name} {}", run.status);
    let message = format!(
        "{}/{total} passed, ${:.2}\n{}",
        stats.passed, stats.cost_usd, run.run_id
    );
    let Some(topic) = &config.ntfy.topic else {
        let status = tokio::process::Command::new("notify")
            .args(["--quiet", "--title", &title, &message])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status();
        let status = timeout(LIMIT, status)
            .await
            .context("notify timed out")?
            .context("set ntfy.topic or install notify")?;
        ensure!(status.success(), "notify failed ({status})");
        return Ok(());
    };
    // ntfy takes JSON at the server root only. Unlike headers, it allows any title.
    let mut request = reqwest::Client::new()
        .post(&config.ntfy.server)
        .timeout(LIMIT)
        .json(&json!({"topic": topic, "title": title, "message": message}));
    if let Some(reference) = config.ntfy.token.clone() {
        let token = blocking(move || AuthResolver::default().resolve(&reference)).await?;
        request = request.bearer_auth(token.expose());
    }
    request.send().await?.error_for_status()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tb_core::BaseDirs;
    use tb_harnesses::ModResolveOptions;

    const SECRET: &str = "fixture-value/with \"quotes\"";
    const PASS_IF_42: &str = r#"[ "$(cat answer)" = 42 ] && r=1 || r=0
echo "{\"reward\":$r}" > /logs/verifier/reward.json"#;

    struct Fixture {
        dir: tempfile::TempDir,
        config: TbConfig,
    }

    impl Fixture {
        /// `command` is what the custom harness runs.
        fn new(command: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            for (name, text) in [
                ("task/task.toml", "artifacts = [\"out\"]\n"),
                ("task/instruction.md", "Write 42 to answer."),
                ("task/environment/workspace/seed", "seed\n"),
                ("task/solution/solve.sh", "echo 42 > answer"),
                ("task/tests/test.sh", PASS_IF_42),
                ("secret", SECRET),
            ] {
                let path = root.join(name);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, text).unwrap();
            }
            let secret = root.join("secret");
            fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
            let mut config = TbConfig::for_dirs(&BaseDirs {
                home: root.join("home"),
                config: root.join("config"),
                data: root.join("data"),
                cache: root.join("cache"),
                runtime: None,
            });
            config.harnesses.insert(
                "custom".into(),
                HarnessConfig {
                    args: Some(vec![command.into()]),
                    secrets: [("FIXTURE_VALUE".into(), SecretRef::File(secret))].into(),
                    ..Default::default()
                },
            );
            Self { dir, config }
        }

        fn spec(&self, harnesses: &[&str]) -> RunSpec {
            RunSpec {
                tasks: vec![self.dir.path().join("task").to_string_lossy().into_owned()],
                harnesses: harnesses.iter().map(ToString::to_string).collect(),
                concurrency: Some(2),
                ..Default::default()
            }
        }

        fn layout(&self) -> RunLayout {
            RunLayout::new(self.dir.path().join("runs"), "r1").unwrap()
        }

        async fn run(&self, spec: &RunSpec, budget: Option<f64>) -> Value {
            let runs = self.dir.path().join("runs");
            execute_with(spec.clone(), &runs, true, "r1", budget, self.config.clone())
                .await
                .unwrap()
        }

        fn trials(&self) -> Vec<TrialRecord> {
            let trials = self.layout().trials().unwrap();
            trials.iter().map(|t| t.read_record().unwrap()).collect()
        }
    }

    fn files(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files(&path, out);
            } else {
                out.push(path);
            }
        }
    }

    #[tokio::test]
    async fn split_lines_and_untrusted_keys_are_redacted() {
        let redact = Rewriter::redacting(["firstpart\nlastpart"]);
        let (tx, rx) = mpsc::channel(3);
        for (stderr, data) in [
            (false, "firstpart\nla"),
            (true, "firstpart\n"),
            (false, "stpart"),
        ] {
            tx.send(StreamChunk {
                stderr,
                data: data.as_bytes().to_vec(),
            })
            .await
            .unwrap();
        }
        drop(tx);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.log");
        let log = record_log(rx, path.clone(), &redact).await.unwrap();
        assert_eq!(log, "[REDACTED]\n".repeat(3));
        assert_eq!(fs::read_to_string(path).unwrap(), log);
        let mut payload = json!({"tool_args":{"firstpart":"lastpart"}});
        redact.json(&mut payload);
        assert_eq!(payload, json!({"tool_args":{"[REDACTED]":"[REDACTED]"}}));
    }

    #[tokio::test]
    async fn matrix_writes_the_contract_without_secrets() {
        let fixture = Fixture::new(
            r#"echo "value: $FIXTURE_VALUE"; mkdir out
printf '%s' "$FIXTURE_VALUE" | tee out/text leaked >/dev/null
mkdir "out/${FIXTURE_VALUE%%/*}"; touch "out/$FIXTURE_VALUE"
printf '\0%s' "$FIXTURE_VALUE" > binary; echo 41 > answer"#,
        );
        let result = fixture
            .run(&fixture.spec(&["oracle", "custom"]), None)
            .await;
        assert_eq!(result["status"], "completed", "{result:#}");
        assert_eq!(result["stats"]["trials"], 2);
        assert_eq!(result["stats"]["passed"], 1);
        assert_eq!(result["cells"][0]["stats"]["pass_at_k"], 1.0);
        assert_eq!(result["comparison"][0]["changed"], json!(["harness"]));
        assert_eq!(result["comparison"][0]["diff"]["regressions"], 1);

        let layout = fixture.layout();
        assert_eq!(layout.read_run().unwrap().status, RunStatus::Completed);
        let rows = tb_core::read_trials_parquet(layout.results_parquet()).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.task_id == "task"));
        for trial in layout.trials().unwrap() {
            for path in [
                trial.reward_json(),
                trial.trajectory_json(),
                trial.agent_log(),
                trial.verifier_log(),
                trial.diff_patch(),
            ] {
                assert!(path.is_file(), "{}", path.display());
            }
            let diff = fs::read_to_string(trial.diff_patch()).unwrap();
            assert!(diff.contains("answer") && !diff.contains("seed"), "{diff}");
            if trial.read_record().unwrap().harness == "custom" {
                let log = fs::read_to_string(trial.agent_log()).unwrap();
                assert_eq!(log, "value: [REDACTED]\n");
                let artifact = fs::read(trial.artifact("out/text").unwrap()).unwrap();
                assert_eq!(artifact, b"[REDACTED]");
                assert!(!diff.contains("GIT binary patch"), "{diff}");
            }
        }
        let mut written = Vec::new();
        files(layout.dir(), &mut written);
        for path in written {
            assert!(!path.to_string_lossy().contains(SECRET));
            let bytes = fs::read(&path).unwrap();
            let leaked = bytes
                .windows(13)
                .any(|part| part == &SECRET.as_bytes()[..13]);
            assert!(!leaked, "{}", path.display());
        }
        let scratch = fixture.config.paths.cache_dir.join("offline");
        assert_eq!(fs::read_dir(scratch).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn resume_keeps_passes_and_budget_counts_earlier_attempts() {
        let mut fixture = Fixture::new("echo 41 > answer");
        let spec = fixture.spec(&["oracle", "custom"]);
        fixture.run(&spec, None).await;
        let before = fixture.trials();

        let metrics = fixture.layout().metrics_jsonl();
        let mut file = fs::OpenOptions::new().append(true).open(metrics).unwrap();
        file.write_all(b"{\"cost_usd\":5}\n").unwrap();
        drop(file);
        let result = fixture.run(&spec, Some(1.0)).await;
        assert_eq!(result["stop_reason"], "budget", "{result:#}");
        assert_eq!(result["finished"], 1);
        assert_eq!(fixture.trials(), before);

        fixture.config.harnesses.get_mut("custom").unwrap().args =
            Some(vec!["echo 42 > answer".into()]);
        let result = fixture.run(&spec, None).await;
        assert_eq!(result["stats"]["passed"], 2, "{result:#}");
        for (old, new) in before.iter().zip(fixture.trials()) {
            let kept = old.status == TrialStatus::Passed;
            assert_eq!(*old == new, kept, "{}", new.harness);
        }
        fs::write(fixture.dir.path().join("task/instruction.md"), "New task").unwrap();
        let err = execute_with(
            spec,
            &fixture.dir.path().join("runs"),
            true,
            "r1",
            None,
            fixture.config.clone(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("task files changed"), "{err}");
    }

    #[tokio::test]
    async fn timeouts_and_cancellation_stop_the_agent() {
        let fixture = Fixture::new("echo 42 > answer; echo started; sleep 60");
        let mut spec = fixture.spec(&["custom"]);
        spec.timeout_secs = Some(1);
        let started = Instant::now();
        fixture.run(&spec, None).await;
        let trial = fixture.trials().remove(0);
        assert_eq!(trial.status, TrialStatus::TimedOut, "{trial:?}");
        assert_eq!(trial.reward, None);

        let fixture = Fixture::new("echo started; sleep 60");
        let mut spec = fixture.spec(&["custom"]);
        spec.k = 2;
        spec.concurrency = Some(1);
        let layout = fixture.layout();
        let running = || {
            let trials = layout.trials().unwrap();
            trials.iter().any(|trial| trial.agent_log().exists())
        };
        let cancel = async {
            while !running() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            fs::write(layout.dir().join(CANCEL_FLAG), "").unwrap();
        };
        let (result, ()) = tokio::join!(fixture.run(&spec, None), cancel);
        assert_eq!(result["status"], "cancelled", "{result:#}");
        assert_eq!(result["finished"], 1);
        assert_eq!(fixture.trials()[0].status, TrialStatus::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(40));
    }

    #[test]
    fn rewriter_covers_encodings_and_credential_files() {
        let login = r#"{"tokens":{"access":"abcdefghijklmnopqrst"},"mode":"chatgpt"}"#;
        let redact = Rewriter::redacting([SECRET, login, "tiny"]);
        assert_eq!(redact.text(SECRET), "[REDACTED]");
        assert_eq!(redact.text(&urlencoding::encode(SECRET)), "[REDACTED]");
        assert_eq!(redact.text(&json!(SECRET).to_string()), "\"[REDACTED]\"");
        assert_eq!(redact.text("abcdefghijklmnopqrst!"), "[REDACTED]!");
        assert_eq!(redact.text("tiny chatgpt"), "[REDACTED] chatgpt");
        let longest = Rewriter::new([
            (b"ab".to_vec(), b"x".to_vec()),
            (b"abc".to_vec(), b"y".to_vec()),
        ]);
        assert_eq!(longest.text("abcab"), "yx");
    }

    #[test]
    fn canonical_roots_match_the_mod_resolver() {
        let options = ModResolveOptions::default();
        assert_eq!(options.config_root, Path::new(CONFIG_ROOT));
        assert_eq!(options.secret_root, Path::new(SECRET_ROOT));
    }

    #[test]
    fn globs() {
        for (pattern, text, expected) in [
            ("*.tmp", "a/b.tmp", true),
            ("a?c", "abc", true),
            ("a*", "ba", false),
            ("*", "", true),
        ] {
            assert_eq!(glob(pattern.as_bytes(), text.as_bytes()), expected);
        }
    }

    #[test]
    fn cancelled_trials_have_no_outcome() {
        let trial = |status, attempt| TrialRecord {
            task_id: "t".into(),
            status,
            attempt,
            cost_usd: 0.5,
            ..Default::default()
        };
        let stats = aggregate(
            &[
                trial(TrialStatus::Passed, 1),
                trial(TrialStatus::TimedOut, 2),
                trial(TrialStatus::Cancelled, 3),
            ],
            2,
        );
        assert_eq!((stats.trials, stats.passed), (2, 1));
        assert_eq!((stats.pass_at_k, stats.pass_pow_k), (1.0, 0.0));
        assert_eq!(stats.cost_usd, 1.5);
    }
}
