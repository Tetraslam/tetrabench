//! Distills one session into errors, touched paths and a sanitized task draft.
//!
//! `errors` may quote tool output (sanitized). `draft_preview` never does: it is
//! built only from user prompts, tool names, touched paths and check commands.

use crate::db::Schema;
use crate::sanitize::sanitize;
use anyhow::{Context, Result};
use regex::Regex;
use rusqlite::Connection;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::LazyLock;
use tb_core::MineSessionDetail;

const MAX_ERRORS: usize = 20;
const MAX_ERROR_CHARS: usize = 600;
const MAX_GOAL_CHARS: usize = 4_000;
const MAX_FOLLOW_UPS: usize = 12;
const MAX_FOLLOW_UP_CHARS: usize = 600;
const MAX_CRITERIA: usize = 12;
const MAX_CRITERION_CHARS: usize = 300;
const MAX_CHECKS: usize = 5;
const MAX_DRAFT_PATHS: usize = 50;

static INJECTED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<system-reminder>.*?(?:</system-reminder>|\z)").expect("static pattern")
});
static FENCED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)```.*?(?:```|\z)").expect("static pattern"));
static CORRECTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^\s*(?:no|nope|wait|stop|actually)\b|\b(?:still (?:broken|fail\w*|not|doesn'?t|wrong)|not what i|that'?s (?:wrong|not)|doesn'?t work|didn'?t work|isn'?t working|not working|try again|you (?:broke|missed|forgot)|revert|undo|instead of|wrong)\b",
    )
    .expect("static pattern")
});
static REQUIREMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:must|should|shouldn'?t|needs? to|has to|have to|ensure|make sure|never|always|without|expected?|don'?t|do not)\b",
    )
    .expect("static pattern")
});
static LIST_ITEM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:[-*+]|\d+[.)])\s+(?:\[[ xX]\]\s+)?(.+)$").expect("static pattern")
});
static CHECK_COMMAND: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:cargo (?:\+\S+ )?(?:test|nextest|clippy|check|build|fmt)|(?:npm|pnpm|yarn|bun)(?: run)? (?:test|lint|build|check|typecheck)|(?:uv run |python3? -m )?(?:pytest|mypy|ruff)|go (?:test|vet|build)|make (?:test|check|lint)|just (?:test|check|lint)|(?:npx |bunx )?(?:tsc|vitest|jest)|zig build|ctest|\./check)(?:\s|$)",
    )
    .expect("static pattern")
});
static PATCH_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?m)^(?:\*\*\* (?:(?:Add|Update|Delete) File|Move to): |\+\+\+ b/|--- a/)(.+?)\s*$",
    )
    .expect("static pattern")
});

struct Message {
    id: Option<String>,
    user: bool,
    text: String,
}

struct ToolCall {
    kind: String,
    target: String,
    command: Option<String>,
    paths: Vec<String>,
    /// Unsanitized error text; `None` when the call did not fail.
    error: Option<String>,
    finished: bool,
}

#[derive(Default)]
struct Transcript {
    prompts: Vec<String>,
    tools: Vec<ToolCall>,
    /// Paths recorded by v1 snapshot parts rather than by a tool call.
    snapshot_paths: Vec<String>,
    message_errors: Vec<String>,
}

/// Inspect a v1 or v2 session without writing to the database.
pub fn inspect_session(db_path: impl AsRef<Path>, session_id: &str) -> Result<MineSessionDetail> {
    let conn = crate::db::open(db_path.as_ref())?;
    // A live assistant may append parts between our two reads. Hold a single
    // WAL snapshot only while collecting the transcript.
    conn.execute_batch("BEGIN DEFERRED")?;
    let (schema, mut session) = crate::scanner::lookup(&conn, session_id)?;
    let transcript = load(&conn, &schema, session_id)
        .with_context(|| format!("reading transcript of session {session_id}"))?;
    conn.execute_batch("ROLLBACK")?;
    // The scanner estimates these; the full transcript gives exact totals.
    session.tool_calls = transcript.tools.len() as u64;
    session.retries = count_retries(&transcript.tools) as u64;

    let errors = collect_errors(&transcript);
    let diffs = touched_paths(&transcript, &session.directory);
    let draft = render_draft(&session.title, &transcript, &diffs);
    Ok(MineSessionDetail {
        session,
        errors,
        diffs,
        draft_preview: Some(draft),
    })
}

fn load(conn: &Connection, schema: &Schema, session_id: &str) -> Result<Transcript> {
    let mut out = Transcript::default();
    let mut messages = Vec::new();
    let mut inline_tools = Vec::new();

    if readable(schema, schema.messages) {
        let table = schema.messages;
        let kind = column(schema, table, "type");
        let id = column(schema, table, "id");
        let order = order_by(schema, table, &["seq", "time_created", "id"]);
        let mut stmt = conn.prepare(&format!(
            "SELECT {id}, {kind}, data FROM {table} WHERE session_id = ?1 ORDER BY {order}"
        ))?;
        let mut rows = stmt.query([session_id])?;
        while let Some(row) = rows.next()? {
            let kind: Option<String> = row.get(1)?;
            let data = json(row.get(2)?);
            let role = kind.as_deref().or_else(|| data["role"].as_str());
            let user = role == Some("user");
            if let Some(error) = error_text(&data["error"]) {
                out.message_errors.push(error);
            }
            for item in data["content"].as_array().into_iter().flatten() {
                if item["type"] == "tool" {
                    inline_tools.push((messages.len(), tool_id(item), tool_call(item)));
                }
            }
            messages.push(Message {
                id: row.get(0)?,
                user,
                text: if user {
                    data["text"].as_str().unwrap_or_default().to_owned()
                } else {
                    String::new()
                },
            });
        }
    }

    let positions: HashMap<String, usize> = messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| Some((message.id.clone()?, index)))
        .collect();
    let mut tools = Vec::new();
    let mut part_ids = HashSet::new();
    let mut part_messages = HashSet::new();
    if readable(schema, schema.parts) {
        let table = schema.parts;
        let kind = column(schema, table, "type");
        let message_id = column(schema, table, "message_id");
        // V1's session index is ordered by rowid, v2's by message and
        // ordinal. Don't sort the large tool payloads in SQLite.
        let order = if table == "part" {
            "rowid".to_owned()
        } else {
            order_by(schema, table, &["message_id", "ordinal", "id"])
        };
        let mut stmt = conn.prepare(&format!(
            "SELECT {message_id}, {kind}, data FROM {table} WHERE session_id = ?1 ORDER BY {order}"
        ))?;
        let mut rows = stmt.query([session_id])?;
        while let Some(row) = rows.next()? {
            let position = row
                .get::<_, Option<String>>(0)?
                .and_then(|id| positions.get(&id).copied());
            let kind: Option<String> = row.get(1)?;
            let data = json(row.get(2)?);
            match kind.as_deref().or_else(|| data["type"].as_str()) {
                Some("tool") => {
                    let position = position.unwrap_or(usize::MAX);
                    part_ids.extend(tool_id(&data));
                    part_messages.insert(position);
                    tools.push((position, tool_call(&data)));
                }
                Some("patch") => out.snapshot_paths.extend(
                    data["files"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|file| file.as_str().map(str::to_owned)),
                ),
                Some("text") if data["synthetic"] != true && data["ignored"] != true => {
                    if let (Some(index), Some(text)) = (position, data["text"].as_str())
                        && messages[index].user
                    {
                        let prompt = &mut messages[index].text;
                        if !prompt.is_empty() {
                            prompt.push('\n');
                        }
                        prompt.push_str(text);
                    }
                }
                _ => {}
            }
        }
    }

    // Migrated v2 messages keep tools inline in `content`, newer ones use part rows.
    // A session can hold both, so skip only the calls that a part row already covers.
    tools.extend(
        inline_tools
            .into_iter()
            .filter(|(position, id, _)| match id {
                Some(id) => !part_ids.contains(id),
                None => !part_messages.contains(position),
            })
            .map(|(position, _, tool)| (position, tool)),
    );
    // Part ordinals restart per message, so message order decides first.
    tools.sort_by_key(|(position, _)| *position);
    out.tools = tools.into_iter().map(|(_, tool)| tool).collect();
    out.prompts = messages
        .into_iter()
        .filter(|message| message.user)
        .map(|message| {
            sanitize(&INJECTED.replace_all(&message.text, ""))
                .trim()
                .to_owned()
        })
        .filter(|text| !text.is_empty())
        .collect();
    Ok(out)
}

/// Partial databases may lack a table or the columns needed to scope it.
fn readable(schema: &Schema, table: &str) -> bool {
    schema.has(table, "session_id") && schema.has(table, "data")
}

fn column<'a>(schema: &Schema, table: &str, name: &'a str) -> &'a str {
    if schema.has(table, name) {
        name
    } else {
        "NULL"
    }
}

fn order_by(schema: &Schema, table: &str, candidates: &[&str]) -> String {
    let mut columns: Vec<&str> = candidates
        .iter()
        .copied()
        .filter(|name| schema.has(table, name))
        .collect();
    if columns.is_empty() {
        columns.push("rowid");
    }
    columns.join(", ")
}

/// Unreadable payloads become null so one bad row cannot hide a whole session.
fn json(data: Option<String>) -> Value {
    data.and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null)
}

fn error_text(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        other => other["message"]
            .as_str()
            .or_else(|| other["data"]["message"].as_str())
            .or_else(|| other["type"].as_str())
            .or_else(|| other["name"].as_str())
            .map(str::to_owned),
    }
}

fn output_text(state: &Value) -> String {
    if let Some(text) = state["output"].as_str() {
        return text.to_owned();
    }
    state["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_id(data: &Value) -> Option<String> {
    ["id", "callID"]
        .iter()
        .find_map(|key| data[*key].as_str())
        .map(str::to_owned)
}

fn tool_call(data: &Value) -> ToolCall {
    let state = &data["state"];
    let input = &state["input"];
    let kind = data["name"]
        .as_str()
        .or_else(|| data["tool"].as_str())
        .unwrap_or("unknown")
        .to_owned();
    let status = state["status"].as_str().unwrap_or("completed");
    let exit = ["exit", "exitCode", "exit_code"]
        .iter()
        .find_map(|key| state["metadata"][*key].as_i64())
        .filter(|code| *code != 0);
    let error = if status == "error" {
        Some(error_text(&state["error"]).unwrap_or_else(|| output_text(state)))
    } else {
        exit.map(|code| format!("exit {code}: {}", tail(&sanitize(&output_text(state)))))
    };

    let path = ["path", "filePath", "file_path"]
        .iter()
        .find_map(|key| input[*key].as_str());
    let command = input["command"].as_str().map(str::to_owned);
    let patch = input["patchText"]
        .as_str()
        .or_else(|| input["patch"].as_str());
    let mut paths: Vec<String> = patch
        .into_iter()
        .flat_map(|text| PATCH_PATH.captures_iter(text))
        .map(|captures| captures[1].to_owned())
        .collect();
    if matches!(
        kind.as_str(),
        "read" | "edit" | "write" | "multiedit" | "patch"
    ) {
        paths.extend(path.map(str::to_owned));
    }
    ToolCall {
        target: path
            .map(str::to_owned)
            .or_else(|| command.clone())
            .or_else(|| paths.first().cloned())
            .unwrap_or_default(),
        kind,
        command,
        paths,
        error,
        finished: status == "completed",
    }
}

fn tail(text: &str) -> String {
    let text = text.trim();
    let skip = text.chars().count().saturating_sub(MAX_ERROR_CHARS);
    if skip == 0 {
        text.to_owned()
    } else {
        format!("...{}", text.chars().skip(skip).collect::<String>())
    }
}

fn head(text: &str, limit: usize) -> String {
    let text = text.trim();
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}...", text[..end].trim_end()),
        None => text.to_owned(),
    }
}

fn collect_errors(transcript: &Transcript) -> Vec<String> {
    let mut seen = HashSet::new();
    let tools = transcript
        .tools
        .iter()
        .filter_map(|tool| Some((tool.kind.as_str(), tool.error.as_deref()?)));
    let messages = transcript
        .message_errors
        .iter()
        .map(|error| ("assistant", error.as_str()));
    tools
        .chain(messages)
        .map(|(kind, error)| {
            // Room for the exit prefix, since that text is already cut to its tail.
            let snippet = head(&sanitize(error), MAX_ERROR_CHARS + 32);
            format!("[{}] {snippet}", sanitize(kind))
        })
        .filter(|snippet| seen.insert(snippet.clone()))
        .take(MAX_ERRORS)
        .collect()
}

fn touched_paths(transcript: &Transcript, directory: &Path) -> Vec<String> {
    // The scanner may hand back an already redacted directory, so compare redacted forms.
    let directory = sanitize(&directory.to_string_lossy());
    let mut seen = HashSet::new();
    transcript
        .tools
        .iter()
        .filter(|tool| tool.finished && tool.error.is_none())
        .flat_map(|tool| &tool.paths)
        .chain(&transcript.snapshot_paths)
        .map(|path| {
            let path = sanitize(path);
            match Path::new(&path).strip_prefix(&directory) {
                Ok(relative) => relative.to_string_lossy().into_owned(),
                Err(_) => path,
            }
        })
        .filter(|path| !path.is_empty() && seen.insert(path.clone()))
        .collect()
}

/// Calls that repeat the kind and target of a call that failed earlier.
fn count_retries(tools: &[ToolCall]) -> usize {
    let mut failed = HashSet::new();
    let mut retries = 0;
    for tool in tools.iter().filter(|tool| !tool.target.is_empty()) {
        let key = (tool.kind.as_str(), tool.target.as_str());
        if failed.remove(&key) {
            retries += 1;
        }
        if tool.error.is_some() {
            failed.insert(key);
        }
    }
    retries
}

fn acceptance_criteria(prompts: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for prompt in prompts {
        // Fenced blocks are usually pasted logs or code, not requirements.
        for line in FENCED.replace_all(prompt, "").lines() {
            let item = LIST_ITEM.captures(line).map(|c| c[1].trim().to_owned());
            let candidates = match item {
                Some(item) => vec![item],
                None => line
                    .split_inclusive(['.', '!', '?', ';'])
                    .fold(Vec::<String>::new(), |mut sentences, piece| {
                        // Only split where whitespace follows, so `foo.rs` stays whole.
                        match sentences.last_mut() {
                            Some(last) if !piece.starts_with(char::is_whitespace) => {
                                last.push_str(piece);
                            }
                            _ => sentences.push(piece.to_owned()),
                        }
                        sentences
                    })
                    .into_iter()
                    .filter(|sentence| {
                        REQUIREMENT.is_match(sentence) && !sentence.trim_end().ends_with('?')
                    })
                    .collect(),
            };
            for candidate in candidates {
                let text = head(&candidate, MAX_CRITERION_CHARS);
                if text.chars().count() >= 8 && seen.insert(text.to_lowercase()) {
                    out.push(text);
                    if out.len() == MAX_CRITERIA {
                        return out;
                    }
                }
            }
        }
    }
    out
}

/// Known test, lint and build commands that succeeded in the session.
fn check_commands(tools: &[ToolCall]) -> Vec<String> {
    let mut seen = HashSet::new();
    tools
        .iter()
        .filter(|tool| tool.finished && tool.error.is_none())
        .filter_map(|tool| tool.command.as_deref())
        .flat_map(|command| command.split(['\n', ';']))
        .flat_map(|command| command.split("&&"))
        .filter_map(|command| {
            let command = command.split('|').next()?.split("2>").next()?.trim();
            (CHECK_COMMAND.is_match(command) && command.len() <= 160 && !command.contains('`'))
                .then(|| sanitize(command))
        })
        .filter(|command| seen.insert(command.clone()))
        .take(MAX_CHECKS)
        .collect()
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn render_draft(title: &str, transcript: &Transcript, paths: &[String]) -> String {
    let prompts = &transcript.prompts;
    let title = one_line(title);
    let title = if title.is_empty() {
        "Untitled session"
    } else {
        &title
    };
    let mut out = format!("# {title}\n\n## Goal\n\n");
    match prompts.first() {
        Some(goal) => out.push_str(&head(goal, MAX_GOAL_CHARS)),
        None => out.push_str(title),
    }
    // A truncated or unbalanced fence would swallow the rest of the document.
    if out.matches("```").count() % 2 == 1 {
        out.push_str("\n```");
    }
    out.push_str("\n\n");

    let follow_ups = prompts.get(1..).unwrap_or_default();
    let corrections = follow_ups
        .iter()
        .filter(|prompt| CORRECTION.is_match(prompt))
        .count();
    if !follow_ups.is_empty() {
        out.push_str("## Follow-up requests\n\n");
        for prompt in follow_ups.iter().take(MAX_FOLLOW_UPS) {
            let label = if CORRECTION.is_match(prompt) {
                "Correction: "
            } else {
                ""
            };
            let text = head(&one_line(prompt), MAX_FOLLOW_UP_CHARS);
            let _ = writeln!(out, "- {label}{text}");
        }
        if follow_ups.len() > MAX_FOLLOW_UPS {
            let _ = writeln!(
                out,
                "- ({} more omitted)",
                follow_ups.len() - MAX_FOLLOW_UPS
            );
        }
        out.push('\n');
    }

    out.push_str("## Acceptance criteria\n\n");
    let criteria = acceptance_criteria(prompts);
    let checks = check_commands(&transcript.tools);
    if criteria.is_empty() {
        out.push_str("- [ ] The behavior described in the goal is implemented.\n");
    }
    for criterion in &criteria {
        let _ = writeln!(out, "- [ ] {criterion}");
    }
    for check in &checks {
        let _ = writeln!(out, "- [ ] `{check}` succeeds.");
    }

    let mut counts = BTreeMap::<String, usize>::new();
    for tool in &transcript.tools {
        *counts.entry(sanitize(&tool.kind)).or_default() += 1;
    }
    let failed = transcript
        .tools
        .iter()
        .filter(|t| t.error.is_some())
        .count();
    let _ = write!(
        out,
        "\n## Session evidence\n\n- User prompts: {}\n- Corrections: {corrections}\n- Failed tool calls: {failed}\n- Retried after failure: {}\n- Tool calls: {}\n",
        prompts.len(),
        count_retries(&transcript.tools),
        transcript.tools.len(),
    );
    for (kind, count) in &counts {
        let _ = writeln!(out, "  - `{kind}`: {count}");
    }
    let _ = writeln!(out, "- Touched paths: {}", paths.len());
    for path in paths.iter().take(MAX_DRAFT_PATHS) {
        let _ = writeln!(out, "  - `{path}`");
    }
    if paths.len() > MAX_DRAFT_PATHS {
        let _ = writeln!(out, "  - ({} more omitted)", paths.len() - MAX_DRAFT_PATHS);
    }
    out
}
