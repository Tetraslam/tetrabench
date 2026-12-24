//! Trial inspector: step timeline, selected step, verifier gates and diff.

use std::borrow::Cow;

use opentui::prelude::Color;
use serde_json::Value;
use tb_core::{AtifStep, StepKind};

use super::matrix::{
    Row, beside, char_cols, cols, count, duration, find_ci, first_line, fit, live, money,
    printable, pulse, rule, status_color, wall_ms, window,
};
use crate::app::{Line, State};

const SPLIT_MIN_WIDTH: usize = 100;
/// Bound on wrapped lines per frame, so a huge tool output cannot stall it.
const MAX_DETAIL_LINES: usize = 4000;

/// Rows `j`/`k` can reach: matching steps, or matching diff lines.
pub(crate) fn len(s: &State) -> usize {
    let terms = terms(s);
    if s.patch {
        diff_lines(&s.trace.diff)
            .filter(|l| matches_all(&terms, |t| find_ci(l.text, t).is_some()))
            .count()
    } else {
        s.trace
            .steps
            .iter()
            .filter(|x| step_matches(x, &terms))
            .count()
    }
}

pub(crate) fn render(s: &State, width: usize, height: usize) -> Vec<Line> {
    let p = s.palette();
    let Some(trial) = s.trial() else {
        let mut lines = vec![
            Row::new(width, p.ink).put("no trial open", p.ink).done(),
            Row::new(width, p.ink)
                .put("press enter on a matrix cell to inspect its trace", p.muted)
                .done(),
        ];
        lines.truncate(height);
        return lines;
    };
    let mut title = Row::new(width, p.ink);
    let mut facts = vec![duration(wall_ms(trial)), money(trial.cost_usd)];
    if !trial.cost_source.is_empty() {
        facts.push(trial.cost_source.clone());
    }
    facts.push(format!("{} in", count(trial.tokens_in)));
    facts.push(format!("{} out", count(trial.tokens_out)));
    if live(trial) {
        title.put(pulse(s), p.accent).put(" ", p.ink);
    }
    title
        .put(trial.status.as_str(), status_color(s, trial.status))
        .put("  ", p.ink)
        .put(&trial.task_id, p.ink)
        .put("  ", p.ink)
        .put(&trial.model, p.muted)
        .put(&format!("  attempt {}", trial.attempt), p.muted);
    let facts = facts.join("  ");
    if title.used() + 2 + cols(&facts) <= width {
        title.right(&facts, p.muted);
    }
    let mut lines = vec![title.done()];

    let terms = terms(s);
    let rest = height.saturating_sub(3);
    let (shown, total, body) = if s.patch {
        diff_body(s, &terms, width, rest)
    } else {
        timeline_body(s, &terms, width, rest)
    };
    let mut tabs = Row::new(width, p.ink);
    let (on, off) = (p.accent, p.muted);
    let (added, removed) = diff_stat(&s.trace.diff);
    tabs.put(
        &format!("timeline {}", s.trace.steps.len()),
        if s.patch { off } else { on },
    )
    .put("   ", p.ink)
    .put("diff", if s.patch { on } else { off })
    .put(&format!(" +{added}"), p.pass)
    .put(&format!(" -{removed}"), p.fail);
    if !terms.is_empty() {
        tabs.put("   /", p.muted)
            .put(&s.query, p.warn)
            .put(&format!("  {shown} of {total}"), p.muted);
    }
    if !s.patch && live(trial) {
        let (text, color) = if s.follow {
            ("following", p.accent)
        } else {
            ("follow off", p.muted)
        };
        if tabs.used() + 2 + cols(text) <= width {
            tabs.right(text, color);
        }
    }
    lines.push(tabs.done());
    lines.push(rule(width, p.muted));
    lines.extend(body);
    lines.truncate(height);
    lines
}

fn terms(s: &State) -> Vec<String> {
    s.query.split_whitespace().map(str::to_lowercase).collect()
}

/// Every word must occur, as in an FTS5 query.
fn matches_all(terms: &[String], has: impl Fn(&str) -> bool) -> bool {
    terms.iter().all(|t| has(t))
}

fn step_matches(step: &AtifStep, terms: &[String]) -> bool {
    matches_all(terms, |t| {
        let hit = |text: &str| find_ci(text, t).is_some();
        hit(kind_label(step.kind()))
            || step.reasoning_content.as_deref().is_some_and(hit)
            || value_has(&step.message, &hit)
            || step
                .tool_calls
                .iter()
                .any(|c| hit(&c.function_name) || value_has(&c.arguments, &hit))
            || step
                .observation
                .iter()
                .flat_map(|o| &o.results)
                .any(|r| value_has(&r.content, &hit))
    })
}

fn value_has(value: &Value, hit: &impl Fn(&str) -> bool) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => hit(if *b { "true" } else { "false" }),
        Value::Number(n) => hit(&n.to_string()),
        Value::String(text) => hit(text),
        Value::Array(items) => items.iter().any(|v| value_has(v, hit)),
        Value::Object(map) => map.iter().any(|(k, v)| hit(k) || value_has(v, hit)),
    }
}

fn kind_label(kind: StepKind) -> &'static str {
    match kind {
        StepKind::Thinking => "think",
        StepKind::ToolCall => "tool",
        StepKind::ToolResult => "result",
        StepKind::Assistant => "agent",
        StepKind::System => "system",
        StepKind::User => "user",
        StepKind::Error => "error",
    }
}

fn kind_color(s: &State, kind: StepKind) -> Color {
    let p = s.palette();
    match kind {
        StepKind::ToolCall => p.accent,
        StepKind::Assistant | StepKind::User => p.ink,
        StepKind::Error => p.fail,
        StepKind::Thinking | StepKind::ToolResult | StepKind::System => p.muted,
    }
}

/// Text of a message or observation, which may be a list of content parts.
fn value_text(value: &Value) -> Cow<'_, str> {
    match value {
        Value::Null => "".into(),
        Value::String(text) => text.into(),
        Value::Array(parts) => parts
            .iter()
            .map(|part| match part.get("text").and_then(Value::as_str) {
                Some(text) => text.to_owned(),
                None => match part.get("type").and_then(Value::as_str) {
                    Some(kind) => format!("[{kind}]"),
                    None => part.to_string(),
                },
            })
            .collect::<Vec<_>>()
            .join("\n")
            .into(),
        other => serde_json::to_string_pretty(other)
            .unwrap_or_else(|_| other.to_string())
            .into(),
    }
}

/// The argument that identifies a call at a glance.
fn args_summary(args: &Value) -> String {
    const KEYS: [&str; 9] = [
        "command",
        "cmd",
        "file_path",
        "filePath",
        "path",
        "pattern",
        "query",
        "url",
        "description",
    ];
    let key = KEYS
        .iter()
        .find_map(|k| args.get(k).and_then(Value::as_str));
    match (key, args) {
        (Some(text), _) => first_line(text).to_owned(),
        (None, Value::String(text)) => first_line(text).to_owned(),
        (None, Value::Null) => String::new(),
        (None, Value::Object(map)) if map.is_empty() => String::new(),
        _ => args.to_string(),
    }
}

fn step_summary(step: &AtifStep) -> String {
    if let Some(call) = step.tool_calls.first() {
        let more = match step.tool_calls.len() {
            1 => String::new(),
            n => format!("(+{} calls) ", n - 1),
        };
        return format!(
            "{} {more}{}",
            call.function_name,
            args_summary(&call.arguments)
        );
    }
    let message = value_text(&step.message);
    let text = first_line(&message);
    if !text.is_empty() {
        return text.to_owned();
    }
    if let Some(result) = step.observation.iter().flat_map(|o| &o.results).next() {
        return first_line(&value_text(&result.content)).to_owned();
    }
    first_line(step.reasoning_content.as_deref().unwrap_or_default()).to_owned()
}

type Body = (usize, usize, Vec<Line>);

fn timeline_body(s: &State, terms: &[String], width: usize, height: usize) -> Body {
    let p = s.palette();
    let total = s.trace.steps.len();
    let steps: Vec<_> = s
        .trace
        .steps
        .iter()
        .filter(|x| step_matches(x, terms))
        .collect();
    let running = s.trial().is_some_and(live);
    let mut gates = gate_lines(s, false);
    if steps.is_empty() {
        let text = match (total, running) {
            (0, true) => "waiting for the first step",
            (0, false) => "no steps recorded for this trial",
            _ => "no step matches the search",
        };
        let mut lines = vec![Row::new(width, p.ink).put(text, p.muted).done(), Vec::new()];
        lines.extend(gate_pane(s, gates, width, height.saturating_sub(2)));
        return (0, total, lines);
    }
    // Stick to the bottom only while new steps can still arrive.
    let last = steps.len() - 1;
    let current = if s.follow && running {
        last
    } else {
        s.row.min(last)
    };

    let split = width >= SPLIT_MIN_WIDTH;
    let list_width = if split {
        (width * 2 / 5).clamp(44, 72)
    } else {
        width
    };
    let list_height = if split {
        height
    } else {
        (height * 2 / 5).max(1)
    };
    let mut list = Vec::new();
    for i in window(current, steps.len(), list_height) {
        let (step, on) = (steps[i], i == current);
        let kind = step.kind();
        let time = step
            .extra
            .as_ref()
            .and_then(|e| e.duration_ms)
            .map(duration)
            .unwrap_or_default();
        let mut row = Row::new(list_width.saturating_sub(cols(&time) + 1), p.ink);
        row.put(if on { "▌" } else { " " }, p.accent)
            .put(&format!("{:>4} ", step.step_id), p.muted)
            .put(&format!("{:<7}", kind_label(kind)), kind_color(s, kind))
            .put_marked(
                &step_summary(step),
                if on { p.accent } else { p.ink },
                p.warn,
                terms,
            );
        let used = row.used();
        let mut line = row.done();
        if !time.is_empty() && list_width > cols(&time) {
            line.push((" ".repeat(list_width - used - cols(&time)), p.muted));
            line.push((time, p.muted));
        }
        list.push(line);
    }

    let side_width = if split { width - list_width - 3 } else { width };
    let side_height = if split {
        height
    } else {
        height.saturating_sub(list.len() + 1)
    };
    // Gates are guaranteed 2/5 of the pane and take any rows the step leaves over.
    let wanted = if gates.is_empty() { 0 } else { gates.len() + 1 };
    let reserved = wanted.min(side_height * 2 / 5);
    let mut side = detail_pane(s, steps[current], terms, side_width, side_height - reserved);
    let gate_height = wanted.min(side_height - side.len());
    if wanted > gate_height {
        gates = gate_lines(s, true);
    }
    if gate_height > 1 {
        side.resize(side_height - gate_height, Vec::new());
        side.push(rule(side_width, p.muted));
        side.extend(gate_pane(s, gates, side_width, gate_height - 1));
    }
    let lines = if split {
        beside(list, side, list_width, height, p.muted)
    } else {
        list.push(rule(width, p.muted));
        list.extend(side);
        list
    };
    (steps.len(), total, lines)
}

fn detail_pane(
    s: &State,
    step: &AtifStep,
    terms: &[String],
    width: usize,
    height: usize,
) -> Vec<Line> {
    let p = s.palette();
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let kind = step.kind();
    let mut head = Row::new(width, p.ink);
    head.put(&format!("step {}  ", step.step_id), p.ink)
        .put(kind_label(kind), kind_color(s, kind));
    if let Some(ms) = step.extra.as_ref().and_then(|e| e.duration_ms) {
        head.put(&format!("  {}", duration(ms)), p.muted);
    }
    if let Some(m) = &step.metrics {
        for (n, unit) in [
            (m.prompt_tokens, "in"),
            (m.cached_tokens, "cached"),
            (m.completion_tokens, "out"),
        ] {
            if let Some(n) = n {
                head.put(&format!("  {} {unit}", count(n)), p.muted);
            }
        }
        if let Some(cost) = m.cost_usd {
            head.put(&format!("  {}", money(cost)), p.muted);
        }
    }
    let mut lines = vec![head.done()];

    let mut text = Wrapped {
        lines: Vec::new(),
        width,
    };
    if let Some(reasoning) = step.reasoning_content.as_deref().filter(|r| !r.is_empty()) {
        text.section("reasoning", p.muted);
        text.push(reasoning, p.muted);
    }
    let message = value_text(&step.message);
    if !message.is_empty() {
        if !text.lines.is_empty() {
            text.section("message", p.muted);
        }
        text.push(
            &message,
            if kind == StepKind::Error {
                p.fail
            } else {
                p.ink
            },
        );
    }
    let results = || step.observation.iter().flat_map(|o| &o.results);
    for call in &step.tool_calls {
        text.section(&call.function_name, p.accent);
        match &call.arguments {
            Value::Object(args) => {
                for (key, value) in args {
                    let value = value_text(value);
                    // Multiline values start on their own line to keep indentation.
                    if value.contains('\n') {
                        text.push(&format!("{key}:"), p.muted);
                        text.push(&value, p.ink);
                    } else {
                        text.push(&format!("{key}: {value}"), p.ink);
                    }
                }
            }
            other => text.push(&value_text(other), p.ink),
        }
        for r in results().filter(|r| r.source_call_id.as_ref() == Some(&call.tool_call_id)) {
            text.section("output", p.muted);
            text.push(&value_text(&r.content), p.ink);
        }
    }
    for r in results().filter(|r| {
        !step
            .tool_calls
            .iter()
            .any(|c| r.source_call_id.as_ref() == Some(&c.tool_call_id))
    }) {
        text.section("output", p.muted);
        text.push(&value_text(&r.content), p.ink);
    }
    if text.lines.is_empty() {
        text.push("empty step", p.muted);
    }

    // Open at the first match so a hit deep in an output is visible.
    let capped = text.lines.len() >= MAX_DETAIL_LINES;
    let text = text.lines;
    let room = height - 1;
    let hit = text
        .iter()
        .position(|(l, _)| terms.iter().any(|t| find_ci(l, t).is_some()))
        .unwrap_or(0);
    let overflow = text.len() > room;
    let body = room.saturating_sub(usize::from(overflow));
    let start = s
        .detail_scroll
        .get()
        .unwrap_or_else(|| hit.saturating_sub(2))
        .min(text.len().saturating_sub(body));
    s.detail_scroll.set(Some(start));
    for (line, color) in text.iter().skip(start).take(body) {
        lines.push(
            Row::new(width, p.ink)
                .put_marked(line, *color, p.warn, terms)
                .done(),
        );
    }
    if overflow && room > 0 {
        let below = text.len().saturating_sub(start + body);
        let plus = if capped { "+" } else { "" };
        let note = match (start, below) {
            (0, b) => format!("{b}{plus} more lines"),
            (a, 0) => format!("{a} lines above"),
            (a, b) => format!("{a} lines above, {b}{plus} below"),
        };
        lines.push(Row::new(width, p.ink).put(&note, p.muted).done());
    }
    lines
}

struct Wrapped {
    lines: Vec<(String, Color)>,
    width: usize,
}

impl Wrapped {
    fn section(&mut self, label: &str, color: Color) {
        if !self.lines.is_empty() {
            self.lines.push((String::new(), color));
        }
        self.push(label, color);
    }
    fn push(&mut self, text: &str, color: Color) {
        for line in text.trim_end().lines() {
            let room = MAX_DETAIL_LINES.saturating_sub(self.lines.len());
            if room == 0 {
                return;
            }
            let wrapped = wrap(line, self.width, room);
            self.lines.extend(wrapped.into_iter().map(|l| (l, color)));
        }
    }
}

/// Breaks at the last space in the second half of a line, else mid-word.
fn wrap(line: &str, width: usize, max_lines: usize) -> Vec<String> {
    let mut out = Vec::new();
    let (mut current, mut used) = (String::new(), 0);
    for c in printable(line) {
        let w = char_cols(c);
        if used + w > width && !current.is_empty() {
            if out.len() + 1 >= max_lines {
                break;
            }
            let split = current
                .rfind(' ')
                .map(|i| i + 1)
                .filter(|&i| i < current.len() && cols(&current[..i]) * 2 > width);
            let carry = split.map(|i| current.split_off(i)).unwrap_or_default();
            out.push(std::mem::replace(&mut current, carry));
            used = cols(&current);
        }
        current.push(c);
        used += w;
    }
    out.push(current);
    out
}

/// Verifier verdict, failed gates first, then metrics and notes.
/// `compact` drops the column header, leaving short panes to the gates.
fn gate_lines(s: &State, compact: bool) -> Vec<Line> {
    let p = s.palette();
    let Some(trial) = s.trial() else {
        return Vec::new();
    };
    // Rendered wide here, then refitted to the pane by `gate_pane`.
    let row = || Row::new(4096, p.ink);
    let mut lines = Vec::new();
    if let Some(error) = trial.error.as_deref().filter(|e| !e.is_empty()) {
        let mut line = row();
        line.put("error ", p.fail).put(first_line(error), p.ink);
        if let Some(code) = trial.exit_code {
            line.put(&format!("  exit {code}"), p.muted);
        }
        lines.push(line.done());
    }
    let Some(reward) = &trial.reward else {
        return lines;
    };
    let (verdict, color) = if reward.passed {
        ("pass", p.pass)
    } else {
        ("fail", p.fail)
    };
    let mut head = row();
    head.put("verifier ", p.muted)
        .put(verdict, color)
        .put(&format!("  reward {}", number(reward.reward)), p.ink)
        .put(&format!("  {}", reward.grader_kind), p.muted);
    if !reward.deterministic {
        head.put("  non-deterministic", p.warn);
    }
    lines.push(head.done());

    let mut gates: Vec<_> = reward.gates.iter().collect();
    gates.sort_by_key(|(_, g)| g.passed);
    let figure = |v: Option<f64>, unit: &Option<String>| match (v, unit) {
        (None, _) => "-".to_owned(),
        (Some(v), Some(unit)) => format!("{} {unit}", number(v)),
        (Some(v), None) => number(v),
    };
    let rows: Vec<_> = gates
        .iter()
        .map(|(name, g)| {
            (
                name.as_str(),
                figure(g.value, &g.unit),
                figure(g.threshold, &g.unit),
                *g,
            )
        })
        .collect();
    let size = |min: usize, max: usize, widths: &mut dyn Iterator<Item = usize>| {
        widths.max().unwrap_or(0).clamp(min, max)
    };
    let name_w = size(4, 28, &mut rows.iter().map(|r| cols(r.0)));
    let value_w = size(5, 16, &mut rows.iter().map(|r| cols(&r.1)));
    let limit_w = size(9, 16, &mut rows.iter().map(|r| cols(&r.2)));
    // Columns no gate reports are left out.
    let has_value = rows.iter().any(|r| r.3.value.is_some());
    let has_limit = rows.iter().any(|r| r.3.threshold.is_some());
    let value_end = 5 + name_w + if has_value { 2 + value_w } else { 0 };
    let limit_end = value_end + if has_limit { 2 + limit_w } else { 0 };
    if (has_value || has_limit) && !compact {
        let mut line = row();
        line.put("     gate", p.muted);
        if has_value {
            line.to(value_end - 5).put("value", p.muted);
        }
        if has_limit {
            line.to(limit_end - 9).put("threshold", p.muted);
        }
        lines.push(line.done());
    }
    for (name, value, limit, gate) in rows {
        let (mark, color) = if gate.passed {
            ("pass ", p.pass)
        } else {
            ("fail ", p.fail)
        };
        let mut line = row();
        line.put(mark, color).put(&fit(name, name_w), p.ink);
        if has_value {
            let value = fit(&value, value_w);
            line.to(value_end - cols(&value)).put(&value, p.ink);
        }
        if has_limit {
            let limit = fit(&limit, limit_w);
            line.to(limit_end - cols(&limit)).put(&limit, p.muted);
        }
        line.to(limit_end);
        if let Some(message) = gate.message.as_deref().filter(|m| !m.is_empty()) {
            line.put("  ", p.ink).put(first_line(message), p.muted);
        }
        lines.push(line.done());
    }
    for (name, value) in &reward.metrics {
        lines.push(
            row()
                .put(&format!("     {name} "), p.muted)
                .put(&number(*value), p.ink)
                .done(),
        );
    }
    if let Some(notes) = reward.notes.as_deref().filter(|n| !n.is_empty()) {
        lines.push(row().put(first_line(notes), p.muted).done());
    }
    lines
}

fn gate_pane(s: &State, gates: Vec<Line>, width: usize, height: usize) -> Vec<Line> {
    let p = s.palette();
    let total = gates.len();
    let keep = if total > height {
        height.saturating_sub(1)
    } else {
        total
    };
    let mut lines: Vec<_> = gates
        .into_iter()
        .take(keep)
        .map(|line| {
            let mut row = Row::new(width, p.ink);
            for (text, color) in &line {
                row.put(text, *color);
            }
            row.done()
        })
        .collect();
    if total > keep && height > 0 {
        lines.push(
            Row::new(width, p.ink)
                .put(&format!("{} more", total - keep), p.muted)
                .done(),
        );
    }
    lines
}

/// Up to three decimals without trailing zeros.
fn number(v: f64) -> String {
    if v != 0.0 && v.abs() < 0.001 {
        return format!("{v:.2e}");
    }
    let text = format!("{v:.3}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mark {
    File,
    Meta,
    Hunk,
    Add,
    Remove,
    Context,
}

#[derive(Clone, Copy, Debug)]
struct DiffLine<'a> {
    text: &'a str,
    mark: Mark,
    old: Option<u64>,
    new: Option<u64>,
    /// One-based index of the file this line belongs to.
    file: usize,
    path: &'a str,
}

/// Hunk line counts decide what is content, so a removed line that starts
/// with `--` is not mistaken for a file header.
fn diff_lines(diff: &str) -> impl Iterator<Item = DiffLine<'_>> {
    let (mut old, mut new, mut old_left, mut new_left) = (0, 0, 0u64, 0u64);
    let (mut file, mut path, mut git) = (0, "", false);
    diff.lines().map(move |text| {
        let (mut from, mut to) = (None, None);
        let in_hunk = old_left > 0 || new_left > 0;
        let mark = if in_hunk && !text.starts_with('\\') {
            let mark = match text.as_bytes().first() {
                Some(b'+') => Mark::Add,
                Some(b'-') => Mark::Remove,
                _ => Mark::Context,
            };
            if mark != Mark::Add {
                from = Some(old);
                old += 1;
                old_left = old_left.saturating_sub(1);
            }
            if mark != Mark::Remove {
                to = Some(new);
                new += 1;
                new_left = new_left.saturating_sub(1);
            }
            mark
        } else if let Some(((a, n), (b, m))) = hunk(text) {
            (old, old_left, new, new_left) = (a, n, b, m);
            Mark::Hunk
        } else if let Some(names) = text.strip_prefix("diff --git ") {
            file += 1;
            git = true;
            path = names.rsplit_once(" b/").map_or(names, |n| n.1);
            Mark::File
        } else {
            if !git && text.starts_with("--- ") {
                file += 1;
            }
            if let Some(name) = text.strip_prefix("+++ ").filter(|n| *n != "/dev/null") {
                path = name.strip_prefix("b/").unwrap_or(name);
            }
            Mark::Meta
        };
        DiffLine {
            text,
            mark,
            old: from,
            new: to,
            file,
            path,
        }
    })
}

/// `@@ -a,n +b,m @@` as `((a, n), (b, m))`.
fn hunk(text: &str) -> Option<((u64, u64), (u64, u64))> {
    let (old, rest) = text.strip_prefix("@@ -")?.split_once(" +")?;
    let new = rest.split_once(" @@")?.0;
    let range = |r: &str| match r.split_once(',') {
        Some((start, len)) => Some((start.parse().ok()?, len.parse().ok()?)),
        None => Some((r.parse().ok()?, 1)),
    };
    Some((range(old)?, range(new)?))
}

fn diff_stat(diff: &str) -> (usize, usize) {
    diff_lines(diff).fold((0, 0), |(a, r), l| match l.mark {
        Mark::Add => (a + 1, r),
        Mark::Remove => (a, r + 1),
        _ => (a, r),
    })
}

fn diff_body(s: &State, terms: &[String], width: usize, height: usize) -> Body {
    let p = s.palette();
    let (mut total, mut files) = (0, 0);
    let lines: Vec<_> = diff_lines(&s.trace.diff)
        .inspect(|l| {
            total += 1;
            files = l.file;
        })
        .filter(|l| matches_all(terms, |t| find_ci(l.text, t).is_some()))
        .collect();
    if lines.is_empty() {
        let text = match (total, s.trial().is_some_and(live)) {
            (0, true) => "the diff is captured when the agent finishes",
            (0, false) => "the agent left the workspace unchanged",
            _ => "no diff line matches the search",
        };
        return (
            0,
            total,
            vec![Row::new(width, p.ink).put(text, p.muted).done()],
        );
    }
    let current = s.row.min(lines.len() - 1);
    let at = lines[current];
    let mut out = vec![
        Row::new(width, p.ink)
            .put(&format!("file {}/{files}  ", at.file), p.muted)
            .put(at.path, p.ink)
            .done(),
    ];
    let digits = lines
        .iter()
        .flat_map(|l| [l.old, l.new])
        .flatten()
        .max()
        .unwrap_or(0)
        .to_string()
        .len()
        .max(3);
    let gutter = |n: Option<u64>| n.map_or(" ".repeat(digits), |n| format!("{n:>digits$}"));
    for i in window(current, lines.len(), height.saturating_sub(1)) {
        let l = &lines[i];
        let color = match l.mark {
            Mark::File | Mark::Context => p.ink,
            Mark::Meta => p.muted,
            Mark::Hunk => p.accent,
            Mark::Add => p.pass,
            Mark::Remove => p.fail,
        };
        out.push(
            Row::new(width, p.ink)
                .put(if i == current { "▌" } else { " " }, p.accent)
                .put(&format!("{} {} ", gutter(l.old), gutter(l.new)), p.muted)
                .put_marked(l.text, color, p.warn, terms)
                .done(),
        );
    }
    (lines.len(), total, out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tb_core::ToolCall;

    #[test]
    fn diff_counts_and_numbers_follow_hunks() {
        let diff = "diff --git a/q.sql b/q.sql\n--- a/q.sql\n+++ b/q.sql\n@@ -3,3 +3,3 @@ x\n keep\n--- old comment\n+++ new\n keep\n\\ No newline at end of file\ndiff --git a/n b/n\n--- /dev/null\n+++ b/n\n@@ -0,0 +1 @@\n+one\n";
        let lines: Vec<_> = diff_lines(diff).collect();
        assert_eq!(diff_stat(diff), (2, 1));
        assert_eq!((lines[5].mark, lines[5].old), (Mark::Remove, Some(4)));
        assert_eq!((lines[6].mark, lines[6].new), (Mark::Add, Some(4)));
        assert_eq!(lines[7].old, Some(5));
        assert_eq!((lines[13].file, lines[13].path), (2, "n"));
    }

    #[test]
    fn search_reads_every_part_of_a_step() {
        let mut step = AtifStep::new(1, StepKind::ToolResult, "Exit code 101");
        step.tool_calls.push(ToolCall {
            function_name: "bash".into(),
            arguments: json!({"command": "cargo test", "opts": {"n": 42}}),
            ..Default::default()
        });
        let has = |q: &str| {
            let terms: Vec<_> = q.split_whitespace().map(str::to_lowercase).collect();
            step_matches(&step, &terms)
        };
        assert!(has("") && has("BASH cargo") && has("exit 42"));
        assert!(!has("cargo missing"));
    }

    #[test]
    fn wrapping_is_lossless_and_bounded() {
        assert_eq!(wrap("hello wide world", 11, 9), ["hello wide ", "world"]);
        assert_eq!(wrap("abcdefgh", 3, 9), ["abc", "def", "gh"]);
        assert_eq!(wrap("abcdefgh", 3, 2).len(), 2);
        assert_eq!(wrap("", 3, 2), [""]);
    }

    #[test]
    fn numbers_drop_trailing_zeros() {
        assert_eq!(number(1.0), "1");
        assert_eq!(number(0.667), "0.667");
        assert_eq!(number(100.0), "100");
        assert_eq!(number(0.0), "0");
    }
}
