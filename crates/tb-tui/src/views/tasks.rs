use super::matrix::{Row, char_cols, cols, duration, fit, printable, rule, window};
use crate::{
    app::{Line, State},
    charts::verdict,
    client::Command,
};
use opentui::prelude::{KeyCode, KeyEvent};
use std::{cell::Cell, collections::HashMap};
use tb_core::{CheckTasksRequest, MineDraftRequest, MineSessionSummary, MineSessionsQuery};

#[derive(Default)]
pub(crate) struct Options {
    pub message: Option<String>,
    mine: bool,
    suite: Option<String>,
    tag: Option<String>,
    query: MineSessionsQuery,
    edit: Option<Filter>,
    dialog: Option<Dialog>,
    reader: Option<Reader>,
}

struct Reader {
    id: String,
    text: String,
    offset: Cell<usize>,
}

enum Dialog {
    Check(CheckTasksRequest),
    Draft(MineDraftRequest, String),
}

struct Filter {
    score: bool,
    value: String,
}

impl Filter {
    fn apply(&self, q: &mut MineSessionsQuery) -> bool {
        if self.score {
            let Ok(v) = self.value.parse::<f64>() else {
                return false;
            };
            if !(0.0..=100.).contains(&v) {
                return false;
            }
            q.min_score = (v > 0.).then_some(v);
        } else {
            let Ok(v) = self.value.parse::<usize>() else {
                return false;
            };
            if !(1..=1000).contains(&v) {
                return false;
            }
            q.limit = Some(v);
        }
        true
    }

    fn input(&mut self, key: &KeyEvent, q: &MineSessionsQuery) {
        let up = key.matches("right") || key.matches("up");
        if up || key.matches("left") || key.matches("down") {
            let (values, initial): (&[usize], f64) = if self.score {
                (&[0, 25, 50, 75, 90, 100], q.min_score.unwrap_or_default())
            } else {
                (
                    &[1, 20, 50, 100, 250, 500, 1000],
                    q.limit.unwrap_or(50) as f64,
                )
            };
            let at = self.value.parse().unwrap_or(initial);
            self.value = if up {
                values
                    .iter()
                    .find(|v| **v as f64 > at)
                    .unwrap_or(&values[0])
            } else {
                values
                    .iter()
                    .rfind(|v| (**v as f64) < at)
                    .unwrap_or(&values[values.len() - 1])
            }
            .to_string();
        } else if key.matches("backspace") {
            self.value.pop();
        } else if let KeyCode::Char(c) = key.code
            && self.value.len() < 16
            && (c.is_ascii_digit() || self.score && c == '.' && !self.value.contains('.'))
        {
            self.value.push(c);
        }
    }
}

fn cycle<'a>(values: impl Iterator<Item = &'a String>, current: Option<&str>) -> Option<String> {
    values.filter(|v| Some(v.as_str()) > current).min().cloned()
}

fn filtered(s: &State) -> impl Iterator<Item = &String> {
    let query = s.query.to_lowercase();
    s.data.tasks.iter().filter(move |id| {
        (query.is_empty() || id.to_lowercase().contains(&query))
            && s.catalog
                .suite
                .as_ref()
                .is_none_or(|v| s.data.suites.get(*id) == Some(v))
            && s.catalog.tag.as_ref().is_none_or(|v| {
                s.data
                    .task_tags
                    .get(*id)
                    .is_some_and(|tags| tags.contains(v))
            })
    })
}

fn ranked(s: &State) -> Vec<&MineSessionSummary> {
    let query = s.query.to_lowercase();
    let mut sessions: Vec<_> = s
        .data
        .sessions
        .iter()
        .filter(|t| t.score >= s.catalog.query.min_score.unwrap_or_default())
        .filter(|t| {
            query.is_empty()
                || t.title.to_lowercase().contains(&query)
                || t.session_id.to_lowercase().contains(&query)
        })
        .collect();
    sessions.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    sessions.truncate(s.catalog.query.limit.unwrap_or(50));
    sessions
}

pub(crate) fn modal(s: &State) -> bool {
    s.catalog.dialog.is_some() || s.catalog.edit.is_some() || s.catalog.reader.is_some()
}
pub(crate) fn reading(s: &State) -> bool {
    s.catalog.reader.is_some()
}
pub(crate) fn len(s: &State) -> usize {
    if s.catalog.mine {
        ranked(s).len()
    } else {
        filtered(s).count()
    }
}
pub(crate) fn selected(s: &State) -> Option<&str> {
    if s.catalog.mine {
        None
    } else {
        filtered(s).nth(s.row).map(String::as_str)
    }
}
pub(crate) fn position(s: &State, id: &str) -> Option<usize> {
    if s.catalog.mine {
        None
    } else {
        filtered(s).position(|t| t == id)
    }
}

fn draft(session: &MineSessionSummary) -> MineDraftRequest {
    let slug: String = session
        .session_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(60)
        .collect();
    MineDraftRequest {
        session_id: session.session_id.clone(),
        output_dir: format!("benchmarks/mined/task-{slug}").into(),
        name: None,
    }
}

fn online(s: &State) -> bool {
    !s.offline && !s.demo && !s.data.from_disk && s.tx.as_ref().is_some_and(|tx| !tx.is_closed())
}

pub(crate) fn key(s: &mut State, key: &KeyEvent) -> bool {
    if let Some(reader) = &s.catalog.reader {
        let at = reader.offset.get();
        if key.matches("escape") || key.matches("i") {
            s.catalog.reader = None;
        } else if key.matches("j") || key.matches("down") {
            reader.offset.set(at.saturating_add(1));
        } else if key.matches("k") || key.matches("up") {
            reader.offset.set(at.saturating_sub(1));
        } else if key.matches("shift+g") {
            reader.offset.set(usize::MAX);
        } else if key.matches("g") {
            reader.offset.set(0);
        }
        return true;
    }
    if let Some(mut dialog) = s.catalog.dialog.take() {
        if key.matches("escape") {
            return true;
        }
        if key.matches("enter") {
            if online(s) {
                let (cmd, msg) = match dialog {
                    Dialog::Check(req) => (Command::Check(req), "Checking task…"),
                    Dialog::Draft(req, _) => (Command::Draft(req), "Drafting task…"),
                };
                s.send(cmd);
                s.catalog.message = Some(msg.into());
            } else {
                s.catalog.message = Some("Requires a live daemon. No changes made.".into());
            }
            return true;
        }
        if let Dialog::Check(req) = &mut dialog {
            if key.matches("o") {
                req.oracle = !req.oracle;
            }
            if key.matches("n") {
                req.noop = !req.noop;
            }
            if key.matches("e") {
                req.engine = cycle(
                    s.data
                        .engines
                        .iter()
                        .filter(|e| e.available)
                        .map(|e| &e.kind),
                    req.engine.as_deref(),
                );
            }
        }
        s.catalog.dialog = Some(dialog);
        return true;
    }
    if let Some(mut edit) = s.catalog.edit.take() {
        if key.matches("escape") {
            return true;
        }
        if !key.matches("enter") || !edit.apply(&mut s.catalog.query) {
            edit.input(key, &s.catalog.query);
            s.catalog.edit = Some(edit);
            return true;
        }
    } else if key.matches("escape") && !s.query.is_empty() {
        return false;
    } else if key.matches("tab")
        || key.matches("m")
        || (s.catalog.mine && (key.matches("escape") || key.matches("h") || key.matches("left")))
        || (!s.catalog.mine && (key.matches("l") || key.matches("right")))
    {
        s.catalog.mine = !s.catalog.mine;
        s.query.clear();
    } else if key.matches("h") || key.matches("l") || key.matches("left") || key.matches("right") {
        return true;
    } else if s.catalog.mine {
        if key.matches("s") || key.matches("shift+l") {
            s.catalog.edit = Some(Filter {
                score: key.matches("s"),
                value: String::new(),
            });
            return true;
        } else if key.matches("d") || key.matches("enter") {
            if online(s) {
                s.catalog.dialog = ranked(s)
                    .get(s.row)
                    .map(|t| Dialog::Draft(draft(t), t.title.clone()));
            }
            return true;
        } else {
            return false;
        }
    } else if key.matches("s") {
        s.catalog.suite = cycle(s.data.suites.values(), s.catalog.suite.as_deref());
        s.catalog.tag = None;
    } else if key.matches("t") {
        let tags = s
            .data
            .tasks
            .iter()
            .filter(|id| {
                s.catalog
                    .suite
                    .as_ref()
                    .is_none_or(|v| s.data.suites.get(*id) == Some(v))
            })
            .filter_map(|id| s.data.task_tags.get(id))
            .flatten();
        s.catalog.tag = cycle(tags, s.catalog.tag.as_deref());
    } else if key.matches("i")
        || (key.matches("enter")
            && selected(s)
                .is_some_and(|id| latest_scored(s, id).is_none() && instruction(s, id).is_some()))
    {
        if let Some(id) = selected(s)
            && let Some(text) = instruction(s, id)
        {
            s.catalog.reader = Some(Reader {
                id: id.into(),
                text: text.into(),
                offset: Cell::new(0),
            });
        }
        return true;
    } else if key.matches("c") {
        if !online(s) {
            return true;
        }
        s.catalog.dialog = selected(s).map(|id| {
            Dialog::Check(CheckTasksRequest {
                tasks: vec![id.into()],
                oracle: false,
                noop: false,
                engine: None,
            })
        });
        return true;
    } else {
        return false;
    }
    s.row = 0;
    s.catalog.message = None;
    if s.catalog.mine && online(s) {
        s.send(Command::Mine(s.catalog.query.clone()));
    }
    true
}

fn instruction<'a>(s: &'a State, id: &str) -> Option<&'a str> {
    let spec = s.data.task_details.get(id)?;
    (!spec.instruction.trim().is_empty()).then_some(&spec.instruction)
}

fn read_instruction(s: &State, reader: &Reader, width: usize, height: usize) -> Vec<Line> {
    let p = s.palette();
    let mut body = Vec::new();
    for paragraph in reader.text.lines() {
        let clean: String = printable(paragraph).collect();
        let mut rest = clean.as_str();
        while !rest.is_empty() {
            let mut used = 0;
            let mut space = None;
            let mut end = rest.len();
            for (i, c) in rest.char_indices() {
                used += char_cols(c);
                if used > width && i != 0 {
                    end = space.unwrap_or(i);
                    break;
                }
                if c.is_whitespace() {
                    space = Some(i + c.len_utf8());
                }
            }
            body.push(rest[..end].to_owned());
            rest = &rest[end..];
        }
        if clean.is_empty() {
            body.push(String::new());
        }
    }
    let room = height.saturating_sub(3);
    let first = reader.offset.get().min(body.len().saturating_sub(room));
    reader.offset.set(first);
    let mut lines = vec![
        vec![
            ("Instruction   ".into(), p.muted),
            (reader.id.clone(), p.accent),
        ],
        Row::new(width, p.muted)
            .put("j/k scroll   g/G top/end   i or Esc back", p.muted)
            .right(
                &format!(
                    "{}–{} of {}",
                    first + 1,
                    (first + room).min(body.len()),
                    body.len()
                ),
                p.muted,
            )
            .done(),
        rule(width, p.muted),
    ];
    lines.extend(
        body.into_iter()
            .skip(first)
            .take(room)
            .map(|line| vec![(line, p.ink)]),
    );
    lines
}

fn preview(text: &str, width: usize, limit: usize) -> Vec<String> {
    let mut lines = Vec::new();
    if limit == 0 {
        return lines;
    }
    for paragraph in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let clean: String = printable(paragraph)
            .take((width + 1) * (limit + 1))
            .collect();
        let mut line = String::new();
        for word in clean.split_whitespace() {
            if lines.len() == limit {
                let last = &mut lines[limit - 1];
                *last = fit(&format!("{last}…"), width);
                return lines;
            }
            if !line.is_empty() && cols(&line) + 1 + cols(word) > width {
                if lines.len() + 1 == limit {
                    line.push('…');
                    lines.push(fit(&line, width));
                    return lines;
                }
                lines.push(fit(&line, width));
                line.clear();
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
        if !line.is_empty() {
            lines.push(fit(&line, width));
        }
    }
    lines
}

fn mine(s: &State, width: usize, height: usize) -> Vec<Line> {
    let p = s.palette();
    let sessions = ranked(s);
    let Some(t) = sessions.get(s.row) else {
        let hint = if s.catalog.query.min_score.is_some() {
            "No matching sessions. Press s to lower the minimum score."
        } else if online(s) {
            "No sessions found. Tab returns to Tasks."
        } else {
            "No sessions cached. Connect to tbd to scan OpenCode sessions."
        };
        return vec![vec![(hint.into(), p.muted)]];
    };
    let domain = width.saturating_sub(36);
    let mut lines = vec![
        Row::new(width, p.muted)
            .put(&format!("  Score   Session ({})", sessions.len()), p.muted)
            .to(domain)
            .put("Domain", p.muted)
            .right("Calls  Retries", p.muted)
            .done(),
    ];
    let room = height.saturating_sub(9).max(1);
    for i in window(s.row, sessions.len(), room) {
        let item = sessions[i];
        let (mark, ink) = if i == s.row {
            ("› ", p.accent)
        } else {
            ("  ", p.ink)
        };
        let tag = item
            .tags
            .iter()
            .find(|tag| *tag != "subagents")
            .map_or("–", String::as_str);
        lines.push(
            Row::new(width, p.muted)
                .put(&format!("{mark}{:5.1}   ", item.score), ink)
                .put(&fit(&item.title, domain.saturating_sub(12)), ink)
                .to(domain)
                .put(&fit(tag, 16), p.muted)
                .right(
                    &format!("{:>5}  {:>7}", item.tool_calls, item.retries),
                    p.ink,
                )
                .done(),
        );
    }
    lines.push(rule(width, p.muted));
    lines.extend(
        preview(&t.title, width, 2)
            .into_iter()
            .map(|line| vec![(line, p.accent)]),
    );
    lines.push(vec![
        (format!("Why {:.1}   ", t.score), p.ink),
        (
            format!(
                "{} tool calls   {} retries   {}",
                t.tool_calls,
                t.retries,
                duration(t.duration_ms)
            ),
            p.ink,
        ),
        (
            if t.tags.iter().any(|tag| tag == "subagents") {
                "   used subagents"
            } else {
                ""
            }
            .into(),
            p.accent,
        ),
    ]);
    let domains = t
        .tags
        .iter()
        .filter(|tag| *tag != "subagents")
        .map(String::as_str)
        .collect::<Vec<_>>();
    if !domains.is_empty() {
        let priority = domains
            .iter()
            .any(|tag| matches!(*tag, "debug" | "perf" | "git-review"));
        lines.push(vec![
            ("Domain match   ".into(), p.muted),
            (domains.join(" · "), p.ink),
            (
                if priority { "   extra weight" } else { "" }.into(),
                p.accent,
            ),
        ]);
    }
    lines.push(vec![(
        "Longer sessions and more tool activity raise the score, with diminishing returns.".into(),
        p.muted,
    )]);
    if t.tags.iter().any(|tag| tag == "subagents") {
        lines.push(vec![(
            "Delegating work to subagents also raises the score.".into(),
            p.muted,
        )]);
    }
    lines.push(vec![(
        format!("{}   {}", t.session_id, t.directory.display()),
        p.muted,
    )]);
    lines
}

pub(crate) fn render(s: &State, width: usize, height: usize) -> Vec<Line> {
    let p = s.palette();
    let o = &s.catalog;
    let mut lines = if let Some(reader) = &o.reader {
        read_instruction(s, reader, width, height)
    } else if let Some(dialog) = &o.dialog {
        let mut lines = match dialog {
            Dialog::Check(req) => {
                let flag = |b| if b { "on" } else { "off" };
                vec![
                    vec![(format!("Check   {}", req.tasks[0]), p.ink)],
                    vec![],
                    vec![("  Lint               always".into(), p.muted)],
                    vec![
                        ("o Oracle + mutants   ".into(), p.ink),
                        (flag(req.oracle).into(), p.accent),
                    ],
                    vec![
                        ("n Noop               ".into(), p.ink),
                        (flag(req.noop).into(), p.accent),
                    ],
                    vec![
                        ("e Engine             ".into(), p.ink),
                        (req.engine.as_deref().unwrap_or("default").into(), p.accent),
                    ],
                ]
            }
            Dialog::Draft(req, title) => vec![
                vec![(format!("Draft   {title}"), p.ink)],
                vec![(req.session_id.clone(), p.muted)],
                vec![],
                vec![(format!("Create {}", req.output_dir.display()), p.accent)],
            ],
        };
        lines.extend([
            vec![],
            vec![(
                if online(s) {
                    "Enter confirm"
                } else {
                    "Live daemon required"
                }
                .into(),
                p.muted,
            )],
        ]);
        lines
    } else {
        let actions = if !online(s) || s.row >= len(s) {
            ""
        } else if o.mine {
            "d Draft    "
        } else {
            "n Run   c Check    "
        };
        let controls = if o.mine && s.data.sessions.is_empty() && o.query.min_score.is_none()
            || !o.mine && s.data.tasks.is_empty()
        {
            String::new()
        } else if o.mine {
            format!(
                "{actions}s Min score {}   L Limit {}",
                o.query.min_score.unwrap_or_default(),
                o.query.limit.unwrap_or(50)
            )
        } else {
            format!(
                "{actions}s Suite {}   t Tag {}",
                o.suite.as_deref().unwrap_or("all"),
                o.tag.as_deref().unwrap_or("all")
            )
        };
        let mut lines = vec![vec![
            (
                if o.mine { " Tasks " } else { "[Tasks]" }.into(),
                if o.mine { p.muted } else { p.accent },
            ),
            (
                if o.mine { " [Mine]" } else { "  Mine " }.into(),
                if o.mine { p.accent } else { p.muted },
            ),
            ("   Tab switch   / filter   ".into(), p.muted),
            (controls, p.ink),
        ]];
        if let Some(edit) = &o.edit {
            let label = if edit.score {
                "Min score (0–100)"
            } else {
                "Limit (1–1000)"
            };
            lines.push(vec![
                (format!("{label}   {}▏", edit.value), p.accent),
                ("    ↑ ↓ presets    Enter apply".into(), p.muted),
            ]);
        } else if let Some(msg) = &o.message {
            lines.push(vec![(msg.clone(), p.ink)]);
        }
        if !online(s) && o.message.is_none() && o.edit.is_none() {
            lines.push(vec![(
                "Read only. Connect to a live daemon to make changes.".into(),
                p.muted,
            )]);
        } else if lines.len() == 1 {
            lines.push(vec![]);
        }
        let room = height.saturating_sub(lines.len());
        lines.extend(if o.mine {
            mine(s, width, room)
        } else {
            catalog(s, width, room)
        });
        lines
    };
    lines.truncate(height);
    for line in &mut lines {
        let mut left = width;
        for (text, _) in line {
            *text = super::matrix::fit(text, left);
            left = left.saturating_sub(super::matrix::cols(text));
        }
    }
    lines
}

fn engines(s: &State, width: usize) -> Line {
    let p = s.palette();
    let engines = &s.data.engines;
    if engines.is_empty() {
        return vec![("engine status unavailable".into(), p.muted)];
    }
    let mut ready = Vec::new();
    let mut down = Vec::new();
    let mut unconfigured = Vec::new();
    for e in engines {
        let error = e.error.as_deref().unwrap_or_default();
        if e.available {
            ready.push(e.kind.as_str());
        } else if matches!(
            (e.kind.as_str(), error),
            (
                "ssh",
                "invalid SSH host \"\"" | "no hosts configured" | "not configured"
            ) | ("plugin", "not configured")
        ) || e.kind == "plugin"
            && error
                .starts_with("could not start plugin tb-engine-plugin: No such file or directory")
        {
            unconfigured.push(e.kind.as_str());
        } else {
            down.push(e.kind.as_str());
        }
    }
    let mut line = Row::new(width, p.muted);
    for (label, names, ink) in [
        ("Ready", ready, p.muted),
        ("Down", down, p.fail),
        ("Unconfigured", unconfigured, p.muted),
    ] {
        if !names.is_empty() {
            if line.used() > 0 {
                line.put("   ", p.muted);
            }
            line.put(label, ink)
                .put(" ", p.muted)
                .put(&names.join(", "), p.ink);
        }
    }
    let active: u64 = engines.iter().map(|e| e.active).sum();
    let activity = format!("{active} active");
    if active > 0 && line.used() + activity.len() + 2 <= width {
        line.right(&activity, p.muted);
    }
    line.done()
}

#[derive(Default)]
struct Score {
    latest: usize,
    passed: usize,
    total: usize,
}

impl Score {
    fn record(&mut self, index: usize, pass: bool) {
        if self.total == 0 {
            self.latest = index;
        }
        if self.latest == index {
            self.passed += usize::from(pass);
            self.total += 1;
        }
    }

    fn reference(&self) -> String {
        if self.total == 0 {
            "—".into()
        } else {
            format!("{}/{} passed", self.passed, self.total)
        }
    }
}

#[derive(Default)]
struct History {
    model: Score,
    oracle: Score,
    noop: Score,
    cancelled: Option<usize>,
    last_seen: Option<usize>,
    runs: usize,
}

pub(crate) fn latest_scored(s: &State, id: &str) -> Option<usize> {
    let scores = history(s);
    let task = scores.get(id)?;
    (task.runs > 0).then_some(task.model.latest)
}

fn history(s: &State) -> HashMap<&str, History> {
    let mut scores = HashMap::new();
    // Runs are newest first. Count each scored run once, even for matrices.
    for (index, run) in s.data.runs.iter().enumerate() {
        for trial in s.records(index) {
            let history = scores
                .entry(trial.task_id.as_str())
                .or_insert_with(History::default);
            let reference = match trial.harness.as_str() {
                "oracle" => Some(&mut history.oracle),
                "noop" => Some(&mut history.noop),
                _ => None,
            };
            if let Some(score) = reference {
                if let Some(pass) = verdict(trial) {
                    score.record(index, pass);
                }
                continue;
            }
            if run.status == tb_core::RunStatus::Cancelled {
                history.cancelled.get_or_insert(index);
            }
            let Some(pass) = verdict(trial) else { continue };
            if history.last_seen != Some(index) {
                history.runs += 1;
                history.last_seen = Some(index);
            }
            history.model.record(index, pass);
        }
    }
    scores
}

fn catalog(s: &State, width: usize, height: usize) -> Vec<Line> {
    let p = s.palette();
    let tasks: Vec<_> = filtered(s).collect();
    let Some(&id) = tasks.get(s.row) else {
        let hint = if s.data.tasks.is_empty() {
            "No tasks discovered. Check the daemon’s benchmark directories."
        } else {
            "No matching tasks. Cycle s Suite or t Tag to change filters."
        };
        return vec![vec![(hint.into(), p.muted)], vec![], engines(s, width)];
    };
    let scores = history(s);
    let suite = width.saturating_sub(56).max(16);
    let difficulty = suite + 17;
    let mut lines = vec![
        Row::new(width, p.muted)
            .put(&format!("  Task ({})", tasks.len()), p.muted)
            .to(suite)
            .put("Suite", p.muted)
            .to(difficulty)
            .put("Difficulty", p.muted)
            .right("Mutants  Latest pass  Runs", p.muted)
            .done(),
    ];
    let room = height
        .saturating_sub(if height >= 22 { 11 } else { 9 })
        .max(1);
    for i in window(s.row, tasks.len(), room) {
        let task = tasks[i];
        let spec = s.data.task_details.get(task);
        let group = s.data.suites.get(task).map_or("–", String::as_str);
        let level = spec.and_then(|t| t.difficulty.as_deref()).unwrap_or("–");
        let mutants = spec.map_or_else(|| "–".into(), |t| t.config.mutants.len().to_string());
        let (mark, ink) = if i == s.row {
            ("› ", p.accent)
        } else {
            ("  ", p.ink)
        };
        let mut row = Row::new(width, p.muted);
        row.put(mark, ink)
            .put(&fit(task, suite - 4), ink)
            .to(suite)
            .put(&fit(group, 15), p.muted)
            .to(difficulty)
            .put(&fit(level, 11), p.muted)
            .to(difficulty + 13)
            .put(&format!("{mutants:>7}"), p.ink);
        if let Some(history) = scores.get(task.as_str()).filter(|h| h.runs > 0) {
            let score = &history.model;
            let color = if score.passed == 0 { p.fail } else { p.muted };
            let rate = score.passed as f64 * 100. / score.total as f64;
            row.put(&format!("{rate:>12.0}%"), color)
                .put(&format!("{:>6}", history.runs), p.ink);
        } else {
            row.right("–     0", p.muted);
        }
        lines.push(row.done());
    }
    lines.push(rule(width, p.muted));
    let hint = if instruction(s, id).is_some() {
        "i Expand"
    } else {
        ""
    };
    let mut header = Row::new(width, p.muted);
    header
        .put("Instruction   ", p.muted)
        .put(&fit(id, width.saturating_sub(16 + hint.len())), p.accent);
    for (i, tag) in s.data.task_tags.get(id).into_iter().flatten().enumerate() {
        if header.used() + cols(tag) + hint.len() + 5 > width {
            break;
        }
        header
            .put(if i == 0 { "   " } else { " · " }, p.muted)
            .put(tag, p.muted);
    }
    lines.push(header.right(hint, p.accent).done());
    let detail = s.data.task_details.get(id);
    let steps;
    let text = match detail {
        Some(t) if !t.instruction.trim().is_empty() => t.instruction.as_str(),
        Some(t) if !t.config.steps.is_empty() => {
            steps = format!(
                "Steps: {}",
                t.config
                    .steps
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
                    .join(" → ")
            );
            &steps
        }
        Some(t) if !t.description.is_empty() => &t.description,
        _ => "Instruction unavailable.",
    };
    let limit = height.saturating_sub(lines.len() + 3).min(7);
    lines.extend(
        preview(text, width, limit)
            .into_iter()
            .map(|line| vec![(line, p.ink)]),
    );
    let empty = History::default();
    let history = scores.get(id.as_str()).unwrap_or(&empty);
    let score = &history.model;
    if history.runs > 0 {
        lines.push(vec![
            ("Latest scored   ".into(), p.muted),
            (format!("{}/{} passed   ", score.passed, score.total), p.ink),
            (crate::labels::title(s, score.latest), p.muted),
        ]);
    } else {
        lines.push(vec![("No scored runs in loaded history.".into(), p.muted)]);
    }
    let mut checks = vec![
        ("Oracle ".into(), p.muted),
        (history.oracle.reference(), p.ink),
        ("   Noop ".into(), p.muted),
        (history.noop.reference(), p.ink),
    ];
    if let Some(index) = history.cancelled {
        let status = if history.runs == 0 {
            "Cancelled run · 0 scored for this task"
        } else if index < score.latest {
            "Newer run cancelled · 0 scored for this task"
        } else if index == score.latest {
            "Scored before cancellation"
        } else {
            ""
        };
        if !status.is_empty() {
            checks.push((format!("   {status}"), p.muted));
        }
    }
    lines.extend([checks, engines(s, width)]);
    lines.truncate(height);
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn newest_scored_run_ignores_live_attempts_and_counts_runs_once() {
        use tb_core::TrialStatus::{Cancelled, Failed, Passed, RunningAgent};
        let mut s = State::default();
        for (run, statuses) in [
            ("active", vec![RunningAgent, Cancelled]),
            ("recent", vec![Passed, Failed, RunningAgent]),
            ("old", vec![Passed, Passed]),
        ] {
            s.data.runs.push(tb_core::RunSummary {
                run_id: run.into(),
                ..Default::default()
            });
            s.data.trials.insert(
                run.into(),
                statuses
                    .into_iter()
                    .map(|status| tb_core::TrialRecord {
                        task_id: "a".into(),
                        status,
                        ..Default::default()
                    })
                    .collect(),
            );
        }
        let h = &history(&s)["a"];
        assert_eq!(
            (h.model.latest, h.model.passed, h.model.total, h.runs),
            (1, 1, 2, 2)
        );
        assert_eq!(h.cancelled, None);
        s.data.runs[0].status = tb_core::RunStatus::Cancelled;
        s.data.tasks.push("a".into());
        let frame = catalog(&s, 92, 21)
            .into_iter()
            .flatten()
            .map(|(text, _)| text)
            .collect::<String>();
        assert!(frame.contains("Oracle —   Noop —   Newer run cancelled"));
        s.data.trials.get_mut("recent").unwrap()[0].harness = "oracle".into();
        let h = &history(&s)["a"];
        assert_eq!(h.oracle.reference(), "1/1 passed");
        assert_eq!((h.model.passed, h.model.total), (0, 1));
    }

    #[test]
    fn unavailable_is_not_always_unconfigured() {
        let mut s = State::default();
        for (kind, error) in [
            ("ssh", "invalid SSH host \"\""),
            (
                "plugin",
                "could not start plugin tb-engine-plugin: No such file or directory (os error 2)",
            ),
            ("docker", "permission denied"),
            ("harbor", "engine health check timed out"),
        ] {
            s.data.engines.push(tb_core::EngineStatus {
                kind: kind.into(),
                error: Some(error.into()),
                ..Default::default()
            });
        }
        let frame = engines(&s, 92)
            .into_iter()
            .map(|(text, _)| text)
            .collect::<String>();
        assert_eq!(frame, "Down docker, harbor   Unconfigured ssh, plugin");
    }

    #[test]
    fn preview_preserves_paragraphs_and_marks_truncation() {
        assert_eq!(
            preview("do this\n\nthen  this\nand more", 12, 2),
            ["do this", "then this…"]
        );
        assert_eq!(preview("one two three", 8, 1), ["one two…"]);
    }

    #[test]
    fn reader_reaches_the_last_line_and_keeps_long_tokens() {
        let s = State::default();
        let reader = Reader {
            id: "test".into(),
            text: format!("{}\n\nend", "x".repeat(180)),
            offset: Cell::new(usize::MAX),
        };
        let lines = read_instruction(&s, &reader, 80, 6);
        assert_eq!(reader.offset.get(), 2);
        assert_eq!(lines[3][0].0, "x".repeat(20));
        assert_eq!(lines[5][0].0, "end");
    }

    #[test]
    fn empty_and_offline_views_hide_actions() {
        let mut s = State::default();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        s.tx = Some(tx);
        for offline in [false, true] {
            s.offline = offline;
            if offline {
                s.data.tasks.push("test".into());
                s.data.sessions.push(MineSessionSummary::default());
            }
            for mine in [false, true] {
                s.catalog.mine = mine;
                let frame = render(&s, 92, 23)
                    .into_iter()
                    .flatten()
                    .map(|(t, _)| t)
                    .collect::<String>();
                for action in ["n Run", "c Check", "d Draft"] {
                    assert!(!frame.contains(action), "{frame}");
                }
            }
        }
    }

    #[test]
    fn session_signals_and_action_fit_both_widths() {
        let mut s = State::default();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        s.tx = Some(tx);
        s.catalog.mine = true;
        s.data.sessions.push(MineSessionSummary {
            title: "fix crash".into(),
            tags: vec!["subagents".into(), "debug".into()],
            score: 91.,
            tool_calls: 32,
            retries: 4,
            ..Default::default()
        });
        for (w, h) in [(92, 23), (116, 31)] {
            let frame = render(&s, w, h)
                .into_iter()
                .flatten()
                .map(|(t, _)| t)
                .collect::<String>();
            for signal in [
                "d Draft",
                "Why 91.0",
                "32 tool calls",
                "4 retries",
                "subagents",
                "debug",
            ] {
                assert!(frame.contains(signal), "{frame}");
            }
        }
    }

    #[test]
    fn mine_limits_are_checked_before_query_update() {
        let mut q = MineSessionsQuery::default();
        for (score, value, valid) in [
            (true, "77.25", true),
            (true, "100.1", false),
            (false, "1000", true),
            (false, "1001", false),
            (false, "0", false),
        ] {
            let edit = Filter {
                score,
                value: value.into(),
            };
            assert_eq!(edit.apply(&mut q), valid);
        }
        assert_eq!(q.min_score, Some(77.25));
        assert_eq!(q.limit, Some(1000));
    }

    #[test]
    fn selection_tracks_intersection() {
        let mut s = State::default();
        s.data.tasks = vec!["a".into(), "b".into(), "c".into()];
        s.data.suites = HashMap::from([("b".into(), "sys".into()), ("c".into(), "sys".into())]);
        s.data.task_tags = HashMap::from([
            ("a".into(), vec!["perf".into()]),
            ("c".into(), vec!["perf".into()]),
        ]);
        s.catalog.suite = Some("sys".into());
        s.catalog.tag = Some("perf".into());
        assert_eq!(len(&s), 1);
        assert_eq!(position(&s, "c"), Some(0));
        assert_eq!(selected(&s), Some("c"));
        s.catalog.mine = true;
        assert_eq!(selected(&s), None);
    }
    #[test]
    fn ranked_drafts_are_scoped() {
        let mut s = State::default();
        s.catalog.mine = true;
        s.catalog.query.min_score = Some(50.);
        for score in [40., 55., 99.] {
            s.data.sessions.push(MineSessionSummary {
                session_id: "../../session".into(),
                score,
                ..Default::default()
            });
        }
        let rows = ranked(&s);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].score, 99.);
        assert_eq!(
            draft(rows[0]).output_dir.to_str(),
            Some("benchmarks/mined/task-session")
        );
    }
}
