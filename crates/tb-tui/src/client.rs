//! Data for the cockpit: the daemon over HTTP + SSE, or run directories on disk.
mod demo;
mod disk;
mod http;
mod sse;
#[cfg(test)]
mod tests;

pub(crate) use demo::{demo, demo_trace};

use std::{collections::HashMap, future::Future, path::PathBuf};
use tb_core::{
    AtifStep, DaemonEvent, EngineStatus, MineSessionSummary, RunRecord, RunSummary, TaskSpec,
    TrialRecord, TrialStatus,
};
use tokio::{
    sync::mpsc::{self, UnboundedReceiver},
    task::JoinSet,
};

/// Newest runs kept in the cockpit. Older ones stay reachable through `tb`.
const MAX_RUNS: usize = 200;

#[derive(Debug, Default)]
pub(crate) struct Data {
    /// Newest first.
    pub runs: Vec<RunSummary>,
    /// Keyed by run ID.
    pub trials: HashMap<String, Vec<TrialRecord>>,
    pub tasks: Vec<String>,
    pub task_tags: HashMap<String, Vec<String>>,
    pub task_details: HashMap<String, TaskSpec>,
    pub from_disk: bool,
    pub suite_names: Vec<String>,
    /// Task ID to the name of the directory containing it.
    pub suites: HashMap<String, String>,
    pub engines: Vec<EngineStatus>,
    pub sessions: Vec<MineSessionSummary>,
    /// Why some of the above is missing or came from disk.
    pub error: Option<String>,
}

#[derive(Debug, Default)]
pub(crate) struct Trace {
    pub steps: Vec<AtifStep>,
    pub diff: String,
    pub agent_log: String,
    pub verifier_log: String,
}

#[derive(Debug)]
pub(crate) enum Command {
    Check(tb_core::CheckTasksRequest),
    Mine(tb_core::MineSessionsQuery),
    Draft(tb_core::MineDraftRequest),
    Launch(Box<tb_core::RunSpec>),
    Resume(String),
    Refresh,
    Inspect { run_id: String, trial_id: String },
}

#[derive(Debug)]
pub(crate) enum Update {
    Action(String),
    Sessions(Result<Vec<MineSessionSummary>, String>),
    Launched(Result<String, String>),
    Resumed(Result<RunSummary, String>),
    /// Replaces everything loaded so far.
    Data(Data),
    /// Trial ID and its full trace, replacing any steps streamed earlier.
    Trace(String, Trace),
    /// Run, trial and pool events may repeat after a refresh, so apply them by ID.
    Event(DaemonEvent),
    Error(String),
    Connected(bool),
}

/// Reads snapshots and traces, preferring the daemon and falling back to disk.
#[derive(Clone)]
pub(crate) struct TuiDataSource {
    /// `None` when offline was requested.
    daemon: Option<http::Daemon>,
    runs_dir: PathBuf,
}

impl TuiDataSource {
    pub(crate) fn new(opts: &crate::TuiOptions) -> anyhow::Result<Self> {
        Ok(Self {
            daemon: if opts.offline {
                None
            } else {
                Some(http::Daemon::new(&opts.daemon_url)?)
            },
            runs_dir: opts.runs_dir.clone(),
        })
    }

    /// Everything except mined sessions, which can be slow and load separately.
    pub(crate) async fn load(&self) -> Data {
        let Some(daemon) = &self.daemon else {
            return self.load_disk().await;
        };
        match daemon.load().await {
            Ok(data) => data,
            Err(error) => {
                let mut data = self.load_disk().await;
                push_error(
                    &mut data.error,
                    format!("showing runs on disk, daemon unavailable: {error:#}"),
                );
                data
            }
        }
    }

    async fn load_disk(&self) -> Data {
        let dir = self.runs_dir.clone();
        let mut data = tokio::task::spawn_blocking(move || disk::load(&dir))
            .await
            .unwrap_or_else(|error| Data {
                error: Some(format!("reading runs: {error}")),
                ..Default::default()
            });
        data.from_disk = true;
        data
    }

    pub(crate) async fn trace(&self, run_id: &str, trial_id: &str) -> anyhow::Result<Trace> {
        let remote = match &self.daemon {
            Some(daemon) => match daemon.trace(trial_id).await {
                Ok(trace) => return Ok(trace),
                Err(error) => Some(error),
            },
            None => None,
        };
        let (dir, run, trial) = (
            self.runs_dir.clone(),
            run_id.to_owned(),
            trial_id.to_owned(),
        );
        let local = tokio::task::spawn_blocking(move || disk::trace(&dir, &run, &trial)).await?;
        // The daemon's error explains more than a missing local copy does.
        local.map_err(|error| remote.unwrap_or(error))
    }
}

enum Done {
    Checked(anyhow::Result<String>),
    Drafted(anyhow::Result<String>),
    Launched(anyhow::Result<String>),
    Resumed(anyhow::Result<RunSummary>),
    Loaded(Box<Data>),
    Mined(anyhow::Result<Vec<MineSessionSummary>>),
    Traced(String, anyhow::Result<Trace>),
}

/// Serves `commands` and forwards daemon events until the command channel closes.
pub(crate) async fn worker(
    opts: crate::TuiOptions,
    mut commands: UnboundedReceiver<Command>,
    send: impl Fn(Update) + Send + Sync + 'static,
) {
    let source = match TuiDataSource::new(&opts) {
        Ok(source) => source,
        Err(error) => {
            send(Update::Connected(false));
            send(Update::Error(format!("daemon client: {error:#}")));
            return;
        }
    };
    // Dropping the set on return aborts the event stream and pending requests.
    let mut jobs = JoinSet::new();
    let mut streams = JoinSet::new();
    let (net_tx, mut net) = mpsc::channel(256);
    let mut state = State::default();
    match &source.daemon {
        // The first connection attempt, successful or not, triggers the first load.
        Some(daemon) => {
            streams.spawn(sse::follow(daemon.clone(), net_tx));
        }
        None => {
            drop(net_tx);
            send(Update::Connected(false));
            state.refresh(&source, &mut jobs);
        }
    }

    loop {
        tokio::select! {
            command = commands.recv() => match command {
                None => return,
                Some(Command::Mine(query)) => {
                    if source.daemon.is_none() {
                        send(Update::Sessions(Err("Offline · start tbd to mine sessions".into())));
                        continue;
                    }
                    state.query = query;
                    state.mine(&source, &mut jobs);
                }
                Some(Command::Check(request)) => {
                    let Some(daemon) = source.daemon.clone() else {
                        send(Update::Action("Offline · start tbd to check tasks".into()));
                        continue;
                    };
                    jobs.spawn(async move { Done::Checked(daemon.check(&request).await) });
                }
                Some(Command::Draft(request)) => {
                    let Some(daemon) = source.daemon.clone() else {
                        send(Update::Action("Offline · start tbd to draft tasks".into()));
                        continue;
                    };
                    jobs.spawn(async move { Done::Drafted(daemon.draft(&request).await) });
                }
                Some(Command::Launch(spec)) => {
                    let Some(daemon) = source.daemon.clone() else {
                        send(Update::Launched(Err("offline: start tbd to launch runs".into())));
                        continue;
                    };
                    jobs.spawn(async move { Done::Launched(daemon.launch(&spec).await) });
                }
                Some(Command::Resume(id)) => {
                    let Some(daemon) = source.daemon.clone() else {
                        send(Update::Resumed(Err("Offline · start tbd to resume runs".into())));
                        continue;
                    };
                    jobs.spawn(async move { Done::Resumed(daemon.resume(&id).await) });
                }
                Some(Command::Refresh) => {
                    state.refresh(&source, &mut jobs);
                    state.mine(&source, &mut jobs);
                }
                Some(Command::Inspect { run_id, trial_id }) => {
                    if state.tracing.contains_key(&trial_id) {
                        continue;
                    }
                    state.tracing.insert(trial_id.clone(), vec![]);
                    let source = source.clone();
                    jobs.spawn(async move {
                        let trace = source.trace(&run_id, &trial_id).await;
                        Done::Traced(trial_id, trace)
                    });
                }
            },
            Some(message) = net.recv() => match message {
                sse::Message::Connected(connected) => {
                    send(Update::Connected(connected));
                    // Events sent while disconnected are lost, so start from a new snapshot.
                    state.refresh(&source, &mut jobs);
                    if connected {
                        state.mine(&source, &mut jobs);
                    }
                }
                sse::Message::Event(event) => {
                    state.note(&event);
                    send(Update::Event(event));
                }
            },
            Some(done) = jobs.join_next() => match done {
                Err(error) => {
                    // Which job died is unknown, so unblock all of them.
                    state = State { sessions: state.sessions, query: state.query, ..Default::default() };
                    send(Update::Error(format!("background job failed: {error}")));
                }
                Ok(Done::Launched(result)) => {
                    if result.is_ok() {
                        state.refresh(&source, &mut jobs);
                    }
                    send(Update::Launched(result.map_err(|e| format!("{e:#}"))));
                }
                Ok(Done::Resumed(result)) => {
                    // Even a timed-out request may have reached the scheduler.
                    state.refresh(&source, &mut jobs);
                    send(Update::Resumed(result.map_err(|e| format!("{e:#}"))));
                }
                Ok(Done::Loaded(mut data)) => {
                    data.sessions.clone_from(&state.sessions);
                    send(Update::Data(*data));
                    // The snapshot may predate these.
                    for event in state.replay.drain(..) {
                        send(Update::Event(event));
                    }
                    state.loading = false;
                    if std::mem::take(&mut state.reload) {
                        state.refresh(&source, &mut jobs);
                    }
                }
                Ok(Done::Mined(result)) => {
                    state.mining = false;
                    if std::mem::take(&mut state.remine) {
                        state.mine(&source, &mut jobs);
                    } else {
                        if let Ok(sessions) = &result {
                            state.sessions.clone_from(sessions);
                        }
                        send(Update::Sessions(result.map_err(|e| format!("mined sessions: {e:#}"))));
                    }
                }
                Ok(Done::Checked(result)) => {
                    send(Update::Action(result.unwrap_or_else(|e| format!("Check failed: {e:#}"))));
                }
                Ok(Done::Drafted(result)) => {
                    if result.is_ok() {
                        state.refresh(&source, &mut jobs);
                    }
                    send(Update::Action(result.unwrap_or_else(|e| format!("Draft failed: {e:#}"))));
                }
                Ok(Done::Traced(trial_id, result)) => {
                    let streamed = state.tracing.remove(&trial_id).unwrap_or_default();
                    match result {
                        Ok(mut trace) => {
                            merge_steps(&mut trace.steps, streamed);
                            send(Update::Trace(trial_id, trace));
                        }
                        Err(error) => send(Update::Error(format!("trial {trial_id}: {error:#}"))),
                    }
                }
            },
        }
    }
}

#[derive(Default)]
struct State {
    loading: bool,
    /// Another refresh was requested while one was in flight.
    reload: bool,
    mining: bool,
    remine: bool,
    query: tb_core::MineSessionsQuery,
    /// State events that arrived while a snapshot was in flight.
    replay: Vec<DaemonEvent>,
    /// Traces in flight, with the steps streamed since each was requested.
    tracing: HashMap<String, Vec<AtifStep>>,
    sessions: Vec<MineSessionSummary>,
}

impl State {
    fn refresh(&mut self, source: &TuiDataSource, jobs: &mut JoinSet<Done>) {
        if self.loading {
            self.reload = true;
            return;
        }
        self.loading = true;
        let source = source.clone();
        jobs.spawn(async move { Done::Loaded(Box::new(source.load().await)) });
    }

    fn mine(&mut self, source: &TuiDataSource, jobs: &mut JoinSet<Done>) {
        if self.mining {
            // Coalesce rapid filter changes. Never publish a stale ranking.
            self.remine = true;
        } else if let Some(daemon) = &source.daemon {
            self.mining = true;
            let daemon = daemon.clone();
            let query = self.query.clone();
            jobs.spawn(async move { Done::Mined(daemon.sessions(&query).await) });
        }
    }

    fn note(&mut self, event: &DaemonEvent) {
        match event {
            DaemonEvent::TrialStep { trial_id, step, .. } => {
                if let Some(steps) = self.tracing.get_mut(trial_id) {
                    steps.push((**step).clone());
                }
            }
            // Neither steps nor logs are part of a snapshot.
            DaemonEvent::TrialLog { .. } => {}
            _ if self.loading => self.replay.push(event.clone()),
            _ => {}
        }
    }
}

/// Adds streamed steps to a fetched trace; the streamed version of a step is newer.
fn merge_steps(steps: &mut Vec<AtifStep>, streamed: Vec<AtifStep>) {
    for step in streamed {
        match steps.binary_search_by_key(&step.step_id, |s| s.step_id) {
            Ok(i) => steps[i] = step,
            Err(i) => steps.insert(i, step),
        }
    }
}

impl Data {
    fn set_tasks(&mut self, tasks: Vec<TaskSpec>) {
        self.suites = tasks
            .iter()
            .filter_map(|task| {
                let suite = task.path.parent()?.file_name()?;
                Some((task.id.clone(), suite.to_string_lossy().into_owned()))
            })
            .collect();
        self.tasks = tasks.iter().map(|task| task.id.clone()).collect();
        self.task_tags = tasks
            .iter()
            .map(|task| (task.id.clone(), task.tags.clone()))
            .collect();
        self.task_details = tasks
            .into_iter()
            .map(|task| (task.id.clone(), task))
            .collect();
    }
}

fn push_error(slot: &mut Option<String>, error: String) {
    match slot {
        Some(existing) => {
            existing.push_str("; ");
            existing.push_str(&error);
        }
        None => *slot = Some(error),
    }
}

/// First failure per kind of request, so one broken route is reported once.
type Errors = std::sync::Mutex<std::collections::BTreeMap<&'static str, String>>;

/// Keeps a result's value, recording a failure in `errors` instead.
async fn or_default<T: Default>(
    what: &'static str,
    errors: &Errors,
    request: impl Future<Output = anyhow::Result<T>>,
) -> T {
    request.await.unwrap_or_else(|error| {
        let mut errors = errors.lock().unwrap_or_else(|e| e.into_inner());
        errors
            .entry(what)
            .or_insert_with(|| format!("{what}: {error:#}"));
        T::default()
    })
}

fn summarize(run: &RunRecord, trials: &[TrialRecord]) -> RunSummary {
    // The matrix size counts trials that have not reached disk yet.
    let planned = run
        .spec
        .expand(&run.run_id)
        .map_or(0, |matrix| matrix.len());
    RunSummary {
        run_id: run.run_id.clone(),
        name: if run.spec.name.is_empty() {
            run.run_id.clone()
        } else {
            run.spec.name.clone()
        },
        status: run.status,
        tags: run.spec.tags.clone(),
        started_at: run.started_at.clone(),
        ended_at: run.ended_at.clone(),
        total: planned.max(trials.len()) as u64,
        finished: trials.iter().filter(|t| t.status.is_terminal()).count() as u64,
        passed: trials
            .iter()
            .filter(|t| t.status == TrialStatus::Passed)
            .count() as u64,
        cost_usd: trials.iter().map(|t| t.cost_usd).sum(),
    }
}
