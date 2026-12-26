//! Trial inspector: step timeline, selected step, verifier gates and diff.

mod prompt;

use std::{borrow::Cow, cell::Cell, collections::BTreeSet};

use opentui::prelude::{Color, KeyEvent};
use serde_json::Value;
use tb_core::{AtifStep, StepKind, TrialRecord, TrialStatus};

use super::matrix::{
    Row, char_cols, cols, count, duration, find_ci, first_line, fit, live, money, printable,
    status_color, wall_ms, window,
};
use crate::app::{Line, State};
use crate::labels;

const OUTPUT_LIMIT: usize = 30;
const VIEWS: [&str; 4] = ["all", "calls", "think", "errors"];
const FILTERS: [&str; 4] = ["all", "live", "failed", "passed"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pane {
    Timeline,
    Prompt,
    Verifier,
    Logs,
}

#[derive(Debug)]
pub(crate) struct Options {
    pub preview: usize,
    pane: Pane,
    prompt_max: Cell<usize>,
    prompt_page: Cell<usize>,
    detail_page: Cell<usize>,
    view: usize,
    filter: usize,
    folded: BTreeSet<u64>,
    full_output: BTreeSet<u64>,
    pub info: bool,
    show_generated: bool,
    timestamps: bool,
    wall: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            preview: 2,
            pane: Pane::Timeline,
            prompt_max: Cell::default(),
            prompt_page: Cell::default(),
            detail_page: Cell::default(),
            view: 0,
            filter: 0,
            folded: BTreeSet::new(),
            full_output: BTreeSet::new(),
            info: false,
            show_generated: false,
            timestamps: false,
            wall: false,
        }
    }
}

impl Options {
    pub(crate) fn timeline(&self) -> bool {
        self.pane == Pane::Timeline
    }
    pub(crate) fn prompt(&self) -> bool {
        self.pane == Pane::Prompt
    }

    pub(crate) fn new_trial(&mut self) {
        self.folded.clear();
        self.full_output.clear();
        self.reset();
    }
    pub(crate) fn clear_filter(&mut self) {
        self.filter = 0;
    }
    pub(crate) fn reset(&mut self) {
        self.pane = Pane::Timeline;
        self.view = 0;
        self.show_generated = false;
        self.info = false;
    }
}

fn snapshot(s: &State) -> bool {
    !s.demo && (!s.connected || s.offline || s.data.from_disk)
}

pub(crate) fn accepts(s: &State, t: &TrialRecord) -> bool {
    match s.timeline.filter {
        1 => live(t),
        2 => matches!(
            t.status,
            TrialStatus::Failed | TrialStatus::Errored | TrialStatus::TimedOut
        ),
        3 => t.status == TrialStatus::Passed,
        _ => true,
    }
}

pub(crate) fn key(s: &mut State, key: &KeyEvent) -> bool {
    if s.timeline.info {
        if key.matches("escape") || key.matches("i") || key.matches("enter") {
            s.timeline.info = false;
        }
        return true;
    }
    if key.matches("i") && !s.picker && s.trial().is_some() {
        s.timeline.info = true;
    } else if s.picker && key.matches("escape") {
        s.timeline.clear_filter();
        s.picker = false;
    } else if key.matches("b") {
        s.picker = !s.picker;
    } else if s.patch && !s.picker && key.matches("g") {
        s.timeline.show_generated = !s.timeline.show_generated;
        s.follow = false;
        s.row = s.row.min(len(s).saturating_sub(1));
    } else if s.picker && key.matches("p") {
        s.timeline.filter = (s.timeline.filter + 1) % FILTERS.len();
        s.shift_rollout(0);
    } else if !s.picker
        && !s.patch
        && s.timeline.timeline()
        && (key.matches("pageup") || key.matches("pagedown"))
    {
        s.follow = false;
        let start = s.detail_scroll.get().unwrap_or_default();
        let page = s.timeline.detail_page.get().max(1);
        s.detail_scroll.set(Some(if key.matches("pageup") {
            start.saturating_sub(page)
        } else {
            start.saturating_add(page)
        }));
    } else if !s.picker
        && s.timeline.pane == Pane::Prompt
        && (key.matches("pageup") || key.matches("pagedown"))
    {
        let page = s.timeline.prompt_page.get();
        s.follow = false;
        s.row = if key.matches("pageup") {
            s.row.min(s.timeline.prompt_max.get()).saturating_sub(page)
        } else {
            s.row.saturating_add(page).min(s.timeline.prompt_max.get())
        };
    } else if key.matches("p")
        || key.matches("shift+v")
        || key.matches("shift+l")
        || key.matches("v")
        || (key.matches("escape")
            && !s.picker
            && s.query.is_empty()
            && s.timeline.pane != Pane::Timeline)
    {
        let pane = if key.matches("p") {
            Pane::Prompt
        } else if key.matches("shift+v") {
            Pane::Verifier
        } else if key.matches("shift+l") {
            Pane::Logs
        } else {
            Pane::Timeline
        };
        let filter = key.matches("v") && !s.patch && s.timeline.pane == Pane::Timeline;
        if filter {
            s.timeline.view = (s.timeline.view + 1) % VIEWS.len();
        }
        s.timeline.pane = if pane == s.timeline.pane {
            Pane::Timeline
        } else {
            pane
        };
        s.picker = false;
        s.patch = false;
        if !filter {
            s.query.clear();
            s.follow = match s.timeline.pane {
                Pane::Verifier | Pane::Prompt => false,
                Pane::Logs => true,
                Pane::Timeline => s.trial().is_some_and(live),
            };
        }
        s.row = 0;
        s.detail_scroll.set(None);
    } else if key.matches("d") || key.matches("f") {
        if key.matches("f") {
            s.timeline.reset();
        } else {
            s.timeline.pane = Pane::Timeline;
        }
        return false;
    } else if !s.picker
        && !s.patch
        && s.timeline.pane == Pane::Timeline
        && (key.matches("e") || key.matches("enter"))
    {
        s.detail_scroll.set(None);
        let target = visible_steps(s, &terms(s))
            .nth(s.row)
            .map(|step| (step.step_id, large_output(step)));
        if let Some((id, large)) = target
            && !s.timeline.folded.remove(&id)
            && !(large && s.timeline.full_output.insert(id))
        {
            s.timeline.folded.insert(id);
        }
    } else if key.matches("t") {
        (s.timeline.timestamps, s.timeline.wall) = match (s.timeline.timestamps, s.timeline.wall) {
            (false, _) => (true, false),
            (true, false) => (true, true),
            (true, true) => (false, false),
        };
    } else {
        return false;
    }
    true
}

fn visible_steps<'a>(s: &'a State, terms: &'a [String]) -> impl Iterator<Item = &'a AtifStep> {
    s.trace.steps.iter().filter(move |step| {
        let visible = match s.timeline.view {
            1 => step.kind() == StepKind::ToolCall || !step.tool_calls.is_empty(),
            2 => {
                step.kind() == StepKind::Thinking
                    || step
                        .reasoning_content
                        .as_deref()
                        .is_some_and(|r| !r.trim().is_empty())
            }
            3 => step.kind() == StepKind::Error,
            _ => true,
        };
        visible && step_matches(step, terms)
    })
}

/// Rows `j`/`k` can reach in the selected pane.
pub(crate) fn len(s: &State) -> usize {
    let terms = terms(s);
    if s.patch {
        patch_lines(s)
            .0
            .filter(|l| matches_all(&terms, |t| find_ci(l.text, t).is_some()))
            .count()
    } else if s.timeline.pane == Pane::Verifier {
        verifier_rows(s, &terms).1.len()
    } else if s.timeline.pane == Pane::Prompt {
        s.timeline.prompt_max.get() + 1
    } else if s.timeline.pane == Pane::Logs {
        log_rows(s, &terms)
            .map(|rows| rows.len())
            .into_iter()
            .max()
            .unwrap_or(0)
    } else {
        visible_steps(s, &terms).count()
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
    let elapsed = elapsed(s, trial);
    if s.timeline.info {
        let mut lines = header(s, trial, &elapsed, width);
        for (name, value) in [
            ("Run", &trial.run_id),
            ("Trial", &trial.trial_id),
            ("Model", &trial.model),
            ("Harness", &trial.harness),
            ("Engine", &trial.engine_kind),
        ] {
            lines.push(
                Row::new(width, p.ink)
                    .put(name, p.muted)
                    .to(14)
                    .put(value, p.ink)
                    .done(),
            );
        }
        if !s.patch
            && s.timeline.timeline()
            && let Some(step) = visible_steps(s, &terms(s)).nth(s.row)
        {
            let mut row = Row::new(width, p.ink);
            row.put(&format!("Step {}", step.step_id), p.muted).to(14);
            if let Some(timestamp) = &step.timestamp {
                row.put(timestamp, p.ink).put("   ", p.muted);
            }
            if let Some(ms) = step.extra.as_ref().and_then(|e| e.duration_ms) {
                row.put(&duration(ms), p.ink);
            }
            if let Some(m) = &step.metrics {
                for (n, unit) in [
                    (m.prompt_tokens, "in"),
                    (m.cached_tokens, "cached"),
                    (m.completion_tokens, "out"),
                ] {
                    if let Some(n) = n {
                        row.put(&format!("  {} {unit}", count(n)), p.ink);
                    }
                }
                if let Some(cost) = m.cost_usd {
                    row.put(&format!("  {}", money(cost)), p.ink);
                }
            }
            lines.push(row.done());
        }
        lines.extend(gate_pane(
            s,
            gate_lines(s, false),
            width,
            height.saturating_sub(lines.len()),
        ));
        return lines;
    }
    let mut title = Row::new(width, p.ink);
    title
        .put(&trial.task_id, p.ink)
        .put(&format!(" · #{}", trial.attempt), p.muted);
    if let Some(reason) = labels::reason(trial) {
        title.put("   ", p.muted).put(&reason, p.fail);
        if let Some(msg) = trial
            .reward
            .iter()
            .flat_map(|r| r.gates.values())
            .find(|g| !g.passed)
            .and_then(|g| g.message.as_deref())
        {
            title.put(": ", p.muted).put(first_line(msg), p.ink);
        }
    }
    let mut lines = vec![title.done()];
    let running = live(trial);
    let room = height.saturating_sub(1 + usize::from(running));
    if s.picker {
        lines.extend(picker(s, trial, width, (room / 3).min(6)));
    }
    let terms = terms(s);
    let rest = room.saturating_sub(lines.len());
    let (shown, total, body) = if s.patch {
        diff_body(s, &terms, width, rest)
    } else if s.timeline.pane == Pane::Verifier {
        verifier_body(s, &terms, width, rest)
    } else if s.timeline.pane == Pane::Prompt {
        prompt::body(s, trial, &terms, width, rest)
    } else if s.timeline.pane == Pane::Logs {
        log_body(s, &terms, width, rest)
    } else {
        timeline_body(s, &terms, width, rest)
    };
    let mut info = Row::new(width, p.ink);
    for (name, active) in [
        ("v Timeline", !s.patch && s.timeline.pane == Pane::Timeline),
        ("p Prompt", s.timeline.pane == Pane::Prompt),
        ("V Verifier", s.timeline.pane == Pane::Verifier),
        ("d Diff", s.patch),
        ("L Logs", s.timeline.pane == Pane::Logs),
    ] {
        info.put(if active { "› " } else { "  " }, p.accent)
            .put(name, if active { p.accent } else { p.muted })
            .put(" ", p.ink);
    }
    if s.patch {
        let (added, removed) = diff_stat(&s.trace.diff);
        info.put(&format!("+{added}"), p.muted)
            .put(&format!(" -{removed}  "), p.muted);
    } else if s.timeline.pane == Pane::Timeline {
        info.put(" filter: ", p.muted)
            .put(VIEWS[s.timeline.view], p.accent);
        if s.timeline.timestamps {
            info.put("  t ", p.muted).put(
                if s.timeline.wall {
                    "wall UTC"
                } else {
                    "relative"
                },
                p.ink,
            );
        }
    }
    if s.timeline.pane == Pane::Prompt {
        info.put(" j/k PgUp/PgDn scroll  Esc back", p.muted);
    } else if (s.patch || s.timeline.pane != Pane::Timeline) && terms.is_empty() {
        info.put(" j/k scroll   Esc back", p.muted);
    }
    if s.timeline.pane != Pane::Prompt
        && (!terms.is_empty()
            || (!s.patch && s.timeline.pane == Pane::Timeline && s.timeline.view != 0))
    {
        info.put(&format!("  {shown} of {total}"), p.muted);
    }
    lines.push(info.done());
    lines.extend(body);
    if running {
        lines.resize(height.saturating_sub(1), Vec::new());
        lines.push(live_line(s, trial, &elapsed, width));
    }
    lines.truncate(height);
    lines
}

fn elapsed(s: &State, t: &TrialRecord) -> String {
    let mut seconds = wall_ms(t).saturating_add(500) / 1000;
    if live(t)
        && !snapshot(s)
        && t.ended_at.is_none()
        && t.cost_source != "demo"
        && let Some(start) = t
            .started_at
            .as_deref()
            .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok())
    {
        seconds = seconds.max((chrono::Utc::now() - start.to_utc()).num_seconds().max(0) as u64);
    }
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m {:02}s", seconds / 60, seconds % 60),
        _ if (seconds / 60).is_multiple_of(60) => format!("{}h", seconds / 3600),
        _ => format!("{}h {:02}m", seconds / 3600, seconds / 60 % 60),
    }
}

fn status(t: &TrialRecord) -> &str {
    match t.status {
        TrialStatus::RunningAgent => "running",
        _ => t.status.as_str(),
    }
}

fn header(s: &State, t: &TrialRecord, elapsed: &str, width: usize) -> Vec<Line> {
    let p = s.palette();
    let mut lines = Vec::new();
    let mut row = Row::new(width, p.ink);
    if let Some(reason) = labels::reason(t) {
        let gates = t
            .reward
            .iter()
            .flat_map(|r| r.gates.values())
            .filter(|g| !g.passed)
            .count();
        let label = match gates {
            0 => " · error: ",
            1 => " · gate: ",
            _ => " · gates: ",
        };
        row.put(status(t), status_color(s, t.status))
            .put(label, p.muted)
            .put(&reason, p.ink);
        if let Some(code) = t.exit_code {
            let exit = format!("exit {code}");
            if row.used() + 2 + cols(&exit) <= width {
                row.right(&exit, p.muted);
            }
        }
        lines.push(row.done());
        row = Row::new(width, p.ink);
    } else {
        if !t.status.is_terminal() && snapshot(s) {
            row.put("last known · ", p.muted);
        }
        row.put(status(t), status_color(s, t.status))
            .put(" · ", p.muted);
    }
    let attempts = s
        .trials()
        .iter()
        .filter(|r| {
            r.task_id == t.task_id
                && r.model == t.model
                && r.harness == t.harness
                && r.mod_digest == t.mod_digest
                && r.mod_name == t.mod_name
        })
        .map(|r| r.attempt)
        .max()
        .unwrap_or(t.attempt);
    let attempt = format!(" · a{}/{attempts} · ", t.attempt);
    let tail = if t.status == TrialStatus::Queued || live(t) {
        String::new()
    } else {
        format!(" · {elapsed} · {}", money(t.cost_usd))
    };
    let space = width.saturating_sub(row.used() + cols(&attempt) + cols(&tail));
    let label = labels::model(if t.model.is_empty() {
        &t.harness
    } else {
        &t.model
    });
    let task_width = space.saturating_sub(cols(label)).max(space / 2);
    let task = fit(&t.task_id, task_width);
    row.put(&task, p.ink)
        .put(&attempt, p.muted)
        .put(&fit(label, space.saturating_sub(cols(&task))), p.ink)
        .put(&tail, p.muted);
    if !s.picker {
        let hint = format!("b rollouts · {}", FILTERS[s.timeline.filter]);
        if row.used() + cols(&hint) + 2 <= width {
            row.right(&hint, p.muted);
        } else if row.used() + 12 <= width {
            row.right("b rollouts", p.muted);
        }
    }
    lines.push(row.done());
    lines
}

fn live_line(s: &State, t: &TrialRecord, elapsed: &str, width: usize) -> Line {
    let p = s.palette();
    let mut row = Row::new(width, p.ink);
    if snapshot(s) {
        row.put("last known · ", p.muted).put(status(t), p.muted);
    } else {
        row.put("• ", p.accent).put(status(t), p.accent);
    }
    let tokens = count(t.tokens_in.saturating_add(t.tokens_out))
        .replace(".0k", "k")
        .replace(".0M", "M");
    let mut stats = format!(" · {elapsed} · {tokens} tok · {}", money(t.cost_usd));
    let paused = if snapshot(s) {
        ""
    } else if s.patch || s.timeline.pane != Pane::Timeline {
        " · f timeline"
    } else if s.follow {
        ""
    } else {
        " · paused · f live"
    };
    if let Some(at) = s.last_step
        && !snapshot(s)
    {
        let age = match at.elapsed().as_secs() {
            0 => " · just updated".to_string(),
            secs => format!(" · updated {secs}s ago"),
        };
        if row.used() + 18 + cols(&stats) + cols(&age) + cols(paused) <= width {
            stats.push_str(&age);
        }
    }
    let latest = s.trace.steps.last();
    if t.status == TrialStatus::RunningAgent
        && s.live_steps.get(&t.trial_id).is_some_and(|&n| {
            latest.is_none_or(|step| {
                n > step.step_id
                    || (n == step.step_id
                        && step.tool_calls.is_empty()
                        && s.live_tools.contains_key(&t.trial_id))
            })
        })
    {
        let room = width.saturating_sub(row.used() + cols(&stats) + cols(paused) + 1);
        row.put(" ", p.muted)
            .put(&fit(&labels::activity(s, t), room), p.ink);
    } else if let Some(step) = latest
        && t.status == TrialStatus::RunningAgent
    {
        row.put(&format!(" step {}", step.step_id), p.ink);
        let room = width.saturating_sub(row.used() + cols(&stats) + cols(paused) + 3);
        if !snapshot(s)
            && room >= 7
            && step.kind() == StepKind::Assistant
            && step_summary(step).is_empty()
        {
            row.put(" · working", p.muted);
        } else if room >= 4 && (!snapshot(s) || !step.tool_calls.is_empty()) {
            let action = if step.tool_calls.is_empty() {
                match step.kind() {
                    StepKind::Thinking => "thinking…".to_owned(),
                    _ => kind_label(step).to_owned(),
                }
            } else {
                step_summary(step)
            };
            row.put(" · ", p.muted).put(&fit(&action, room), p.ink);
        }
    }
    row.put(
        &fit(&stats, width.saturating_sub(row.used() + cols(paused))),
        p.muted,
    )
    .put(paused, p.accent)
    .done()
}

fn picker(s: &State, trial: &TrialRecord, width: usize, height: usize) -> Vec<Line> {
    let p = s.palette();
    let all = s.rollouts();
    let at = all.iter().position(|t| t.trial_id == trial.trial_id);
    let index = at.map_or(0, |i| i + 1);
    let mut rows = vec![
        Row::new(width, p.ink)
            .put(
                &format!(
                    "rollouts  {index}/{}   p {}   [ ] move   b close",
                    all.len(),
                    FILTERS[s.timeline.filter]
                ),
                p.muted,
            )
            .done(),
    ];
    if all.is_empty() {
        rows.push(
            Row::new(width, p.ink)
                .put("  no matching rollouts · p changes filter", p.muted)
                .done(),
        );
    }
    // Common dimensions already appear in the title. Spend those columns on
    // the task and the specific failure or live activity instead.
    let model = all.iter().any(|t| t.model != trial.model);
    let harness = all.iter().any(|t| t.harness != trial.harness);
    let module = all.iter().any(|t| t.mod_name != trial.mod_name);
    let range = window(at.unwrap_or_default(), all.len(), height.saturating_sub(1));
    let task_width = all[range.clone()]
        .iter()
        .map(|t| cols(&t.task_id))
        .max()
        .unwrap_or(0)
        .min(width.saturating_sub(if model || harness || module { 40 } else { 20 }));
    for i in range {
        let t = all[i];
        let mut row = Row::new(width, p.ink);
        row.put(if Some(i) == at { "› " } else { "  " }, p.accent)
            .put(
                &fit(&t.task_id, task_width),
                if Some(i) == at { p.accent } else { p.ink },
            )
            .to(task_width + 4)
            .put(&format!("a{}  ", t.attempt), p.muted)
            .put(status(t), status_color(s, t.status))
            .to(task_width + 19);
        for (show, label) in [
            (model, labels::model(&t.model)),
            (harness, t.harness.as_str()),
            (module, t.mod_name.as_str()),
        ] {
            if show && !label.is_empty() {
                row.put(label, p.ink).put("  ", p.muted);
            }
        }
        if let Some(reason) = labels::reason(t) {
            row.put(&reason, p.muted);
        } else if t.status == TrialStatus::RunningAgent && s.live_steps.contains_key(&t.trial_id) {
            row.put(&labels::activity(s, t), p.muted);
        }
        rows.push(row.done());
    }
    rows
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
        hit(kind_label(step))
            || (step.kind() == StepKind::ToolCall && hit("tool"))
            || (step.kind() == StepKind::Assistant && hit("agent"))
            || step.reasoning_content.as_deref().is_some_and(hit)
            || value_has(&step.message, &hit)
            || step
                .fields
                .get("model_context")
                .is_some_and(|v| value_has(v, &hit))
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

fn kind_label(step: &AtifStep) -> &'static str {
    if let Some(name) = step.tool_name() {
        return match name {
            "edit" | "write" | "apply_patch" | "patch" | "str_replace_editor" | "multiedit" => {
                "edit"
            }
            _ => "call",
        };
    }
    match step.kind() {
        StepKind::Thinking => "think",
        StepKind::ToolCall => "call",
        StepKind::ToolResult => "result",
        StepKind::Assistant => "answer",
        StepKind::System => "context",
        StepKind::User => "prompt",
        StepKind::Error => "error",
    }
}

fn kind_color(s: &State, kind: StepKind) -> Color {
    let p = s.palette();
    match kind {
        StepKind::ToolCall | StepKind::Assistant | StepKind::User => p.ink,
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

fn tool_text(value: &Value) -> Cow<'_, str> {
    match value {
        Value::String(text) => text.into(),
        _ => serde_json::to_string_pretty(value)
            .unwrap_or_else(|_| value.to_string())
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
        "pattern",
        "path",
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
            "{}: {more}{}",
            call.function_name,
            args_summary(&call.arguments)
        );
    }
    let message = value_text(&step.message);
    if let Some(text) = message
        .lines()
        .map(str::trim)
        .find(|l| printable(l).any(|c| !c.is_whitespace()))
    {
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
    let steps: Vec<_> = visible_steps(s, terms).collect();
    let running = s.trial().is_some_and(live);

    if steps.is_empty() {
        let text = match (total, s.trial().map(|t| t.status)) {
            (0, _) if snapshot(s) => "no steps recorded",
            (0, Some(TrialStatus::Queued)) => "waiting to start",
            (0, Some(TrialStatus::Preparing | TrialStatus::RunningAgent)) => {
                "waiting for the first step"
            }
            (0, _) => "no steps recorded",
            _ => "no matching steps · v changes view · Esc clears search",
        };
        let mut lines = vec![Row::new(width, p.ink).put(text, p.muted).done(), Vec::new()];
        lines.extend(gate_pane(
            s,
            gate_lines(s, false),
            width,
            height.saturating_sub(2),
        ));
        return (0, total, lines);
    }
    // Stick to the bottom only while new steps can still arrive.
    let last = steps.len() - 1;
    let current = if s.follow && running {
        last
    } else {
        s.row.min(last)
    };

    let room = height;
    let mut lines = detail_pane(s, steps[current], terms, width, room, true);
    // Fill the remaining rows with nearby steps,
    // alternating around the selection so the live tail stays in view.
    let mut before = Vec::new();
    let mut after = Vec::new();
    let mut prev = steps[..current].iter().rev();
    let mut next = steps[current + 1..].iter();
    while lines.len() + before.len() + after.len() + 2 <= room {
        let left = before.len() <= after.len() && prev.len() > 0 || next.len() == 0;
        let Some(step) = (if left { prev.next() } else { next.next() }) else {
            break;
        };
        let space = room - lines.len() - before.len() - after.len() - 1;
        let mut block = detail_pane(s, step, terms, width, space, false);
        if left {
            before.push(Vec::new());
            before.extend(block.into_iter().rev());
        } else {
            after.push(Vec::new());
            after.append(&mut block);
        }
    }
    before.reverse();
    before.append(&mut lines);
    before.append(&mut after);
    if next.len() > 0 && before.len() < room {
        let note = format!(
            "step {}/{} · {} below",
            current + 1,
            steps.len(),
            next.len()
        );
        let line = Row::new(width, p.ink).right(&note, p.muted).done();
        before.push(line);
    }
    (steps.len(), total, before)
}

fn step_time(s: &State, step: &AtifStep) -> Option<String> {
    let parse = |v: &str| chrono::DateTime::parse_from_rfc3339(v).ok();
    let at = parse(step.timestamp.as_deref()?)?;
    if s.timeline.wall {
        return Some(at.to_utc().format("%H:%M:%S").to_string());
    }
    let start = s
        .trial()
        .and_then(|t| t.started_at.as_deref())
        .and_then(parse)
        .or_else(|| {
            s.trace
                .steps
                .iter()
                .find_map(|x| x.timestamp.as_deref().and_then(parse))
        })?;
    let seconds = (at - start).num_seconds();
    let sign = if seconds < 0 { "-" } else { "+" };
    let secs = seconds.unsigned_abs();
    Some(format!("{sign}{}:{:02}", secs / 60, secs % 60))
}

fn step_head(s: &State, step: &AtifStep, selected: bool, width: usize) -> Row {
    let p = s.palette();
    let mut row = Row::new(width, p.ink);
    let label = if step.kind() == StepKind::Assistant && step_summary(step).is_empty() {
        ""
    } else {
        kind_label(step)
    };
    row.put(if selected { "› " } else { "  " }, p.accent);
    if s.timeline.timestamps {
        row.put(
            &format!(
                "{:>3}  {:>8}  ",
                step.step_id,
                step_time(s, step).as_deref().unwrap_or("·")
            ),
            p.muted,
        );
    }
    row.put(
        &format!("{label:<9}"),
        if selected {
            p.accent
        } else {
            kind_color(s, step.kind())
        },
    );
    row
}

fn preview(s: &State, step: &AtifStep, terms: &[String], width: usize, space: usize) -> Vec<Line> {
    let p = s.palette();
    let mut row = step_head(s, step, false, width);
    let indent = row.used();
    let mut summary = step_summary(step);
    if summary.is_empty() {
        summary = if step.kind() == StepKind::Assistant && !snapshot(s) {
            "thinking…"
        } else {
            "empty step"
        }
        .to_owned();
    }
    let color = match step.kind() {
        StepKind::ToolResult => p.muted,
        StepKind::Error => p.fail,
        _ => p.ink,
    };
    if kind_label(step) == "edit"
        && let Some(path) = summary.strip_prefix("edit: ")
    {
        summary = path.to_owned();
    }
    if space > 1
        && (matches!(step.kind(), StepKind::Assistant | StepKind::Thinking)
            || (!step.tool_calls.is_empty() && cols(&summary) > width.saturating_sub(indent)))
    {
        let mut lines = Vec::new();
        let parts = wrap(&summary, width.saturating_sub(indent), space + 1);
        for part in parts.iter().take(space) {
            let mut part = part.clone();
            if lines.len() + 1 == space && parts.len() > space {
                part.push('…');
            }
            lines.push(
                row.to(indent)
                    .put_marked(&part, color, p.accent, terms)
                    .done(),
            );
            row = Row::new(width, p.ink);
        }
        return lines;
    }
    row.put_marked(&summary, color, p.accent, terms);
    let mut lines = vec![row.done()];
    if space > 1
        && !terms.is_empty()
        && let Some(hit) = step
            .tool_calls
            .iter()
            .filter_map(|call| call.arguments.as_object())
            .flat_map(|args| args.values())
            .filter_map(Value::as_str)
            .flat_map(str::lines)
            .find(|line| {
                terms.iter().any(|term| find_ci(line, term).is_some())
                    && !summary.contains(line.trim())
            })
    {
        lines.push(
            Row::new(width, p.ink)
                .to(indent)
                .put_marked(hit.trim(), p.ink, p.accent, terms)
                .done(),
        );
        return lines;
    }
    if space > 1
        && !step.tool_calls.is_empty()
        && let Some(result) = step.observation.iter().flat_map(|o| &o.results).next()
    {
        let text = value_text(&result.content);
        let output = first_line(&text);
        if !output.is_empty() && output.strip_prefix("Edited ") != Some(summary.as_str()) {
            lines.push(
                Row::new(width, p.ink)
                    .to(indent)
                    .put_marked(output, p.muted, p.accent, terms)
                    .done(),
            );
        }
    }
    lines
}

fn large_output(step: &AtifStep) -> bool {
    (step.kind() == StepKind::ToolResult
        && value_text(&step.message).lines().count() > OUTPUT_LIMIT)
        || step
            .observation
            .iter()
            .flat_map(|o| &o.results)
            .any(|r| tool_text(&r.content).lines().count() > OUTPUT_LIMIT)
}

fn detail_pane(
    s: &State,
    step: &AtifStep,
    terms: &[String],
    width: usize,
    height: usize,
    selected: bool,
) -> Vec<Line> {
    let p = s.palette();
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let kind = step.kind();
    let mut row = step_head(s, step, selected, width);
    let indent = row.used();
    if s.timeline.folded.contains(&step.step_id) && terms.is_empty() {
        let mut block = preview(s, step, terms, width, height.min(s.timeline.preview));
        if let Some(first) = block.first_mut() {
            *first = row
                .put("[Enter: open] ", p.muted)
                .put(&step_summary(step), p.ink)
                .done();
        }
        return block;
    }
    let full = s.timeline.full_output.contains(&step.step_id) || !terms.is_empty();
    let mut lines = Vec::new();

    let mut text = Wrapped {
        lines: Vec::new(),
        width: width.saturating_sub(indent).max(1),
        limit: usize::MAX,
        filter: &[],
    };
    let message = value_text(&step.message);
    let reasoning = step.reasoning_content.as_deref().filter(|r| !r.is_empty());
    let thinking = kind == StepKind::Thinking || reasoning.is_some();
    let mut thought_end = 0;
    if thinking {
        let label = if let Some(ms) = step.extra.as_ref().and_then(|e| e.duration_ms) {
            format!("Thought for {:.1}s", ms as f64 / 1000.)
        } else if s.trial().is_some_and(live)
            && s.trace
                .steps
                .last()
                .is_some_and(|last| last.step_id == step.step_id)
        {
            "Thinking…".into()
        } else {
            "Thought".into()
        };
        text.push(&label, p.muted);
        text.width = text.width.saturating_sub(2).max(1);
        text.prose(reasoning.unwrap_or(&message), p.ink);
        text.width = width.saturating_sub(indent).max(1);
        thought_end = text.lines.len();
    }
    if kind == StepKind::System
        && let Some(ctx) = prompt::context(step)
    {
        prompt::sections(s, &mut text, &ctx, None);
        if message != ctx.render_summary() {
            text.prose(&message, p.ink);
        }
    } else if kind != StepKind::ToolResult
        && !message.is_empty()
        && (!thinking || reasoning.is_some_and(|r| r != message))
    {
        if kind == StepKind::User && step.step_id <= 2 {
            text.section("Task Prompt (instruction.md)", p.muted);
        } else if !text.lines.is_empty() {
            text.section("message", p.muted);
        }
        text.prose(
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
        // Keep the full invocation in the wrapped stream, not the one-line
        // summary (which only retains the first line of a shell script).
        let command = ["command", "cmd"].into_iter().find_map(|key| {
            call.arguments
                .get(key)?
                .as_str()
                .map(|script| (key, script))
        });
        if let Some((_, script)) = command {
            text.section(&format!("{}: {script}", call.function_name), p.ink);
        } else {
            text.section(&call.function_name, p.ink);
        }
        match &call.arguments {
            Value::Object(args) => {
                for (key, value) in args {
                    if command.is_some_and(|(name, _)| name == key) {
                        continue;
                    }
                    let value = tool_text(value);
                    // Multiline values start on their own line to keep indentation.
                    if value.contains('\n') {
                        text.push(&format!("{key}:"), p.muted);
                        text.push(&value, p.ink);
                    } else {
                        text.push(&format!("{key}: {value}"), p.ink);
                    }
                }
            }
            other => text.push(&tool_text(other), p.ink),
        }
        for r in results().filter(|r| r.source_call_id.as_ref() == Some(&call.tool_call_id)) {
            text.section("output", p.muted);
            text.output(&tool_text(&r.content), full, p.muted);
        }
    }
    for r in results().filter(|r| {
        !step
            .tool_calls
            .iter()
            .any(|c| r.source_call_id.as_ref() == Some(&c.tool_call_id))
    }) {
        text.section("output", p.muted);
        text.output(&tool_text(&r.content), full, p.muted);
    }
    if kind == StepKind::ToolResult && !message.is_empty() {
        text.output(&message, full, p.ink);
    }
    let leading = text
        .lines
        .iter()
        .take_while(|(l, _)| l.trim().is_empty())
        .count();
    if leading == text.lines.len() {
        text.lines.drain(..leading);
    }
    if text.lines.is_empty() {
        text.push(
            if kind == StepKind::Assistant && !snapshot(s) {
                "thinking…"
            } else {
                "empty step"
            },
            p.muted,
        );
    }

    // Open at the first match so a hit deep in an output is visible.
    let text = text.lines;
    let room = height;
    let hit = text
        .iter()
        .position(|(l, _)| terms.iter().any(|t| find_ci(l, t).is_some()))
        .unwrap_or(0);
    let overflow = text.len() > room;
    let body = room.saturating_sub(usize::from(overflow)).max(1);
    let start = (if selected {
        s.detail_scroll.get()
    } else {
        None
    })
    .unwrap_or_else(|| hit.saturating_sub(2))
    .min(text.len().saturating_sub(body));
    if selected {
        s.detail_scroll.set(Some(start));
        s.timeline.detail_page.set(body.saturating_sub(1));
    }
    for (i, (line, color)) in text.iter().skip(start).take(body).enumerate() {
        row.to(indent);
        if (1..thought_end).contains(&(start + i)) {
            row.put("│ ", p.muted);
        }
        row.put_marked(line, *color, p.accent, terms);
        lines.push(row.done());
        row = Row::new(width, p.ink);
    }
    if overflow && room > 1 {
        let below = text.len().saturating_sub(start + body);
        let note = match (start, below) {
            (0, b) => format!("{b} more lines"),
            (a, 0) => format!("{a} lines above"),
            (a, b) => format!("{a} lines above, {b} below"),
        };

        lines.push(Row::new(width, p.ink).to(indent).put(&note, p.muted).done());
    }
    lines
}

struct Wrapped<'a> {
    filter: &'a [String],
    limit: usize,
    lines: Vec<(String, Color)>,
    width: usize,
}

impl Wrapped<'_> {
    fn output(&mut self, text: &str, full: bool, color: Color) {
        let n = text.lines().count();
        if full || n <= OUTPUT_LIMIT {
            self.push(text, color);
        } else {
            self.push(&format!("[Enter: show all {n} lines]"), color);
            for line in text.lines().take(OUTPUT_LIMIT) {
                self.push(line, color);
            }
        }
    }
    fn prose(&mut self, text: &str, color: Color) {
        let mut code = false;
        for line in text.split('\n') {
            if line.trim_start().starts_with("```") {
                code = !code;
            }
            let heading =
                !code && line.starts_with('#') && line.trim_start_matches('#').starts_with(' ');
            if heading && self.lines.last().is_some_and(|(l, _)| !l.is_empty()) {
                self.section(line, color);
            } else {
                self.push(line, color);
            }
        }
    }
    fn section(&mut self, label: &str, color: Color) {
        if !self.lines.is_empty() && self.filter.is_empty() {
            self.lines.push((String::new(), color));
        }
        self.push(label, color);
    }
    fn push(&mut self, text: &str, color: Color) {
        for line in text.split('\n') {
            if !matches_all(self.filter, |term| find_ci(line, term).is_some()) {
                continue;
            }
            let room = self.limit.saturating_sub(self.lines.len());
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

fn log_rows<'a>(s: &'a State, terms: &[String]) -> [Vec<&'a str>; 2] {
    [&s.trace.agent_log, &s.trace.verifier_log].map(|log| {
        log.lines()
            .filter(|line| matches_all(terms, |t| find_ci(line, t).is_some()))
            .collect()
    })
}

/// Both cursors are indexed by distance from their respective tails.
fn log_body(s: &State, terms: &[String], width: usize, height: usize) -> Body {
    let p = s.palette();
    let [agent, verifier] = log_rows(s, terms);
    let total = s.trace.agent_log.lines().count() + s.trace.verifier_log.lines().count();
    let shown = agent.len() + verifier.len();
    let offset = if s.follow {
        0
    } else {
        agent.len().max(verifier.len()).saturating_sub(s.row + 1)
    };
    let room = height.saturating_sub(2);
    let first = (room / 2)
        .max(room.saturating_sub(verifier.len().max(1)))
        .min(agent.len());
    let mut lines = Vec::new();
    for (name, rows, size) in [
        ("agent.log", agent, first),
        ("verifier.log", verifier, room.saturating_sub(first)),
    ] {
        let at = rows.len().saturating_sub(offset + 1);
        let range = window(at, rows.len(), size);
        let mut head = Row::new(width, p.ink);
        head.put(name, p.ink);
        if rows.is_empty() {
            head.put(
                if terms.is_empty() {
                    "  no output available"
                } else {
                    "  no matches"
                },
                p.muted,
            );
        } else {
            head.put(
                &format!("  {}–{} of {}", range.start + 1, range.end, rows.len()),
                p.muted,
            );
        }
        lines.push(head.done());
        for i in range {
            lines.push(
                Row::new(width, p.ink)
                    .put(if i == at { "› " } else { "  " }, p.accent)
                    .put_marked(rows[i], p.ink, p.accent, terms)
                    .done(),
            );
        }
    }
    (shown, total, lines)
}

fn verifier_rows(s: &State, terms: &[String]) -> (usize, Vec<Line>) {
    let mut rows = gate_lines(s, false);
    let total = rows.len();
    rows.retain(|row| {
        matches_all(terms, |t| {
            row.iter().any(|(text, _)| find_ci(text, t).is_some())
        })
    });
    (total, rows)
}

fn verifier_body(s: &State, terms: &[String], width: usize, height: usize) -> Body {
    let p = s.palette();
    let (total, rows) = verifier_rows(s, terms);
    let mut lines = Vec::new();
    if rows.is_empty() {
        let text = if total == 0 {
            "no verifier result recorded"
        } else {
            "no matching verifier rows"
        };
        lines.push(Row::new(width, p.ink).put(text, p.muted).done());
    }
    let at = s.row.min(rows.len().saturating_sub(1));
    for i in window(at, rows.len(), height) {
        let mut row = Row::new(width, p.ink);
        row.put(if i == at { "› " } else { "  " }, p.accent);
        for (text, color) in &rows[i] {
            row.put_marked(text, *color, p.accent, terms);
        }
        lines.push(row.done());
    }
    (rows.len(), total, lines)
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
    if let Some(error) = trial.error.as_deref().filter(|e| !e.is_empty())
        && (s.timeline.pane == Pane::Verifier
            || trial
                .reward
                .as_ref()
                .is_some_and(|r| r.gates.values().any(|g| !g.passed)))
    {
        let mut line = row();
        line.put("error ", p.fail).put(first_line(error), p.ink);
        lines.push(line.done());
    }
    let Some(reward) = &trial.reward else {
        return lines;
    };
    let (verdict, color) = if reward.passed {
        ("pass", p.muted)
    } else {
        ("fail", p.fail)
    };
    let mut head = row();
    head.put("verifier ", p.muted)
        .put(verdict, color)
        .put(&format!("  reward {}", number(reward.reward)), p.ink)
        .put(&format!("  {}", reward.grader_kind), p.muted);
    if !reward.deterministic {
        head.put("  non-deterministic", p.muted);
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
    let name_w = size(4, 54, &mut rows.iter().map(|r| cols(r.0)));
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
            ("pass ", p.muted)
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
            if !git && let Some(name) = text.strip_prefix("--- ") {
                file += 1;
                path = name.split('\t').next().unwrap_or_default();
                path = path.strip_prefix("a/").unwrap_or(path);
            }
            if let Some(name) = text.strip_prefix("+++ ").filter(|n| *n != "/dev/null") {
                let name = name.split('\t').next().unwrap_or_default();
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

/// A binary marker can follow the file header, so classify whole files before
/// emitting rows. Keep source positions stable when the folded tail opens.
fn patch_lines(s: &State) -> (impl Iterator<Item = DiffLine<'_>>, usize) {
    let mut files = vec![(false, Vec::new())];
    for line in diff_lines(&s.trace.diff) {
        if line.file == files.len() {
            files.push((false, Vec::new()));
        }
        let (generated, rows) = &mut files[line.file];
        if !*generated && matches!(line.mark, Mark::File | Mark::Meta) {
            *generated |= line.path.ends_with(".pyc")
                || line.path.split('/').any(|part| part == "__pycache__")
                || line.text == "GIT binary patch"
                || (line.text.starts_with("Binary files ") && line.text.ends_with(" differ"));
        }
        if !*generated || s.timeline.show_generated {
            rows.push(line);
        }
    }
    let count = files.iter().filter(|(generated, _)| *generated).count();
    if s.timeline.show_generated {
        files[1..].sort_by_key(|(generated, _)| *generated);
    } else {
        files.retain(|(generated, _)| !generated);
    }
    let lines = files
        .into_iter()
        .enumerate()
        .flat_map(|(file, (_, rows))| rows.into_iter().map(move |line| DiffLine { file, ..line }));
    (lines, count)
}

fn diff_body(s: &State, terms: &[String], width: usize, height: usize) -> Body {
    let p = s.palette();
    let mut total = 0;
    let mut stats = vec![(0usize, 0usize)];
    let (patch, generated) = patch_lines(s);
    let mut out = Vec::new();
    if generated > 0 {
        let noun = if generated == 1 { "file" } else { "files" };
        let state = if s.timeline.show_generated {
            "shown (press g to hide)"
        } else {
            "hidden (press g to show)"
        };
        out.push(
            Row::new(width, p.ink)
                .put(
                    &format!("+ {generated} generated/binary {noun} {state}"),
                    p.muted,
                )
                .done(),
        );
    }
    let lines: Vec<_> = patch
        .inspect(|l| {
            total += 1;
            if l.file == stats.len() {
                stats.push((0, 0));
            }
            match l.mark {
                Mark::Add => stats[l.file].0 += 1,
                Mark::Remove => stats[l.file].1 += 1,
                _ => {}
            }
        })
        .filter(|l| matches_all(terms, |t| find_ci(l.text, t).is_some()))
        .collect();
    if lines.is_empty() {
        if total == 0 && generated > 0 {
            return (0, 0, out);
        }
        let text = if total == 0 {
            "no diff recorded"
        } else {
            "no diff line matches the search"
        };
        out.push(Row::new(width, p.ink).put(text, p.muted).done());
        return (0, total, out);
    }
    let current = s.row.min(lines.len() - 1);
    let at = lines[current];
    let files = stats.len() - 1;
    let (added, removed) = stats[at.file];
    let name = if at.file == 0 {
        "patch".to_owned()
    } else {
        format!("file {}/{files}", at.file)
    };
    out.push(
        Row::new(width, p.ink)
            .put(&name, p.muted)
            .put(&format!("  +{added}"), p.muted)
            .put(&format!(" -{removed}  "), p.muted)
            .put(at.path, p.ink)
            .done(),
    );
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
    for i in window(current, lines.len(), height.saturating_sub(out.len())) {
        let l = &lines[i];
        let color = match l.mark {
            Mark::File | Mark::Context => p.ink,
            Mark::Meta => p.muted,
            Mark::Hunk => p.ink,
            Mark::Add => p.ink,
            Mark::Remove => p.muted,
        };
        out.push(
            Row::new(width, p.ink)
                .put(if i == current { "›" } else { " " }, p.accent)
                .put(&format!("{} {} ", gutter(l.old), gutter(l.new)), p.muted)
                .put_marked(l.text, color, p.accent, terms)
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
    fn verdict_precedes_trace_and_diff_even_with_one_row() {
        let mut s = State::default();
        s.data.runs.push(Default::default());
        let gate = "test_crash_recovery_after_lease_expiry";
        let failed = TrialRecord {
            status: TrialStatus::Failed,
            reward: Some(
                serde_json::from_value(json!({
                    "reward": 0.0,
                    "gates": {(gate): {"passed": false}, "other": {"passed": true}}
                }))
                .unwrap(),
            ),
            ..Default::default()
        };
        let error = TrialRecord {
            status: TrialStatus::Errored,
            error: Some("sandbox unavailable".into()),
            ..Default::default()
        };
        for (trial, reason) in [
            (failed, format!(" · #0   {gate}")),
            (error, " · #0   sandbox unavailable".into()),
        ] {
            s.data.trials.insert(String::new(), vec![trial]);
            s.shift_rollout(0);
            for patch in [false, true] {
                s.patch = patch;
                let lines = render(&s, 64, 1);
                let text = lines[0].iter().map(|(v, _)| v.as_str()).collect::<String>();
                assert_eq!(text, reason);
            }
        }
    }

    #[test]
    fn logs_show_both_sanitized_tails_and_search_each_source() {
        let mut s = State::default();
        s.timeline.pane = Pane::Logs;
        s.follow = true;
        s.trace.agent_log = "old\n".repeat(100) + "\x1b[31mfailed to build\x1b[0m";
        s.trace.verifier_log = "test\n".repeat(80) + "\x1b]0;unsafe\x07exit 1";
        for (width, height) in [(96, 28), (120, 36)] {
            let (_, _, lines) = log_body(&s, &[], width, height);
            assert_eq!(lines.len(), height);
            let text = lines
                .into_iter()
                .flatten()
                .map(|(text, _)| text)
                .collect::<String>();
            assert!(text.contains("failed to build") && text.contains("exit 1"));
            assert!(!text.contains("unsafe") && !text.contains(char::is_control));
        }
        s.query = "exit".into();
        assert_eq!(len(&s), 1);
        assert_eq!(log_body(&s, &terms(&s), 96, 28).0, 1);
    }

    #[test]
    fn header_keeps_distinct_status_and_model_labels() {
        let mut s = State::default();
        s.connected = true;
        for (status, expected) in [
            (TrialStatus::Cancelled, "cancelled"),
            (TrialStatus::Queued, "queued"),
            (TrialStatus::TimedOut, "timed_out"),
            (TrialStatus::RunningAgent, "running"),
        ] {
            let trial = TrialRecord {
                status,
                model: "openai/gpt-5".into(),
                ..Default::default()
            };
            let text = header(&s, &trial, "0s", 120)
                .into_iter()
                .flatten()
                .map(|(text, _)| text)
                .collect::<String>();
            assert!(text.starts_with(expected) && text.contains(labels::model(&trial.model)));
            assert!(!text.contains("openai/"));
        }
    }

    #[test]
    fn disconnected_trace_keeps_recorded_time_and_never_implies_live_work() {
        let mut s = State::default();
        let trial = TrialRecord {
            status: TrialStatus::RunningAgent,
            started_at: Some("2021-01-01T00:00:00Z".into()),
            agent_ms: 42_000,
            ..Default::default()
        };
        s.data.runs.push(Default::default());
        s.data.trials.insert(String::new(), vec![trial]);
        s.shift_rollout(0);
        s.trace
            .steps
            .push(AtifStep::new(1, StepKind::Assistant, ""));
        for (connected, offline, disk) in [
            (false, false, false),
            (true, true, false),
            (true, false, true),
        ] {
            s.connected = connected;
            s.offline = offline;
            s.data.from_disk = disk;
            let text = render(&s, 96, 28)
                .into_iter()
                .flatten()
                .map(|(v, _)| v)
                .collect::<String>();
            assert!(text.contains("last known · running") && text.contains("42s"));
            assert!(!text.contains("working") && !text.contains("thinking…"));
        }
    }

    #[test]
    fn step_filter_search_and_navigation_agree() {
        let mut s = State::default();
        s.trace.steps = vec![
            AtifStep::new(1, StepKind::Assistant, "ready"),
            AtifStep::new(2, StepKind::ToolCall, "read"),
            AtifStep::new(3, StepKind::Thinking, "inspect"),
            AtifStep::new(4, StepKind::Error, "broken"),
        ];
        for (view, expected) in [4, 1, 1, 1].into_iter().enumerate() {
            s.timeline.view = view;
            assert_eq!(len(&s), expected);
            assert_eq!(timeline_body(&s, &[], 96, 20).0, expected);
        }
        s.query = "READY".into();
        assert_eq!(len(&s), 0);
        s.query = "BROKEN".into();
        assert_eq!(len(&s), 1);
    }

    #[test]
    fn timestamps_use_first_step_when_start_unknown() {
        let mut s = State::default();
        let mut step = AtifStep::new(1, StepKind::Assistant, "");
        assert_eq!(step_time(&s, &step), None);
        step.timestamp = Some("2026-01-01T23:59:45Z".into());
        s.trace.steps.push(step.clone());
        step.timestamp = Some("2026-01-02T01:01:00+01:00".into());
        assert_eq!(step_time(&s, &step).as_deref(), Some("+1:15"));
        s.timeline.wall = true;
        assert_eq!(step_time(&s, &step).as_deref(), Some("00:01:00"));
    }

    #[test]
    fn expanded_neighbors_keep_selection_scroll_and_never_show_empty_say() {
        let mut s = State::default();
        s.demo = true;
        s.trace.steps = vec![
            AtifStep::new(1, StepKind::Assistant, " \n "),
            AtifStep::new(2, StepKind::ToolResult, "first\nsecond\nthird"),
        ];
        for (width, height) in [(96, 28), (120, 36)] {
            for expanded in [false, true] {
                if expanded {
                    s.timeline.folded.clear();
                } else {
                    s.timeline.folded.insert(2);
                }
                let (_, _, lines) = timeline_body(&s, &[], width, height);
                let rows = lines
                    .iter()
                    .map(|l| l.iter().map(|(text, _)| text.as_str()).collect::<String>())
                    .collect::<Vec<_>>();
                assert!(rows.len() <= height && rows.iter().all(|l| cols(l) <= width));
                let text = rows.join("\n");
                assert!(text.contains("thinking…") && !text.contains("say"));
                assert_eq!(text.contains("third"), expanded);
                assert_eq!(s.detail_scroll.get(), Some(0));
            }
        }
    }

    #[test]
    fn drawer_filters_distinguish_failures_from_cancellations() {
        use TrialStatus::{Cancelled, Failed, Passed, RunningAgent, TimedOut};
        let mut s = State::default();
        let statuses = [Cancelled, Failed, Passed, RunningAgent, TimedOut];
        for (filter, expected) in [5, 1, 2, 1].into_iter().enumerate() {
            s.timeline.filter = filter;
            assert_eq!(
                statuses
                    .iter()
                    .filter(|&&status| accepts(
                        &s,
                        &TrialRecord {
                            status,
                            ..Default::default()
                        }
                    ))
                    .count(),
                expected
            );
        }
    }

    #[test]
    fn live_status_uses_the_latest_call_even_when_paused() {
        let mut s = State::default();
        s.demo = true;
        let t = TrialRecord {
            status: TrialStatus::RunningAgent,
            agent_ms: 61_000,
            tokens_in: 80_000,
            tokens_out: 4_000,
            cost_usd: 0.004,
            ..Default::default()
        };
        let mut step = AtifStep::new(9, StepKind::ToolCall, "");
        step.tool_calls.push(ToolCall {
            function_name: "shell".into(),
            arguments: json!({"command": "pytest"}),
            ..Default::default()
        });
        s.trace.steps.push(step);
        let text = live_line(&s, &t, &elapsed(&s, &t), 100)
            .into_iter()
            .map(|(text, _)| text)
            .collect::<String>();
        assert_eq!(
            text,
            "• running step 9 · shell: pytest · 1m 01s · 84k tok · $0.004 · paused · f live"
        );
    }

    #[test]
    fn patch_folds_whole_generated_files_and_keeps_source_first() {
        let mut s = State::default();
        s.patch = true;
        s.trace.diff = concat!(
            "diff --git a/__pycache__/a b/__pycache__/a\n+cache\n",
            "diff --git a/b.pyc b/b.pyc\n+cache\n",
            "diff --git a/image b/image\nindex abc..def\nGIT binary patch\nliteral 12\npayload\n",
            "diff --git a/logo b/logo\nBinary files a/logo and b/logo differ\n",
            "diff --git a/main.py b/main.py\n@@ -1 +1 @@\n-old\n+fixed\n"
        )
        .into();
        let frame = |s: &State| {
            let (shown, _, rows) = diff_body(s, &terms(s), 96, 28);
            assert_eq!(shown, len(s));
            rows.into_iter()
                .flatten()
                .map(|(text, _)| text)
                .collect::<String>()
        };
        let hidden = frame(&s);
        assert!(hidden.contains("+ 4 generated/binary files hidden (press g to show)"));
        assert!(hidden.contains("file 1/1  +1 -1  main.py") && hidden.contains("+fixed"));
        assert!(!hidden.contains("cache") && !hidden.contains("payload"));
        s.timeline.show_generated = true;
        let shown = frame(&s);
        assert!(shown.contains("file 1/5") && shown.contains("press g to hide"));
        assert!(shown.find("+fixed").unwrap() < shown.find("payload").unwrap());
        s.query = "payload".into();
        assert_eq!(len(&s), 1);
        s.timeline.reset();
        assert_eq!(len(&s), 0);
        s.trace.diff = "diff --git a/only.pyc b/only.pyc\n+cache\n".into();
        assert!(frame(&s).contains("1 generated/binary file hidden"));
    }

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
    fn expanded_shell_wraps_invocation_and_output_for_selection_and_neighbors() {
        let mut s = State::default();
        s.timeline.full_output.insert(1);
        let tool = format!("shell_{}", "runner".repeat(17));
        let command = format!("cargo test {} --all\nprintf done", "x".repeat(140));
        let output = format!("{} passed", "y".repeat(110));
        let mut step = AtifStep::new(1, StepKind::ToolResult, output.clone());
        step.tool_calls.push(ToolCall {
            function_name: tool.clone(),
            arguments: json!({"command": command, "timeout": 20}),
            ..Default::default()
        });
        s.trace.steps = vec![step, AtifStep::new(2, StepKind::Assistant, "done")];
        for (width, height) in [(96, 28), (120, 36)] {
            let indent = step_head(&s, &s.trace.steps[0], true, width).used();
            for selected in [0, 1] {
                s.row = selected;
                let lines = timeline_body(&s, &[], width, height).2;
                let body = lines
                    .into_iter()
                    .map(|line| {
                        let text = line.into_iter().map(|(v, _)| v).collect::<String>();
                        assert!(cols(&text) <= width);
                        text.chars().skip(indent).collect::<String>()
                    })
                    .collect::<String>();
                assert!(
                    body.contains(&format!("{tool}: {}", command.replace('\n', ""))),
                    "{body}"
                );
                assert!(
                    body.contains("timeout: 20") && body.contains(&output),
                    "{body}"
                );
                assert!(!body.contains('…'));
            }
        }
    }

    #[test]
    fn expanded_tool_keeps_nested_input_and_long_observation() {
        let mut s = State::default();
        s.timeline.full_output.insert(1);
        let mut step = AtifStep::new(
            1,
            StepKind::ToolResult,
            "line\n".repeat(4100) + "tail marker",
        );
        step.tool_calls.push(ToolCall {
            function_name: "inspect".into(),
            arguments: json!({"items":[{"type":"custom","data":"inner marker"}]}),
            ..Default::default()
        });
        let frame = || {
            detail_pane(&s, &step, &[], 96, 20, true)
                .into_iter()
                .flatten()
                .map(|(text, _)| text)
                .collect::<String>()
        };
        assert!(frame().contains("inner marker"));
        s.detail_scroll.set(Some(usize::MAX));
        assert!(frame().contains("tail marker"));
    }

    #[test]
    fn compact_shell_uses_spare_preview_row_for_long_command() {
        let s = State::default();
        let mut step = AtifStep::new(1, StepKind::ToolCall, "");
        step.tool_calls.push(ToolCall {
            function_name: "shell".into(),
            arguments: json!({"cmd": format!("echo {} --last-flag", "x".repeat(90))}),
            ..Default::default()
        });
        for width in [96, 120] {
            let lines = preview(&s, &step, &[], width, 2);
            assert_eq!(lines.len(), 2);
            let text = lines
                .into_iter()
                .flatten()
                .map(|(v, _)| v)
                .collect::<String>();
            assert!(
                text.contains("shell: echo") && text.ends_with("--last-flag"),
                "{text}"
            );
        }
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
