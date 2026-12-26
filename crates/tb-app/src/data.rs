//! What the cockpit shows: runs and their trials, tasks, mined sessions and engine telemetry.
//! Wire types come from `tb-core`; the few shapes here are the ones a view needs joined up.

use std::collections::BTreeMap;

use tb_core::{
    AtifStep, CatalogResponse, DbStats, EngineProbeResponse, GateResult, MineSessionSummary,
    RunStatus, StepKind, TrialRecord, TrialStatus, pass_at_k, pass_pow_k, wilson_ci_95,
};

#[derive(Clone, Debug, Default)]
pub struct Dataset {
    /// The moment ages are measured from. Fixed in the demo so renders are reproducible.
    pub now_unix: i64,
    pub runs: Vec<Run>,
    pub tasks: Vec<TaskInfo>,
    pub sessions: Vec<MineSession>,
    pub engines: Engines,
}

/// What the daemon can launch right now: `/api/catalog`, and whether it has answered. The
/// new-run sheet owns the one copy.
#[derive(Clone, Debug, Default)]
pub struct Catalog {
    pub body: CatalogResponse,
    /// The daemon has answered at least once; before that the sheet works from run history.
    pub loaded: bool,
    /// A fetch is out.
    pub loading: bool,
    /// Why the latest fetch failed; `body` is then the older answer.
    pub fault: Option<String>,
}

/// A live smoke test of one engine: asked for, or answered.
#[derive(Clone, Debug)]
pub enum Probe {
    Running,
    Done(EngineProbeResponse),
    /// The request itself failed, so the engine was never tried.
    Unreached(String),
}

impl Probe {
    pub fn running(&self) -> bool {
        matches!(self, Self::Running)
    }

    /// The engine was tried and failed.
    pub fn failed(&self) -> bool {
        matches!(self, Self::Done(r) if !r.ok) || matches!(self, Self::Unreached(_))
    }
}

#[derive(Clone, Debug, Default)]
pub struct Run {
    /// Pass evidence for older runs outside the initial trial fetch.
    pub archived_passes: u64,
    pub duration_ms: Option<u64>,
    /// Derived from the full launch spec, before reducing axes for the rail.
    pub command: Option<String>,
    pub id: String,
    pub name: String,
    pub model: String,
    pub harness: String,
    pub engine: String,
    pub mod_name: String,
    pub tags: Vec<String>,
    pub status: RunStatus,
    pub k: u32,
    pub started_unix: i64,
    pub git_sha: String,
    pub trials: Vec<Trial>,
}

#[derive(Clone, Debug, Default)]
pub struct Trial {
    pub rec: TrialRecord,
    /// Empty until fetched when talking to a daemon; always present in the demo.
    pub steps: Vec<AtifStep>,
    pub steps_loaded: bool,
    pub diff: String,
    pub verifier_log: String,
    /// The tail of what the agent's process printed, as it streamed in.
    pub agent_log: String,
}

/// The most of an agent's output kept in memory; the artifact on disk has the rest.
pub const AGENT_LOG_CAP: usize = 256 * 1024;

fn unix_of(at: Option<&str>) -> Option<i64> {
    Some(chrono::DateTime::parse_from_rfc3339(at?).ok()?.timestamp())
}

impl Trial {
    pub fn wall_ms(&self) -> u64 {
        self.rec.setup_ms + self.rec.agent_ms + self.rec.verify_ms
    }

    /// Wall time as of `now_unix`: a live attempt's clock runs from its start (or its first
    /// step, when the daemon has not said when it started), a finished one reads its record.
    pub fn elapsed_ms(&self, now_unix: i64) -> u64 {
        let wall = self.wall_ms();
        if !self.live() {
            return wall;
        }
        let first = || self.steps.first().and_then(|s| s.timestamp.as_deref());
        let since = unix_of(self.rec.started_at.as_deref()).or_else(|| unix_of(first()));
        let running = since.map_or(0, |at| (now_unix - at).max(0) as u64 * 1000);
        wall.max(running)
    }

    /// Appends streamed agent output, keeping the newest [`AGENT_LOG_CAP`] bytes whole-line.
    pub fn push_agent_log(&mut self, line: &str) {
        let log = &mut self.agent_log;
        if !log.is_empty() && !log.ends_with('\n') {
            log.push('\n');
        }
        log.push_str(line);
        if log.len() > AGENT_LOG_CAP {
            let mut cut = log.len() - AGENT_LOG_CAP * 3 / 4;
            while !log.is_char_boundary(cut) {
                cut += 1;
            }
            let cut = log[cut..].find('\n').map_or(cut, |i| cut + i + 1);
            log.drain(..cut);
        }
    }

    /// Takes the live totals its steps add up to, never below what the record already says:
    /// the daemon prices an attempt when it ends, the steps say what it has spent so far.
    pub fn fold_step_metrics(&mut self) {
        let (mut tin, mut tout, mut cached, mut cost) = (0u64, 0u64, 0u64, 0.0f64);
        for m in self.steps.iter().filter_map(|s| s.metrics.as_ref()) {
            tin += m.prompt_tokens.unwrap_or(0);
            tout += m.completion_tokens.unwrap_or(0);
            cached += m.cached_tokens.unwrap_or(0);
            cost += m.cost_usd.unwrap_or(0.0);
        }
        let rec = &mut self.rec;
        rec.tokens_in = rec.tokens_in.max(tin);
        rec.tokens_out = rec.tokens_out.max(tout);
        rec.tokens_cache_read = rec.tokens_cache_read.max(cached);
        rec.cost_usd = rec.cost_usd.max(cost);
    }

    pub fn live(&self) -> bool {
        matches!(
            self.rec.status,
            TrialStatus::Preparing | TrialStatus::RunningAgent | TrialStatus::Grading
        )
    }

    pub fn scored(&self) -> bool {
        matches!(
            self.rec.status,
            TrialStatus::Passed
                | TrialStatus::Failed
                | TrialStatus::Errored
                | TrialStatus::TimedOut
        )
    }

    pub fn passed(&self) -> bool {
        self.rec.status == TrialStatus::Passed
    }

    pub fn signal(&self, now: i64) -> String {
        use TrialStatus::*;
        match self.rec.status {
            Passed => "passed".into(),
            Queued => "queued".into(),
            Cancelled => "cancelled".into(),
            TimedOut => "timeout".into(),
            Failed => {
                let names = self
                    .gates()
                    .into_iter()
                    .filter_map(|(name, g)| (!g.passed).then_some(name))
                    .collect::<Vec<_>>();
                if names.is_empty() {
                    "failed".into()
                } else {
                    format!("fail: {}", names.join(", "))
                }
            }
            Errored => {
                let text = self.rec.error.as_deref().unwrap_or("").trim();
                let line = text.lines().next().unwrap_or("");
                if line.is_empty() {
                    "error".into()
                } else if let Some((end, _)) = line.char_indices().nth(72) {
                    format!("err: {}…", &line[..end])
                } else {
                    format!("err: {line}")
                }
            }
            Preparing | RunningAgent | Grading => {
                let phase = match self.rec.status {
                    Preparing => "preparing",
                    Grading => "grading",
                    _ => "running",
                };
                let elapsed = crate::ui::dur(self.elapsed_ms(now));
                let Some(step) = self.steps.last() else {
                    return format!("{phase} · {elapsed}");
                };
                let action = if self.rec.status == RunningAgent && !step_blank(step) {
                    step.tool_name().unwrap_or_else(|| kind_label(step.kind()))
                } else {
                    phase
                };
                format!("step {} · {action} · {elapsed}", step.step_id)
            }
        }
    }

    /// Gates in a stable order: failures first, then by name.
    pub fn gates(&self) -> Vec<(&str, &GateResult)> {
        let mut gates: Vec<(&str, &GateResult)> = self
            .rec
            .reward
            .iter()
            .flat_map(|r| r.gates.iter().map(|(k, g)| (k.as_str(), g)))
            .collect();
        gates.sort_by_key(|(name, g)| (g.passed, *name));
        gates
    }
}

/// One square of the matrix: a run's attempts at one task.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Cell {
    pub total: u32,
    pub scored: u32,
    pub passes: u32,
    /// Steps taken so far by an attempt that is running now.
    pub live_steps: Option<usize>,
    pub cost_usd: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RunStats {
    pub trials: u64,
    pub scored: u64,
    pub passed: u64,
    pub tasks: u64,
    pub tasks_passed: u64,
    /// Mean per-attempt pass rate.
    pub pass_at_1: f64,
    /// Tasks with at least k scored attempts, the denominator of both reliability estimates.
    pub eligible_tasks: u64,
    pub pass_at_k: Option<f64>,
    pub pass_pow_k: Option<f64>,
    pub wilson: [f64; 2],
    pub cost_usd: f64,
    pub cost_per_task: f64,
    pub median_wall_ms: u64,
}

/// (pass@k, pass^k) for a task. Fewer than k observations cannot estimate either.
pub fn reliability(n: u64, passed: u64, k: u64) -> Option<(f64, f64)> {
    if k == 0 || n < k {
        return None;
    }
    Some((pass_at_k(n, passed, k)?, pass_pow_k(n, passed, k)?))
}

impl Run {
    pub fn live(&self) -> bool {
        self.status == RunStatus::Running
    }

    pub fn task_ids(&self) -> Vec<&str> {
        let mut seen = Vec::new();
        for t in &self.trials {
            if !seen.contains(&t.rec.task_id.as_str()) {
                seen.push(t.rec.task_id.as_str());
            }
        }
        seen
    }

    pub fn trials_for<'a>(&'a self, task: &'a str) -> impl Iterator<Item = (usize, &'a Trial)> {
        self.trials
            .iter()
            .enumerate()
            .filter(move |(_, t)| t.rec.task_id == task)
    }

    pub fn cell(&self, task: &str) -> Cell {
        let mut cell = Cell::default();
        for (_, t) in self.trials_for(task) {
            cell.total += 1;
            cell.scored += u32::from(t.scored());
            cell.passes += u32::from(t.passed());
            cell.cost_usd += t.rec.cost_usd;
            if t.live() {
                cell.live_steps = Some(cell.live_steps.unwrap_or(0).max(t.steps.len()));
            }
        }
        cell
    }

    /// The attempt a cell opens on: one running now, else the first failure, else the first.
    pub fn representative(&self, task: &str) -> Option<usize> {
        let of =
            |f: &dyn Fn(&Trial) -> bool| self.trials_for(task).find(|(_, t)| f(t)).map(|(i, _)| i);
        of(&|t| t.live())
            .or_else(|| of(&|t| t.scored() && !t.passed()))
            .or_else(|| of(&|_| true))
    }

    pub fn stats(&self) -> RunStats {
        let mut per_task: BTreeMap<&str, (u64, u64)> = BTreeMap::new();
        let mut walls = Vec::new();
        let mut s = RunStats::default();
        for t in &self.trials {
            s.trials += 1;
            s.cost_usd += t.rec.cost_usd;
            if t.scored() {
                s.scored += 1;
                s.passed += u64::from(t.passed());
                let e = per_task.entry(&t.rec.task_id).or_default();
                e.0 += 1;
                e.1 += u64::from(t.passed());
                walls.push(t.wall_ms());
            }
        }
        s.tasks = per_task.len() as u64;
        if s.scored == 0 {
            s.wilson = [0.0, 1.0];
            return s;
        }
        let k = u64::from(self.k.max(1));
        let (mut at_k, mut pow_k) = (0.0, 0.0);
        for &(n, c) in per_task.values() {
            s.tasks_passed += u64::from(c >= n.div_ceil(2));
            if let Some((a, b)) = reliability(n, c, k) {
                at_k += a;
                pow_k += b;
                s.eligible_tasks += 1;
            }
        }
        s.pass_at_1 = s.passed as f64 / s.scored as f64;
        if s.eligible_tasks > 0 {
            s.pass_at_k = Some(at_k / s.eligible_tasks as f64);
            s.pass_pow_k = Some(pow_k / s.eligible_tasks as f64);
        }
        let ci = wilson_ci_95(s.passed, s.scored);
        s.wilson = [ci.low, ci.high];
        s.cost_per_task = s.cost_usd / s.tasks.max(1) as f64;
        walls.sort_unstable();
        s.median_wall_ms = walls[walls.len() / 2];
        s
    }

    pub fn records(&self) -> Vec<TrialRecord> {
        self.trials.iter().map(|t| t.rec.clone()).collect()
    }
}

#[derive(Clone, Debug, Default)]
pub struct TaskInfo {
    pub id: String,
    pub suite: String,
    pub description: String,
    pub tags: Vec<String>,
    pub engines: Vec<String>,
    pub difficulty: String,
    pub timeout_secs: u64,
    pub instruction: String,
    pub gates: Vec<String>,
    /// Reward of the last oracle and no-op checks; `None` when never run.
    pub oracle: Option<f64>,
    pub noop: Option<f64>,
    /// Mutants scored 0.0 of those declared.
    pub mutants: (u32, u32),
    pub checked_unix: Option<i64>,
    pub checking: bool,
}

impl TaskInfo {
    /// Oracle 1.0, no-op 0.0 and every mutant dead: the task measures what it says.
    pub fn sound(&self) -> bool {
        self.oracle == Some(1.0) && self.noop == Some(0.0) && self.mutants.0 == self.mutants.1
    }
}

/// Inspection is independent of the ranked summary. A successful inspection can have no prompt.
#[derive(Debug)]
pub enum MineLoad {
    Loading,
    Loaded { retries: u64, tools: u64 },
    Failed(String),
}

#[derive(Clone, Debug, Default)]
pub struct MineSession {
    pub summary: MineSessionSummary,
    pub domain: String,
    pub subagents: u32,
    pub errors: Vec<String>,
    pub diffs: Vec<String>,
    /// The distilled prompt a drafted task would open with.
    pub draft: String,
    /// Where the task was written, once drafted.
    pub drafted: Option<String>,
}

/// A measurement, or which of the two ways there is none: a missing number is never a zero.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Reading<T> {
    /// The daemon does not send this one.
    #[default]
    Absent,
    /// The daemon sends it and has nothing measured yet.
    Pending,
    Taken(T),
}

impl<T> Reading<T> {
    pub fn taken(&self) -> Option<&T> {
        match self {
            Self::Taken(v) => Some(v),
            _ => None,
        }
    }
}

impl<T> From<T> for Reading<T> {
    fn from(v: T) -> Self {
        Self::Taken(v)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    /// Checked out by a trial.
    Busy,
    /// Warm, waiting for its trial.
    Idle,
    Booting,
    /// Room for a warm container that nothing has asked for.
    Empty,
}

/// One trial out on Modal. Fields the daemon leaves out stay `None`.
#[derive(Clone, Debug, Default)]
pub struct Sandbox {
    pub id: String,
    pub task: String,
    pub age_secs: Option<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct Layer {
    pub harness: String,
    pub version: String,
    pub digest: String,
    pub bytes: Option<u64>,
    pub hits: Option<u64>,
    pub used_unix: Option<i64>,
    pub in_use: bool,
    pub built_unix: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct EngineRow {
    pub kind: String,
    /// Set up to be used at all. An optional backend nobody configured is not a fault.
    pub configured: bool,
    pub available: bool,
    /// Why it is down, or what it does without; empty when all is well.
    pub note: String,
    pub active: u64,
    /// Trial start to agent start.
    pub p50_ms: Reading<f32>,
    pub p99_ms: Reading<f32>,
}

impl Default for EngineRow {
    fn default() -> Self {
        Self {
            kind: String::new(),
            configured: true,
            available: false,
            note: String::new(),
            active: 0,
            p50_ms: Reading::Absent,
            p99_ms: Reading::Absent,
        }
    }
}

/// What an engine is good for right now. Everything that says or counts it asks here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineState {
    Ready,
    /// Usable, without something it should have; the note says what.
    Degraded,
    /// Configured and broken: the only state that is a fault.
    Down,
    /// Optional and never set up.
    Unconfigured,
}

impl EngineState {
    pub const fn word(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Degraded => "degraded",
            Self::Down => "down",
            Self::Unconfigured => "not configured",
        }
    }
}

impl EngineRow {
    pub fn state(&self) -> EngineState {
        if !self.configured && !self.available {
            return EngineState::Unconfigured;
        }
        match (self.available, self.note.is_empty()) {
            (false, _) => EngineState::Down,
            (true, false) => EngineState::Degraded,
            (true, true) => EngineState::Ready,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Engines {
    // From `/api/health`; an empty version means it has not answered yet.
    pub version: String,
    pub uptime_secs: u64,
    pub active_runs: u64,
    pub db: DbStats,

    // From `/api/engines`.
    /// It has answered at least once, so what is absent is absent from the daemon.
    pub polled: bool,
    /// Why the latest poll failed; every reading below is then an older one.
    pub fault: Option<String>,
    /// The daemon measures itself, beyond the status every version sends.
    pub telemetry: bool,
    pub events_per_sec: Reading<f32>,
    pub search_p99_ms: Reading<f32>,
    pub rows: Vec<EngineRow>,
    /// The latest live probe of each engine, by kind.
    pub probes: BTreeMap<String, Probe>,
    /// Docker's containers: those checked out, then the warm pool's slots.
    pub pool: Vec<Slot>,
    pub pool_hit_rate: Reading<f32>,
    /// Checkouts since the daemon started that found a warm container, of how many.
    pub pool_checkouts: Reading<(u64, u64)>,
    /// Passed oracle trials on Docker, cold starts included.
    pub oracle_p50_ms: Reading<f32>,
    pub ns_isolated: Reading<bool>,
    pub ns_filesystem: Reading<String>,
    /// Whether staging clones files there instead of copying them.
    pub ns_reflink: Option<bool>,
    pub ns_base: Reading<String>,
    /// Sandbox directories on disk, live or left behind.
    pub ns_snapshots: Reading<u64>,
    pub ns_free_bytes: Reading<u64>,
    pub ns_spawn_p50_ms: Reading<f32>,
    pub sandboxes: Option<Vec<Sandbox>>,
    /// `None` until an upload has reached storage or failed to.
    pub tigris_healthy: Option<bool>,
    pub tigris_configured: Option<bool>,
    pub tigris_bucket: Reading<String>,
    pub pending_uploads: u64,
    /// Uploaded since the daemon started.
    pub synced_bytes: Reading<u64>,
    pub layers: Option<Vec<Layer>>,
}

impl Engines {
    pub fn busy(&self) -> usize {
        self.slots(Slot::Busy)
    }

    pub fn slots(&self, slot: Slot) -> usize {
        self.pool.iter().filter(|s| **s == slot).count()
    }

    pub fn in_state(&self, state: EngineState) -> usize {
        self.rows.iter().filter(|r| r.state() == state).count()
    }

    pub fn row(&self, kind: &str) -> Option<&EngineRow> {
        self.rows.iter().find(|r| r.kind == kind)
    }
}

impl Dataset {
    pub fn task(&self, id: &str) -> Option<&TaskInfo> {
        self.tasks.iter().find(|t| t.id == id)
    }

    /// Suite names in first-seen order.
    pub fn suites(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for t in &self.tasks {
            if !out.contains(&t.suite.as_str()) {
                out.push(&t.suite);
            }
        }
        out
    }

    /// Every task any run attempted, grouped by suite in catalogue order; tasks the catalogue
    /// does not know come last.
    pub fn matrix_tasks(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .tasks
            .iter()
            .filter(|t| {
                self.runs
                    .iter()
                    .any(|r| r.trials.iter().any(|x| x.rec.task_id == t.id))
            })
            .map(|t| t.id.clone())
            .collect();
        for r in &self.runs {
            for id in r.task_ids() {
                if !out.iter().any(|o| o == id) {
                    out.push(id.to_owned());
                }
            }
        }
        out
    }

    pub fn suite_of(&self, task: &str) -> &str {
        self.task(task).map_or("other", |t| t.suite.as_str())
    }

    pub fn run_index(&self, id: &str) -> Option<usize> {
        self.runs.iter().position(|r| r.id == id)
    }
}

/// Text a search can match in a step: reasoning, message, calls and what came back.
pub fn step_text(step: &AtifStep) -> String {
    let mut out = String::new();
    if let Some(r) = &step.reasoning_content {
        out.push_str(r);
        out.push('\n');
    }
    if let Some(m) = step.message.as_str() {
        out.push_str(m);
        out.push('\n');
    }
    for call in &step.tool_calls {
        out.push_str(&call.function_name);
        out.push(' ');
        out.push_str(&call_args(&call.arguments));
        out.push('\n');
    }
    for o in step.observation.iter().flat_map(|o| &o.results) {
        out.push_str(&value_text(&o.content));
        out.push('\n');
    }
    out
}

pub fn value_text(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Null => String::new(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    }
}

/// A tool call's arguments as one readable block: a lone `command` or `patch` is shown bare.
pub fn call_args(v: &serde_json::Value) -> String {
    let Some(map) = v.as_object() else {
        return value_text(v);
    };
    let mut lines = Vec::new();
    for (k, val) in map {
        let val = value_text(val);
        if matches!(k.as_str(), "command" | "patch" | "content") {
            lines.push(val);
        } else {
            lines.push(format!("{k}: {val}"));
        }
    }
    lines.join("\n")
}

/// A step with nothing in it yet: the harness opened it and the model has not answered.
pub fn step_blank(step: &AtifStep) -> bool {
    let no_message = match &step.message {
        serde_json::Value::Null => true,
        serde_json::Value::String(m) => m.trim().is_empty(),
        serde_json::Value::Array(parts) => parts.is_empty(),
        _ => false,
    };
    let no_reasoning = (step.reasoning_content.as_deref()).is_none_or(|r| r.trim().is_empty());
    let no_output = (step.observation.as_ref()).is_none_or(|o| o.results.is_empty());
    no_message && no_reasoning && step.tool_calls.is_empty() && no_output
}

/// How much a step says, to tell a filled-in copy of it from the placeholder it replaces.
pub fn step_weight(step: &AtifStep) -> usize {
    step_text(step).len() + usize::from(step.metrics.is_some())
}

pub fn step_duration_ms(step: &AtifStep) -> Option<u64> {
    step.extra.as_ref().and_then(|e| e.duration_ms)
}

pub fn kind_label(kind: StepKind) -> &'static str {
    match kind {
        StepKind::Thinking => "think",
        StepKind::ToolCall => "call",
        StepKind::ToolResult => "result",
        StepKind::Assistant => "say",
        StepKind::System => "system",
        StepKind::User => "task",
        StepKind::Error => "error",
    }
}
