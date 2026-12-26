use crate::{
    app::{Line, State},
    charts::{clip_text, verdict},
    client::Command,
};
use opentui::prelude::{KeyCode, KeyEvent};
use std::collections::HashMap;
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
}

enum Dialog {
    Check(CheckTasksRequest),
    Draft(MineDraftRequest),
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
    s.data.tasks.iter().filter(|id| {
        s.catalog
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
    let mut sessions: Vec<_> = s
        .data
        .sessions
        .iter()
        .filter(|t| t.score >= s.catalog.query.min_score.unwrap_or_default())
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
    s.catalog.dialog.is_some() || s.catalog.edit.is_some()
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
    !s.offline && !s.demo && s.tx.as_ref().is_some_and(|tx| !tx.is_closed())
}

pub(crate) fn key(s: &mut State, key: &KeyEvent) -> bool {
    if let Some(mut dialog) = s.catalog.dialog.take() {
        if key.matches("escape") {
            return true;
        }
        if key.matches("enter") {
            if online(s) {
                let (cmd, msg) = match dialog {
                    Dialog::Check(req) => (Command::Check(req), "Checking task…"),
                    Dialog::Draft(req) => (Command::Draft(req), "Drafting task…"),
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
    } else if key.matches("tab") || key.matches("m") {
        s.catalog.mine = !s.catalog.mine;
    } else if s.catalog.mine {
        if key.matches("s") || key.matches("l") {
            s.catalog.edit = Some(Filter {
                score: key.matches("s"),
                value: String::new(),
            });
            return true;
        } else if key.matches("d") {
            s.catalog.dialog = ranked(s).get(s.row).map(|t| Dialog::Draft(draft(t)));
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
    } else if key.matches("c") {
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

fn mine(s: &State, width: usize, height: usize) -> Vec<Line> {
    let p = s.palette();
    let sessions = ranked(s);
    let mut lines = vec![vec![
        ("    #  score  calls  retries   ".into(), p.muted),
        (format!("{} ranked sessions", sessions.len()), p.ink),
    ]];
    if sessions.is_empty() {
        lines.push(vec![("No matching sessions.".into(), p.muted)]);
        return lines;
    }
    let room = height.saturating_sub(4);
    let first = s
        .row
        .saturating_sub(room / 2)
        .min(sessions.len().saturating_sub(room));
    for (i, t) in sessions.iter().enumerate().skip(first).take(room) {
        let mark = if i == s.row { "›" } else { " " };
        lines.push(vec![
            (
                format!(
                    "{mark} {:>3}  {:>5.1}  {:>5}  {:>7}   ",
                    i + 1,
                    t.score,
                    t.tool_calls,
                    t.retries
                ),
                p.muted,
            ),
            (
                clip_text(&t.title, width.saturating_sub(31)),
                if i == s.row { p.accent } else { p.ink },
            ),
        ]);
    }
    if let Some(t) = sessions.get(s.row) {
        lines.extend([
            vec![],
            vec![(clip_text(&t.session_id, width), p.ink)],
            vec![(clip_text(&t.tags.join("  "), width), p.muted)],
        ]);
    }
    lines
}

pub(crate) fn render(s: &State, width: usize, height: usize) -> Vec<Line> {
    let p = s.palette();
    let o = &s.catalog;
    let mut lines = if let Some(dialog) = &o.dialog {
        let (name, options) = match dialog {
            Dialog::Check(req) => {
                let flag = |b| if b { "on" } else { "off" };
                (
                    format!("Check   {}", req.tasks[0]),
                    format!(
                        "lint   o oracle + mutants {}   n noop {}   e engine {}",
                        flag(req.oracle),
                        flag(req.noop),
                        req.engine.as_deref().unwrap_or("default")
                    ),
                )
            }
            Dialog::Draft(req) => (
                format!("Draft   {}", req.session_id),
                format!("Create {}", req.output_dir.display()),
            ),
        };
        vec![
            vec![(name, p.ink)],
            vec![],
            vec![(options, p.accent)],
            vec![],
            vec![(
                if online(s) {
                    "Enter confirm    Esc cancel"
                } else {
                    "Live daemon required    Esc cancel"
                }
                .into(),
                p.muted,
            )],
        ]
    } else {
        let controls = if o.mine {
            format!(
                "s min score {}   l limit {}   d draft",
                o.query.min_score.unwrap_or_default(),
                o.query.limit.unwrap_or(50)
            )
        } else {
            format!(
                "s suite {}   t tag {}   c check",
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
            (format!("   Tab switch     {controls}"), p.muted),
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
        lines.push(vec![]);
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
    let mut line = vec![("engines".into(), p.muted)];
    for e in engines {
        let (mark, color) = if e.available {
            ("●", p.pass)
        } else {
            ("○", p.muted)
        };
        line.push((format!("   {mark} "), color));
        line.push((e.kind.clone(), if e.available { p.ink } else { p.muted }));
        if e.active > 0 {
            line.push((format!(" {} active", e.active), p.muted));
        }
    }
    if line
        .iter()
        .map(|(text, _)| text.chars().count())
        .sum::<usize>()
        > width
    {
        let ready = engines.iter().filter(|e| e.available).count();
        return vec![(format!("{ready}/{} engines ready", engines.len()), p.muted)];
    }
    line
}

fn catalog(s: &State, width: usize, height: usize) -> Vec<Line> {
    let p = s.palette();
    let tasks: Vec<_> = filtered(s).collect();
    let suite = |i: usize| {
        s.data
            .suites
            .get(tasks[i])
            .map_or("ungrouped", String::as_str)
    };
    let mut lines = Vec::new();
    if tasks.is_empty() {
        lines.push(vec![("no tasks discovered".into(), p.muted)]);
    } else {
        let mut scores = HashMap::new();
        for trial in s.trials() {
            if let Some(pass) = verdict(trial) {
                let (passed, total) = scores.entry(&trial.task_id).or_insert((0usize, 0usize));
                *passed += usize::from(pass);
                *total += 1;
            }
        }
        let show_scores = width >= 36 && s.run < s.data.runs.len();
        let col = width.min(64).saturating_sub(16);
        if height >= 6 {
            let count = format!(
                "{} task{}",
                tasks.len(),
                if tasks.len() == 1 { "" } else { "s" }
            );
            let available = width.min(64).saturating_sub(count.len());
            let mut header = vec![(count, p.ink)];
            if show_scores {
                let name = clip_text(&s.data.runs[s.run].name, available.saturating_sub(2));
                header.push((format!("{name:>available$}"), p.muted));
            }
            lines.extend([header, vec![]]);
        }

        // Budget backwards in task indices, reserving a heading even for a partial suite.
        let room = (height - lines.len()).saturating_sub(if height >= 6 { 2 } else { 0 });
        let spaced = tasks.len() < room
            && tasks.len()
                + 1
                + 2 * (1..tasks.len())
                    .filter(|&i| suite(i - 1) != suite(i))
                    .count()
                <= room;
        let selected = s.row.min(tasks.len() - 1);
        let mut start = selected;
        let mut used = 2;
        while start > 0 {
            used += 1 + usize::from(suite(start - 1) != suite(start));
            if used > room {
                break;
            }
            start -= 1;
        }
        let end = lines.len() + room;
        for (i, &task) in tasks.iter().enumerate().skip(start) {
            if lines.len() >= end {
                break;
            }
            if room >= 2 && (i == start || suite(i) != suite(i - 1)) {
                if lines.len() + 1 == end {
                    break;
                }
                if spaced && i > start {
                    lines.push(vec![]);
                }
                lines.push(vec![(clip_text(suite(i), width), p.muted)]);
            }
            let (mark, color) = if i == selected {
                ("› ", p.accent)
            } else {
                ("  ", p.ink)
            };
            let name = clip_text(
                task,
                (if show_scores { col } else { width }).saturating_sub(2),
            );
            let mut line = vec![(format!("{mark}{name}"), color)];
            if show_scores && let Some((passed, total)) = scores.get(task) {
                let score = format!("{passed}/{total} passed");
                let pad = col + 16 - name.chars().count() - 2;
                line.push((format!("{score:>pad$}"), p.muted));
            }
            if width >= 80
                && let Some(tags) = s.data.task_tags.get(task)
            {
                let used: usize = line.iter().map(|(t, _)| t.chars().count()).sum();
                line.push((" ".repeat(66usize.saturating_sub(used)), p.muted));
                line.push((clip_text(&tags.join("  "), width - 66), p.muted));
            }
            lines.push(line);
        }
    }
    if lines.len() + 2 <= height {
        lines.extend([vec![], engines(s, width)]);
    }
    lines.truncate(height);
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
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
