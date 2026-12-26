//! SQLite WAL + FTS5 index over the run directory.
//!
//! Files are the contract; this database is a rebuildable cache of them. One
//! connection writes, a small pool of read-only connections serves queries, and
//! user SQL gets a fresh locked-down connection each time.
//!
//! All methods block. Call them from `spawn_blocking` in async code.
use anyhow::{Context, Result, ensure};
use rusqlite::{
    Connection, Error as SqliteError, OpenFlags, OptionalExtension, Row, Transaction,
    TransactionBehavior,
    config::DbConfig,
    hooks::{AuthAction, AuthContext, Authorization},
    limits::Limit,
    params,
    types::ValueRef,
};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    fmt,
    fs::OpenOptions,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};
use tb_core::{
    api::{
        DbStats, RunSummary, RunsQuery, SearchHit, SearchQuery, SqlRequest, SqlResponse,
        TrialsQuery,
    },
    atif::{AtifStep, StepKind, StepSource},
    run::{RunRecord, TrialRecord, TrialStatus},
    task::TaskSpec,
};

const SCHEMA_VERSION: i64 = 2;
const MAX_IDLE_READERS: usize = 8;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

const DEFAULT_RUNS: usize = 100;
const DEFAULT_HITS: usize = 20;
const MAX_HITS: usize = 200;

/// `SearchHit::source` of trajectory steps and of task instructions. Other
/// sources are whatever `index_text` was given.
pub const SOURCE_TRAJECTORY: &str = "trajectory";
pub const SOURCE_INSTRUCTION: &str = "instruction";

/// Long texts are split so building a snippet never tokenizes a whole log.
const CHUNK_BYTES: usize = 4 << 10;
/// Beyond this only the head and tail of a text are indexed.
const MAX_INDEXED_BYTES: usize = 4 << 20;

/// Text columns of `steps` keep this much.
const MAX_COLUMN_BYTES: usize = 1 << 20;

const MAX_TERMS: usize = 16;
const MAX_QUERY_CHARS: usize = 512;
/// Newest matches considered for ranking.
const RANK_WINDOW: usize = 512;
/// bm25 walks every match of every phrase to compute IDF, which costs over 30 ms
/// for a word in all of 100k steps. Phrases more common than this are left out
/// of the ranking (never out of the match); they would barely affect it.
const COMMON_PHRASE: usize = 2048;

/// Each prefix index also serves words one letter shorter. Without one, FTS5 merges
/// the matches of every word that starts with the prefix, up to 100 ms for 100k steps.
const SEARCH_INDEX: &str = "
CREATE VIRTUAL TABLE steps_fts USING fts5(
  scope, body, content='documents', content_rowid='doc_id', prefix='3 5 7',
  tokenize='unicode61 remove_diacritics 2'
);
";

const SCHEMA: &str = "
CREATE TABLE counters(
  id INTEGER PRIMARY KEY CHECK(id = 1),
  runs INTEGER NOT NULL DEFAULT 0,
  trials INTEGER NOT NULL DEFAULT 0,
  steps INTEGER NOT NULL DEFAULT 0
);
INSERT INTO counters(id) VALUES(1);

-- Costs are summed as integers so counter deltas never drift.
CREATE TABLE runs(
  run_key INTEGER PRIMARY KEY,
  run_id TEXT NOT NULL UNIQUE,
  name TEXT NOT NULL,
  status TEXT NOT NULL,
  engine TEXT NOT NULL,
  tags TEXT NOT NULL,
  models TEXT NOT NULL,
  harnesses TEXT NOT NULL,
  started_at TEXT,
  ended_at TEXT,
  sort_ms INTEGER NOT NULL,
  git_sha TEXT,
  host TEXT NOT NULL,
  planned INTEGER NOT NULL,
  trials INTEGER NOT NULL DEFAULT 0,
  finished INTEGER NOT NULL DEFAULT 0,
  passed INTEGER NOT NULL DEFAULT 0,
  steps INTEGER NOT NULL DEFAULT 0,
  tokens_in INTEGER NOT NULL DEFAULT 0,
  tokens_out INTEGER NOT NULL DEFAULT 0,
  cost_nanousd INTEGER NOT NULL DEFAULT 0,
  cost_usd REAL GENERATED ALWAYS AS (cost_nanousd / 1e9) VIRTUAL,
  total_trials INTEGER GENERATED ALWAYS AS (max(planned, trials)) VIRTUAL,
  completed_trials INTEGER GENERATED ALWAYS AS (finished) VIRTUAL,
  passed_trials INTEGER GENERATED ALWAYS AS (passed) VIRTUAL,
  -- Finished without passing, so errors, timeouts and cancellations too.
  failed_trials INTEGER GENERATED ALWAYS AS (finished - passed) VIRTUAL,
  total_cost_usd REAL GENERATED ALWAYS AS (cost_nanousd / 1e9) VIRTUAL,
  search_text TEXT NOT NULL,
  record TEXT NOT NULL
);
CREATE INDEX runs_recent ON runs(sort_ms DESC, run_key DESC);
CREATE INDEX runs_status ON runs(status, sort_ms DESC, run_key DESC);

-- What the scanner last indexed for a run, so unchanged directories are skipped.
CREATE TABLE sync_state(
  run_id TEXT PRIMARY KEY REFERENCES runs(run_id) ON DELETE CASCADE,
  fingerprint TEXT NOT NULL
);

CREATE TABLE run_facets(
  kind TEXT NOT NULL,
  value TEXT NOT NULL,
  run_key INTEGER NOT NULL REFERENCES runs(run_key) ON DELETE CASCADE,
  PRIMARY KEY(kind, value, run_key)
) WITHOUT ROWID;
CREATE INDEX run_facets_run ON run_facets(run_key);

CREATE TABLE trials(
  trial_key INTEGER PRIMARY KEY,
  trial_id TEXT NOT NULL UNIQUE,
  run_id TEXT NOT NULL REFERENCES runs(run_id) ON DELETE CASCADE,
  task_id TEXT NOT NULL,
  model TEXT NOT NULL,
  harness TEXT NOT NULL,
  mod_name TEXT NOT NULL,
  mod_digest TEXT NOT NULL,
  engine TEXT NOT NULL,
  attempt INTEGER NOT NULL,
  status TEXT NOT NULL,
  finished INTEGER NOT NULL,
  passed INTEGER NOT NULL,
  started_at TEXT,
  ended_at TEXT,
  setup_ms INTEGER NOT NULL,
  agent_ms INTEGER NOT NULL,
  verify_ms INTEGER NOT NULL,
  tokens_in INTEGER NOT NULL,
  tokens_out INTEGER NOT NULL,
  tokens_cache_read INTEGER NOT NULL,
  tokens_reasoning INTEGER NOT NULL,
  cost_nanousd INTEGER NOT NULL,
  cost_usd REAL NOT NULL,
  cost_source TEXT NOT NULL,
  exit_code INTEGER,
  reward REAL,
  grader_kind TEXT,
  steps INTEGER NOT NULL DEFAULT 0,
  error TEXT,
  record TEXT NOT NULL
);
CREATE INDEX trials_cell ON trials(run_id, task_id, model, harness, mod_name, attempt);
CREATE INDEX trials_status ON trials(run_id, status, task_id, model);
CREATE INDEX trials_task ON trials(task_id, model, status, cost_usd);

CREATE TABLE gates(
  trial_id TEXT NOT NULL REFERENCES trials(trial_id) ON DELETE CASCADE,
  run_id TEXT NOT NULL,
  task_id TEXT NOT NULL,
  name TEXT NOT NULL,
  passed INTEGER NOT NULL,
  value REAL,
  threshold REAL,
  unit TEXT,
  message TEXT,
  PRIMARY KEY(trial_id, name)
) WITHOUT ROWID;
CREATE INDEX gates_run ON gates(run_id, passed, name);

CREATE TABLE tasks(
  task_key INTEGER PRIMARY KEY,
  task_id TEXT NOT NULL,
  name TEXT NOT NULL,
  path TEXT NOT NULL UNIQUE,
  description TEXT NOT NULL,
  difficulty TEXT,
  category TEXT,
  tags TEXT NOT NULL,
  instruction TEXT NOT NULL
);
CREATE INDEX tasks_id ON tasks(task_id);

-- tool_name and tool_args describe the first call of a step; `documents` has
-- the text of all of them.
CREATE TABLE steps(
  step_key INTEGER PRIMARY KEY,
  trial_id TEXT NOT NULL REFERENCES trials(trial_id) ON DELETE CASCADE,
  step_index INTEGER NOT NULL,
  step_id INTEGER GENERATED ALWAYS AS (step_index) VIRTUAL,
  run_id TEXT NOT NULL,
  task_id TEXT NOT NULL,
  kind TEXT NOT NULL,
  source TEXT NOT NULL,
  tool_name TEXT,
  timestamp TEXT,
  duration_ms INTEGER,
  prompt_tokens INTEGER,
  completion_tokens INTEGER,
  cached_tokens INTEGER,
  cost_usd REAL,
  tool_args TEXT,
  output TEXT,
  reasoning TEXT,
  error TEXT
);
CREATE UNIQUE INDEX steps_trial ON steps(trial_id, step_index);
CREATE INDEX steps_run ON steps(run_id, kind, tool_name);

-- Everything searchable. `scope` is one token naming the run, so filtering by
-- run is a doclist intersection instead of a scan over other runs' matches.
CREATE TABLE documents(
  doc_id INTEGER PRIMARY KEY,
  trial_id TEXT REFERENCES trials(trial_id) ON DELETE CASCADE,
  task_key INTEGER REFERENCES tasks(task_key) ON DELETE CASCADE,
  run_id TEXT,
  task_id TEXT NOT NULL,
  step_id INTEGER,
  source TEXT NOT NULL,
  chunk INTEGER NOT NULL,
  scope TEXT NOT NULL,
  body TEXT NOT NULL,
  CHECK((trial_id IS NULL) <> (task_key IS NULL))
);
CREATE INDEX documents_trial ON documents(trial_id, source, step_id, chunk);
CREATE INDEX documents_task ON documents(task_key);

CREATE TRIGGER documents_ai AFTER INSERT ON documents BEGIN
  INSERT INTO steps_fts(rowid, scope, body) VALUES(new.doc_id, new.scope, new.body);
END;
CREATE TRIGGER documents_ad AFTER DELETE ON documents BEGIN
  INSERT INTO steps_fts(steps_fts, rowid, scope, body)
    VALUES('delete', old.doc_id, old.scope, old.body);
END;
CREATE TRIGGER documents_au AFTER UPDATE OF doc_id, scope, body ON documents BEGIN
  INSERT INTO steps_fts(steps_fts, rowid, scope, body)
    VALUES('delete', old.doc_id, old.scope, old.body);
  INSERT INTO steps_fts(rowid, scope, body) VALUES(new.doc_id, new.scope, new.body);
END;

CREATE TRIGGER runs_ai AFTER INSERT ON runs BEGIN
  UPDATE counters SET runs = runs + 1;
END;
CREATE TRIGGER runs_ad AFTER DELETE ON runs BEGIN
  UPDATE counters SET runs = runs - 1;
END;
CREATE TRIGGER trials_ai AFTER INSERT ON trials BEGIN
  UPDATE runs SET
    trials = trials + 1, finished = finished + new.finished, passed = passed + new.passed,
    steps = steps + new.steps, tokens_in = tokens_in + new.tokens_in,
    tokens_out = tokens_out + new.tokens_out, cost_nanousd = cost_nanousd + new.cost_nanousd
  WHERE run_id = new.run_id;
  UPDATE counters SET trials = trials + 1, steps = steps + new.steps;
END;
CREATE TRIGGER trials_ad AFTER DELETE ON trials BEGIN
  UPDATE runs SET
    trials = trials - 1, finished = finished - old.finished, passed = passed - old.passed,
    steps = steps - old.steps, tokens_in = tokens_in - old.tokens_in,
    tokens_out = tokens_out - old.tokens_out, cost_nanousd = cost_nanousd - old.cost_nanousd
  WHERE run_id = old.run_id;
  UPDATE counters SET trials = trials - 1, steps = steps - old.steps;
END;
CREATE TRIGGER trials_au AFTER UPDATE ON trials
WHEN (old.finished, old.passed, old.steps, old.tokens_in, old.tokens_out, old.cost_nanousd)
  IS NOT (new.finished, new.passed, new.steps, new.tokens_in, new.tokens_out, new.cost_nanousd)
BEGIN
  UPDATE runs SET
    finished = finished + new.finished - old.finished,
    passed = passed + new.passed - old.passed,
    steps = steps + new.steps - old.steps,
    tokens_in = tokens_in + new.tokens_in - old.tokens_in,
    tokens_out = tokens_out + new.tokens_out - old.tokens_out,
    cost_nanousd = cost_nanousd + new.cost_nanousd - old.cost_nanousd
  WHERE run_id = new.run_id;
  UPDATE counters SET steps = steps + new.steps - old.steps;
END;
";

/// Errors the HTTP layer maps to a status code. Recover them with
/// `error.downcast_ref::<DbError>()`; anything else is internal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbError {
    NotFound {
        kind: &'static str,
        id: String,
    },
    /// Rejected, malformed or over-budget user SQL.
    Sql(String),
}
impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound { kind, id } => write!(f, "{kind} not found: {id}"),
            Self::Sql(message) => write!(f, "SQL error: {message}"),
        }
    }
}
impl std::error::Error for DbError {}

fn not_found(kind: &'static str, id: &str) -> anyhow::Error {
    DbError::NotFound {
        kind,
        id: id.into(),
    }
    .into()
}

/// How long one finished trial took.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timing {
    pub engine: String,
    pub harness: String,
    pub passed: bool,
    pub setup_ms: u64,
    pub agent_ms: u64,
    pub verify_ms: u64,
}

/// A started trial of a running run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedTrial {
    pub trial_id: String,
    pub run_id: String,
    pub task_id: String,
    pub started_at: Option<String>,
}

#[derive(Clone)]
pub struct Db {
    inner: Arc<Inner>,
}
struct Inner {
    path: PathBuf,
    writer: Mutex<Connection>,
    readers: Mutex<Vec<Connection>>,
}

/// A poisoned lock is safe to reuse: transactions roll back while unwinding.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let writer = open_writer(path).with_context(|| format!("open index {}", path.display()))?;
        Ok(Self {
            inner: Arc::new(Inner {
                path: path.to_path_buf(),
                writer: Mutex::new(writer),
                readers: Mutex::new(Vec::new()),
            }),
        })
    }

    fn write<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let mut conn = lock(&self.inner.writer);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// Runs `f` against one consistent snapshot.
    fn read<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let idle = lock(&self.inner.readers).pop();
        let mut conn = match idle {
            Some(conn) => conn,
            None => open_reader(&self.inner.path)?,
        };
        let tx = conn.transaction()?;
        let out = f(&tx);
        tx.finish()?;
        let mut readers = lock(&self.inner.readers);
        if readers.len() < MAX_IDLE_READERS {
            readers.push(conn);
        }
        out
    }

    pub fn upsert_run(&self, run: &RunRecord) -> Result<()> {
        let spec = &run.spec;
        // Specs that cannot be expanded yet still deserve a row.
        let planned = spec.expand(&run.run_id).map_or(0, |trials| trials.len());
        let started_ms = run
            .started_at
            .as_deref()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .map(|at| at.timestamp_millis());
        let mut search_text = format!("{}\n{}", spec.name, run.run_id);
        for value in [&spec.tags, &spec.tasks, &spec.models, &spec.harnesses]
            .into_iter()
            .flatten()
        {
            search_text.push('\n');
            search_text.push_str(value);
        }
        self.write(|tx| {
            let key: i64 = tx
                .prepare_cached(
                    "INSERT INTO runs(run_id, name, status, engine, tags, models, harnesses,
                       started_at, ended_at, sort_ms, git_sha, host, planned, search_text, record)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, coalesce(?10, ?11), ?12, ?13, ?14,
                       ?15, ?16)
                     ON CONFLICT(run_id) DO UPDATE SET
                       name = excluded.name, status = excluded.status, engine = excluded.engine,
                       tags = excluded.tags, models = excluded.models,
                       harnesses = excluded.harnesses, started_at = excluded.started_at,
                       ended_at = excluded.ended_at, sort_ms = coalesce(?10, sort_ms),
                       git_sha = excluded.git_sha, host = excluded.host,
                       planned = excluded.planned, search_text = excluded.search_text,
                       record = excluded.record
                     RETURNING run_key",
                )?
                .query_row(
                    params![
                        run.run_id,
                        spec.name,
                        run.status.as_str(),
                        spec.engine,
                        serde_json::to_string(&spec.tags)?,
                        serde_json::to_string(&spec.models)?,
                        serde_json::to_string(&spec.harnesses)?,
                        run.started_at,
                        run.ended_at,
                        started_ms,
                        chrono::Utc::now().timestamp_millis(),
                        run.git_sha,
                        run.host,
                        sql_len(planned),
                        search_text.to_lowercase(),
                        serde_json::to_string(run)?,
                    ],
                    |row| row.get(0),
                )?;
            tx.prepare_cached("DELETE FROM run_facets WHERE run_key = ?1")?
                .execute([key])?;
            let mut insert = tx.prepare_cached(
                "INSERT OR IGNORE INTO run_facets(kind, value, run_key) VALUES(?1, ?2, ?3)",
            )?;
            for (kind, values) in [
                ("tag", &spec.tags),
                ("model", &spec.models),
                ("harness", &spec.harnesses),
            ] {
                for value in values {
                    insert.execute(params![kind, value, key])?;
                }
            }
            Ok(())
        })
        .with_context(|| format!("index run {}", run.run_id))
    }

    /// The fingerprint last given to [`Db::mark_indexed`], if any.
    pub fn fingerprint(&self, run_id: &str) -> Result<Option<String>> {
        self.read(|tx| {
            Ok(tx
                .prepare_cached("SELECT fingerprint FROM sync_state WHERE run_id = ?1")?
                .query_row([run_id], |row| row.get(0))
                .optional()?)
        })
    }

    /// Call once everything under the run is indexed, so that a crash midway
    /// leaves the old fingerprint and the run is scanned again.
    pub fn mark_indexed(&self, run_id: &str, fingerprint: &str) -> Result<()> {
        self.write(|tx| {
            run_key(tx, run_id)?.ok_or_else(|| not_found("run", run_id))?;
            tx.prepare_cached(
                "INSERT INTO sync_state(run_id, fingerprint) VALUES(?1, ?2)
                 ON CONFLICT(run_id) DO UPDATE SET fingerprint = excluded.fingerprint",
            )?
            .execute([run_id, fingerprint])?;
            Ok(())
        })
    }

    /// The run must already be indexed.
    pub fn upsert_trial(&self, trial: &TrialRecord) -> Result<()> {
        let reward = trial.reward.as_ref();
        // JSON has no NaN, so a non-finite number would make the record unreadable.
        ensure!(
            trial.cost_usd.is_finite()
                && reward
                    .is_none_or(|r| r.reward.is_finite()
                        && r.metrics.values().all(|value| value.is_finite())),
            "trial {} has a non-finite cost, reward or metric",
            trial.trial_id
        );
        self.write(|tx| {
            run_key(tx, &trial.run_id)?.ok_or_else(|| not_found("run", &trial.run_id))?;
            let changed = tx
                .prepare_cached(
                    "INSERT INTO trials(trial_id, run_id, task_id, model, harness, mod_name,
                       mod_digest, engine, attempt, status, finished, passed, started_at, ended_at,
                       setup_ms, agent_ms, verify_ms, tokens_in, tokens_out, tokens_cache_read,
                       tokens_reasoning, cost_nanousd, cost_usd, cost_source, exit_code, reward,
                       grader_kind, error, record)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                       ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29)
                     ON CONFLICT(trial_id) DO UPDATE SET
                       task_id = excluded.task_id, model = excluded.model,
                       harness = excluded.harness, mod_name = excluded.mod_name,
                       mod_digest = excluded.mod_digest, engine = excluded.engine,
                       attempt = excluded.attempt, status = excluded.status,
                       finished = excluded.finished, passed = excluded.passed,
                       started_at = excluded.started_at, ended_at = excluded.ended_at,
                       setup_ms = excluded.setup_ms, agent_ms = excluded.agent_ms,
                       verify_ms = excluded.verify_ms, tokens_in = excluded.tokens_in,
                       tokens_out = excluded.tokens_out,
                       tokens_cache_read = excluded.tokens_cache_read,
                       tokens_reasoning = excluded.tokens_reasoning,
                       cost_nanousd = excluded.cost_nanousd, cost_usd = excluded.cost_usd,
                       cost_source = excluded.cost_source, exit_code = excluded.exit_code,
                       reward = excluded.reward, grader_kind = excluded.grader_kind,
                       error = excluded.error, record = excluded.record
                     WHERE run_id = excluded.run_id",
                )?
                .execute(params![
                    trial.trial_id,
                    trial.run_id,
                    trial.task_id,
                    trial.model,
                    trial.harness,
                    trial.mod_name,
                    trial.mod_digest,
                    trial.engine_kind,
                    trial.attempt,
                    trial.status.as_str(),
                    trial.status.is_terminal(),
                    trial.status == TrialStatus::Passed,
                    trial.started_at,
                    trial.ended_at,
                    trial.setup_ms,
                    trial.agent_ms,
                    trial.verify_ms,
                    trial.tokens_in,
                    trial.tokens_out,
                    trial.tokens_cache_read,
                    trial.tokens_reasoning,
                    (trial.cost_usd * 1e9).round() as i64,
                    trial.cost_usd,
                    trial.cost_source,
                    trial.exit_code,
                    reward.map(|r| r.reward),
                    reward.map(|r| &r.grader_kind),
                    trial.error,
                    serde_json::to_string(trial)?,
                ])?;
            ensure!(changed == 1, "trial already belongs to another run");
            tx.prepare_cached("DELETE FROM gates WHERE trial_id = ?1")?
                .execute([&trial.trial_id])?;
            let mut insert = tx.prepare_cached(
                "INSERT INTO gates(trial_id, run_id, task_id, name, passed, value, threshold,
                   unit, message)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            for (name, gate) in reward.iter().flat_map(|r| &r.gates) {
                insert.execute(params![
                    trial.trial_id,
                    trial.run_id,
                    trial.task_id,
                    name,
                    gate.passed,
                    gate.value,
                    gate.threshold,
                    gate.unit,
                    gate.message,
                ])?;
            }
            Ok(())
        })
        .with_context(|| format!("index trial {}", trial.trial_id))
    }

    /// Replaces every indexed step of the trial, which must already be indexed.
    /// Meant for finished trajectories, not for each streamed step.
    pub fn index_steps(&self, trial: &TrialRecord, steps: &[AtifStep]) -> Result<()> {
        self.write(|tx| {
            let docs = TrialDocs::new(tx, trial)?;
            docs.clear(SOURCE_TRAJECTORY)?;
            tx.prepare_cached("DELETE FROM steps WHERE trial_id = ?1")?
                .execute([&trial.trial_id])?;
            let mut insert = tx.prepare_cached(
                "INSERT INTO steps(trial_id, step_index, run_id, task_id, kind, source, tool_name,
                   timestamp, duration_ms, prompt_tokens, completion_tokens, cached_tokens,
                   cost_usd, tool_args, output, reasoning, error)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                   ?17)",
            )?;
            for step in steps {
                let metrics = step.metrics.as_ref();
                let args = step.tool_args().map(Value::to_string);
                let output = step_output(step);
                let error = (step.kind() == StepKind::Error).then_some(output.as_str());
                insert
                    .execute(params![
                        trial.trial_id,
                        step.step_id,
                        trial.run_id,
                        trial.task_id,
                        kind_str(step.kind()),
                        source_str(step.source),
                        step.tool_name(),
                        step.timestamp,
                        step.extra.as_ref().and_then(|extra| extra.duration_ms),
                        metrics.and_then(|m| m.prompt_tokens),
                        metrics.and_then(|m| m.completion_tokens),
                        metrics.and_then(|m| m.cached_tokens),
                        metrics.and_then(|m| m.cost_usd),
                        args.as_deref().map(clip),
                        Some(clip(&output)).filter(|text| !text.is_empty()),
                        step.reasoning_content.as_deref().map(clip),
                        error.map(clip),
                    ])
                    .with_context(|| format!("step {}", step.step_id))?;
                docs.insert(SOURCE_TRAJECTORY, Some(step.step_id), &step_text(step))?;
            }
            tx.prepare_cached("UPDATE trials SET steps = ?2 WHERE trial_id = ?1")?
                .execute(params![trial.trial_id, sql_len(steps.len())])?;
            Ok(())
        })
        .with_context(|| format!("index steps of trial {}", trial.trial_id))
    }

    /// Replaces the trial's text for `source`, such as `agent_log` or `diff`.
    pub fn index_text(&self, trial: &TrialRecord, source: &str, text: &str) -> Result<()> {
        ensure!(
            !matches!(source, "" | SOURCE_TRAJECTORY | SOURCE_INSTRUCTION),
            "reserved search source {source:?}"
        );
        self.write(|tx| {
            let docs = TrialDocs::new(tx, trial)?;
            docs.clear(source)?;
            docs.insert(source, None, text)
        })
        .with_context(|| format!("index {source} of trial {}", trial.trial_id))
    }

    /// Tasks are keyed by path since directory names may repeat across suites.
    /// The config is not stored: its environment tables may hold credentials.
    pub fn index_task(&self, task: &TaskSpec) -> Result<()> {
        let path = task.path.to_string_lossy();
        let tags = serde_json::to_string(&task.tags)?;
        self.write(|tx| {
            // Discovery reindexes everything, so unchanged tasks must be cheap.
            let changed = tx
                .prepare_cached(
                    "INSERT INTO tasks(task_id, name, path, description, difficulty, category, tags,
                       instruction)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(path) DO UPDATE SET
                       task_id = excluded.task_id, name = excluded.name,
                       description = excluded.description, difficulty = excluded.difficulty,
                       category = excluded.category, tags = excluded.tags,
                       instruction = excluded.instruction
                     WHERE (task_id, name, description, difficulty, category, tags, instruction)
                       IS NOT (excluded.task_id, excluded.name, excluded.description,
                         excluded.difficulty, excluded.category, excluded.tags,
                         excluded.instruction)
                     RETURNING task_key",
                )?
                .query_row(
                    params![
                        task.id,
                        task.name,
                        path,
                        task.description,
                        task.difficulty,
                        task.category,
                        tags,
                        task.instruction,
                    ],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?;
            let Some(key) = changed else {
                return Ok(());
            };
            tx.prepare_cached("DELETE FROM documents WHERE task_key = ?1")?
                .execute([key])?;
            let text = format!(
                "{}\n{}\n{}\n{}",
                task.name,
                task.description,
                task.tags.join(" "),
                task.instruction
            );
            let mut insert = tx.prepare_cached(
                "INSERT INTO documents(task_key, task_id, source, chunk, scope, body)
                 VALUES(?1, ?2, ?3, ?4, 'task', ?5)",
            )?;
            for (i, body) in chunks(&text).enumerate() {
                insert.execute(params![key, task.id, SOURCE_INSTRUCTION, sql_len(i), body])?;
            }
            Ok(())
        })
        .with_context(|| format!("index task {path}"))
    }

    /// Newest first; 100 runs unless `limit` says otherwise.
    pub fn runs(&self, query: &RunsQuery) -> Result<Vec<RunSummary>> {
        use std::fmt::Write as _;
        let mut sql = format!("SELECT {SUMMARY} FROM runs r WHERE 1");
        let mut args: Vec<String> = Vec::new();
        if let Some(status) = query.status {
            args.push(status.as_str().into());
            sql.push_str(" AND r.status = ?1");
        }
        for (kind, value) in [
            ("tag", &query.tag),
            ("model", &query.model),
            ("harness", &query.harness),
        ] {
            if let Some(value) = value.as_ref().filter(|value| !value.is_empty()) {
                args.push(value.clone());
                write!(
                    sql,
                    " AND EXISTS(SELECT 1 FROM run_facets f
                       WHERE f.kind = '{kind}' AND f.value = ?{} AND f.run_key = r.run_key)",
                    args.len()
                )?;
            }
        }
        if let Some(q) = query.q.as_deref().map(str::trim).filter(|q| !q.is_empty()) {
            args.push(q.to_lowercase());
            write!(sql, " AND instr(r.search_text, ?{}) > 0", args.len())?;
        }
        write!(
            sql,
            " ORDER BY r.sort_ms DESC, r.run_key DESC LIMIT {}",
            sql_len(query.limit.unwrap_or(DEFAULT_RUNS))
        )?;
        self.read(|tx| {
            tx.prepare_cached(&sql)?
                .query_and_then(rusqlite::params_from_iter(&args), summary_row)?
                .collect()
        })
    }

    pub fn summary(&self, run_id: &str) -> Result<RunSummary> {
        self.read(|tx| {
            tx.prepare_cached(&format!("SELECT {SUMMARY} FROM runs r WHERE r.run_id = ?1"))?
                .query_and_then([run_id], summary_row)?
                .next()
                .unwrap_or_else(|| Err(not_found("run", run_id)))
        })
    }

    pub fn run(&self, run_id: &str) -> Result<RunRecord> {
        self.read(|tx| {
            let json: String = tx
                .prepare_cached("SELECT record FROM runs WHERE run_id = ?1")?
                .query_row([run_id], |row| row.get(0))
                .optional()?
                .ok_or_else(|| not_found("run", run_id))?;
            Ok(serde_json::from_str(&json)?)
        })
    }

    /// Ordered by task, model, harness, mod and attempt.
    pub fn trials(&self, run_id: &str, query: &TrialsQuery) -> Result<Vec<TrialRecord>> {
        self.read(|tx| {
            run_key(tx, run_id)?.ok_or_else(|| not_found("run", run_id))?;
            tx.prepare_cached(
                "SELECT record FROM trials
                 WHERE run_id = ?1 AND (?2 IS NULL OR task_id = ?2)
                   AND (?3 IS NULL OR model = ?3) AND (?4 IS NULL OR status = ?4)
                 ORDER BY task_id, model, harness, mod_name, attempt",
            )?
            .query_and_then(
                params![
                    run_id,
                    query.task,
                    query.model,
                    query.status.map(TrialStatus::as_str)
                ],
                |row| Ok(serde_json::from_str(row.get_ref(0)?.as_str()?)?),
            )?
            .collect()
        })
    }

    pub fn trial(&self, trial_id: &str) -> Result<TrialRecord> {
        self.read(|tx| {
            let json: String = tx
                .prepare_cached("SELECT record FROM trials WHERE trial_id = ?1")?
                .query_row([trial_id], |row| row.get(0))
                .optional()?
                .ok_or_else(|| not_found("trial", trial_id))?;
            Ok(serde_json::from_str(&json)?)
        })
    }

    /// Distinct models, most recently used first. Rates are per finished trial.
    pub(crate) fn catalog_history(&self) -> Result<(Vec<tb_core::CatalogModel>, Vec<String>)> {
        self.read(|tx| {
            let mut query = tx.prepare_cached(
                "SELECT model, count(DISTINCT run_id),
                        avg(passed) FILTER (WHERE finished),
                        avg(cost_usd) FILTER (WHERE finished)
                 FROM trials WHERE model <> '' GROUP BY model
                 ORDER BY max(started_at) DESC, max(trial_key) DESC",
            )?;
            let models = query
                .query_map([], |row| {
                    Ok(tb_core::CatalogModel {
                        id: row.get(0)?,
                        runs: row.get(1)?,
                        pass_rate: row.get(2)?,
                        avg_cost_usd: row.get(3)?,
                        source: "history".into(),
                        ..Default::default()
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
            let mut query =
                tx.prepare_cached("SELECT DISTINCT mod_name FROM trials WHERE mod_name <> ''")?;
            let mods = query
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok((models, mods))
        })
    }

    /// Finished trials among the `limit` most recently added ones.
    pub fn recent_timings(&self, limit: usize) -> Result<Vec<Timing>> {
        self.read(|tx| {
            // The inner limit bounds the scan, however few trials have finished.
            let mut query = tx.prepare_cached(
                "SELECT engine, harness, passed, setup_ms, agent_ms, verify_ms
                 FROM (SELECT * FROM trials ORDER BY trial_key DESC LIMIT ?1) WHERE finished",
            )?;
            let rows = query.query_map([sql_len(limit)], |row| {
                Ok(Timing {
                    engine: row.get(0)?,
                    harness: row.get(1)?,
                    passed: row.get(2)?,
                    setup_ms: row.get(3)?,
                    agent_ms: row.get(4)?,
                    verify_ms: row.get(5)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Trials on `engine` that were started and have no result yet, oldest first.
    pub fn trials_in_flight(&self, engine: &str) -> Result<Vec<StartedTrial>> {
        self.read(|tx| {
            let mut query = tx.prepare_cached(
                "SELECT t.trial_id, t.run_id, t.task_id, t.started_at
                 FROM runs r JOIN trials t ON t.run_id = r.run_id
                 WHERE r.status = 'running' AND r.engine = ?1
                   AND NOT t.finished AND t.status <> 'queued'
                 ORDER BY t.started_at, t.trial_id",
            )?;
            let rows = query.query_map([engine], |row| {
                Ok(StartedTrial {
                    trial_id: row.get(0)?,
                    run_id: row.get(1)?,
                    task_id: row.get(2)?,
                    started_at: row.get(3)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// `bytes` covers the database and its write-ahead log.
    pub fn stats(&self) -> Result<DbStats> {
        let mut wal = self.inner.path.clone().into_os_string();
        wal.push("-wal");
        let size = |path: &Path| std::fs::metadata(path).map_or(0, |meta| meta.len());
        let bytes = size(&self.inner.path) + size(Path::new(&wal));
        self.read(|tx| {
            Ok(tx
                .prepare_cached("SELECT runs, trials, steps FROM counters")?
                .query_row([], |row| {
                    Ok(DbStats {
                        runs: row.get(0)?,
                        trials: row.get(1)?,
                        steps: row.get(2)?,
                        bytes,
                    })
                })?)
        })
    }

    /// All words must match. `"quoted text"` is a phrase and `word*` a prefix.
    /// If nothing matches, the last word is retried as a prefix, so results
    /// appear while typing.
    ///
    /// Hits are ordered by `rank`, lower being better, then newest first. Only
    /// the newest matches are ranked, see [`RANK_WINDOW`] and [`COMMON_PHRASE`].
    pub fn search(&self, query: &SearchQuery) -> Result<Vec<SearchHit>> {
        let limit = query.limit.unwrap_or(DEFAULT_HITS).min(MAX_HITS);
        let mut terms = Term::parse(&query.q);
        if terms.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        self.read(|tx| {
            let scope = match &query.run_id {
                None => String::new(),
                Some(run_id) => match run_key(tx, run_id)? {
                    Some(key) => format!("scope : \"r{key}\" AND "),
                    None => return Ok(Vec::new()),
                },
            };
            let mut expr = format!("{scope}{}", match_body(&terms));
            let mut docs = newest_matches(tx, &expr)?;
            if docs.is_empty()
                && let Some(last) = terms.last_mut()
                && last.can_extend()
            {
                last.prefix = true;
                expr = format!("{scope}{}", match_body(&terms));
                docs = newest_matches(tx, &expr)?;
            }
            let ranked = rank(tx, &terms, docs)?;

            let mut place =
                tx.prepare_cached("SELECT trial_id, step_id FROM documents WHERE doc_id = ?1")?;
            // A long step has several chunks but should be one hit.
            let mut seen = HashSet::new();
            let mut best = Vec::with_capacity(limit.min(ranked.len()));
            for (doc, rank) in ranked {
                let (trial, step): (Option<String>, Option<u64>) =
                    place.query_row([doc], |row| Ok((row.get(0)?, row.get(1)?)))?;
                if step.is_some() && !seen.insert((trial, step)) {
                    continue;
                }
                best.push((doc, rank));
                if best.len() == limit {
                    break;
                }
            }
            let docs = || best.iter().map(|(doc, _)| *doc);
            let (Some(oldest), Some(newest)) = (docs().min(), docs().max()) else {
                return Ok(Vec::new());
            };
            // One pass over at most RANK_WINDOW matches. Asking for one row at a time
            // would set up the whole match again for each. The `+` keeps `IN` out of FTS5.
            let mut found: HashMap<i64, SearchHit> = tx
                .prepare_cached(
                    "SELECT d.doc_id, d.run_id, d.trial_id, d.task_id, d.step_id, d.source,
                       snippet(steps_fts, 1, '', '', '…', 24)
                     FROM steps_fts CROSS JOIN documents d ON d.doc_id = steps_fts.rowid
                     WHERE steps_fts MATCH ?1 AND steps_fts.rowid BETWEEN ?2 AND ?3
                       AND +steps_fts.rowid IN (SELECT value FROM json_each(?4))",
                )?
                .query_map(
                    params![
                        expr,
                        oldest,
                        newest,
                        serde_json::to_string(&docs().collect::<Vec<_>>())?
                    ],
                    |row| {
                        Ok((
                            row.get(0)?,
                            SearchHit {
                                run_id: row.get(1)?,
                                trial_id: row.get(2)?,
                                task_id: row.get(3)?,
                                step_id: row.get(4)?,
                                source: row.get(5)?,
                                snippet: row.get(6)?,
                                rank: 0.0,
                            },
                        ))
                    },
                )?
                .collect::<rusqlite::Result<_>>()?;
            best.into_iter()
                .map(|(doc, rank)| {
                    let hit = found.remove(&doc).context("search hit disappeared")?;
                    Ok(SearchHit { rank, ..hit })
                })
                .collect()
        })
    }

    pub fn execute_readonly_sql(&self, sql: &str) -> Result<SqlResponse> {
        self.sql(&SqlRequest {
            sql: sql.into(),
            limit: None,
        })
    }

    /// Runs one untrusted read-only statement. See [`authorize`] for what it may
    /// touch and [`SqlBudget`] for how much it may use.
    pub fn sql(&self, request: &SqlRequest) -> Result<SqlResponse> {
        self.sql_within(request, SqlBudget::default())
    }

    fn sql_within(&self, request: &SqlRequest, budget: SqlBudget) -> Result<SqlResponse> {
        let conn = open_sandbox(&self.inner.path, budget)?;
        let limit = request.limit.unwrap_or(budget.default_rows);
        run_sql(&conn, &request.sql, limit.min(budget.max_rows), budget).map_err(|error| {
            let message = match error {
                SqliteError::SqliteFailure(e, _)
                    if e.code == rusqlite::ErrorCode::OperationInterrupted =>
                {
                    format!("query exceeded {:?}", budget.time)
                }
                SqliteError::SqliteFailure(_, Some(message)) => message,
                SqliteError::SqlInputError { msg, .. } => msg,
                other => other.to_string(),
            };
            DbError::Sql(message).into()
        })
    }
}

fn open_writer(path: &Path) -> Result<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Logs and prompts are private. SQLite gives the WAL the same mode.
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
    ensure!(
        mode == "wal",
        "filesystem does not support WAL (got {mode})"
    );
    conn.execute_batch(
        "PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON; PRAGMA cache_size = -65536;
         PRAGMA temp_store = MEMORY; PRAGMA mmap_size = 268435456;
         PRAGMA journal_size_limit = 67108864;",
    )?;
    conn.set_prepared_statement_cache_capacity(64);
    // Another process may be creating the schema at the same time.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version == 0 {
        tx.execute_batch(SEARCH_INDEX)?;
        tx.execute_batch(SCHEMA)?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    } else if version == 1 {
        // Only the search index changed, and `documents` has its text.
        tx.execute_batch("DROP TABLE steps_fts;")?;
        tx.execute_batch(SEARCH_INDEX)?;
        tx.execute_batch("INSERT INTO steps_fts(steps_fts) VALUES('rebuild');")?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    } else {
        ensure!(
            version == SCHEMA_VERSION,
            "index has schema {version}, expected {SCHEMA_VERSION}; \
             delete it to rebuild from the run directory"
        );
    }
    tx.commit()?;
    Ok(conn)
}

fn open_reader(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.execute_batch(
        "PRAGMA query_only = ON; PRAGMA cache_size = -65536; PRAGMA temp_store = MEMORY;
         PRAGMA mmap_size = 268435456;",
    )?;
    conn.set_prepared_statement_cache_capacity(64);
    Ok(conn)
}

fn sql_len(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn run_key(tx: &Transaction<'_>, run_id: &str) -> Result<Option<i64>> {
    Ok(tx
        .prepare_cached("SELECT run_key FROM runs WHERE run_id = ?1")?
        .query_row([run_id], |row| row.get(0))
        .optional()?)
}

const SUMMARY: &str = "r.run_id, r.name, r.status, r.tags, r.started_at, r.ended_at, \
     max(r.planned, r.trials), r.finished, r.passed, r.cost_usd";

fn summary_row(row: &Row<'_>) -> Result<RunSummary> {
    Ok(RunSummary {
        run_id: row.get(0)?,
        name: row.get(1)?,
        status: row.get_ref(2)?.as_str()?.parse()?,
        tags: serde_json::from_str(row.get_ref(3)?.as_str()?)?,
        started_at: row.get(4)?,
        ended_at: row.get(5)?,
        total: row.get(6)?,
        finished: row.get(7)?,
        passed: row.get(8)?,
        cost_usd: row.get(9)?,
    })
}

struct TrialDocs<'a> {
    tx: &'a Transaction<'a>,
    trial: &'a TrialRecord,
    scope: String,
}
impl<'a> TrialDocs<'a> {
    fn new(tx: &'a Transaction<'a>, trial: &'a TrialRecord) -> Result<Self> {
        let key: i64 = tx
            .prepare_cached(
                "SELECT r.run_key FROM trials t JOIN runs r USING(run_id)
                 WHERE t.trial_id = ?1 AND t.run_id = ?2",
            )?
            .query_row([&trial.trial_id, &trial.run_id], |row| row.get(0))
            .optional()?
            .ok_or_else(|| not_found("trial", &trial.trial_id))?;
        Ok(Self {
            tx,
            trial,
            scope: format!("r{key}"),
        })
    }
    fn clear(&self, source: &str) -> Result<()> {
        self.tx
            .prepare_cached("DELETE FROM documents WHERE trial_id = ?1 AND source = ?2")?
            .execute([self.trial.trial_id.as_str(), source])?;
        Ok(())
    }
    fn insert(&self, source: &str, step_id: Option<u64>, text: &str) -> Result<()> {
        let mut insert = self.tx.prepare_cached(
            "INSERT INTO documents(trial_id, run_id, task_id, step_id, source, chunk, scope, body)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        for (i, body) in chunks(text).enumerate() {
            insert.execute(params![
                self.trial.trial_id,
                self.trial.run_id,
                self.trial.task_id,
                step_id,
                source,
                sql_len(i),
                self.scope,
                body,
            ])?;
        }
        Ok(())
    }
}

/// Splits into pieces of at most [`CHUNK_BYTES`], at a line or word break when
/// one is near. Concatenated they give the text back, unless it was so long
/// that its middle was skipped.
fn chunks(text: &str) -> impl Iterator<Item = &str> {
    let (mut head, mut tail) = (text, "");
    if text.len() > MAX_INDEXED_BYTES {
        head = &text[..text.floor_char_boundary(MAX_INDEXED_BYTES / 2)];
        tail = &text[text.ceil_char_boundary(text.len() - MAX_INDEXED_BYTES / 2)..];
    }
    std::iter::from_fn(move || {
        if head.is_empty() {
            head = std::mem::take(&mut tail);
        }
        if head.is_empty() {
            return None;
        }
        let mut end = head.len();
        if end > CHUNK_BYTES {
            end = head.floor_char_boundary(CHUNK_BYTES);
            let near = head.floor_char_boundary(CHUNK_BYTES / 2);
            let window = &head[near..end];
            if let Some(at) = window.rfind('\n').or_else(|| window.rfind([' ', '\t'])) {
                end = near + at + 1;
            }
        }
        let (chunk, rest) = head.split_at(end);
        head = rest;
        Some(chunk)
    })
}

/// Strings are indexed raw rather than as JSON, whose escapes would glue an `n`
/// onto the first word of every line.
fn step_text(step: &AtifStep) -> String {
    let mut out = String::new();
    push_text(&mut out, &step.message);
    if let Some(context) = step.fields.get("model_context") {
        for key in ["argv", "mod_digest"] {
            if let Some(value) = context.get(key) {
                push_text(&mut out, value);
            }
        }
    }
    if let Some(reasoning) = &step.reasoning_content {
        push_line(&mut out, reasoning);
    }
    for call in &step.tool_calls {
        push_line(&mut out, &call.function_name);
        push_text(&mut out, &call.arguments);
    }
    for result in step.observation.iter().flat_map(|o| &o.results) {
        push_text(&mut out, &result.content);
    }
    out
}

/// The message followed by any tool results.
fn step_output(step: &AtifStep) -> String {
    let mut out = String::new();
    push_text(&mut out, &step.message);
    for result in step.observation.iter().flat_map(|o| &o.results) {
        push_text(&mut out, &result.content);
    }
    out
}

fn clip(text: &str) -> &str {
    &text[..text.floor_char_boundary(MAX_COLUMN_BYTES)]
}

fn push_line(out: &mut String, text: &str) {
    if !text.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(text);
    }
}

fn push_text(out: &mut String, value: &Value) {
    match value {
        Value::Null => {}
        Value::Bool(_) | Value::Number(_) => push_line(out, &value.to_string()),
        // Inline media.
        Value::String(text) if text.starts_with("data:") && text.contains(";base64,") => {}
        Value::String(text) => push_line(out, text),
        Value::Array(items) => items.iter().for_each(|item| push_text(out, item)),
        Value::Object(fields) => match fields.get("type").and_then(Value::as_str) {
            Some("text") if fields.contains_key("text") => push_text(out, &fields["text"]),
            Some("image" | "image_url" | "audio" | "input_image" | "input_audio") => {}
            _ => {
                for (key, value) in fields {
                    push_line(out, key);
                    push_text(out, value);
                }
            }
        },
    }
}

const fn kind_str(kind: StepKind) -> &'static str {
    match kind {
        StepKind::Thinking => "thinking",
        StepKind::ToolCall => "tool_call",
        StepKind::ToolResult => "tool_result",
        StepKind::Assistant => "assistant",
        StepKind::System => "system",
        StepKind::User => "user",
        StepKind::Error => "error",
    }
}

const fn source_str(source: StepSource) -> &'static str {
    match source {
        StepSource::System => "system",
        StepSource::User => "user",
        StepSource::Agent => "agent",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Term {
    text: String,
    quoted: bool,
    prefix: bool,
}
impl Term {
    fn parse(q: &str) -> Vec<Self> {
        let q: String = q
            .chars()
            .take(MAX_QUERY_CHARS)
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let mut terms = Vec::new();
        for (i, part) in q.split('"').enumerate() {
            if i % 2 == 1 {
                terms.push(Self {
                    text: part.into(),
                    quoted: true,
                    prefix: false,
                });
                continue;
            }
            for word in part.split_whitespace() {
                let mut term = Self {
                    text: word.trim_end_matches('*').into(),
                    quoted: false,
                    prefix: false,
                };
                term.prefix = word.ends_with('*') && term.can_extend();
                terms.push(term);
            }
        }
        // FTS5 has no tokens for pure punctuation.
        terms.retain(|term| term.text.contains(char::is_alphanumeric));
        terms.truncate(MAX_TERMS);
        terms
    }
    /// Shorter prefixes match too much of the vocabulary to be fast or useful.
    fn can_extend(&self) -> bool {
        !self.quoted
            && self
                .text
                .chars()
                .rev()
                .take_while(|c| c.is_alphanumeric())
                .count()
                >= 3
    }
    /// `text` has no quotes left, so it cannot escape the FTS5 string.
    fn expr(&self) -> String {
        format!("\"{}\"{}", self.text, if self.prefix { " *" } else { "" })
    }
}

fn match_body<'a>(terms: impl IntoIterator<Item = &'a Term>) -> String {
    let terms: Vec<_> = terms.into_iter().map(Term::expr).collect();
    format!("body : ({})", terms.join(" AND "))
}

fn newest_matches(tx: &Transaction<'_>, expr: &str) -> Result<Vec<i64>> {
    Ok(tx
        .prepare_cached(
            "SELECT rowid FROM steps_fts WHERE steps_fts MATCH ?1 ORDER BY rowid DESC LIMIT ?2",
        )?
        .query_map(params![expr, sql_len(RANK_WINDOW)], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// `docs` must be newest first, which is kept among equal ranks.
fn rank(tx: &Transaction<'_>, terms: &[Term], docs: Vec<i64>) -> Result<Vec<(i64, f64)>> {
    let (Some(&newest), Some(&oldest)) = (docs.first(), docs.last()) else {
        return Ok(Vec::new());
    };
    let mut probe =
        tx.prepare_cached("SELECT 1 FROM steps_fts WHERE steps_fts MATCH ?1 LIMIT 1 OFFSET ?2")?;
    let mut telling = Vec::new();
    for term in terms {
        if !probe.exists(params![match_body([term]), sql_len(COMMON_PHRASE)])? {
            telling.push(term);
        }
    }
    let mut ranks: HashMap<i64, f64> = HashMap::new();
    if !telling.is_empty() {
        ranks = tx
            .prepare_cached(
                "SELECT rowid, bm25(steps_fts, 0.0, 1.0) FROM steps_fts
                 WHERE steps_fts MATCH ?1 AND rowid BETWEEN ?2 AND ?3",
            )?
            .query_map(params![match_body(telling), oldest, newest], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
    }
    let mut ranked: Vec<_> = docs
        .into_iter()
        .map(|doc| (doc, ranks.get(&doc).copied().unwrap_or(0.0)))
        .collect();
    ranked.sort_by(|a, b| a.1.total_cmp(&b.1));
    Ok(ranked)
}

#[derive(Debug, Clone, Copy)]
struct SqlBudget {
    time: Duration,
    default_rows: usize,
    max_rows: usize,
    /// Approximate size of all returned values.
    bytes: usize,
}
impl Default for SqlBudget {
    fn default() -> Self {
        Self {
            time: Duration::from_secs(2),
            default_rows: 1_000,
            max_rows: 10_000,
            bytes: 8 << 20,
        }
    }
}

/// Allows reading the documented tables and nothing else. Queries go through
/// this while being compiled, so a denied one never starts.
fn authorize(ctx: AuthContext<'_>) -> Authorization {
    let allowed = match ctx.action {
        AuthAction::Select | AuthAction::Recursive => true,
        AuthAction::Read {
            table_name,
            column_name,
        } => {
            matches!(
                table_name,
                "runs"
                    | "trials"
                    | "steps"
                    | "gates"
                    | "tasks"
                    | "documents"
                    | "json_each"
                    | "json_tree"
                    | "sqlite_master"
                    | "sqlite_schema"
            )
            // Sources read without naming a column, as in `count(*)`, arrive
            // with an empty one. That includes CTEs, whose names are arbitrary,
            // and exposes at most a row count.
                || column_name.is_empty()
        }
        AuthAction::Pragma { pragma_name, .. } => {
            matches!(pragma_name, "table_info" | "table_xinfo")
        }
        AuthAction::Function { function_name } => !matches!(
            function_name.to_ascii_lowercase().as_str(),
            "load_extension" | "fts3_tokenizer"
        ),
        _ => false,
    };
    if allowed {
        Authorization::Allow
    } else {
        Authorization::Deny
    }
}

/// A read-only connection hardened for untrusted SQL. It is never pooled.
fn open_sandbox(path: &Path, budget: SqlBudget) -> Result<Connection> {
    let conn = open_reader(path)?;
    // Let a huge untrusted sort spill to disk rather than fill memory.
    conn.execute_batch("PRAGMA temp_store = FILE; PRAGMA cache_size = -16384;")?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
    for (limit, value) in [
        (Limit::SQLITE_LIMIT_LENGTH, 8 << 20),
        (Limit::SQLITE_LIMIT_SQL_LENGTH, 64 << 10),
        (Limit::SQLITE_LIMIT_COLUMN, 256),
        (Limit::SQLITE_LIMIT_EXPR_DEPTH, 200),
        (Limit::SQLITE_LIMIT_COMPOUND_SELECT, 50),
        (Limit::SQLITE_LIMIT_VDBE_OP, 100_000),
        (Limit::SQLITE_LIMIT_LIKE_PATTERN_LENGTH, 256),
        (Limit::SQLITE_LIMIT_ATTACHED, 0),
        (Limit::SQLITE_LIMIT_WORKER_THREADS, 0),
    ] {
        conn.set_limit(limit, value)?;
    }
    let deadline = Instant::now() + budget.time;
    conn.progress_handler(1_000, Some(move || Instant::now() >= deadline));
    conn.authorizer(Some(authorize));
    Ok(conn)
}

fn run_sql(
    conn: &Connection,
    sql: &str,
    limit: usize,
    budget: SqlBudget,
) -> rusqlite::Result<SqlResponse> {
    let mut stmt = conn.prepare(sql)?;
    // Independent of the authorizer and of the read-only connection.
    if !stmt.readonly() || stmt.column_count() == 0 {
        return Err(SqliteError::InvalidQuery);
    }
    let columns: Vec<String> = stmt.column_names().into_iter().map(Into::into).collect();
    let width = columns.len();
    let mut response = SqlResponse {
        columns,
        ..Default::default()
    };
    let mut bytes = 0;
    // `raw_query` leaves any `?` parameters NULL.
    let mut rows = stmt.raw_query();
    while let Some(row) = rows.next()? {
        if response.rows.len() == limit {
            response.truncated = true;
            break;
        }
        let mut values = Vec::with_capacity(width);
        for i in 0..width {
            let value = json_value(row.get_ref(i)?);
            bytes += 16 + value.as_str().map_or(0, str::len);
            values.push(value);
        }
        if bytes > budget.bytes {
            response.truncated = true;
            break;
        }
        response.rows.push(values);
    }
    Ok(response)
}

/// JSON has no blobs or infinities: they become hex and text.
fn json_value(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(n) => n.into(),
        ValueRef::Real(x) => serde_json::Number::from_f64(x)
            .map_or_else(|| Value::String(x.to_string()), Value::Number),
        ValueRef::Text(text) => String::from_utf8_lossy(text).into(),
        ValueRef::Blob(blob) => {
            use std::fmt::Write as _;
            let mut hex = String::with_capacity(blob.len() * 2);
            for byte in blob {
                let _ = write!(hex, "{byte:02x}");
            }
            hex.into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tb_core::{
        atif::{Observation, ObservationResult, ToolCall},
        run::{GateResult, RewardRecord, RunSpec, RunStatus},
    };

    fn db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("nested/index.db")).unwrap();
        (dir, db)
    }
    fn run(id: &str) -> RunRecord {
        RunRecord {
            run_id: id.into(),
            spec: RunSpec {
                name: format!("Run {id}"),
                tags: vec!["nightly".into()],
                tasks: vec!["t1".into(), "t2".into()],
                models: vec!["opus".into()],
                harnesses: vec!["claude-code".into()],
                ..Default::default()
            },
            host: "box".into(),
            ..Default::default()
        }
    }
    fn trial(run: &str, id: &str) -> TrialRecord {
        TrialRecord {
            trial_id: id.into(),
            run_id: run.into(),
            task_id: "t1".into(),
            model: "opus".into(),
            harness: "claude-code".into(),
            attempt: 1,
            ..Default::default()
        }
    }
    fn seeded() -> (tempfile::TempDir, Db, TrialRecord) {
        let (dir, db) = db();
        db.upsert_run(&run("r")).unwrap();
        let t = trial("r", "t");
        db.upsert_trial(&t).unwrap();
        (dir, db, t)
    }
    fn say(id: u64, text: &str) -> AtifStep {
        AtifStep::new(id, StepKind::Assistant, text)
    }
    fn find(db: &Db, q: &str, run_id: Option<&str>) -> Vec<SearchHit> {
        db.search(&SearchQuery {
            q: q.into(),
            run_id: run_id.map(Into::into),
            limit: None,
        })
        .unwrap()
    }
    fn step_ids(hits: &[SearchHit]) -> Vec<u64> {
        hits.iter().filter_map(|hit| hit.step_id).collect()
    }
    /// Fails if the external-content index and `documents` disagree.
    fn check_index(db: &Db) {
        lock(&db.inner.writer)
            .execute(
                "INSERT INTO steps_fts(steps_fts, rank) VALUES('integrity-check', 1)",
                [],
            )
            .unwrap();
    }
    fn is_missing(error: &anyhow::Error) -> bool {
        matches!(error.downcast_ref(), Some(DbError::NotFound { .. }))
    }

    #[test]
    fn timings_and_trials_in_flight() {
        let (_dir, db) = db();
        for (id, engine, status) in [
            ("live", "modal", RunStatus::Running),
            ("dead", "modal", RunStatus::Failed),
            ("local", "docker", RunStatus::Running),
        ] {
            let mut run = run(id);
            run.spec.engine = engine.into();
            run.status = status;
            db.upsert_run(&run).unwrap();
            for (name, status) in [
                ("queued", TrialStatus::Queued),
                ("started", TrialStatus::Preparing),
                ("passed", TrialStatus::Passed),
            ] {
                let mut t = trial(id, &format!("{id}-{name}"));
                t.engine_kind = engine.into();
                t.status = status;
                (t.setup_ms, t.agent_ms, t.verify_ms) = (1, 20, 300);
                db.upsert_trial(&t).unwrap();
            }
        }
        let open = db.trials_in_flight("modal").unwrap();
        assert_eq!(open.len(), 1, "{open:?}");
        assert_eq!(open[0].trial_id, "live-started");

        let timings = db.recent_timings(100).unwrap();
        assert_eq!(timings.len(), 3);
        assert_eq!(
            timings[0],
            Timing {
                engine: "docker".into(),
                harness: "claude-code".into(),
                passed: true,
                setup_ms: 1,
                agent_ms: 20,
                verify_ms: 300,
            }
        );
        // Counts trials added, not trials returned.
        assert_eq!(db.recent_timings(3).unwrap().len(), 1);
    }

    #[test]
    fn records_roundtrip_and_reopen() {
        let (dir, db, mut t) = seeded();
        t.status = TrialStatus::Failed;
        t.cost_usd = 0.125;
        t.reward = Some(RewardRecord {
            reward: 0.5,
            gates: [(
                "latency".to_string(),
                GateResult {
                    value: Some(9.5),
                    ..Default::default()
                },
            )]
            .into(),
            ..Default::default()
        });
        db.upsert_trial(&t).unwrap();
        drop(db);
        let path = dir.path().join("nested/index.db");
        let db = Db::open(&path).unwrap();
        assert_eq!(db.run("r").unwrap(), run("r"));
        assert_eq!(db.trial("t").unwrap(), t);
        let gates = db
            .execute_readonly_sql("SELECT name, passed, value FROM gates")
            .unwrap();
        assert_eq!(gates.rows, [[json!("latency"), json!(0), json!(9.5)]]);
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(is_missing(&db.run("x").unwrap_err()));
        assert!(is_missing(&db.summary("x").unwrap_err()));
        assert!(is_missing(&db.trial("x").unwrap_err()));
        assert!(is_missing(
            &db.trials("x", &Default::default()).unwrap_err()
        ));

        lock(&db.inner.writer)
            .pragma_update(None, "user_version", 99)
            .unwrap();
        assert!(Db::open(&path).is_err());
    }

    /// Turns the database back into what version 1 wrote.
    fn downgrade(db: &Db) {
        let old = SEARCH_INDEX.replace("prefix='3 5 7'", "prefix='3'");
        assert_ne!(old, SEARCH_INDEX);
        lock(&db.inner.writer)
            .execute_batch(&format!(
                "DROP TABLE steps_fts; {old} PRAGMA user_version = 1;
                 INSERT INTO steps_fts(steps_fts) VALUES('rebuild');"
            ))
            .unwrap();
    }

    #[test]
    fn version_1_migrates_once_and_keeps_everything() {
        let (dir, db, t) = seeded();
        db.index_steps(
            &t,
            &[say(1, "migration survivor"), say(2, "Survivors survive")],
        )
        .unwrap();
        db.index_text(&t, "agent.log", "one survivor logged")
            .unwrap();
        db.mark_indexed("r", "stamp").unwrap();
        downgrade(&db);
        let state = |db: &Db| {
            let rows = ["runs", "trials", "steps", "documents"].map(|table| {
                let sql = format!("SELECT * FROM {table} ORDER BY 1");
                json!(db.execute_readonly_sql(&sql).unwrap().rows)
            });
            let hits = [
                "survivor",
                "surviv",
                "survivor*",
                "sur*",
                "\"one survivor\"",
            ]
            .map(|q| [None, Some("r")].map(|run| find(db, q, run)));
            assert!(hits.iter().flatten().all(|hits| !hits.is_empty()));
            (rows, json!(hits), db.fingerprint("r").unwrap())
        };
        let before = state(&db);
        drop(db);

        let path = dir.path().join("nested/index.db");
        let db = Db::open(&path).unwrap();
        assert_eq!(state(&db), before);
        check_index(&db);
        // An emptied index stays empty, so opening version 2 does not rebuild it.
        lock(&db.inner.writer)
            .execute_batch("INSERT INTO steps_fts(steps_fts) VALUES('delete-all')")
            .unwrap();
        drop(db);
        assert!(find(&Db::open(&path).unwrap(), "survivor", None).is_empty());
    }

    #[test]
    fn failed_migration_leaves_version_1() {
        let (dir, db, _) = seeded();
        downgrade(&db);
        lock(&db.inner.writer)
            .execute_batch("ALTER TABLE documents RENAME TO hidden")
            .unwrap();
        drop(db);
        let path = dir.path().join("nested/index.db");
        assert!(Db::open(&path).is_err());
        let conn = Connection::open(&path).unwrap();
        let (version, ddl): (i64, String) = conn
            .query_row(
                "SELECT user_version, sql FROM pragma_user_version, sqlite_master
                 WHERE name = 'steps_fts'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(version, 1);
        assert!(ddl.contains("prefix='3',"), "{ddl}");
    }

    #[test]
    fn counters_follow_every_change() {
        let (_dir, db, mut a) = seeded();
        let s = db.summary("r").unwrap();
        // Two planned tasks, one indexed so far.
        assert_eq!((s.total, s.finished, s.passed), (2, 0, 0));
        let mut b = trial("r", "u");
        b.task_id = "t2".into();
        a.status = TrialStatus::Passed;
        a.cost_usd = 0.1;
        b.status = TrialStatus::Failed;
        b.cost_usd = 0.2;
        for _ in 0..3 {
            db.upsert_trial(&a).unwrap();
            db.upsert_trial(&b).unwrap();
        }
        db.index_steps(&a, &[say(1, "x"), say(2, "y")]).unwrap();
        db.index_steps(&a, &[say(1, "z")]).unwrap();
        // Updating either row must leave the counters alone.
        db.upsert_run(&run("r")).unwrap();
        db.upsert_trial(&a).unwrap();
        let s = db.summary("r").unwrap();
        assert_eq!((s.total, s.finished, s.passed), (2, 2, 1));
        assert_eq!(s.cost_usd, 0.3);
        let aliases = db
            .execute_readonly_sql(
                "SELECT total_trials, completed_trials, passed_trials, failed_trials,
                   total_cost_usd FROM runs",
            )
            .unwrap();
        assert_eq!(json!(aliases.rows), json!([[2, 2, 1, 1, 0.3]]));
        let stats = db.stats().unwrap();
        assert_eq!((stats.runs, stats.trials, stats.steps), (1, 2, 1));
        assert!(stats.bytes > 0);

        // A resumed trial goes back to the queue.
        a.status = TrialStatus::Queued;
        a.cost_usd = 0.0;
        db.upsert_trial(&a).unwrap();
        let s = db.summary("r").unwrap();
        assert_eq!((s.finished, s.passed, s.cost_usd), (1, 0, 0.2));

        lock(&db.inner.writer)
            .execute("DELETE FROM runs", [])
            .unwrap();
        let stats = db.stats().unwrap();
        assert_eq!((stats.runs, stats.trials, stats.steps), (0, 0, 0));
        assert!(find(&db, "z", None).is_empty());
        check_index(&db);
    }

    #[test]
    fn fingerprints() {
        let (_dir, db, _) = seeded();
        assert_eq!(db.fingerprint("r").unwrap(), None);
        for fingerprint in ["a", "b"] {
            db.mark_indexed("r", fingerprint).unwrap();
            assert_eq!(db.fingerprint("r").unwrap().as_deref(), Some(fingerprint));
        }
        db.upsert_run(&run("r")).unwrap();
        assert_eq!(db.fingerprint("r").unwrap().as_deref(), Some("b"));
        assert!(is_missing(&db.mark_indexed("x", "a").unwrap_err()));
        lock(&db.inner.writer)
            .execute("DELETE FROM runs", [])
            .unwrap();
        assert_eq!(db.fingerprint("r").unwrap(), None);
    }

    #[test]
    fn invalid_trials_are_rejected() {
        let (_dir, db, mut t) = seeded();
        assert!(is_missing(
            &db.upsert_trial(&trial("nope", "x")).unwrap_err()
        ));
        assert!(is_missing(
            &db.index_steps(&trial("r", "x"), &[]).unwrap_err()
        ));
        db.upsert_run(&run("other")).unwrap();
        assert!(db.upsert_trial(&trial("other", "t")).is_err());
        assert!(db.index_text(&t, SOURCE_TRAJECTORY, "x").is_err());
        // A failed replacement keeps the previous steps.
        db.index_steps(&t, &[say(1, "kept")]).unwrap();
        assert!(db.index_steps(&t, &[say(1, "a"), say(1, "b")]).is_err());
        assert_eq!(find(&db, "kept", None).len(), 1);
        t.cost_usd = f64::NAN;
        assert!(db.upsert_trial(&t).is_err());
    }

    #[test]
    fn run_and_trial_filters() {
        let (_dir, db) = db();
        for (id, started, model) in [
            ("old", Some("2026-01-01T00:00:00Z"), "opus"),
            // Later than `old` although it sorts lower as text.
            ("new", Some("2025-12-31T23:00:00-05:00"), "gpt"),
            ("queued", None, "opus"),
        ] {
            let mut r = run(id);
            r.started_at = started.map(Into::into);
            r.spec.models = vec![model.into()];
            if started.is_some() {
                r.status = RunStatus::Completed;
            }
            db.upsert_run(&r).unwrap();
        }
        let ids = |q: RunsQuery| -> Vec<String> {
            db.runs(&q).unwrap().into_iter().map(|r| r.run_id).collect()
        };
        let all = RunsQuery::default();
        assert_eq!(ids(all.clone()), ["queued", "new", "old"]);
        assert_eq!(
            ids(RunsQuery {
                limit: Some(1),
                status: Some(RunStatus::Completed),
                ..all.clone()
            }),
            ["new"]
        );
        assert_eq!(
            ids(RunsQuery {
                model: Some("opus".into()),
                tag: Some("nightly".into()),
                harness: Some("claude-code".into()),
                q: Some(" RUN o".into()),
                ..all.clone()
            }),
            ["old"]
        );
        assert!(
            ids(RunsQuery {
                tag: Some("' OR 1 --".into()),
                ..all
            })
            .is_empty()
        );

        let mut t = trial("old", "b");
        t.attempt = 2;
        db.upsert_trial(&t).unwrap();
        db.upsert_trial(&trial("old", "a")).unwrap();
        t = trial("old", "c");
        t.task_id = "t0".into();
        t.status = TrialStatus::TimedOut;
        db.upsert_trial(&t).unwrap();
        let ids = |q: TrialsQuery| -> Vec<String> {
            let trials = db.trials("old", &q).unwrap();
            trials.into_iter().map(|t| t.trial_id).collect()
        };
        assert_eq!(ids(Default::default()), ["c", "a", "b"]);
        assert_eq!(
            ids(TrialsQuery {
                task: Some("t0".into()),
                model: Some("opus".into()),
                status: Some(TrialStatus::TimedOut)
            }),
            ["c"]
        );
        assert!(db.trials("new", &Default::default()).unwrap().is_empty());
    }

    #[test]
    fn steps_logs_and_tasks_are_searchable() {
        let (dir, db, t) = seeded();
        let mut call = say(2, "");
        call.extra = None;
        call.tool_calls = vec![ToolCall {
            tool_call_id: "1".into(),
            function_name: "bash".into(),
            arguments: json!({"command": "echo\ngrep run_id src/main.rs"}),
            ..Default::default()
        }];
        call.observation = Some(Observation {
            results: vec![ObservationResult {
                content: json!([
                    {"type": "text", "text": "Permission denied"},
                    {"type": "image", "source": {"data": "secretpixels"}}
                ]),
                ..Default::default()
            }],
            ..Default::default()
        });
        db.index_steps(&t, &[say(1, "Crème brûlée"), call]).unwrap();
        db.index_text(&t, "agent_log", "panicked at the disco")
            .unwrap();
        db.index_text(&t, "diff", "+fn frobnicate() {}").unwrap();

        let row = db
            .execute_readonly_sql(
                "SELECT step_index, step_id, tool_name, tool_args ->> 'command', output, reasoning,
                   error FROM steps WHERE kind = 'tool_call'",
            )
            .unwrap();
        assert_eq!(
            json!(row.rows),
            json!([[
                2,
                2,
                "bash",
                "echo\ngrep run_id src/main.rs",
                "Permission denied",
                null,
                null
            ]])
        );

        // `grep` follows a newline inside a JSON string.
        for q in [
            "grep",
            "run_id",
            "src/main.rs",
            "\"permission denied\"",
            "bash denied",
        ] {
            assert_eq!(step_ids(&find(&db, q, None)), [2], "{q}");
        }
        assert_eq!(step_ids(&find(&db, "creme", None)), [1]);
        assert!(find(&db, "\"denied permission\"", None).is_empty());
        assert!(find(&db, "secretpixels", None).is_empty());
        let hit = &find(&db, "DISCO", Some("r"))[0];
        assert_eq!(hit.source, "agent_log");
        assert_eq!(hit.trial_id.as_deref(), Some("t"));
        assert_eq!(hit.snippet, "panicked at the disco");
        assert!(find(&db, "disco", Some("missing")).is_empty());
        // Explicit prefixes, and the as-you-type fallback on the last word.
        assert_eq!(find(&db, "frob*", None)[0].source, "diff");
        assert_eq!(find(&db, "fn frobn", None)[0].source, "diff");
        assert!(find(&db, "\"frobn\"", None).is_empty());

        db.index_text(&t, "agent_log", "calm").unwrap();
        assert!(find(&db, "disco", None).is_empty());

        let task = dir.path().join("my-task");
        std::fs::create_dir(&task).unwrap();
        std::fs::write(task.join("task.toml"), "").unwrap();
        for text in ["Defuse the bomb", "Defuse the bomb", "Water the plants"] {
            std::fs::write(task.join("instruction.md"), text).unwrap();
            db.index_task(&TaskSpec::load(&task).unwrap()).unwrap();
            assert_eq!(find(&db, text, None).len(), 1);
        }
        assert!(find(&db, "bomb", None).is_empty());
        let hit = &find(&db, "plants", None)[0];
        assert_eq!(hit.task_id.as_deref(), Some("my-task"));
        assert_eq!((hit.source.as_str(), &hit.run_id), ("instruction", &None));
        assert!(find(&db, "plants", Some("r")).is_empty());
        check_index(&db);
    }

    #[test]
    fn hostile_search_input_is_literal() {
        let (_dir, db, t) = seeded();
        db.index_steps(&t, &[say(1, "alpha NOT beta")]).unwrap();
        for q in [
            "", "   ", "\"", "\"\"\"", "*", "--", "(", "NEAR(", "a\0b", "^", "{", "*:*",
        ] {
            assert!(find(&db, q, None).is_empty(), "{q:?}");
        }
        assert_eq!(find(&db, "alpha NOT beta", None).len(), 1);
        assert!(find(&db, "scope : r1", None).is_empty());
        assert_eq!(find(&db, "\"alpha", None).len(), 1);
        find(&db, &"x\" OR ".repeat(10_000), None);
    }

    #[test]
    fn rare_words_rank_and_long_steps_are_one_hit() {
        let (_dir, db, t) = seeded();
        let long = "needle in héstack\n".repeat(3_000);
        db.index_steps(
            &t,
            &[
                say(1, "needle needle"),
                say(2, &long),
                say(3, &format!("needle {}", "hay ".repeat(500))),
            ],
        )
        .unwrap();
        let hits = find(&db, "needle", None);
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[2].step_id, Some(3));
        assert!(hits.windows(2).all(|w| w[0].rank <= w[1].rank));
        let text = db
            .execute_readonly_sql("SELECT output FROM steps WHERE step_id = 2")
            .unwrap();
        assert_eq!(text.rows[0][0], json!(long));
    }

    #[test]
    fn chunking_is_lossless_and_bounded() {
        for text in ["", "short", &"é".repeat(9_000), &"word ".repeat(9_000)] {
            assert_eq!(chunks(text).collect::<String>(), text);
            assert!(chunks(text).all(|c| !c.is_empty() && c.len() <= CHUNK_BYTES));
        }
        let huge = format!("first{}last", "é".repeat(MAX_INDEXED_BYTES));
        let kept: String = chunks(&huge).collect();
        assert!(kept.len() <= MAX_INDEXED_BYTES);
        assert!(kept.starts_with("first") && kept.ends_with("last"));
    }

    #[test]
    fn sql_reads() {
        let (_dir, db, t) = seeded();
        db.index_steps(&t, &[say(1, "one"), say(2, "two"), say(3, "three")])
            .unwrap();
        let rows = |sql: &str| {
            db.execute_readonly_sql(sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"))
                .rows
        };
        for table in ["runs", "trials", "steps", "gates", "tasks"] {
            rows(&format!("SELECT * FROM {table}"));
            assert!(!rows(&format!("PRAGMA table_info({table})")).is_empty());
        }
        assert_eq!(rows("SELECT count(*) FROM steps"), [[json!(3)]]);
        assert_eq!(
            rows("WITH x AS (SELECT output FROM steps WHERE step_id > 1) SELECT count(*) FROM x"),
            [[json!(2)]]
        );
        assert_eq!(
            rows("SELECT j.value FROM runs, json_each(runs.tags) j"),
            [[json!("nightly")]]
        );
        assert_eq!(
            rows(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3)
                 SELECT sum(i) FROM n"
            ),
            [[json!(6)]]
        );
        assert_eq!(
            rows("SELECT NULL, 9e999, x'00ff', 1.5, ?1; -- done"),
            [[
                Value::Null,
                json!("inf"),
                json!("00ff"),
                json!(1.5),
                Value::Null
            ]]
        );
        rows("EXPLAIN QUERY PLAN SELECT * FROM steps");
        rows("SELECT name FROM sqlite_master");

        let limited = |limit| {
            db.sql(&SqlRequest {
                sql: "SELECT step_id FROM steps".into(),
                limit: Some(limit),
            })
            .unwrap()
        };
        assert_eq!(limited(2).rows.len(), 2);
        assert!(limited(2).truncated && !limited(3).truncated);
        assert_eq!(limited(0).columns, ["step_id"]);
    }

    #[test]
    fn sql_cannot_write_or_escape() {
        let (dir, db, _) = seeded();
        let out = dir.path().join("out.db");
        let out = out.display();
        for sql in [
            "DROP TABLE runs",
            "INSERT INTO tasks(task_id) VALUES('x')",
            "INSERT INTO runs SELECT * FROM runs",
            "UPDATE runs SET name = 'x'",
            "UPDATE runs SET name = 'x' RETURNING name",
            "DELETE FROM trials",
            "WITH x AS (SELECT 1) DELETE FROM runs",
            "REPLACE INTO counters VALUES(1, 0, 0, 0)",
            "ALTER TABLE runs RENAME TO x",
            "CREATE TABLE x(y)",
            "CREATE TEMP TABLE x(y)",
            "CREATE TEMP VIEW x AS SELECT 1",
            "CREATE VIRTUAL TABLE temp.x USING fts5(y)",
            "SELECT 1; DROP TABLE runs",
            "SELECT 1; SELECT 2",
            &format!("ATTACH '{out}' AS x"),
            &format!("VACUUM INTO '{out}'"),
            "VACUUM",
            "REINDEX",
            "ANALYZE",
            "BEGIN IMMEDIATE",
            "COMMIT",
            "SAVEPOINT x",
            "PRAGMA query_only = OFF",
            "PRAGMA writable_schema = ON",
            "PRAGMA journal_mode = DELETE",
            "PRAGMA wal_checkpoint(TRUNCATE)",
            "PRAGMA database_list",
            "SELECT file FROM pragma_database_list",
            "SELECT load_extension('x')",
            "SELECT * FROM steps_fts",
            "SELECT * FROM steps_fts_data",
            "INSERT INTO steps_fts(steps_fts) VALUES('delete-all')",
            "SELECT runs FROM counters",
            "SELECT * FROM dbstat",
            "",
            "-- nothing",
            "SELEC 1",
        ] {
            let error = db.execute_readonly_sql(sql).expect_err(sql);
            assert!(
                matches!(error.downcast_ref(), Some(DbError::Sql(_))),
                "{sql}: {error:?}"
            );
        }
        assert!(!dir.path().join("out.db").exists());
        let stats = db.stats().unwrap();
        assert_eq!((stats.runs, stats.trials), (1, 1));
        assert_eq!(db.run("r").unwrap(), run("r"));
        check_index(&db);
    }

    #[test]
    fn sql_is_bounded() {
        let (_dir, db, _) = seeded();
        let forever = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n)";
        let budget = SqlBudget {
            time: Duration::from_millis(50),
            ..Default::default()
        };
        let request = |sql: String| SqlRequest {
            sql,
            limit: Some(usize::MAX),
        };
        let start = Instant::now();
        let error = db
            .sql_within(&request(format!("{forever} SELECT max(i) FROM n")), budget)
            .unwrap_err();
        assert!(error.to_string().contains("exceeded"), "{error}");
        assert!(start.elapsed() < Duration::from_secs(2));

        let rows = db.sql(&request(format!("{forever} SELECT i FROM n")));
        let rows = rows.unwrap();
        assert_eq!(rows.rows.len(), SqlBudget::default().max_rows);
        assert!(rows.truncated);

        let wide = db.sql(&request(format!(
            "{forever} SELECT hex(zeroblob(1000000)) FROM n"
        )));
        let wide = wide.unwrap();
        assert!(wide.truncated && wide.rows.len() < 5);
        assert!(
            db.execute_readonly_sql("SELECT zeroblob(100000000)")
                .is_err()
        );
    }

    #[test]
    fn readers_do_not_wait_for_the_writer() {
        let (_dir, db, t) = seeded();
        let mut conn = lock(&db.inner.writer);
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        tx.execute("UPDATE runs SET name = 'dirty'", []).unwrap();
        let threads: Vec<_> = (0..16)
            .map(|_| {
                let db = db.clone();
                std::thread::spawn(move || db.summary("r").unwrap().name)
            })
            .collect();
        for thread in threads {
            assert_eq!(thread.join().unwrap(), "Run r");
        }
        drop(tx);
        drop(conn);
        assert!(lock(&db.inner.readers).len() <= MAX_IDLE_READERS);
        db.index_steps(&t, &[say(1, "after")]).unwrap();
        assert_eq!(find(&db, "after", None).len(), 1);
    }

    #[test]
    fn search_100k_steps_p99_under_5ms() {
        const TRIALS: usize = 50;
        const STEPS: usize = 2_000;
        let (_dir, db) = db();
        let mut seed = 1u64;
        let mut word = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            // Squaring skews the distribution towards low numbers.
            let x = (seed >> 33) as f64 / (1u64 << 31) as f64;
            format!("w{}", (x * x * 5_000.0) as u32)
        };
        for i in 0..TRIALS {
            let run_id = format!("run{}", i % 10);
            if i < 10 {
                db.upsert_run(&run(&run_id)).unwrap();
            }
            let t = trial(&run_id, &format!("trial{i}"));
            db.upsert_trial(&t).unwrap();
            let steps: Vec<_> = (0..STEPS)
                .map(|s| {
                    let mut text = format!("cargo test error needle{} ", (i * STEPS + s) % 1_000);
                    for _ in 0..30 {
                        text.push_str(&word());
                        text.push(' ');
                    }
                    say(s as u64 + 1, &text)
                })
                .collect();
            db.index_steps(&t, &steps).unwrap();
        }
        assert_eq!(db.stats().unwrap().steps, (TRIALS * STEPS) as u64);

        let queries = [
            ("cargo", None),
            ("cargo test error", None),
            ("\"cargo test\"", None),
            ("needle7", None),
            ("cargo needle7", None),
            ("w17 w42", None),
            ("w4000", None),
            ("cargo", Some("run3")),
            ("cargo needle7 w1", Some("run7")),
            ("nee*", None),
            ("absent", None),
        ];
        // Measure the whole workload, including stalls, not the best round.
        let mut times = Vec::new();
        for _ in 0..200 {
            for (q, run_id) in queries {
                let start = Instant::now();
                let hits = find(&db, q, run_id);
                times.push(start.elapsed());
                assert!(hits.len() <= DEFAULT_HITS);
                assert!(run_id.is_none() || hits.iter().all(|h| h.run_id.as_deref() == run_id));
                assert_eq!(hits.is_empty(), q == "absent", "{q}");
            }
        }
        times.sort();
        let p99 = times[times.len() * 99 / 100];
        println!("p50 {:?}, p99 {p99:?}", times[times.len() / 2]);
        assert!(p99 < Duration::from_millis(5), "p99 {p99:?}");
    }
}
