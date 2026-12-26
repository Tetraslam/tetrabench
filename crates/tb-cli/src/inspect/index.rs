//! Offline SQL and full-text search: the daemon's index read-only, or one built in memory.
use super::source;
use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags, params, types::ValueRef};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use tb_core::{
    AtifStep, DiscoverOptions, RunLayout, RunRecord, SearchHit, SearchQuery, SqlResponse, TaskSpec,
    TrialRecord, TrialStatus, discover_tasks_lenient,
};

/// The queryable part of the daemon's schema, so the same SQL works with or without its index.
const SCHEMA: &str = "
CREATE TABLE runs(run_id TEXT PRIMARY KEY, name TEXT, status TEXT, engine TEXT, tags TEXT,
    models TEXT, harnesses TEXT, started_at TEXT, ended_at TEXT, git_sha TEXT, host TEXT,
    planned INTEGER, trials INTEGER, finished INTEGER, passed INTEGER, steps INTEGER,
    tokens_in INTEGER, tokens_out INTEGER, cost_usd REAL, record TEXT);
CREATE TABLE trials(trial_id TEXT PRIMARY KEY, run_id TEXT, task_id TEXT, model TEXT, harness TEXT,
    mod_name TEXT, mod_digest TEXT, engine TEXT, attempt INTEGER, status TEXT, finished INTEGER,
    passed INTEGER, started_at TEXT, ended_at TEXT, setup_ms INTEGER, agent_ms INTEGER,
    verify_ms INTEGER, tokens_in INTEGER, tokens_out INTEGER, tokens_cache_read INTEGER,
    tokens_reasoning INTEGER, cost_usd REAL, cost_source TEXT, exit_code INTEGER, reward REAL,
    grader_kind TEXT, steps INTEGER, error TEXT, record TEXT);
CREATE TABLE gates(trial_id TEXT, run_id TEXT, task_id TEXT, name TEXT, passed INTEGER, value REAL,
    threshold REAL, unit TEXT, message TEXT);
CREATE TABLE tasks(task_id TEXT, name TEXT, path TEXT, description TEXT, difficulty TEXT,
    category TEXT, tags TEXT, instruction TEXT);
CREATE TABLE steps(trial_id TEXT, step_id INTEGER, run_id TEXT, task_id TEXT, kind TEXT,
    source TEXT, tool_name TEXT, timestamp TEXT, duration_ms INTEGER, prompt_tokens INTEGER,
    completion_tokens INTEGER, cached_tokens INTEGER, cost_usd REAL, text TEXT);
";

/// Shaped like the daemon's search tables, so both answer [`search_in`].
const SEARCH_SCHEMA: &str = "
CREATE TABLE documents(doc_id INTEGER PRIMARY KEY, trial_id TEXT, run_id TEXT, task_id TEXT,
    step_id INTEGER, source TEXT, scope TEXT, body TEXT);
CREATE VIRTUAL TABLE search USING fts5(scope, body, content='documents', content_rowid='doc_id',
    tokenize='unicode61 remove_diacritics 0');
";

fn index_path(runs_dir: &Path) -> PathBuf {
    runs_dir
        .parent()
        .unwrap_or(Path::new("."))
        .join("index.sqlite3")
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}

/// The daemon's index, unless runs on disk have changed since it was last written, as happens
/// when they execute without the daemon.
fn open_index(runs_dir: &Path) -> Option<Connection> {
    let path = index_path(runs_dir);
    let wal = path.with_extension("sqlite3-wal");
    let written = modified(&path)?.max(modified(&wal).unwrap_or(SystemTime::UNIX_EPOCH));
    let stale = source::layouts(runs_dir).ok()?.iter().any(|run| {
        [run.metrics_jsonl(), run.meta_json(), run.run_json()]
            .iter()
            .any(|file| modified(file).is_some_and(|at| at > written))
    });
    if stale {
        return None;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags).ok()?;
    conn.busy_timeout(Duration::from_secs(1)).ok()?;
    conn.pragma_update(None, "query_only", true).ok()?;
    // An unreadable or half-created index is as good as none.
    conn.prepare("SELECT 1 FROM runs, trials LIMIT 1").ok()?;
    Some(conn)
}

// ---------------------------------------------------------------------------
// SQL
// ---------------------------------------------------------------------------

pub(super) fn sql(
    config: &tb_core::TbConfig,
    runs_dir: &Path,
    query: &str,
    limit: usize,
) -> Result<SqlResponse> {
    ensure_select(query)?;
    let conn = match open_index(runs_dir) {
        Some(conn) => conn,
        None => build(config, runs_dir, query)?,
    };
    let mut stmt = conn.prepare(query)?;
    ensure!(stmt.readonly(), "only read-only queries are allowed");
    let columns: Vec<String> = stmt.column_names().into_iter().map(Into::into).collect();
    let mut response = SqlResponse {
        rows: vec![],
        truncated: false,
        columns,
    };
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        if response.rows.len() == limit {
            response.truncated = true;
            break;
        }
        let values: Result<_, rusqlite::Error> = (0..response.columns.len())
            .map(|i| row.get_ref(i).map(to_json))
            .collect();
        response.rows.push(values?);
    }
    Ok(response)
}

/// SQLite calls `ATTACH` and `VACUUM INTO` read-only, yet both can create files.
fn ensure_select(query: &str) -> Result<()> {
    let mut rest = query.trim_start();
    loop {
        let after = if let Some(comment) = rest.strip_prefix("--") {
            comment.split_once('\n').map(|(_, after)| after)
        } else if let Some(comment) = rest.strip_prefix("/*") {
            comment.split_once("*/").map(|(_, after)| after)
        } else {
            break;
        };
        rest = after.unwrap_or_default().trim_start();
    }
    let word: String = rest
        .chars()
        .take_while(char::is_ascii_alphabetic)
        .collect::<String>()
        .to_ascii_lowercase();
    ensure!(
        matches!(word.as_str(), "select" | "with" | "values" | "explain"),
        "only SELECT, WITH, VALUES and EXPLAIN queries are allowed"
    );
    Ok(())
}

fn to_json(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(n) => json!(n),
        // Infinity has no JSON form and becomes null.
        ValueRef::Real(x) => json!(x),
        ValueRef::Text(text) => json!(String::from_utf8_lossy(text)),
        ValueRef::Blob(blob) => json!(blob.iter().map(|b| format!("{b:02x}")).collect::<String>()),
    }
}

/// Loads run files into memory. Trajectories and tasks are only read if the query needs them.
fn build(config: &tb_core::TbConfig, runs_dir: &Path, query: &str) -> Result<Connection> {
    let query = query.to_ascii_lowercase();
    // `SELECT *` includes the step counts of runs and trials.
    let with_steps = query.contains("steps") || query.replace("(*)", "").contains('*');
    let mut conn = Connection::open_in_memory()?;
    conn.execute_batch(SCHEMA)?;
    let tx = conn.transaction()?;
    for (layout, run) in source::read_runs(runs_dir)? {
        let trials = source::read_trials(&layout)?;
        let mut run_steps = 0;
        for trial in &trials {
            let steps = if with_steps {
                read_steps(&layout, trial)?
            } else {
                vec![]
            };
            run_steps += steps.len();
            insert_trial(&tx, trial, steps.len())?;
            insert_steps(&tx, trial, &steps)?;
        }
        insert_run(&tx, &run, &trials, run_steps)?;
    }
    if query.contains("tasks") {
        let mut insert = tx.prepare("INSERT INTO tasks VALUES(?,?,?,?,?,?,?,?)")?;
        for task in tasks(config) {
            insert.execute(params![
                task.id,
                task.name,
                task.path.to_string_lossy(),
                task.description,
                task.difficulty,
                task.category,
                serde_json::to_string(&task.tags)?,
                task.instruction,
            ])?;
        }
    }
    tx.commit()?;
    Ok(conn)
}

fn tasks(config: &tb_core::TbConfig) -> Vec<TaskSpec> {
    match discover_tasks_lenient::<&str>(&[], &DiscoverOptions::from_config(config, None)) {
        Ok(found) => found.tasks,
        Err(error) => {
            eprintln!("warning: tasks unavailable: {error}");
            vec![]
        }
    }
}

/// One corrupt trajectory should not hide the rest.
fn read_steps(layout: &RunLayout, trial: &TrialRecord) -> Result<Vec<AtifStep>> {
    Ok(
        source::read_steps(&layout.trial(&trial.trial_id)?).unwrap_or_else(|error| {
            eprintln!("warning: skipped trajectory: {error:#}");
            vec![]
        }),
    )
}

fn insert_run(
    conn: &Connection,
    run: &RunRecord,
    trials: &[TrialRecord],
    steps: usize,
) -> Result<()> {
    let count = |test: fn(&TrialRecord) -> bool| trials.iter().filter(|t| test(t)).count() as i64;
    let sum = |field: fn(&TrialRecord) -> u64| trials.iter().map(field).sum::<u64>() as i64;
    let planned = run
        .spec
        .expand(&run.run_id)
        .map_or(0, |matrix| matrix.len());
    conn.prepare_cached("INSERT INTO runs VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)")?
        .execute(params![
            run.run_id,
            run.spec.name,
            run.status.as_str(),
            run.spec.engine,
            serde_json::to_string(&run.spec.tags)?,
            serde_json::to_string(&run.spec.models)?,
            serde_json::to_string(&run.spec.harnesses)?,
            run.started_at,
            run.ended_at,
            run.git_sha,
            run.host,
            planned as i64,
            trials.len() as i64,
            count(|t| t.status.is_terminal()),
            count(|t| t.status == TrialStatus::Passed),
            steps as i64,
            sum(|t| t.tokens_in),
            sum(|t| t.tokens_out),
            trials.iter().map(|t| t.cost_usd).sum::<f64>(),
            serde_json::to_string(run)?,
        ])?;
    Ok(())
}

fn insert_trial(conn: &Connection, t: &TrialRecord, steps: usize) -> Result<()> {
    let reward = t.reward.as_ref();
    conn.prepare_cached(
        "INSERT INTO trials
         VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
    )?
    .execute(params![
        t.trial_id,
        t.run_id,
        t.task_id,
        t.model,
        t.harness,
        t.mod_name,
        t.mod_digest,
        t.engine_kind,
        t.attempt,
        t.status.as_str(),
        t.status.is_terminal(),
        t.status == TrialStatus::Passed,
        t.started_at,
        t.ended_at,
        t.setup_ms as i64,
        t.agent_ms as i64,
        t.verify_ms as i64,
        t.tokens_in as i64,
        t.tokens_out as i64,
        t.tokens_cache_read as i64,
        t.tokens_reasoning as i64,
        t.cost_usd,
        t.cost_source,
        t.exit_code,
        reward.map(|r| r.reward),
        reward.map(|r| &r.grader_kind),
        steps as i64,
        t.error,
        serde_json::to_string(t)?,
    ])?;
    let mut insert = conn.prepare_cached("INSERT INTO gates VALUES(?,?,?,?,?,?,?,?,?)")?;
    for (name, gate) in reward.iter().flat_map(|r| &r.gates) {
        insert.execute(params![
            t.trial_id,
            t.run_id,
            t.task_id,
            name,
            gate.passed,
            gate.value,
            gate.threshold,
            gate.unit,
            gate.message,
        ])?;
    }
    Ok(())
}

fn insert_steps(conn: &Connection, trial: &TrialRecord, steps: &[AtifStep]) -> Result<()> {
    let mut insert =
        conn.prepare_cached("INSERT INTO steps VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)")?;
    for step in steps {
        let metrics = step.metrics.as_ref();
        let extra = step.extra.as_ref();
        insert.execute(params![
            trial.trial_id,
            step.step_id as i64,
            trial.run_id,
            trial.task_id,
            super::wire(&step.kind()),
            super::wire(&step.source),
            step.tool_name(),
            step.timestamp,
            extra.and_then(|e| e.duration_ms).map(|n| n as i64),
            metrics.and_then(|m| m.prompt_tokens).map(|n| n as i64),
            metrics.and_then(|m| m.completion_tokens).map(|n| n as i64),
            metrics.and_then(|m| m.cached_tokens).map(|n| n as i64),
            metrics.and_then(|m| m.cost_usd),
            step_text(step),
        ])?;
    }
    Ok(())
}

/// Everything readable in a step, one part per line.
fn step_text(step: &AtifStep) -> String {
    let mut parts = vec![super::text_of(&step.message)];
    if let Some(context) = step.fields.get("model_context") {
        for key in ["argv", "mod_digest"] {
            if let Some(value) = context.get(key) {
                parts.push(super::text_of(value));
            }
        }
    }
    parts.extend(step.reasoning_content.clone());
    for call in &step.tool_calls {
        parts.push(format!("{} {}", call.function_name, call.arguments));
    }
    for result in step.observation.iter().flat_map(|o| &o.results) {
        parts.push(super::text_of(&result.content));
    }
    parts.retain(|part| !part.is_empty());
    parts.join("\n")
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

/// A word or quoted phrase, matched as a prefix if it ended in `*`.
struct Term {
    text: String,
    prefix: bool,
}

/// All terms must match. FTS5 operators are plain text here, so `foo::bar` works unquoted.
fn terms(q: &str) -> Vec<Term> {
    let mut terms = vec![];
    for (i, part) in q.split('"').enumerate() {
        if i % 2 == 1 {
            terms.push(Term {
                text: part.into(),
                prefix: false,
            });
        } else {
            terms.extend(part.split_whitespace().map(|word| Term {
                text: word.trim_end_matches('*').into(),
                prefix: word.ends_with('*'),
            }));
        }
    }
    terms.retain(|term| term.text.contains(char::is_alphanumeric));
    terms
}

pub(super) fn search(
    config: &tb_core::TbConfig,
    runs_dir: &Path,
    query: &SearchQuery,
) -> Result<Vec<SearchHit>> {
    let mut terms = terms(&query.q);
    ensure!(!terms.is_empty(), "nothing to search for in {:?}", query.q);
    let run_id = query.run_id.as_deref();
    let limit = query.limit.unwrap_or(20);
    if let Some(conn) = open_index(runs_dir)
        && let Ok(hits) = search_in(&conn, &mut terms, run_id, limit)
    {
        return Ok(hits);
    }
    let conn = build_search(config, runs_dir, &terms, run_id)?;
    search_in(&conn, &mut terms, run_id, limit)
}

fn search_in(
    conn: &Connection,
    terms: &mut [Term],
    run_id: Option<&str>,
    limit: usize,
) -> Result<Vec<SearchHit>> {
    let hits = matches(conn, terms, run_id, limit)?;
    // Like the daemon, treat an unfinished last word as a prefix if nothing matches it whole.
    match terms.last_mut() {
        Some(last) if hits.is_empty() && !last.prefix => {
            last.prefix = true;
            let hits = matches(conn, terms, run_id, limit);
            if let Some(last) = terms.last_mut() {
                last.prefix = false;
            }
            hits
        }
        _ => Ok(hits),
    }
}

fn matches(
    conn: &Connection,
    terms: &[Term],
    run_id: Option<&str>,
    limit: usize,
) -> Result<Vec<SearchHit>> {
    let phrases: Vec<String> = terms
        .iter()
        .map(|term| format!("\"{}\"{}", term.text, if term.prefix { " *" } else { "" }))
        .collect();
    let expression = format!("body : ({})", phrases.join(" AND "));
    // Snippets are slow, so rank first and only build them for the winners.
    let mut ranked = conn.prepare(
        "SELECT d.doc_id, d.trial_id, d.step_id, bm25(search, 0.0, 1.0) AS score
         FROM search JOIN documents d ON d.doc_id = search.rowid
         WHERE search MATCH ?1 AND (?2 IS NULL OR d.run_id = ?2)
         ORDER BY score, d.doc_id DESC",
    )?;
    let mut detail = conn.prepare(
        "SELECT d.run_id, d.trial_id, d.task_id, d.step_id, d.source,
             snippet(search, 1, '', '', '…', 24)
         FROM search JOIN documents d ON d.doc_id = search.rowid
         WHERE search MATCH ?1 AND search.rowid = ?2",
    )?;
    // The daemon splits long steps into several documents.
    let mut seen = HashSet::new();
    let mut hits = vec![];
    let mut rows = ranked.query(params![expression, run_id])?;
    while hits.len() < limit
        && let Some(row) = rows.next()?
    {
        let (doc, rank): (i64, f64) = (row.get(0)?, row.get(3)?);
        let (trial, step): (Option<String>, Option<i64>) = (row.get(1)?, row.get(2)?);
        if step.is_some() && !seen.insert((trial, step)) {
            continue;
        }
        hits.push(detail.query_row(params![expression, doc], |row| {
            Ok(SearchHit {
                run_id: row.get(0)?,
                trial_id: row.get(1)?,
                task_id: row.get(2)?,
                step_id: row.get::<_, Option<i64>>(3)?.map(|id| id as u64),
                source: row.get(4)?,
                snippet: row.get(5)?,
                rank,
            })
        })?);
    }
    Ok(hits)
}

/// Indexes the files that can match `terms` in memory.
fn build_search(
    config: &tb_core::TbConfig,
    runs_dir: &Path,
    terms: &[Term],
    run_id: Option<&str>,
) -> Result<Connection> {
    let mut conn = Connection::open_in_memory()?;
    conn.execute_batch(SEARCH_SCHEMA)?;
    let tx = conn.transaction()?;
    let needles: Vec<String> = terms
        .iter()
        .flat_map(|term| term.text.split(|c: char| !c.is_ascii_alphanumeric()))
        .map(str::to_ascii_lowercase)
        .collect();
    let add = |trial: Option<&TrialRecord>,
               task: &str,
               step: Option<u64>,
               source: &str,
               body: &str|
     -> Result<()> {
        // Indexing is far slower than reading, so skip what cannot match.
        let lower = body.to_ascii_lowercase();
        if needles.iter().all(|needle| lower.contains(needle)) {
            tx.prepare_cached(
                "INSERT INTO documents(trial_id, run_id, task_id, step_id, source, body)
                 VALUES(?,?,?,?,?,?)",
            )?
            .execute(params![
                trial.map(|t| &t.trial_id),
                trial.map(|t| &t.run_id),
                task,
                step.map(|id| id as i64),
                source,
                body,
            ])?;
            tx.prepare_cached("INSERT INTO search(rowid, body) VALUES(last_insert_rowid(), ?)")?
                .execute([body])?;
        }
        Ok(())
    };
    for layout in source::layouts(runs_dir)? {
        if run_id.is_some_and(|id| id != layout.run_id()) {
            continue;
        }
        for trial in source::read_trials(&layout)? {
            let files = layout.trial(&trial.trial_id)?;
            for (name, path) in [
                ("agent.log", files.agent_log()),
                ("verifier.log", files.verifier_log()),
                ("diff.patch", files.diff_patch()),
            ] {
                if let Some(text) = source::read_text(&path)? {
                    add(Some(&trial), &trial.task_id, None, name, &text)?;
                }
            }
            for step in read_steps(&layout, &trial)? {
                let id = Some(step.step_id);
                add(
                    Some(&trial),
                    &trial.task_id,
                    id,
                    "trajectory",
                    &step_text(&step),
                )?;
            }
        }
    }
    // Instructions belong to no run.
    if run_id.is_none() {
        for task in tasks(config) {
            add(None, &task.id, None, "instruction", &task.instruction)?;
        }
    }
    tx.commit()?;
    Ok(conn)
}
