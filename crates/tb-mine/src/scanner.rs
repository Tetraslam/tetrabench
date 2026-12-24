use crate::{
    db::{self, Schema},
    sanitize::sanitize,
};
use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use rusqlite::Connection;
use std::{
    collections::HashSet,
    path::Path,
    time::{Duration, Instant},
};
use tb_core::{MineSessionSummary, MineSessionsQuery};

#[derive(Clone, Debug, Default)]
pub struct MineScanFilter {
    /// Inclusive threshold on the 0–100 ranking scale.
    pub min_score: Option<f64>,
    /// Literal substring of the original title or working directory.
    pub query: Option<String>,
    /// Case-insensitive domain tag, e.g. `ml-infra` or `debug`.
    pub domain: Option<String>,
    /// Defaults to 50 roots.
    pub limit: Option<usize>,
    /// Restrict by last update, including long-running sessions.
    pub since_days: Option<u32>,
}

impl From<MineSessionsQuery> for MineScanFilter {
    fn from(q: MineSessionsQuery) -> Self {
        Self {
            min_score: q.min_score,
            query: q.q,
            limit: q.limit,
            ..Self::default()
        }
    }
}

const DOMAINS: &[(&str, &[&str])] = &[
    (
        "perf",
        &[
            "perf",
            "latency",
            "optimiz",
            "speedup",
            "throughput",
            "benchmark",
        ],
    ),
    (
        "ml-infra",
        &[
            "ml-infra",
            "inference",
            "training",
            "llama",
            "gpu",
            "cuda",
            "grpo",
        ],
    ),
    (
        "git-review",
        &[
            "review",
            "pull request",
            "rebase",
            "merge conflict",
            "github",
            "pr loop",
        ],
    ),
    (
        "native-ui",
        &[
            "rune",
            "native-ui",
            "desktop",
            "wayland",
            "hyprland",
            "qml",
            "opentui",
        ],
    ),
    (
        "debug",
        &[
            "bug",
            "deadlock",
            "panic",
            "crash",
            "fail",
            "retry",
            "regression",
            "broken",
            "fix ",
            "error",
        ],
    ),
    (
        "agent-tooling",
        &[
            "opencode",
            "agent",
            "mcp",
            "harness",
            "tetrabench",
            "claude",
        ],
    ),
    (
        "systems",
        &[
            "system", "linux", "rust", "kernel", "socket", "daemon", "sqlite", "docker", "sandbox",
            "btrfs",
        ],
    ),
];

struct Candidate {
    summary: MineSessionSummary,
    updated: i64,
    schema: usize,
}

fn roots(
    conn: &Connection,
    s: &Schema,
    schema: usize,
    id: Option<&str>,
    now: i64,
    deadline: Option<Instant>,
) -> Result<Vec<Candidate>> {
    let table = s.sessions;
    let col = |name: &str, fallback: &str| {
        if s.has(table, name) {
            format!("coalesce(s.{name},{fallback})")
        } else {
            fallback.to_owned()
        }
    };
    let created = col("time_created", "0");
    let updated = col("time_updated", &created);
    // Order by the bare column to use v2's (parent_id,time_updated) index.
    let order = if table == "session" {
        // V1 has only (parent_id,rowid); sorting time_updated would read every
        // metadata page before emitting the first row, defeating the deadline.
        "s.rowid"
    } else if s.has(table, "time_updated") {
        "s.time_updated"
    } else {
        "5"
    };
    let parent = s.has(table, "parent_id");
    let selection = if id.is_some() {
        "s.id=?1"
    } else if parent {
        "s.parent_id IS NULL"
    } else {
        "1"
    };
    let children = if parent {
        format!("(SELECT count(*) FROM (SELECT 1 FROM {table} c WHERE c.parent_id=s.id LIMIT 32))")
    } else {
        "0".into()
    };
    let sql = format!(
        "SELECT s.id, {}, {}, {created}, {updated}, {}, {}, {}, {children}
        FROM {table} s WHERE {selection} ORDER BY {order} DESC LIMIT 4096",
        col("title", "''"),
        col("directory", "''"),
        col("tokens_output", "0"),
        col("summary_files", "0"),
        col("resume_attempts", "0")
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(id))?;
    let mut result = Vec::new();
    while result.is_empty() || deadline.is_none_or(|end| Instant::now() < end) {
        let Some(row) = rows.next()? else { break };
        let title: String = row.get(1)?;
        let directory: String = row.get(2)?;
        let start: i64 = row.get(3)?;
        let updated: i64 = row.get(4)?;
        let duration_ms = updated.saturating_sub(start).max(0) as u64;
        let tokens: f64 = row.get(5)?;
        let files: f64 = row.get(6)?;
        let retries: u64 = row.get(7)?;
        let children: u64 = row.get(8)?;
        let text = format!("{title} {directory}").to_ascii_lowercase();
        let mut tags: Vec<_> = DOMAINS
            .iter()
            .filter(|(_, keys)| keys.iter().any(|k| text.contains(k)))
            .map(|(tag, _)| tag.to_string())
            .collect();
        let mut score = if tags.is_empty() { 0.0 } else { 10.0 };
        if tags
            .iter()
            .any(|t| matches!(t.as_str(), "debug" | "perf" | "git-review"))
        {
            score += 12.0;
        }
        if children > 0 {
            tags.push("subagents".into());
        }
        let age_days = now.saturating_sub(updated).max(0) as f64 / 86_400_000.;
        score += 10.0 / (1.0 + age_days / 30.0)
            + (children as f64).ln_1p() * 3.0
            + tokens.max(0.).ln_1p().min(14.)
            + files.clamp(0., 5.)
            + (duration_ms as f64 / 60_000.).ln_1p().min(6.)
            + retries.min(5) as f64;
        result.push(Candidate {
            updated,
            schema,
            summary: MineSessionSummary {
                session_id: row.get(0)?,
                title,
                directory: directory.into(),
                score,
                tags,
                started_at: (start > 0)
                    .then(|| DateTime::from_timestamp_millis(start))
                    .flatten()
                    .map(|t| t.to_rfc3339()),
                duration_ms,
                retries,
                tool_calls: 0,
            },
        });
    }
    Ok(result)
}

// Counts saturate at the score ceiling. On live v2 the message probe uses
// the covering (session_id,type,seq) index, never the transcript payload.
fn activity(conn: &Connection, s: &Schema, c: &mut Candidate) -> Result<()> {
    let m = s.messages;
    if !s.has(m, "session_id") {
        return Ok(());
    }
    let assistant = if s.has(m, "type") {
        "type='assistant'"
    } else {
        "1"
    };
    let sql = format!(
        "SELECT count(*),coalesce(sum(a),0) FROM (SELECT {assistant} AS a FROM {m} WHERE session_id=? LIMIT 256)"
    );
    let summary = &mut c.summary;
    let (messages, assistants): (u64, u64) = conn
        .prepare_cached(&sql)?
        .query_row([&summary.session_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    // Larger transcripts can contain hundreds of MB of inline tools. Use
    // assistant turns as a proxy there; inspection replaces it with the total.
    summary.tool_calls = if messages <= 8 && s.indexed_parts && s.has(s.parts, "data") {
        let kind = if s.has(s.parts, "type") {
            "type"
        } else {
            "CASE WHEN json_valid(data) THEN data->>'type' END"
        };
        let sql = format!(
            "SELECT count(*) FROM (SELECT {kind} AS kind FROM {} WHERE session_id=? LIMIT 32) WHERE kind='tool'",
            s.parts
        );
        let mut count: u64 = conn
            .prepare_cached(&sql)?
            .query_row([&summary.session_id], |r| r.get(0))?;
        if s.has(m, "type") && s.has(m, "data") {
            let sql = format!(
                "SELECT count(*) FROM {m} m,
                 json_each(CASE WHEN json_valid(m.data) THEN m.data END,'$.content') j
                 WHERE m.session_id=? AND m.type='assistant' AND j.type='object'
                 AND j.value->>'type'='tool'"
            );
            count += conn
                .prepare_cached(&sql)?
                .query_row([&summary.session_id], |r| r.get::<_, u64>(0))?;
        }
        count
    } else {
        assistants
    };
    summary.score += (messages as f64).ln_1p() * 3. + (summary.tool_calls as f64).ln_1p() * 2.;
    Ok(())
}

// Avoid looking through assistant output or blobs for prompt signals. V1
// requires a message-to-part lookup; v2 user text is on the message itself.
fn sample(conn: &Connection, s: &Schema, c: &mut Candidate) -> Result<()> {
    let (m, p) = (s.messages, s.parts);
    if !s.has(m, "session_id") || !s.has(m, "data") {
        return Ok(());
    }
    let sql = if s.has(m, "type") {
        format!(
            "SELECT CASE WHEN json_valid(data) THEN substr(data->>'text',1,1024) END
             FROM {m} WHERE session_id=? AND type='user' LIMIT 2"
        )
    } else if p == "part" && s.has(m, "id") && s.has(p, "message_id") && s.has(p, "data") {
        format!("WITH recent AS MATERIALIZED (SELECT id,data FROM {m} WHERE session_id=? LIMIT 16)
          SELECT CASE WHEN json_valid(p.data) THEN substr(p.data->>'text',1,1024) END
          FROM recent r CROSS JOIN {p} p ON p.message_id=r.id WHERE CASE WHEN json_valid(r.data) THEN r.data->>'role'='user' END LIMIT 3")
    } else {
        return Ok(());
    };
    let summary = &mut c.summary;
    let mut stmt = conn.prepare_cached(&sql)?;
    let mut rows = stmt.query([&summary.session_id])?;
    let mut signal = false;
    while let Some(r) = rows.next()? {
        let Some(text) = r.get::<_, Option<String>>(0)? else {
            continue;
        };
        let text = text.to_ascii_lowercase();
        signal |= [
            "bug", "perf", "deadlock", "crash", "retry", "review", "optimiz", "fail", "broken",
            "fix ",
        ]
        .iter()
        .any(|k| text.contains(k));
        if ["retry", "try again", "still ", "instead", "wrong"]
            .iter()
            .any(|k| text.contains(k))
        {
            summary.retries += 1;
        }
    }
    if signal {
        summary.score += 7.;
    }
    Ok(())
}

fn finish(mut summary: MineSessionSummary) -> MineSessionSummary {
    summary.title = sanitize(&summary.title);
    summary.directory = sanitize(&summary.directory.to_string_lossy()).into();
    summary.score = summary.score.min(100.);
    summary
}

/// Rank up to 4096 recent roots per generation; migrated IDs prefer v2.
/// On cold storage the unfiltered scan returns a time-bounded recent sample.
/// Probe the top 96 metadata candidates for activity and the top 16 for
/// prompt signals, subject to a latency budget. `tool_calls` is approximate
/// (up to 256 assistant turns on v2, messages on v1), zero when unprobed.
/// Inspect a session for exact counts.
pub fn scan_sessions(
    db_path: impl AsRef<Path>,
    filter: &MineScanFilter,
) -> Result<Vec<MineSessionSummary>> {
    let start = Instant::now();
    let conn = db::open(db_path.as_ref())?;
    let schemas = db::schemas(&conn)?;
    let now = Utc::now().timestamp_millis();
    let cutoff = filter
        .since_days
        .map(|days| now - i64::from(days) * 86_400_000);
    let query = filter.query.as_ref().map(|s| s.to_ascii_lowercase());
    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    for (idx, s) in schemas.iter().enumerate() {
        // Filtered searches must reach older matches too. For an interactive
        // overview, stop page faults on cold roots before probing transcripts.
        let deadline = (query.is_none() && filter.domain.is_none() && filter.min_score.is_none())
            .then(|| start + Duration::from_millis(if idx == 0 { 55 } else { 65 }));
        for c in roots(&conn, s, idx, None, now, deadline)? {
            let v = &c.summary;
            if !seen.insert(v.session_id.clone())
                || cutoff.is_some_and(|t| c.updated < t)
                || filter
                    .domain
                    .as_ref()
                    .is_some_and(|d| !v.tags.iter().any(|t| t.eq_ignore_ascii_case(d)))
                || query.as_ref().is_some_and(|q| {
                    !v.title.to_ascii_lowercase().contains(q)
                        && !v
                            .directory
                            .to_string_lossy()
                            .to_ascii_lowercase()
                            .contains(q)
                })
            {
                continue;
            }
            candidates.push(c);
        }
    }
    let rank = |a: &Candidate, b: &Candidate| {
        b.summary
            .score
            .total_cmp(&a.summary.score)
            .then(b.updated.cmp(&a.updated))
            .then(a.summary.session_id.cmp(&b.summary.session_id))
    };
    candidates.sort_by(rank);
    // Cold random reads compete with OpenCode and can take milliseconds per
    // page. Degrade to metadata rather than waiting on every optional probe.
    for c in candidates.iter_mut().take(96) {
        if start.elapsed() >= Duration::from_millis(85) {
            break;
        }
        activity(&conn, &schemas[c.schema], c)?;
    }
    candidates.sort_by(rank);
    for c in candidates.iter_mut().take(16) {
        if start.elapsed() >= Duration::from_millis(100) {
            break;
        }
        sample(&conn, &schemas[c.schema], c)?;
    }
    candidates.sort_by(rank);
    Ok(candidates
        .into_iter()
        .filter(|c| c.summary.score.min(100.) >= filter.min_score.unwrap_or(0.))
        .take(filter.limit.unwrap_or(50))
        .map(|c| finish(c.summary))
        .collect())
}

pub(crate) fn lookup(conn: &Connection, id: &str) -> Result<(Schema, MineSessionSummary)> {
    for s in db::schemas(conn)? {
        if let Some(mut c) =
            roots(conn, &s, 0, Some(id), Utc::now().timestamp_millis(), None)?.pop()
        {
            activity(conn, &s, &mut c)?;
            sample(conn, &s, &mut c)?;
            return Ok((s, finish(c.summary)));
        }
    }
    bail!("OpenCode session not found")
}
