//! Shared `/api` contract. List endpoints return arrays; diff and log bodies
//! are UTF-8 text. IDs and timestamps are opaque strings on the wire.
use crate::{
    atif::AtifStep,
    run::{RunRecord, RunSpec, RunStatus, TrialRecord, TrialStatus},
    stats::{FailureCluster, ParetoPoint, RunDiff},
    task::{TaskSpec, TaskValidation},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, path::PathBuf};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PoolStats {
    pub engine: String,
    pub idle: u64,
    pub busy: u64,
    pub capacity: u64,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DbStats {
    pub runs: u64,
    pub trials: u64,
    pub steps: u64,
    pub bytes: u64,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HealthResponse {
    pub version: String,
    pub uptime_secs: u64,
    pub active_runs: u64,
    pub pools: Vec<PoolStats>,
    pub db: DbStats,
}

pub type CreateRunRequest = RunSpec;
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateRunResponse {
    pub run_id: String,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunsQuery {
    pub status: Option<RunStatus>,
    pub tag: Option<String>,
    pub model: Option<String>,
    pub harness: Option<String>,
    pub q: Option<String>,
    pub limit: Option<usize>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunSummary {
    pub run_id: String,
    pub name: String,
    pub status: RunStatus,
    pub tags: Vec<String>,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub total: u64,
    pub finished: u64,
    pub passed: u64,
    pub cost_usd: f64,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AggregateStats {
    pub pass_at_k: f64,
    pub pass_pow_k: f64,
    pub wilson_ci: [f64; 2],
    pub cost_usd: f64,
    pub duration_ms: u64,
    pub trials: u64,
    pub passed: u64,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MatrixCell {
    pub run_id: String,
    pub model: String,
    pub harness: String,
    pub mod_digest: String,
    pub stats: AggregateStats,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunDetail {
    pub run: RunRecord,
    pub stats: AggregateStats,
    pub cells: Vec<MatrixCell>,
}
pub type CancelRunResponse = RunSummary;
pub type ResumeRunResponse = RunSummary;
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TrialsQuery {
    pub task: Option<String>,
    pub model: Option<String>,
    pub status: Option<TrialStatus>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TrialDetail {
    pub trial: TrialRecord,
    pub cost_breakdown: BTreeMap<String, f64>,
    pub diff_bytes: Option<u64>,
    pub files_changed: Option<u64>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TrajectoryQuery {
    pub offset: Option<usize>,
    pub limit: Option<usize>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TrajectoryResponse {
    pub steps: Vec<AtifStep>,
    pub next_offset: Option<usize>,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogStream {
    #[default]
    Agent,
    Verifier,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LogsQuery {
    #[serde(default)]
    pub stream: LogStream,
    pub tail: Option<usize>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffQuery {
    pub a: String,
    pub b: String,
    /// Interval level for the pass-rate delta and verdict, from 0.5 to 0.999. Defaults to 0.95.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
}
pub type DiffResponse = RunDiff;
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatrixQuery {
    /// Comma-separated run IDs.
    pub runs: String,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MatrixResponse {
    pub leaderboard: Vec<MatrixCell>,
    pub frontier: Vec<ParetoPoint>,
}
pub type FailuresResponse = Vec<FailureCluster>;
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TasksQuery {
    pub suite: Option<String>,
    pub tag: Option<String>,
    pub q: Option<String>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TasksResponse {
    pub tasks: Vec<TaskSpec>,
    pub suites: Vec<String>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CheckTasksRequest {
    pub tasks: Vec<String>,
    #[serde(default)]
    pub oracle: bool,
    #[serde(default)]
    pub noop: bool,
    pub engine: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskCheckResult {
    pub task_id: String,
    pub validation: TaskValidation,
    pub oracle_reward: Option<f64>,
    pub noop_reward: Option<f64>,
    pub mutant_rewards: BTreeMap<String, f64>,
}
pub type CheckTasksResponse = Vec<TaskCheckResult>;
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchQuery {
    pub q: String,
    pub run_id: Option<String>,
    pub limit: Option<usize>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SearchHit {
    pub run_id: Option<String>,
    pub trial_id: Option<String>,
    pub task_id: Option<String>,
    pub step_id: Option<u64>,
    pub source: String,
    pub snippet: String,
    pub rank: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SqlRequest {
    #[serde(alias = "query")]
    pub sql: String,
    pub limit: Option<usize>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SqlResponse {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub truncated: bool,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MineSessionsQuery {
    pub limit: Option<usize>,
    pub min_score: Option<f64>,
    pub q: Option<String>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MineSessionSummary {
    pub session_id: String,
    pub title: String,
    pub directory: PathBuf,
    pub score: f64,
    pub tags: Vec<String>,
    pub started_at: Option<String>,
    pub duration_ms: u64,
    pub retries: u64,
    pub tool_calls: u64,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MineSessionDetail {
    pub session: MineSessionSummary,
    pub errors: Vec<String>,
    pub diffs: Vec<String>,
    pub draft_preview: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MineDraftRequest {
    pub session_id: String,
    pub output_dir: PathBuf,
    pub name: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MineDraftResponse {
    pub task_dir: PathBuf,
    pub warnings: Vec<String>,
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineStatus {
    pub kind: String,
    #[serde(default = "default_true")]
    pub configured: bool,
    pub available: bool,
    pub error: Option<String>,
    pub active: u64,
    pub pool: Option<PoolStats>,
}

impl Default for EngineStatus {
    fn default() -> Self {
        Self {
            kind: String::new(),
            configured: true,
            available: false,
            error: None,
            active: 0,
            pool: None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EngineProbeResponse {
    pub kind: String,
    pub ok: bool,
    pub latency_ms: u64,
    pub detail: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CatalogProvider {
    pub id: String,
    pub label: String,
    pub ready: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CatalogModel {
    pub id: String,
    pub label: String,
    pub provider: String,
    pub family: String,
    pub ready: bool,
    pub source: String,
    pub runs: u64,
    pub pass_rate: Option<f64>,
    pub avg_cost_usd: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CatalogPack {
    pub id: String,
    pub name: String,
    pub description: String,
    pub models: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CatalogHarness {
    pub id: String,
    pub label: String,
    pub available: bool,
    pub version: Option<String>,
    pub takes_model: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CatalogMod {
    pub name: String,
    pub path: Option<String>,
    pub available: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CatalogDefaults {
    pub engine: String,
    pub harness: String,
    pub models: Vec<String>,
    pub attempts: u32,
    pub concurrency: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CatalogResponse {
    pub providers: Vec<CatalogProvider>,
    pub models: Vec<CatalogModel>,
    pub packs: Vec<CatalogPack>,
    pub harnesses: Vec<CatalogHarness>,
    pub mods: Vec<CatalogMod>,
    pub defaults: CatalogDefaults,
}

#[test]
fn legacy_engine_status_is_configured() {
    let old = r#"{"kind":"docker","available":true,"active":0}"#;
    assert!(
        serde_json::from_str::<EngineStatus>(old)
            .unwrap()
            .configured
    );
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EngineStatusResponse {
    pub engines: Vec<EngineStatus>,
    pub tigris_healthy: Option<bool>,
    pub pending_uploads: u64,
}

/// `event_name()` is the SSE event field. The JSON body is self-describing
/// so a replay can also be consumed outside SSE.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", content = "data")]
pub enum DaemonEvent {
    #[serde(rename = "run.started")]
    RunStarted(RunSummary),
    #[serde(rename = "run.updated")]
    RunUpdated(RunSummary),
    #[serde(rename = "run.finished")]
    RunFinished(RunSummary),
    #[serde(rename = "trial.started")]
    TrialStarted(Box<TrialRecord>),
    #[serde(rename = "trial.step")]
    TrialStep {
        run_id: String,
        trial_id: String,
        step: Box<AtifStep>,
    },
    #[serde(rename = "trial.log")]
    TrialLog {
        run_id: String,
        trial_id: String,
        stream: LogStream,
        line: String,
    },
    #[serde(rename = "trial.finished")]
    TrialFinished(Box<TrialRecord>),
    #[serde(rename = "pool.updated")]
    PoolUpdated(PoolStats),
}
impl DaemonEvent {
    pub const fn event_name(&self) -> &'static str {
        match self {
            Self::RunStarted(_) => "run.started",
            Self::RunUpdated(_) => "run.updated",
            Self::RunFinished(_) => "run.finished",
            Self::TrialStarted(_) => "trial.started",
            Self::TrialStep { .. } => "trial.step",
            Self::TrialLog { .. } => "trial.log",
            Self::TrialFinished(_) => "trial.finished",
            Self::PoolUpdated(_) => "pool.updated",
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sse_names_match_envelopes() {
        for e in [
            DaemonEvent::RunStarted(Default::default()),
            DaemonEvent::RunUpdated(Default::default()),
            DaemonEvent::RunFinished(Default::default()),
            DaemonEvent::TrialStarted(Default::default()),
            DaemonEvent::TrialStep {
                run_id: "r".into(),
                trial_id: "t".into(),
                step: Default::default(),
            },
            DaemonEvent::TrialLog {
                run_id: "r".into(),
                trial_id: "t".into(),
                stream: LogStream::Verifier,
                line: "one\ntwo".into(),
            },
            DaemonEvent::TrialFinished(Default::default()),
            DaemonEvent::PoolUpdated(Default::default()),
        ] {
            let json = serde_json::to_value(&e).unwrap();
            assert_eq!(json["event"], e.event_name());
            let decoded: DaemonEvent = serde_json::from_value(json).unwrap();
            assert_eq!(decoded.event_name(), e.event_name());
        }
    }
    #[test]
    fn filters_and_defaults() {
        let q: TrialsQuery = serde_json::from_str(r#"{"status":"running_agent"}"#).unwrap();
        assert_eq!(q.status, Some(TrialStatus::RunningAgent));
        let q: LogsQuery = serde_json::from_str("{}").unwrap();
        assert_eq!(q.stream, LogStream::Agent);
        assert!(serde_json::from_str::<LogsQuery>(r#"{"stream":"../../"}"#).is_err());
        let req: CheckTasksRequest = serde_json::from_str(r#"{"tasks":["@systems"]}"#).unwrap();
        assert!(!req.oracle && !req.noop);
    }
}
