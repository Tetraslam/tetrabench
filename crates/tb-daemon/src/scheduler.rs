//! Run lifecycle: resolve a spec, fan its matrix out, persist every result, finalize.
//!
//! The run directory is the authority and the database an index of it. Exactly one task
//! drives a run at a time, holding its [`RunWriter`] lock. [`Scheduler`] maps the runs
//! this process drives to the tokens that stop them.

mod modal;

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    panic::AssertUnwindSafe,
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use chrono::{SecondsFormat, Utc};
use futures_util::{FutureExt, future::join_all};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tb_core::{
    DaemonEvent, DiscoverOptions, GraderKind, RunLayout, RunRecord, RunSpec, RunStatus, RunSummary,
    RunWriter, SecretRef, StoreError, TaskSpec, TbConfig, TrialRecord, TrialStatus,
    atomic_write_json, discover_tasks, hash_task_dir, read_json, write_trials_parquet,
};
use tb_engines::{SandboxEngine, SandboxPhase, SandboxRequest};
use tb_harnesses::{HarnessLayerCache, ModResolveOptions, ResolvedModBundle, lookup};
use tokio::{
    sync::Semaphore,
    task::{JoinSet, spawn_blocking},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use crate::AppState;

/// Every trial gets a database row up front, so a typo in `k` must not create millions.
const MAX_TRIALS: usize = 100_000;
/// How long a cancelled trial may take to clean up before it is abandoned.
const CANCEL_GRACE: Duration = Duration::from_secs(60);
const LOCK_WAIT: Duration = Duration::from_secs(2);
const SWEEP_TIMEOUT: Duration = Duration::from_secs(60);
/// How long API callers wait for a cancelled run to settle.
const CANCEL_WAIT: Duration = Duration::from_secs(30);
/// Long enough for `CANCEL_GRACE` plus the final sweep.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(150);
/// Selected tasks with their digests. `run.json` only has IDs, which cannot locate a
/// task that was given by path.
const TASKS_FILE: &str = "tasks.json";
const NO_MODS: &str = "none";

// ---------------------------------------------------------------------------
// Active runs
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct Scheduler {
    runs: Mutex<HashMap<String, Active>>,
}

#[derive(Clone)]
struct Active {
    /// Stops the run and marks what is unfinished as cancelled.
    token: CancellationToken,
    /// Fires once the run directory is unlocked and the run is no longer listed.
    done: CancellationToken,
    docker: bool,
}

impl Scheduler {
    pub fn active(&self) -> u64 {
        self.lock().len() as u64
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Active>> {
        self.runs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn get(&self, run_id: &str) -> Option<Active> {
        self.lock().get(run_id).cloned()
    }
}

/// Lists a run as active until dropped, including when its task panics.
struct Registration {
    state: AppState,
    run_id: String,
    active: Active,
}

impl Registration {
    fn new(state: &AppState, run_id: &str, engine: &str) -> Result<Self> {
        // Modal batches outlive the daemon, so shutdown detaches from them instead.
        let token = if engine == "modal" {
            CancellationToken::new()
        } else {
            state.shutdown.child_token()
        };
        let active = Active {
            token,
            done: CancellationToken::new(),
            docker: engine == "docker",
        };
        let mut runs = state.scheduler.lock();
        // `shutdown` cancels before it takes this lock, so no run slips past it.
        ensure!(
            !state.shutdown.is_cancelled(),
            "the daemon is shutting down"
        );
        ensure!(!runs.contains_key(run_id), "run {run_id} is already active");
        runs.insert(run_id.to_owned(), active.clone());
        drop(runs);
        Ok(Self {
            state: state.clone(),
            run_id: run_id.to_owned(),
            active,
        })
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.state.scheduler.lock().remove(&self.run_id);
        self.active.done.cancel();
    }
}

// ---------------------------------------------------------------------------
// Public operations
// ---------------------------------------------------------------------------

/// Resolves and persists the run, then starts it in the background.
pub async fn create_run(state: AppState, spec: RunSpec) -> Result<String> {
    let run_id = new_run_id();
    let registration = Registration::new(&state, &run_id, &spec.engine)?;
    let (job, pending) = {
        let (state, run_id) = (state.clone(), run_id.clone());
        let token = registration.active.token.clone();
        spawn_blocking(move || Job::create(state, run_id, spec, token)).await??
    };
    tokio::spawn(job.drive(pending, registration));
    Ok(run_id)
}

/// Stops a run. Docker cancellation is a barrier for tracked container removals.
/// A run left unfinished by an earlier daemon is cleaned up and marked cancelled.
pub async fn cancel_run(state: AppState, id: &str) -> Result<RunSummary> {
    let active = match state.scheduler.get(id) {
        Some(active) => {
            active.token.cancel();
            active
        }
        None => {
            let run = stored_run(&state, id).await?;
            if run.status.is_terminal() {
                if run.spec.engine == "docker" {
                    state.engines.docker().drain_cleanup().await?;
                }
                return summary(&state, id).await;
            }
            let registration = Registration::new(&state, id, &run.spec.engine)?;
            registration.active.token.cancel();
            let active = registration.active.clone();
            let (job, pending) = reopen(&state, run, &registration, is_open).await?;
            tokio::spawn(job.drive(pending, registration));
            active
        }
    };
    if active.docker {
        active.done.cancelled().await;
        state.engines.docker().drain_cleanup().await?;
    } else if timeout(CANCEL_WAIT, active.done.cancelled()).await.is_err() {
        tracing::warn!(run_id = id, "run is still stopping");
    }
    summary(&state, id).await
}

/// Runs the trials that have no passing result yet, in place.
pub async fn resume_run(state: AppState, id: &str) -> Result<RunSummary> {
    let mut run = stored_run(&state, id).await?;
    if run.status.is_terminal()
        && let Some(active) = state.scheduler.get(id)
    {
        // Only publishing its result. Whoever reacts to that event may resume at once.
        let _ = timeout(CANCEL_WAIT, active.done.cancelled()).await;
        run = stored_run(&state, id).await?;
    }
    let finished = run.status.is_terminal();
    let registration = Registration::new(&state, id, &run.spec.engine)?;
    if finished && !has_retries(&state, &run).await? {
        return summary(&state, id).await;
    }
    let (job, pending) = reopen(&state, run, &registration, needs_retry).await?;
    if registration.active.docker {
        // Clear stale labels from a previous daemon before reusing trial IDs.
        job.sweep(state.engines.docker()).await;
    }
    tokio::spawn(job.drive(pending, registration));
    summary(&state, id).await
}

/// Re-attaches to Modal runs that a previous daemon left running. Call once at startup.
/// Unlike [`resume_run`] this never repeats a trial that already has a result.
pub async fn recover(state: AppState) {
    let root = state.config.runs_dir();
    let found = spawn_blocking(move || -> Result<Vec<RunRecord>> {
        let mut runs = Vec::new();
        for entry in fs::read_dir(&root)? {
            let entry = entry?;
            // Directories that are not runs were already reported while indexing.
            if entry.file_type()?.is_dir()
                && let Some(id) = entry.file_name().to_str()
                && let Ok(layout) = RunLayout::new(&root, id)
                && layout
                    .dir()
                    .join("modal.json")
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file())
                && !layout.run_json().is_symlink()
                && !layout.meta_json().is_symlink()
                && let Ok(run) = layout.read_run()
                && run.run_id == id
                && run.spec.engine == "modal"
                && !run.status.is_terminal()
            {
                runs.push(run);
            }
        }
        Ok(runs)
    })
    .await;
    let runs = match found {
        Ok(Ok(runs)) => runs,
        Ok(Err(error)) => return tracing::warn!("cannot look for detached runs: {error:#}"),
        Err(error) => return tracing::warn!("looking for detached runs panicked: {error}"),
    };
    for run in runs {
        let run_id = run.run_id.clone();
        let attached = async {
            let registration = Registration::new(&state, &run_id, &run.spec.engine)?;
            let (job, pending) = reopen(&state, run, &registration, is_open).await?;
            tokio::spawn(job.drive(pending, registration));
            anyhow::Ok(())
        };
        match attached.await {
            Ok(()) => tracing::info!(run_id, "re-attached to a detached run"),
            Err(error) => tracing::warn!(run_id, "cannot re-attach: {error:#}"),
        }
    }
}

/// Cancels local runs and detaches from Modal runs, which [`resume_run`] picks up again.
pub async fn shutdown(state: AppState) {
    state.shutdown.cancel();
    let runs: Vec<Active> = state.scheduler.lock().values().cloned().collect();
    let docker = join_all(
        runs.iter()
            .filter(|run| run.docker)
            .map(|run| run.done.cancelled()),
    );
    let others = join_all(
        runs.iter()
            .filter(|run| !run.docker)
            .map(|run| run.done.cancelled()),
    );
    let (_, settled) = tokio::join!(docker, timeout(SHUTDOWN_WAIT, others));
    if settled.is_err() {
        tracing::warn!("some runs did not stop in time; resume them after a restart");
    }
    if let Err(error) = state.engines.docker().shutdown().await {
        tracing::error!(%error, "could not drain Docker cleanup");
    }
}

async fn summary(state: &AppState, id: &str) -> Result<RunSummary> {
    let (state, id) = (state.clone(), id.to_owned());
    spawn_blocking(move || state.db.summary(&id)).await?
}

/// Reads the run from its files. The index may be stale, or say `failed` for a run that
/// was merely interrupted.
async fn stored_run(state: &AppState, id: &str) -> Result<RunRecord> {
    let layout = RunLayout::new(state.config.runs_dir(), id)?;
    spawn_blocking(move || {
        layout
            .read_run()
            .with_context(|| format!("cannot open run {}", layout.run_id()))
    })
    .await?
}

async fn has_retries(state: &AppState, run: &RunRecord) -> Result<bool> {
    let layout = RunLayout::new(state.config.runs_dir(), &run.run_id)?;
    let run = run.clone();
    spawn_blocking(move || Ok(!unfinished(&layout, &run, needs_retry)?.is_empty())).await?
}

async fn reopen(
    state: &AppState,
    run: RunRecord,
    registration: &Registration,
    wanted: fn(TrialStatus) -> bool,
) -> Result<(Arc<Job>, Vec<Pending>)> {
    let (state, token) = (state.clone(), registration.active.token.clone());
    spawn_blocking(move || Job::reopen(state, run, token, wanted)).await?
}

// ---------------------------------------------------------------------------
// Jobs
// ---------------------------------------------------------------------------

/// One open run.
struct Job {
    state: AppState,
    run: RunRecord,
    /// The daemon config with the run's profile applied.
    config: TbConfig,
    writer: RunWriter,
    tasks: HashMap<String, Arc<TaskSpec>>,
    bundles: Bundles,
    token: CancellationToken,
    /// A result could not be stored, so the run cannot count as completed.
    broken: AtomicBool,
}

/// A trial to run. `prior` means an earlier attempt's result is on disk, and stays there
/// unless this attempt starts.
struct Pending {
    trial: TrialRecord,
    prior: bool,
}

#[derive(PartialEq)]
enum Outcome {
    Settled,
    /// The daemon is stopping while a remote batch keeps running.
    Detached,
}

impl Job {
    fn create(
        state: AppState,
        run_id: String,
        mut spec: RunSpec,
        token: CancellationToken,
    ) -> Result<(Arc<Self>, Vec<Pending>)> {
        let config = profiled(&state.config, &spec)?;
        state.engines.get(&spec.engine)?;
        for harness in &spec.harnesses {
            lookup(harness)?;
        }
        normalize(&mut spec, &config)?;
        let tasks = discover_tasks(&spec.tasks, &state.discovery)?;
        ensure!(!tasks.is_empty(), "no tasks match {:?}", spec.tasks);
        spec.tasks = tasks.iter().map(|task| task.id.clone()).collect();
        let bundles = Bundles::resolve(&spec)?;
        spec.mod_digests = bundles.digests.clone();

        let trials = spec.expand(&run_id)?;
        ensure!(
            trials.len() <= MAX_TRIALS,
            "{} trials is more than the limit of {MAX_TRIALS}",
            trials.len()
        );
        let trials: Vec<TrialRecord> = trials.collect();
        let pins = tasks.iter().map(TaskPin::new).collect::<Result<Vec<_>>>()?;
        let tasks = by_id(tasks);
        if spec.engine == "modal" {
            modal::check(&config, &spec, &trials, &tasks, &bundles)?;
        }

        let run = RunRecord {
            git_sha: git_sha(&state.discovery),
            host: hostname(),
            status: RunStatus::Running,
            started_at: Some(now()),
            ended_at: None,
            run_id,
            spec,
        };
        let writer = RunWriter::create(state.config.runs_dir(), &run)?;
        atomic_write_json(&writer.layout().dir().join(TASKS_FILE), &pins)?;
        state.db.upsert_run(&run)?;
        for task in tasks.values() {
            state.db.index_task(task)?;
        }
        for trial in &trials {
            state.db.upsert_trial(trial)?;
        }
        state.emit(DaemonEvent::RunStarted(state.db.summary(&run.run_id)?));

        let pending = trials
            .into_iter()
            .map(|trial| Pending {
                trial,
                prior: false,
            })
            .collect();
        let job = Self {
            state,
            run,
            config,
            writer,
            tasks,
            bundles,
            token,
            broken: AtomicBool::new(false),
        };
        Ok((Arc::new(job), pending))
    }

    /// Opens an existing run to resume it, or only to settle it when `token` has already
    /// been cancelled.
    fn reopen(
        state: AppState,
        mut run: RunRecord,
        token: CancellationToken,
        wanted: fn(TrialStatus) -> bool,
    ) -> Result<(Arc<Self>, Vec<Pending>)> {
        let cancelling = token.is_cancelled();
        let layout = RunLayout::new(state.config.runs_dir(), &run.run_id)?;
        let (config, tasks, bundles) = if cancelling {
            // Nothing will start, so a deleted task or mod must not block the cleanup.
            let tasks = pinned_tasks(&layout, &run.spec).unwrap_or_default();
            (state.config.clone(), tasks, Bundles::default())
        } else {
            let tasks = pinned_tasks(&layout, &run.spec)?;
            let bundles = Bundles::resolve(&run.spec)?;
            ensure!(
                bundles.digests == run.spec.mod_digests,
                "the mods changed since run {} was created; start a new run",
                run.run_id
            );
            (profiled(&state.config, &run.spec)?, tasks, bundles)
        };

        run.status = RunStatus::Running;
        run.started_at.get_or_insert_with(now);
        run.ended_at = None;
        // Takes the lock, so the trial records cannot change after this.
        let writer = reopen_writer(&state.config.runs_dir(), &run)?;
        let pending = unfinished(&layout, &run, wanted)?;

        state.db.upsert_run(&run)?;
        for item in pending.iter().filter(|item| !item.prior) {
            state.db.upsert_trial(&item.trial)?;
        }
        state.emit(DaemonEvent::RunUpdated(state.db.summary(&run.run_id)?));
        let job = Self {
            state,
            run,
            config,
            writer,
            tasks,
            bundles,
            token,
            broken: AtomicBool::new(false),
        };
        Ok((Arc::new(job), pending))
    }

    /// Runs `pending` to the end and closes the run.
    async fn drive(self: Arc<Self>, pending: Vec<Pending>, registration: Registration) {
        let run_id = self.run.run_id.clone();
        let outcome = if self.run.spec.engine == "modal" {
            modal::drive(&self, self.state.engines.modal(), pending).await
        } else {
            self.run_local(pending).await
        };
        let outcome = outcome.unwrap_or_else(|error| {
            tracing::error!(run_id, "run failed: {error:#}");
            self.broken.store(true, Ordering::Relaxed);
            Outcome::Settled
        });
        if outcome == Outcome::Detached {
            tracing::info!(run_id, "detached from a remote run");
            drop(self);
            return drop(registration);
        }

        let state = self.state.clone();
        let closed = spawn_blocking(move || {
            let run = self.close()?;
            let summary = self.state.db.summary(&run.run_id)?;
            // Unlocks the directory. No trial holds the job any more.
            drop(self);
            anyhow::Ok((run, summary))
        })
        .await;
        match closed {
            Ok(Ok((run, summary))) => {
                state.emit(DaemonEvent::RunFinished(summary));
                state.finished(&run);
            }
            Ok(Err(error)) => tracing::error!(run_id, "cannot finalize run: {error:#}"),
            Err(error) => tracing::error!(run_id, "finalizing panicked: {error}"),
        }
        // Last: until now a resume cannot change what was just reported, and shutdown
        // waits for the uploads and notifications to be scheduled.
        drop(registration);
    }

    async fn run_local(self: &Arc<Self>, pending: Vec<Pending>) -> Result<Outcome> {
        let spec = &self.run.spec;
        let engine = self.state.engines.get(&spec.engine)?;
        let limit = spec
            .concurrency
            .unwrap_or(self.config.defaults.concurrency)
            .clamp(1, MAX_TRIALS as u32) as usize;
        let slots = Arc::new(Semaphore::new(limit));
        let mut queue = pending.into_iter();
        let mut warming = JoinSet::new();
        // Keep at least two pairs ahead: a single warm trial can finish faster
        // than the following pair boots. Bound speculation by pool capacity.
        let lookahead = if engine.kind() == "docker" {
            limit
                .max(2)
                .min(self.state.engines.docker().pool_stats().capacity as usize / 2)
        } else {
            0
        };
        let mut prefetched = 0;
        let mut running = JoinSet::new();
        let mut swept = false;
        loop {
            // A slot is taken before its task exists, so at most `limit` tasks do.
            while !self.token.is_cancelled()
                && !queue.as_slice().is_empty()
                && let Ok(slot) = slots.clone().try_acquire_owned()
                && let Some(item) = queue.next()
            {
                let job = self.clone();
                if prefetched > 0 {
                    prefetched -= 1;
                } else {
                    self.warm_verifier(&item.trial, &mut warming);
                }
                running.spawn(async move {
                    let _slot = slot;
                    job.run_trial(item.trial).await;
                });
            }
            while warming.try_join_next().is_some() {}
            if !self.token.is_cancelled() {
                for next in queue.as_slice().iter().take(lookahead).skip(prefetched) {
                    self.warm_agent(&next.trial, &mut warming);
                    self.warm_verifier(&next.trial, &mut warming);
                    prefetched += 1;
                }
            }
            if running.is_empty() {
                break;
            }
            tokio::select! {
                _ = self.token.cancelled(), if !swept => {
                    swept = true;
                    warming.shutdown().await;
                    self.sweep(engine.as_ref()).await;
                }
                Some(joined) = running.join_next() => {
                    if let Err(error) = joined {
                        tracing::error!(run_id = self.run.run_id, "trial task died: {error}");
                        self.broken.store(true, Ordering::Relaxed);
                    }
                }
            }
        }
        warming.shutdown().await;
        for item in queue {
            self.skip(item).await;
        }
        // Catches sandboxes that raced the first sweep, and unused warm containers.
        if self.token.is_cancelled() {
            self.sweep(engine.as_ref()).await;
        } else if engine.kind() == "docker" {
            self.state.engines.docker().finish_run(&self.run.run_id);
        }
        Ok(Outcome::Settled)
    }

    async fn sweep(&self, engine: &dyn SandboxEngine) {
        let run_id = &self.run.run_id;
        let swept = if engine.kind() == "docker" {
            Ok(engine.cancel_run(run_id).await)
        } else {
            timeout(SWEEP_TIMEOUT, engine.cancel_run(run_id)).await
        };
        match swept {
            Ok(Ok(report)) => {
                for error in report.errors {
                    tracing::warn!(run_id, "sandbox cleanup: {error}");
                }
            }
            Ok(Err(error)) => tracing::warn!(run_id, "sandbox cleanup failed: {error:#}"),
            Err(_) => tracing::warn!(run_id, "sandbox cleanup timed out"),
        }
    }

    async fn run_trial(self: Arc<Self>, mut trial: TrialRecord) {
        let result = match self.begin(&mut trial).await {
            Ok(()) => self.execute(&mut trial).await,
            Err(error) => Err(error.context("cannot start the trial")),
        };
        self.conclude(&mut trial, result);
        self.finish(trial).await;
        if self.run.spec.engine == "docker" {
            let pool = self.state.engines.docker().pool_stats();
            self.state.emit(DaemonEvent::PoolUpdated(pool));
        }
    }

    async fn execute(&self, trial: &mut TrialRecord) -> Result<()> {
        let task = self
            .tasks
            .get(&trial.task_id)
            .with_context(|| format!("task {} is not loaded", trial.task_id))?;
        let layout = self.writer.layout().trial(&trial.trial_id)?;
        let bundle = self.bundles.get(&trial.mod_name, &trial.harness);
        let work = crate::trial::execute(
            self.state.clone(),
            &self.run,
            trial,
            task,
            &layout,
            bundle.as_deref(),
            self.token.child_token(),
        );
        let abandoned = async {
            self.token.cancelled().await;
            tokio::time::sleep(CANCEL_GRACE).await;
        };
        tokio::select! {
            result = AssertUnwindSafe(work).catch_unwind() => {
                result.unwrap_or_else(|_| Err(anyhow!("the trial panicked")))
            }
            _ = abandoned => Err(anyhow!("the trial did not stop after being cancelled")),
        }
    }

    /// Boots the container of the trial that is next in line, while all slots are busy.
    /// Skipped when the trial will mount credentials, whose directory does not exist yet.
    fn warm_agent(&self, trial: &TrialRecord, warming: &mut JoinSet<()>) {
        let login = self
            .config
            .harnesses
            .get(&trial.harness)
            .and_then(|settings| settings.auth.as_ref());
        let staged = self
            .bundles
            .get(&trial.mod_name, &trial.harness)
            .is_some_and(|bundle| !bundle.secrets.files().is_empty());
        if self.run.spec.engine != "docker"
            || staged
            || matches!(login, Some(SecretRef::NativeProfile(_)))
        {
            return;
        }
        let Some(task) = self.tasks.get(&trial.task_id).cloned() else {
            return;
        };
        let (state, run, trial) = (self.state.clone(), self.run.clone(), trial.clone());
        warming.spawn(async move {
            let warmed = async {
                let layer = match lookup(&trial.harness)?.package() {
                    Some(_) => {
                        let root = state.config.paths.cache_dir.join("layers");
                        let cache = HarnessLayerCache::with_root(root);
                        Some(cache.ensure_layer(&trial.harness, None).await?)
                    }
                    None => None,
                };
                let request = crate::trial::agent_request(&run, &trial, &task, layer.as_ref());
                state.engines.docker().warm(&request).await
            };
            // Only an optimization: the trial reports a real failure itself.
            if let Err(error) = warmed.await {
                tracing::debug!(trial_id = trial.trial_id, "agent not warmed: {error:#}");
            }
        });
    }

    /// Boots the verifier's container while the agent works, so grading starts at once.
    /// The request must match the one the grader makes.
    fn warm_verifier(&self, trial: &TrialRecord, warming: &mut JoinSet<()>) {
        if self.run.spec.engine != "docker" {
            return;
        }
        let Some(task) = self.tasks.get(&trial.task_id) else {
            return;
        };
        if task.config.effective_grader().kind == GraderKind::LlmJudge {
            return;
        }
        let state = self.state.clone();
        let request = SandboxRequest::new(
            &self.run.run_id,
            &trial.trial_id,
            task.as_ref().clone(),
            SandboxPhase::Verifier,
        );
        warming.spawn(async move {
            // Only an optimization: the grader reports a real failure itself.
            if let Err(error) = state.engines.docker().warm(&request).await {
                tracing::debug!(
                    trial_id = request.trial_id,
                    "verifier not warmed: {error:#}"
                );
            }
        });
    }

    /// Replaces any earlier attempt with a fresh trial directory and announces the start.
    async fn begin(self: &Arc<Self>, trial: &mut TrialRecord) -> Result<()> {
        trial.status = TrialStatus::Preparing;
        trial.started_at = Some(now());
        let (job, record) = (self.clone(), trial.clone());
        spawn_blocking(move || {
            let layout = job.writer.layout().trial(&record.trial_id)?;
            if layout.dir().try_exists()? {
                // Validate the path before removing a previous attempt.
                layout.create()?;
                fs::remove_dir_all(layout.dir())?;
            }
            // write_record creates the directory and rejects symlinks.
            layout.write_record(&record)?;
            job.state.db.upsert_trial(&record)
        })
        .await??;
        self.state
            .emit(DaemonEvent::TrialStarted(Box::new(trial.clone())));
        Ok(())
    }

    /// Gives the trial a terminal status, keeping one the executor already chose.
    fn conclude(&self, trial: &mut TrialRecord, result: Result<()>) {
        let error = result.err().map(|error| format!("{error:#}"));
        if !trial.status.is_terminal() {
            trial.status = if self.token.is_cancelled() {
                TrialStatus::Cancelled
            } else if error.is_some() {
                TrialStatus::Errored
            } else {
                match &trial.reward {
                    Some(reward) if reward.passed => TrialStatus::Passed,
                    Some(_) => TrialStatus::Failed,
                    None => TrialStatus::Errored,
                }
            };
        }
        if trial.error.is_none() {
            trial.error = error.or_else(|| {
                (trial.status == TrialStatus::Errored && trial.reward.is_none())
                    .then(|| "the trial ended without a reward".into())
            });
        }
    }

    /// Settles a trial that never started because the run was cancelled.
    async fn skip(self: &Arc<Self>, item: Pending) {
        if item.prior {
            return;
        }
        let mut trial = item.trial;
        trial.status = TrialStatus::Cancelled;
        self.finish(trial).await;
    }

    /// Persists a terminal trial, then publishes it.
    async fn finish(self: &Arc<Self>, mut trial: TrialRecord) {
        trial.ended_at.get_or_insert_with(now);
        let trial_id = trial.trial_id.clone();
        let job = self.clone();
        let stored = spawn_blocking(move || {
            if let Err(error) = job.writer.finish_trial(&trial) {
                // Most likely a value JSON cannot hold, so keep only what must be there.
                trial.status = TrialStatus::Errored;
                trial.error = Some(format!("cannot store the result: {error}"));
                trial.reward = None;
                if !trial.cost_usd.is_finite() {
                    trial.cost_usd = 0.;
                }
                job.writer.finish_trial(&trial)?;
            }
            job.state.db.upsert_trial(&trial)?;
            let summary = job.state.db.summary(&job.run.run_id)?;
            anyhow::Ok((trial, summary))
        })
        .await;
        match stored {
            Ok(Ok((trial, summary))) => {
                self.state.emit(DaemonEvent::TrialFinished(Box::new(trial)));
                self.state.emit(DaemonEvent::RunUpdated(summary));
            }
            Ok(Err(error)) => {
                tracing::error!(trial_id, "cannot store trial: {error:#}");
                self.broken.store(true, Ordering::Relaxed);
            }
            Err(error) => {
                tracing::error!(trial_id, "storing the trial panicked: {error}");
                self.broken.store(true, Ordering::Relaxed);
            }
        }
    }

    /// Writes `results.parquet` and the final status.
    fn close(&self) -> Result<RunRecord> {
        let layout = self.writer.layout();
        let mut trials = Vec::new();
        let mut missing = false;
        for expected in self.run.spec.expand(&self.run.run_id)? {
            match stored_trial(layout, &expected)? {
                Some(trial) if trial.status.is_terminal() => trials.push(trial),
                _ => missing = true,
            }
        }
        let exported = write_trials_parquet(layout.results_parquet(), &trials);
        if let Err(error) = &exported {
            tracing::error!(run_id = self.run.run_id, "cannot export results: {error:#}");
        }
        let broken = missing || exported.is_err() || self.broken.load(Ordering::Relaxed);
        let mut run = self.run.clone();
        run.status = final_status(&trials, broken);
        run.ended_at = Some(now());
        self.writer.update_meta(&run)?;
        self.state.db.upsert_run(&run)?;
        Ok(run)
    }
}

/// `Failed` means that some trials have no verdict. A low score is still a completed run.
fn final_status(trials: &[TrialRecord], broken: bool) -> RunStatus {
    let any = |status| trials.iter().any(|trial| trial.status == status);
    if broken {
        RunStatus::Failed
    } else if any(TrialStatus::Cancelled) {
        RunStatus::Cancelled
    } else if any(TrialStatus::Errored) {
        RunStatus::Failed
    } else {
        RunStatus::Completed
    }
}

// ---------------------------------------------------------------------------
// Resuming
// ---------------------------------------------------------------------------

/// Everything short of a pass runs again. That includes trials the verifier scored as
/// failed, so a resumed run gives those extra attempts.
fn needs_retry(status: TrialStatus) -> bool {
    status != TrialStatus::Passed
}

fn is_open(status: TrialStatus) -> bool {
    !status.is_terminal()
}

/// A sandbox forked just before the run was closed holds a copy of its locked file until
/// it execs a few milliseconds later. A lock that lasts longer belongs to someone else.
fn reopen_writer(root: &Path, run: &RunRecord) -> Result<RunWriter> {
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match RunWriter::resume(root, run) {
            Err(StoreError::RunLocked(_)) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            result => return Ok(result?),
        }
    }
}

/// Trials with no result, or whose recorded status is `wanted`.
fn unfinished(
    layout: &RunLayout,
    run: &RunRecord,
    wanted: fn(TrialStatus) -> bool,
) -> Result<Vec<Pending>> {
    let mut pending = Vec::new();
    for trial in run.spec.expand(&run.run_id)? {
        let stored = stored_trial(layout, &trial)?.map(|stored| stored.status);
        if stored.is_none_or(wanted) {
            pending.push(Pending {
                trial,
                prior: stored.is_some_and(TrialStatus::is_terminal),
            });
        }
    }
    Ok(pending)
}

fn stored_trial(layout: &RunLayout, trial: &TrialRecord) -> Result<Option<TrialRecord>> {
    let layout = layout.trial(&trial.trial_id)?;
    if !layout.trial_json().try_exists()? {
        return Ok(None);
    }
    Ok(Some(layout.read_record()?))
}

/// Where a task was and what it contained when the run was created.
#[derive(Serialize, Deserialize)]
struct TaskPin {
    id: String,
    path: std::path::PathBuf,
    digest: String,
}

impl TaskPin {
    fn new(task: &TaskSpec) -> Result<Self> {
        Ok(Self {
            id: task.id.clone(),
            path: task.path.clone(),
            digest: hash_task_dir(&task.path)?,
        })
    }
}

fn pinned_tasks(layout: &RunLayout, spec: &RunSpec) -> Result<HashMap<String, Arc<TaskSpec>>> {
    let pins: Vec<TaskPin> = read_json(&layout.dir().join(TASKS_FILE))?;
    let mut tasks = Vec::with_capacity(pins.len());
    for pin in pins {
        let task = TaskSpec::load(&pin.path)?;
        ensure!(
            task.id == pin.id && hash_task_dir(&pin.path)? == pin.digest,
            "task {} changed since the run was created; start a new run",
            pin.id
        );
        tasks.push(task);
    }
    let tasks = by_id(tasks);
    for id in &spec.tasks {
        ensure!(tasks.contains_key(id), "{TASKS_FILE} has no task {id}");
    }
    Ok(tasks)
}

fn by_id(tasks: Vec<TaskSpec>) -> HashMap<String, Arc<TaskSpec>> {
    tasks
        .into_iter()
        .map(|task| (task.id.clone(), Arc::new(task)))
        .collect()
}

// ---------------------------------------------------------------------------
// Spec resolution
// ---------------------------------------------------------------------------

fn profiled(config: &TbConfig, spec: &RunSpec) -> Result<TbConfig> {
    Ok(match &spec.profile {
        Some(name) => config.with_profile(name)?,
        None => config.clone(),
    })
}

fn takes_model(harness: &str) -> bool {
    !matches!(harness, "oracle" | "custom")
}

/// Writes configured defaults into the spec, so `run.json` says what actually ran.
fn normalize(spec: &mut RunSpec, config: &TbConfig) -> Result<()> {
    if spec.models.is_empty() && spec.harnesses.iter().any(|name| takes_model(name)) {
        let configured = shared_default(spec, "models", |name| {
            config.harnesses.get(name)?.model.clone()
        })?;
        spec.models = match configured {
            Some(model) => vec![model],
            None => config.defaults.models.clone(),
        };
        ensure!(!spec.models.is_empty(), "no model given or configured");
    }
    if spec.mods.is_empty() {
        let configured = shared_default(spec, "mods", |name| {
            let layers = config.harnesses.get(name)?.mods.as_ref()?;
            // `+` separates layers on the wire.
            let layers: Vec<_> = layers
                .iter()
                .map(|layer| layer.replace('+', "%2B"))
                .collect();
            (!layers.is_empty()).then(|| layers.join("+"))
        })?;
        spec.mods = vec![configured.unwrap_or_default()];
    }
    for stack in &mut spec.mods {
        if stack.trim().is_empty() {
            *stack = NO_MODS.into();
        }
    }
    Ok(())
}

/// The default that all agent harnesses in the run agree on. They share one axis, so
/// differing defaults cannot be expressed and must be given explicitly.
fn shared_default(
    spec: &RunSpec,
    axis: &str,
    get: impl Fn(&str) -> Option<String>,
) -> Result<Option<String>> {
    let mut values = spec
        .harnesses
        .iter()
        .filter(|name| takes_model(name))
        .map(|name| get(name));
    let first = values.next().flatten();
    if values.any(|value| value != first) {
        bail!("these harnesses have different default {axis}; pass {axis} explicitly");
    }
    Ok(first)
}

/// Mod stacks resolved once per harness and kept in memory only, since they hold secrets.
#[derive(Default)]
struct Bundles {
    /// Digest of each stack, as recorded in `RunSpec::mod_digests`.
    digests: BTreeMap<String, String>,
    resolved: HashMap<(String, String), Arc<ResolvedModBundle>>,
}

impl Bundles {
    /// Blocks on file reads and possibly on 1Password.
    fn resolve(spec: &RunSpec) -> Result<Self> {
        let mut out = Self::default();
        for raw in &spec.mods {
            let (stack, strip_missing_secrets) = crate::mod_wire::parse(raw)?;
            if stack.sources.is_empty() {
                continue;
            }
            let mut digests = BTreeMap::new();
            for harness in spec.harnesses.iter().filter(|name| takes_model(name)) {
                let options = |modal: bool| {
                    let mut options = ModResolveOptions {
                        strip_missing_secrets,
                        ..Default::default()
                    };
                    if modal {
                        options.config_root = modal::CONFIG_ROOT.into();
                        options.secret_root = modal::SECRET_ROOT.into();
                    }
                    options
                };
                let context = || format!("cannot resolve mod {raw:?} for {harness}");
                let mut bundle = stack
                    .resolve(harness, &options(false))
                    .with_context(context)?;
                // The digest covers rewritten paths. Always taking it from the default
                // roots keeps it comparable across engines.
                digests.insert(harness.as_str(), bundle.mod_digest.clone());
                if spec.engine == "modal" {
                    bundle = stack
                        .resolve(harness, &options(true))
                        .with_context(context)?;
                }
                out.resolved
                    .insert((raw.clone(), harness.clone()), Arc::new(bundle));
            }
            if let Some(digest) = combined_digest(&digests)? {
                out.digests.insert(raw.clone(), digest);
            }
        }
        Ok(out)
    }

    fn get(&self, stack: &str, harness: &str) -> Option<Arc<ResolvedModBundle>> {
        self.resolved
            .get(&(stack.to_owned(), harness.to_owned()))
            .cloned()
    }
}

/// `RunSpec` has room for one digest per stack. With several harnesses that is a digest
/// of all their digests.
fn combined_digest(digests: &BTreeMap<&str, String>) -> Result<Option<String>> {
    Ok(match digests.len() {
        0 => None,
        1 => digests.values().next().cloned(),
        _ => {
            let hash = Sha256::digest(serde_json::to_vec(digests)?);
            Some(hash.iter().map(|byte| format!("{byte:02x}")).collect())
        }
    })
}

// ---------------------------------------------------------------------------
// Provenance
// ---------------------------------------------------------------------------

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Sorts by creation time and fits Modal's 63-character limit with room for a suffix.
fn new_run_id() -> String {
    let random = uuid::Uuid::new_v4().simple().to_string();
    format!("{}-{}", Utc::now().format("%Y%m%d-%H%M%S"), &random[..8])
}

fn hostname() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|name| name.trim().to_owned())
        .unwrap_or_default()
}

/// The commit checked out where tasks are discovered, if that is a repository.
fn git_sha(discovery: &DiscoverOptions) -> Option<String> {
    let dir = discovery.cwd.as_deref().unwrap_or(Path::new("."));
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--verify", "HEAD"])
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    let sha = String::from_utf8(output.stdout).ok()?;
    (output.status.success() && !sha.trim().is_empty()).then(|| sha.trim().to_owned())
}

#[cfg(test)]
mod tests;
