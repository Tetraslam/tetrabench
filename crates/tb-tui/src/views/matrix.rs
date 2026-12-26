//! Focused run inspector and opt-in cross-run comparison.

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

use opentui::prelude::{Color, KeyEvent};
use tb_core::{RunStatus, TrialRecord, TrialStatus};

use crate::app::{Line, State};
use crate::labels;

const GAP: usize = 4;
const METRICS: [&str; 5] = ["pass@1", "pass@k", "pass^k", "cost", "wall"];
const SORTS: [&str; 4] = ["failures first", "suite", "hardest", "name"];

#[derive(Debug, Default)]
pub(crate) struct Options {
    pub metric: usize,
    sort: usize,
    hide_oracle: bool,
    compare: bool,
    pub info: Option<usize>,
    info_max: Cell<usize>,
    pub copied: Option<bool>,
}

pub(crate) fn key(s: &mut State, key: &KeyEvent) -> bool {
    if let Some(offset) = &mut s.grid.info {
        if key.matches("i") || key.matches("escape") || key.matches("enter") {
            s.grid.info = None;
        } else if key.matches("j") || key.matches("down") {
            *offset = offset.saturating_add(1).min(s.grid.info_max.get());
        } else if key.matches("k") || key.matches("up") {
            *offset = offset.saturating_sub(1);
        }
        return true;
    }
    if key.matches("i") && s.run_visible(s.run) {
        s.grid.info = Some(0);
        s.grid.copied = None;
        return true;
    }
    if key.matches("m") {
        s.grid.metric = (s.grid.metric + 1) % METRICS.len();
        s.grid.compare = true;
        s.col = 0;
        s.attempt = 0;
        return true;
    }
    if key.matches("shift+c") || (key.matches("escape") && s.grid.compare && s.query.is_empty()) {
        s.grid.compare = !s.grid.compare;
        s.col = 0;
    } else if key.matches("s") {
        s.grid.sort = (s.grid.sort + 1) % SORTS.len();
        s.col = 0;
    } else if key.matches("o") {
        s.grid.hide_oracle = !s.grid.hide_oracle;
        s.col = 0;
    } else {
        return false;
    }
    s.row = 0;
    s.attempt = 0;
    true
}

/// One matrix column. Harness and mod stack are part of the identity so that
/// ablation runs never pool two different configurations into one pass rate.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Variant<'a> {
    run: usize,
    model: &'a str,
    harness: &'a str,
    mod_name: &'a str,
    mod_digest: &'a str,
}

impl<'a> Variant<'a> {
    fn of(run: usize, t: &'a TrialRecord) -> Self {
        Self {
            run,
            model: &t.model,
            harness: &t.harness,
            mod_name: &t.mod_name,
            mod_digest: &t.mod_digest,
        }
    }
}

/// Rendering, movement and opening a trial all use the same projection.
struct Grid<'a> {
    tasks: Vec<&'a str>,
    variants: Vec<Variant<'a>>,
    cells: BTreeMap<(&'a str, Variant<'a>), Vec<&'a TrialRecord>>,
    depth: BTreeMap<usize, u64>,
}

impl<'a> Grid<'a> {
    fn new(s: &'a State) -> Self {
        let compare = s.grid.compare && labels::scored(s, s.run) > 0;
        let runs = (0..s.data.runs.len()).filter(|&i| {
            i == s.run
                || (compare
                    && s.run_visible(i)
                    && labels::scored(s, i) > 0
                    && labels::comparable(s, s.run, i))
        });
        Self::build(
            s,
            runs.flat_map(|i| s.records(i).iter().map(move |t| (i, t))),
        )
    }

    #[cfg(test)]
    fn project(s: &State, trials: &'a [TrialRecord]) -> Self {
        Self::build(s, trials.iter().map(|t| (s.run, t)))
    }

    fn build(s: &State, trials: impl Iterator<Item = (usize, &'a TrialRecord)>) -> Self {
        let terms: Vec<_> = s.query.split_whitespace().map(str::to_lowercase).collect();
        let mut cells = BTreeMap::<_, Vec<_>>::new();
        let mut tasks = BTreeMap::new();
        let mut variants = BTreeSet::new();
        // RunSpec::expand numbers attempts 1..=k. Infer the planned depth
        // before filtering, including queued and cancelled records.
        let mut depth = BTreeMap::new();
        for (run, t) in trials {
            let cell = cells
                .entry((t.task_id.as_str(), Variant::of(run, t)))
                .or_default();
            cell.push(t);
            let k = depth.entry(run).or_insert(1u64);
            *k = (*k).max(u64::from(t.attempt)).max(cell.len() as u64);
        }
        cells.retain(|&(task, variant), cell| {
            if matches!(s.grid.metric, 1 | 2) && depth.get(&variant.run) != depth.get(&s.run) {
                return false;
            }
            if s.grid.hide_oracle && (variant.harness == "oracle" || variant.model == "oracle") {
                return false;
            }
            if !terms
                .iter()
                .all(|q| find_ci(task, q).is_some() || find_ci(variant.model, q).is_some())
            {
                return false;
            }
            variants.insert(variant);
            let rank = tasks.entry(task).or_insert(2);
            for t in cell.iter() {
                *rank = (*rank).min(priority(t));
            }
            cell.sort_by_key(|t| t.attempt);
            true
        });
        let mut tasks: Vec<_> = tasks.into_iter().collect();
        if s.grid.sort == 0 {
            tasks.sort_by_key(|&(_, rank)| rank);
        }
        let mut tasks: Vec<_> = tasks.into_iter().map(|(task, _)| task).collect();
        match s.grid.sort {
            1 => tasks.sort_by_key(|task| s.data.suites.get(*task)),
            2 => {
                // Equal weight per variant, unscored tasks last.
                let mut rates = BTreeMap::new();
                for ((task, _), cell) in &cells {
                    let n = cell.iter().filter(|t| scored(t)).count();
                    if n > 0 {
                        let (sum, count) = rates.entry(*task).or_insert((0.0, 0));
                        *sum += cell.iter().filter(|t| passed(t)).count() as f64 / n as f64;
                        *count += 1;
                    }
                }
                let rank = |task: &&str| {
                    rates
                        .get(*task)
                        .map_or(f64::INFINITY, |(sum, count)| sum / f64::from(*count))
                };
                tasks.sort_by(|a, b| rank(a).total_cmp(&rank(b)));
            }
            _ => {}
        }
        let mut variants: Vec<_> = variants.into_iter().collect();
        if let Some(&first) = tasks.first() {
            variants.sort_by_key(|&v| {
                let rank = cells
                    .get(&(first, v))
                    .and_then(|cell| cell.iter().map(|t| priority(t)).min());
                (v.run != s.run, v.run, rank.unwrap_or(3))
            });
        }
        Self {
            tasks,
            variants,
            cells,
            depth,
        }
    }

    fn cell(&self, row: usize, col: usize) -> &[&'a TrialRecord] {
        let (Some(task), Some(variant)) = (self.tasks.get(row), self.variants.get(col)) else {
            return &[];
        };
        self.cells
            .get(&(*task, *variant))
            .map_or(&[], Vec::as_slice)
    }

    fn cursor(&self, s: &State) -> (usize, usize) {
        (
            s.row.min(self.tasks.len().saturating_sub(1)),
            s.col.min(self.variants.len().saturating_sub(1)),
        )
    }

    /// Two header lines per column; the second only names what differs.
    fn labels(&self, s: &State) -> Vec<(&'a str, String)> {
        let first = self.variants.first();
        let harness = self
            .variants
            .iter()
            .any(|v| Some(v.harness) != first.map(|f| f.harness));
        let mods = self
            .variants
            .iter()
            .any(|v| Some((v.mod_digest, v.mod_name)) != first.map(|f| (f.mod_digest, f.mod_name)));
        let compare = self
            .variants
            .iter()
            .any(|v| Some(v.run) != first.map(|f| f.run));
        self.variants
            .iter()
            .map(|v| {
                let tail = labels::model(v.model);
                let ambiguous = self
                    .variants
                    .iter()
                    .any(|o| o.model != v.model && labels::model(o.model) == tail);
                let mut parts = Vec::new();
                if compare {
                    let run = &s.data.runs[v.run];
                    let status = match run.status {
                        RunStatus::Completed => "done",
                        RunStatus::Cancelled => "cancel",
                        RunStatus::Failed => "failed",
                        _ if snapshot(s) => "stale",
                        RunStatus::Queued => "queued",
                        RunStatus::Running => "live",
                    };
                    let needed = if matches!(s.grid.metric, 1 | 2) {
                        self.depth[&v.run]
                    } else {
                        1
                    };
                    let covered = self
                        .tasks
                        .iter()
                        .filter(|&&task| {
                            self.cells.get(&(task, *v)).is_some_and(|cell| {
                                cell.iter().filter(|t| scored(t)).count() as u64 >= needed
                            })
                        })
                        .count();
                    parts.push(format!(
                        "#{} {status} {covered}/{}",
                        v.run + 1,
                        self.tasks.len()
                    ));
                }
                if ambiguous {
                    parts.push(v.model.split('/').next().unwrap_or_default().to_owned());
                }
                if harness {
                    parts.push(v.harness.to_owned());
                }
                if mods {
                    let same_name = self
                        .variants
                        .iter()
                        .any(|o| o.mod_name == v.mod_name && o.mod_digest != v.mod_digest);
                    let digest = v.mod_digest.rsplit(':').next().unwrap_or_default();
                    parts.push(match (v.mod_name, same_name) {
                        ("", false) => "no mods".into(),
                        (name, false) => name.into(),
                        (name, true) => {
                            format!("{name}@{}", digest.chars().take(6).collect::<String>())
                        }
                    });
                }
                (tail, parts.join(" "))
            })
            .collect()
    }
}

fn priority(t: &TrialRecord) -> u8 {
    if scored(t) && !passed(t) {
        0
    } else if live(t) {
        1
    } else {
        2
    }
}

// Keep the glyphs chronological while opening the most actionable attempt first.
fn attempt_index(cell: &[&TrialRecord], offset: usize) -> usize {
    let first = cell
        .iter()
        .enumerate()
        .min_by_key(|(_, t)| priority(t))
        .map_or(0, |(i, _)| i);
    (first + offset.min(cell.len().saturating_sub(1))) % cell.len().max(1)
}

/// Statuses that count toward a pass rate, matching `RunDiff::compute`.
fn scored(t: &TrialRecord) -> bool {
    t.status.is_terminal() && t.status != TrialStatus::Cancelled
}

fn passed(t: &TrialRecord) -> bool {
    t.status == TrialStatus::Passed
}

pub(crate) fn live(t: &TrialRecord) -> bool {
    matches!(
        t.status,
        TrialStatus::Preparing | TrialStatus::RunningAgent | TrialStatus::Grading
    )
}

pub(super) fn wall_ms(t: &TrialRecord) -> u64 {
    t.setup_ms
        .saturating_add(t.agent_ms)
        .saturating_add(t.verify_ms)
}

#[derive(Debug, Default, PartialEq)]
struct Summary {
    scored: u64,
    passed: u64,
    eligible: usize,
    /// Mean over cells, so an uneven number of attempts does not reweight tasks.
    rate: Option<f64>,
    median_ms: Option<u64>,
}

fn rate(metric: usize, c: u64, n: u64, k: u64) -> Option<f64> {
    if n == 0 {
        return None;
    }
    match metric {
        1 => tb_core::pass_at_k(n, c, k),
        2 => tb_core::pass_pow_k(n, c, k),
        _ => Some(c as f64 / n as f64),
    }
}

fn summarize<'a>(
    cells: impl Iterator<Item = &'a [&'a TrialRecord]>,
    metric: usize,
    k: u64,
) -> Summary {
    let mut out = Summary::default();
    let mut walls = Vec::new();
    let mut sum = 0.0;
    for cell in cells {
        let (mut n, mut c) = (0, 0);
        for t in cell.iter().filter(|t| scored(t)) {
            n += 1;
            c += u64::from(passed(t));
            walls.push(wall_ms(t));
        }
        if let Some(value) = rate(metric, c, n, k) {
            out.eligible += 1;
            sum += value;
        }
        out.scored += n;
        out.passed += c;
    }
    if walls.is_empty() {
        return out;
    }
    if out.eligible > 0 {
        out.rate = Some(sum / out.eligible as f64);
    }
    walls.sort_unstable();
    let mid = walls.len() / 2;
    out.median_ms = Some(if walls.len() % 2 == 1 {
        walls[mid]
    } else {
        walls[mid - 1].midpoint(walls[mid])
    });
    out
}

/// The trial under the matrix cursor.
pub(crate) fn selected(s: &State) -> Option<&TrialRecord> {
    let grid = Grid::new(s);
    let (row, col) = grid.cursor(s);
    let cell = grid.cell(row, col);
    cell.get(attempt_index(cell, s.attempt)).copied()
}

pub(crate) fn selected_run(s: &State) -> usize {
    let grid = Grid::new(s);
    grid.variants.get(grid.cursor(s).1).map_or(s.run, |v| v.run)
}

/// `(tasks, columns, attempts in the current cell)`.
pub(crate) fn shape(s: &State) -> (usize, usize, usize) {
    let grid = Grid::new(s);
    let (row, col) = grid.cursor(s);
    (
        grid.tasks.len(),
        grid.variants.len(),
        grid.cell(row, col).len(),
    )
}

fn snapshot(s: &State) -> bool {
    !s.demo && (!s.connected || s.offline || s.data.from_disk)
}

fn activity(s: &State, t: &TrialRecord) -> String {
    if t.status == TrialStatus::RunningAgent && !s.live_steps.contains_key(&t.trial_id) {
        "awaiting telemetry".into()
    } else {
        labels::activity(s, t)
    }
}

pub(crate) fn render(s: &State, width: usize, height: usize) -> Vec<Line> {
    let p = s.palette();
    if s.data.runs.is_empty() {
        let mut lines = vec![Row::new(width, p.ink).put("no runs yet", p.ink).done()];
        lines.push(
            Row::new(width, p.ink)
                .put("start one with ", p.muted)
                .put("tb run @systems --oracle", p.ink)
                .done(),
        );
        lines.truncate(height);
        return lines;
    }
    let runs: Vec<_> = (0..s.data.runs.len())
        .filter(|&i| s.run_visible(i))
        .collect();
    let hidden = (0..s.data.runs.len()).filter(|&i| s.incomplete(i)).count();
    let toggle = format!(
        "H {} incomplete ({hidden})",
        if s.show_incomplete { "Hide" } else { "Show" }
    );
    if runs.is_empty() {
        return vec![Row::new(width, p.ink).put(&toggle, p.muted).done()];
    }
    if let Some(offset) = s.grid.info {
        return info(s, width, height, offset);
    }
    if width < 90 || s.grid.compare {
        return main_pane(s, width, height);
    }
    let rail = (width / 4).clamp(23, 38);
    let current = runs.iter().position(|&i| i == s.run).unwrap_or_default();
    let mut left = vec![
        Row::new(rail, p.ink)
            .put("Runs", p.ink)
            .right("[ ]", p.muted)
            .done(),
    ];
    for pos in window(current, runs.len(), height.saturating_sub(2)) {
        let i = runs[pos];
        let run = &s.data.runs[i];
        let active = !run.status.is_terminal() && !snapshot(s);
        let score = if active {
            format!("{}/{}", run.finished, run.total)
        } else {
            percent(run.passed, denominator(s, i))
        };
        let color = if run.status == RunStatus::Completed || active {
            p.ink
        } else {
            p.muted
        };
        let title = labels::title(s, i);
        let name = if run.name == "all" {
            title.split(" · ").next().unwrap_or(&title)
        } else if !run.name.is_empty() && !run.name.starts_with("run-") && run.name != run.run_id {
            &run.name
        } else {
            title
                .split_once(" · ")
                .map_or(title.as_str(), |(_, scope)| scope)
        };
        left.push(
            Row::new(rail, p.ink)
                .put(if i == s.run { "› " } else { "  " }, p.accent)
                .put(&fit(name, rail.saturating_sub(cols(&score) + 3)), color)
                .right(&score, if active { p.accent } else { color })
                .done(),
        );
    }
    if hidden > 0 {
        left.push(Row::new(rail, p.ink).put(&toggle, p.muted).done());
    }
    beside(
        left,
        main_pane(s, width - rail - 3, height),
        rail,
        height,
        p.muted,
    )
}

fn denominator(s: &State, index: usize) -> u64 {
    let run = &s.data.runs[index];
    if run.status == RunStatus::Completed
        && run.total > 0
        && s.records(index).len() < run.total as usize
    {
        run.total
    } else {
        labels::scored(s, index) as u64
    }
}

fn percent(c: u64, n: u64) -> String {
    if n == 0 {
        "—".into()
    } else {
        format!("{:.0}%", 100.0 * c as f64 / n as f64)
    }
}

fn tick(s: &State, t: &TrialRecord) -> (&'static str, Color) {
    let p = s.palette();
    match t.status {
        TrialStatus::Passed => ("│", p.muted),
        TrialStatus::Cancelled | TrialStatus::Queued => ("╵", p.muted),
        _ if live(t) && snapshot(s) => ("╵", p.muted),
        _ if live(t) => (if s.pulse { "╽" } else { "┃" }, p.accent),
        _ => ("┃", p.fail),
    }
}

fn overview(s: &State, index: usize, width: usize, grid: &Grid<'_>) -> Vec<Line> {
    let p = s.palette();
    let run = &s.data.runs[index];
    let trials = s.records(index);
    let tasks = trials
        .iter()
        .map(|t| &t.task_id)
        .collect::<BTreeSet<_>>()
        .len();
    let n = denominator(s, index);
    let stale = !run.status.is_terminal() && snapshot(s);
    let result = if !run.status.is_terminal() {
        format!(
            "{}{}/{}",
            if stale { "last known " } else { "" },
            run.finished,
            run.total
        )
    } else if n == 0 {
        "unscored".into()
    } else {
        format!("{}/{} ({})", run.passed, n, percent(run.passed, n))
    };
    let tail = format!("{result} · {}", money(run.cost_usd));
    let title = if grid.variants.len() > 1 && !s.grid.compare {
        let col = grid.cursor(s).1;
        let labels = grid.labels(s);
        let (model, _) = &labels[col];
        format!(
            "{} tasks · h/l {}/{}  {model}",
            tasks,
            col + 1,
            labels.len()
        )
    } else if let Some(v) = grid
        .variants
        .get(grid.cursor(s).1)
        .filter(|_| !s.grid.compare)
    {
        let model = if v.model.is_empty() {
            v.harness
        } else {
            labels::model(v.model)
        };
        format!(
            "{model} · {tasks} task{}",
            if tasks == 1 { "" } else { "s" }
        )
    } else {
        labels::title(s, index)
    };
    let mut head = Row::new(width, p.ink);
    head.put(&fit(&title, width.saturating_sub(cols(&tail) + 2)), p.ink)
        .right(&tail, p.ink);
    let mut strip = Row::new(width, p.ink);
    let total = trials.len().max(run.total as usize);
    let clipped = total > width;
    let room = width.saturating_sub(2 * usize::from(clipped));
    let selected = if clipped {
        let (row, col) = grid.cursor(s);
        let cell = grid.cell(row, col);
        cell.get(attempt_index(cell, s.attempt))
            .and_then(|t| trials.iter().position(|x| std::ptr::eq(*t, x)))
            .unwrap_or_default()
    } else {
        0
    };
    let range = window(selected, total, room);
    if range.start > 0 {
        strip.put("…", p.muted);
    }
    for i in range.clone() {
        let (mark, color) = trials.get(i).map_or(("╵", p.muted), |t| tick(s, t));
        strip.put(mark, color);
    }
    if range.end < total {
        strip.put("…", p.muted);
    }
    vec![head.done(), strip.done()]
}

pub(crate) fn command(s: &State) -> Option<String> {
    let id = &s.data.runs.get(selected_run(s))?.run_id;
    Some(format!("tb show -- {}", crate::launch::quote(id)))
}

fn info(s: &State, width: usize, height: usize, offset: usize) -> Vec<Line> {
    let p = s.palette();
    let index = selected_run(s);
    let run = &s.data.runs[index];
    let trials = s.records(index);
    let mut cells = BTreeMap::<_, Vec<_>>::new();
    let mut k = 1;
    for t in trials {
        let cell = cells
            .entry((&t.task_id, Variant::of(index, t)))
            .or_default();
        cell.push(t);
        k = k.max(u64::from(t.attempt)).max(cell.len() as u64);
    }
    let stats = |metric| summarize(cells.values().map(Vec::as_slice), metric, k);
    let x = stats(0);
    let tasks = trials
        .iter()
        .map(|t| &t.task_id)
        .collect::<BTreeSet<_>>()
        .len();
    let mut lines = vec![
        Row::new(width, p.ink)
            .put("Run info", p.ink)
            .right(&run.status.to_string(), p.muted)
            .done(),
        vec![],
    ];
    let mut field = |key: &str, value: String| {
        let mut label = key;
        let mut rest = value.as_str();
        loop {
            let mut row = Row::new(width, p.ink);
            row.put(label, p.muted).to(18);
            let room = width.saturating_sub(row.used()).max(2);
            let mut used = 0;
            let end = rest
                .char_indices()
                .find(|(_, c)| {
                    used += char_cols(*c);
                    used > room
                })
                .map_or(rest.len(), |(i, _)| i);
            lines.push(row.put(&rest[..end], p.ink).done());
            if end == rest.len() {
                break;
            }
            rest = &rest[end..];
            label = "";
        }
    };
    field("Run ID", run.run_id.clone());
    let distinct = |get: fn(&TrialRecord) -> &str| {
        trials
            .iter()
            .map(get)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
            .join(", ")
    };
    field("Model", distinct(|t| &t.model));
    field("Harness", distinct(|t| &t.harness));
    field("Engine", distinct(|t| &t.engine_kind));
    field("k", k.to_string());
    field("Age", age(run.started_at.as_deref()));
    field("Scored", format!("{}/{}", x.scored, run.total));
    for (label, rate) in [
        ("pass@1", x.rate),
        ("pass@k", stats(1).rate),
        ("pass^k", stats(2).rate),
    ] {
        field(
            label,
            rate.map_or("—".into(), |v| format!("{:.1}%", 100. * v)),
        );
    }
    field(
        "Wilson 95% CI",
        if x.scored == 0 {
            "—".into()
        } else {
            let ci = tb_core::wilson_ci_95(x.passed, x.scored);
            format!(
                "{:.1}–{:.1}% (scored trials)",
                100. * ci.low,
                100. * ci.high
            )
        },
    );
    field(
        "$/task",
        if tasks == 0 {
            "—".into()
        } else {
            money(run.cost_usd / tasks as f64)
        },
    );
    field("Median wall", x.median_ms.map_or("—".into(), duration));
    field("Command", command(s).unwrap_or_default());
    if let Some(ok) = s.grid.copied {
        field(
            "",
            if ok {
                "Command copied"
            } else {
                "Clipboard unavailable"
            }
            .into(),
        );
    }
    s.grid.info_max.set(lines.len().saturating_sub(height));
    let start = offset.min(s.grid.info_max.get());
    lines.into_iter().skip(start).take(height).collect()
}

/// Both frames are drawn, so the live state never relies on color alone.
pub(super) fn pulse(s: &State) -> &'static str {
    if s.pulse { "◉" } else { "◎" }
}

fn main_pane(s: &State, width: usize, height: usize) -> Vec<Line> {
    let p = s.palette();
    let grid = Grid::new(s);
    let run_index = s.run.min(s.data.runs.len() - 1);
    let run = &s.data.runs[run_index];
    let mut lines = overview(s, run_index, width, &grid);
    let mut controls = Row::new(width, p.ink);
    let multi = grid.variants.len() > 1;
    controls.put("s ", p.muted).put(SORTS[s.grid.sort], p.ink);
    if multi || s.grid.compare {
        controls
            .put("   m ", p.muted)
            .put(METRICS[s.grid.metric], p.accent);
    }
    if multi {
        controls.put("   h/l ", p.muted);
    }
    let note = if !s.grid.compare {
        "C compare"
    } else if grid.variants.iter().any(|v| v.run != s.run) {
        "C exit compare"
    } else if matches!(s.grid.metric, 1 | 2) && grid.depth.len() > 1 {
        "no same-k match · C exit compare"
    } else {
        "C no comparable scored runs"
    };
    let finish_controls = |mut controls: Row| {
        if s.grid.hide_oracle {
            controls.put("   o oracle off", p.muted);
        }
        controls.right(note, p.muted).done()
    };
    if !multi || !s.grid.compare {
        if s.grid.compare {
            lines.push(finish_controls(controls));
        }
        if !grid.tasks.is_empty() {
            let room = height.saturating_sub(lines.len());
            lines.extend(single(s, &grid, width, room));
        } else {
            let text = if !s.trials().is_empty() {
                "no matches · Esc clears search · o toggles oracle"
            } else if run.status.is_terminal() {
                "no trials recorded for this run"
            } else {
                "waiting for the first trial"
            };
            lines.push(Row::new(width, p.ink).put(text, p.muted).done());
        }
        lines.truncate(height);
        return lines;
    }

    let (row, col) = grid.cursor(s);
    let labels = grid.labels(s);
    let detailed = labels.iter().any(|l| !l.1.is_empty());
    // Drop secondary evidence before the grid itself on short terminals.
    let show_cell = height >= 12;
    let reserved = lines.len() + 3 + usize::from(detailed) + if show_cell { 4 } else { 0 };
    let body = height.saturating_sub(reserved).max(1);
    let visible_rows = window(row, grid.tasks.len(), body);

    let longest = grid.tasks.iter().map(|t| cols(t)).max().unwrap_or(0);
    let mut names: Vec<&str> = labels.iter().map(|l| l.0).collect();
    let mut widths = column_widths(&names, &labels);
    let mut task_width = longest.clamp(8, 40);
    let all = |task: usize, widths: &[usize]| {
        task + 2 + widths.iter().map(|w| w + GAP).sum::<usize>() <= width
    };
    // To keep every column visible, shorten model names, then task names.
    if !all(task_width, &widths) {
        names = short_names(&names);
        widths = column_widths(&names, &labels);
    }
    if !s.grid.compare && !all(task_width, &widths) {
        task_width = task_width.min(24);
    }
    task_width = task_width.min(width.saturating_sub(widths[col] + GAP + 2).max(8));
    let room = width.saturating_sub(task_width + 2);
    let shown = visible(col, &widths, room);
    let spare = room.saturating_sub(widths[shown.clone()].iter().sum::<usize>());
    let gap = (spare / shown.len()).clamp(GAP, 12);
    // Right edge of each visible column.
    let ends: Vec<_> = widths[shown.clone()]
        .iter()
        .scan(task_width + 1, |end, w| {
            *end += w + gap;
            Some(*end)
        })
        .collect();

    let place = |row: &mut Row, slot: usize, text: &str, color: Color| {
        let text = fit(text, widths[shown.start + slot]);
        row.to(ends[slot].saturating_sub(cols(&text)))
            .put(&text, color);
    };

    let mut head = Row::new(width, p.ink);
    let hidden = grid.variants.len() - shown.len();
    let corner = if visible_rows.len() < grid.tasks.len() {
        format!(
            "{}–{}/{} tasks",
            visible_rows.start + 1,
            visible_rows.end,
            grid.tasks.len()
        )
    } else {
        "task".into()
    };
    if hidden > 0 {
        let cue = format!(
            "{}{}–{}/{}{}",
            if shown.start > 0 { "← " } else { "" },
            shown.start + 1,
            shown.end,
            grid.variants.len(),
            if shown.end < grid.variants.len() {
                " →"
            } else {
                ""
            }
        );
        controls.put(&cue, p.ink);
    } else {
        controls.put("columns", p.muted);
    }
    lines.push(finish_controls(controls));

    head.put("  ", p.ink)
        .put(&fit(&corner, task_width), p.muted);
    for (slot, c) in shown.clone().enumerate() {
        if c == col {
            head.to(ends[slot].saturating_sub(widths[c] + 2))
                .put("› ", p.accent);
        }
        place(
            &mut head,
            slot,
            names[c],
            if c == col { p.accent } else { p.muted },
        );
    }
    lines.push(head.done());
    if detailed {
        let mut sub = Row::new(width, p.ink);
        if s.grid.compare {
            sub.put(&fit("  task coverage", task_width), p.muted);
        }
        for (slot, c) in shown.clone().enumerate() {
            place(
                &mut sub,
                slot,
                &labels[c].1,
                if c == col { p.ink } else { p.muted },
            );
        }
        lines.push(sub.done());
    }

    lines.push(rule(width, p.muted));
    for r in visible_rows {
        let on = r == row;
        let mut line = Row::new(width, p.ink);
        line.put(if on { "› " } else { "  " }, p.ink)
            .put(&fit(grid.tasks[r], task_width), p.ink);
        for (slot, c) in shown.clone().enumerate() {
            let (text, color) = cell_text(s, grid.cell(r, c), grid.depth[&grid.variants[c].run]);
            if on && c == col {
                // Brackets sit outside the value so digits stay aligned.
                line.to(ends[slot].saturating_sub(cols(&text) + 1))
                    .put("[", p.ink)
                    .put(&text, color)
                    .put("]", p.ink);
            } else {
                place(&mut line, slot, &text, color);
            }
        }
        lines.push(line.done());
    }

    if show_cell {
        lines.push(vec![]);
        lines.extend(cell_detail(s, &grid, row, col, width));
    }
    lines.truncate(height);
    lines
}

fn single(s: &State, grid: &Grid<'_>, width: usize, height: usize) -> Vec<Line> {
    let p = s.palette();
    let (row, col) = grid.cursor(s);
    let mut lines = Vec::new();
    let task = grid
        .tasks
        .iter()
        .map(|name| cols(name))
        .max()
        .unwrap_or_default()
        .clamp(8, (width / 2).clamp(8, 48));
    let glyphs = grid
        .cells
        .values()
        .map(Vec::len)
        .max()
        .unwrap_or_default()
        .min((width / 8).max(1));
    let reason = task + 4 + glyphs * 2;
    for r in window(row, grid.tasks.len(), height) {
        let cell = grid.cell(r, col);
        let on = r == row;
        let mut line = Row::new(width, p.ink);
        line.put(if on { "› " } else { "  " }, p.accent)
            .put(&fit(grid.tasks[r], task), p.ink)
            .to(task + 3);
        if cell.is_empty() {
            lines.push(line.put("—", p.muted).done());
            continue;
        }
        let current = attempt_index(cell, if on { s.attempt } else { 0 });
        for i in window(current, cell.len(), glyphs) {
            let (mark, color) = tick(s, cell[i]);
            line.put(
                if on && current == i && cell.len() > 1 {
                    "›"
                } else {
                    " "
                },
                p.accent,
            )
            .put(mark, color);
        }
        let t = cell[current];
        if priority(t) == 0 {
            let mut cause = labels::reason(t).unwrap_or_else(|| t.status.as_str().into());
            if let Some(msg) = t
                .reward
                .iter()
                .flat_map(|r| r.gates.values())
                .find(|g| !g.passed)
                .and_then(|g| g.message.as_deref())
            {
                cause.push_str(": ");
                cause.push_str(first_line(msg));
            }
            line.to(reason).put(&cause, p.fail);
        } else if live(t) {
            if snapshot(s) {
                line.to(reason).put("last known", p.muted);
            } else {
                line.to(reason).put(&activity(s, t), p.accent);
            }
        }
        lines.push(line.done());
    }
    lines
}

fn column_widths(names: &[&str], labels: &[(&str, String)]) -> Vec<usize> {
    names
        .iter()
        .zip(labels)
        .map(|(name, l)| cols(name).max(cols(&l.1)).clamp(8, 28))
        .collect()
}

/// Drops the `claude-` prefix unless that would make two models look alike.
fn short_names<'a>(names: &[&'a str]) -> Vec<&'a str> {
    let short = |name: &'a str| match name.strip_prefix("claude-") {
        Some(rest) if !rest.is_empty() && !names.contains(&rest) => rest,
        _ => name,
    };
    names.iter().map(|name| short(name)).collect()
}

/// The widest run of columns around `at` that fits, never empty.
fn visible(at: usize, widths: &[usize], room: usize) -> Range<usize> {
    let (mut start, mut end) = (at, at + 1);
    let mut used = widths[at] + GAP;
    loop {
        if end < widths.len() && used + widths[end] + GAP <= room {
            used += widths[end] + GAP;
            end += 1;
        } else if start > 0 && used + widths[start - 1] + GAP <= room {
            start -= 1;
            used += widths[start] + GAP;
        } else {
            return start..end;
        }
    }
}

/// Agent steps of a running trial, known only while its trace is loaded.
fn cell_text(s: &State, cell: &[&TrialRecord], k: u64) -> (String, Color) {
    let p = s.palette();
    if cell.is_empty() {
        return ("·".into(), p.muted);
    }
    if let Some(t) = cell.iter().find(|t| live(t)) {
        if snapshot(s) {
            return ("last known".into(), p.muted);
        }
        let what = match t.status {
            TrialStatus::Preparing => "setup".into(),
            TrialStatus::Grading => "grade".into(),
            _ => s
                .live_steps
                .get(&t.trial_id)
                .map_or("agent".into(), |n| n.to_string()),
        };
        return (format!("{} {what}", pulse(s)), p.accent);
    }
    let n = cell.iter().filter(|t| scored(t)).count();
    if n == 0 {
        let queued = cell.iter().any(|t| t.status == TrialStatus::Queued);
        return (if queued { "queued" } else { "cancel" }.into(), p.muted);
    }
    if s.grid.metric == 3 {
        return (money(cell.iter().map(|t| t.cost_usd).sum()), p.ink);
    }
    if s.grid.metric == 4 {
        return (
            summarize([cell].into_iter(), 0, k)
                .median_ms
                .map_or("-".into(), duration),
            p.ink,
        );
    }
    let c = cell.iter().filter(|t| passed(t)).count();
    let Some(value) = rate(s.grid.metric, c as u64, n as u64, k) else {
        return ("—".into(), p.muted);
    };
    let color = match value {
        0.0 => p.fail,
        1.0 => p.muted,
        _ => p.ink,
    };
    (format!("{:.0}%", 100.0 * value), color)
}

pub(super) fn status_color(s: &State, status: TrialStatus) -> Color {
    let p = s.palette();
    match status {
        TrialStatus::Passed => p.muted,
        TrialStatus::Failed | TrialStatus::Errored => p.fail,
        TrialStatus::TimedOut => p.fail,
        TrialStatus::Queued | TrialStatus::Cancelled => p.muted,
        TrialStatus::Preparing | TrialStatus::RunningAgent | TrialStatus::Grading => p.accent,
    }
}

fn cell_detail(s: &State, grid: &Grid<'_>, row: usize, col: usize, width: usize) -> Vec<Line> {
    let p = s.palette();
    let cell = grid.cell(row, col);
    let v = &grid.variants[col];
    let mut head = Row::new(width, p.ink);
    head.put(grid.tasks[row], p.ink)
        .put("  ", p.ink)
        .put(v.model, p.muted)
        .put("  ", p.ink)
        .put(v.harness, p.muted);
    let mut lines = vec![head.done()];
    if cell.is_empty() {
        lines.push(Row::new(width, p.ink).put("not scheduled", p.muted).done());
        return lines;
    }
    let current = attempt_index(cell, s.attempt);
    let mut attempts = Row::new(width, p.ink);
    attempts.put("attempt ", p.muted);
    for i in window(current, cell.len(), (width / 14).max(1)) {
        let t = cell[i];
        let on = i == current;
        attempts
            .put(if on { "[" } else { " " }, p.ink)
            .put(&format!("{} ", t.attempt), if on { p.ink } else { p.muted })
            .put(t.status.as_str(), if on { p.ink } else { p.muted })
            .put(if on { "]" } else { " " }, p.ink);
    }
    lines.push(attempts.done());

    let t = cell[current];
    let mut facts = Row::new(width, p.ink);
    facts.put(
        &format!(
            "{}  {}  {} in  {} out",
            duration(wall_ms(t)),
            money(t.cost_usd),
            count(t.tokens_in),
            count(t.tokens_out)
        ),
        p.muted,
    );
    let failed: Vec<_> = t
        .reward
        .iter()
        .flat_map(|r| &r.gates)
        .filter(|(_, g)| !g.passed)
        .map(|(name, _)| name.as_str())
        .collect();
    if let Some(error) = t.error.as_deref().filter(|e| !e.is_empty()) {
        facts.put("  ", p.ink).put(first_line(error), p.fail);
    } else if !failed.is_empty() {
        facts
            .put("  failed gates: ", p.muted)
            .put(&failed.join(", "), p.fail);
    }
    lines.push(facts.done());
    lines
}

// Text primitives shared with the trajectory view.

/// Builds one line that never exceeds `max` columns.
pub(super) struct Row {
    spans: Line,
    used: usize,
    max: usize,
    blank: Color,
}

impl Row {
    pub(super) fn new(max: usize, blank: Color) -> Self {
        Self {
            spans: Vec::new(),
            used: 0,
            max,
            blank,
        }
    }
    pub(super) fn put(&mut self, text: &str, color: Color) -> &mut Self {
        let text = fit(text, self.max - self.used);
        self.used += cols(&text);
        if !text.is_empty() {
            self.spans.push((text, color));
        }
        self
    }
    /// Pads with blanks up to column `at`.
    pub(super) fn to(&mut self, at: usize) -> &mut Self {
        let pad = at.min(self.max).saturating_sub(self.used);
        let blank = self.blank;
        self.put(&" ".repeat(pad), blank)
    }
    pub(super) fn right(&mut self, text: &str, color: Color) -> &mut Self {
        let at = self.max.saturating_sub(cols(text));
        self.to(at).put(text, color)
    }
    /// Like `put`, with every occurrence of a search term in `hit`.
    pub(super) fn put_marked(
        &mut self,
        text: &str,
        color: Color,
        hit: Color,
        terms: &[String],
    ) -> &mut Self {
        let text = fit(text, self.max - self.used);
        let mut rest = text.as_str();
        while let Some(found) = terms
            .iter()
            .filter_map(|t| find_ci(rest, t))
            .min_by_key(|r| (r.start, usize::MAX - r.end))
        {
            self.put(&rest[..found.start], color)
                .put(&rest[found.clone()], hit);
            rest = &rest[found.end..];
        }
        self.put(rest, color)
    }
    pub(super) fn used(&self) -> usize {
        self.used
    }
    pub(super) fn done(&mut self) -> Line {
        std::mem::take(&mut self.spans)
    }
}

pub(super) fn rule(width: usize, color: Color) -> Line {
    vec![("─".repeat(width), color)]
}

/// Joins two panes with a three-column gutter.
fn beside(
    left: Vec<Line>,
    right: Vec<Line>,
    left_width: usize,
    height: usize,
    color: Color,
) -> Vec<Line> {
    let (mut left, mut right) = (left.into_iter(), right.into_iter());
    (0..height.min(left.len().max(right.len())))
        .map(|_| {
            let mut line = left.next().unwrap_or_default();
            let used: usize = line.iter().map(|s| cols(&s.0)).sum();
            let pad = " ".repeat(left_width.saturating_sub(used));
            line.push((format!("{pad}   "), color));
            line.extend(right.next().unwrap_or_default());
            line
        })
        .collect()
}

/// The slice of `len` items, at most `size` long, that keeps `at` centered.
pub(super) fn window(at: usize, len: usize, size: usize) -> Range<usize> {
    let size = size.min(len);
    let start = at.saturating_sub(size / 2).min(len - size);
    start..start + size
}

/// Terminal columns of one character. Covers the blocks terminals draw wide.
pub(super) fn char_cols(c: char) -> usize {
    match c as u32 {
        0..=0x1f | 0x7f..=0x9f => 0,
        0x20..=0x2ff => 1,
        0x300..=0x36f | 0x200b..=0x200f | 0x20d0..=0x20ff | 0xfe00..=0xfe0f | 0xfeff => 0,
        0x1100..=0x115f
        | 0x231a..=0x231b
        | 0x23e9..=0x23ec
        | 0x2705
        | 0x274c
        | 0x2e80..=0x303e
        | 0x3041..=0xa4cf
        | 0xac00..=0xd7a3
        | 0xf900..=0xfaff
        | 0xfe30..=0xfe6f
        | 0xff00..=0xff60
        | 0xffe0..=0xffe6
        | 0x1f300..=0x1f64f
        | 0x1f680..=0x1f6ff
        | 0x1f900..=0x1f9ff
        | 0x20000..=0x3fffd => 2,
        _ => 1,
    }
}

pub(super) fn cols(text: &str) -> usize {
    text.chars().map(char_cols).sum()
}

/// Drops terminal escapes and control characters. Agent output is untrusted
/// and must not be able to move the cursor.
pub(super) fn printable(text: &str) -> impl Iterator<Item = char> + '_ {
    let mut chars = text.chars().peekable();
    let mut spaces = 0;
    std::iter::from_fn(move || {
        if spaces > 0 {
            spaces -= 1;
            return Some(' ');
        }
        loop {
            match chars.next()? {
                '\u{1b}' => match chars.next() {
                    Some('[') => while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {},
                    Some(']') => {
                        while let Some(c) = chars.next() {
                            if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some())
                            {
                                break;
                            }
                        }
                    }
                    _ => {}
                },
                '\t' => {
                    spaces = 3;
                    return Some(' ');
                }
                '\n' => return Some(' '),
                c if c.is_control() => {}
                c => return Some(c),
            }
        }
    })
}

/// Printable text cut to `max` columns, ending in an ellipsis when shortened.
pub(super) fn fit(text: &str, max: usize) -> String {
    let (mut out, mut used) = (String::new(), 0);
    for c in printable(text) {
        let w = char_cols(c);
        if used + w > max {
            while used + 1 > max {
                let Some(last) = out.pop() else {
                    return out;
                };
                used -= char_cols(last);
            }
            out.push('…');
            return out;
        }
        out.push(c);
        used += w;
    }
    out
}

pub(super) fn first_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
}

/// Case-insensitive search. `needle` must already be lowercase.
pub(super) fn find_ci(hay: &str, needle: &str) -> Option<Range<usize>> {
    if needle.is_empty() {
        return None;
    }
    if needle.is_ascii() {
        let at = hay
            .as_bytes()
            .windows(needle.len())
            .position(|w| w.eq_ignore_ascii_case(needle.as_bytes()))?;
        return Some(at..at + needle.len());
    }
    hay.char_indices().find_map(|(start, _)| {
        let mut want = needle.chars().peekable();
        for (i, c) in hay[start..].char_indices() {
            for lower in c.to_lowercase() {
                want.next_if_eq(&lower)?;
            }
            if want.peek().is_none() {
                return Some(start..start + i + c.len_utf8());
            }
        }
        None
    })
}

pub(super) fn money(usd: f64) -> String {
    match usd.abs() {
        v if !v.is_finite() => "-".into(),
        v if v >= 1000.0 => format!("${usd:.0}"),
        v if v >= 1.0 => format!("${usd:.2}"),
        v if v >= 0.001 || v == 0.0 => format!("${usd:.3}"),
        _ => format!("${usd:.5}"),
    }
}

pub(super) fn duration(ms: u64) -> String {
    crate::charts::duration(ms as f64 / 1e3)
}

pub(super) fn count(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

fn elapsed(started: Option<&str>) -> Option<i64> {
    let at = chrono::DateTime::parse_from_rfc3339(started?).ok()?;
    Some((chrono::Utc::now() - at.to_utc()).num_seconds().max(0))
}

fn age(started: Option<&str>) -> String {
    let Some(secs) = elapsed(started) else {
        return "-".into();
    };
    match secs {
        0..60 => format!("{secs}s"),
        60..3_600 => format!("{}m", secs / 60),
        3_600..86_400 => format!("{}h", secs / 3_600),
        _ => format!("{}d", secs / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trial(task: &str, digest: &str, attempt: u32, status: TrialStatus) -> TrialRecord {
        TrialRecord {
            task_id: task.into(),
            model: "p/m".into(),
            mod_digest: digest.into(),
            attempt,
            status,
            agent_ms: 1000 * u64::from(attempt + 1),
            cost_usd: 0.5,
            ..Default::default()
        }
    }

    #[test]
    fn only_failure_and_live_ticks_use_signal_colors() {
        use TrialStatus::*;
        let mut s = State::default();
        s.connected = true;
        let p = s.palette();
        for (status, mark, color) in [
            (Passed, "│", p.muted),
            (Cancelled, "╵", p.muted),
            (Queued, "╵", p.muted),
            (RunningAgent, "┃", p.accent),
            (Failed, "┃", p.fail),
            (TimedOut, "┃", p.fail),
            (Errored, "┃", p.fail),
        ] {
            assert_eq!(tick(&s, &trial("a", "", 1, status)), (mark, color));
        }
        let records = [
            trial("a", "", 1, Passed),
            trial("a", "", 2, Failed),
            trial("a", "", 3, Passed),
        ];
        assert_eq!(
            cell_text(&s, &records.iter().collect::<Vec<_>>(), 3),
            ("67%".into(), p.ink)
        );
        s.offline = true;
        assert_eq!(tick(&s, &trial("a", "", 1, RunningAgent)), ("╵", p.muted));
    }

    #[test]
    fn cancellations_count_only_toward_cost() {
        let mut s = State::default();
        let trials = [
            trial("a", "", 0, TrialStatus::Passed),
            trial("a", "", 1, TrialStatus::Failed),
            trial("a", "", 2, TrialStatus::Cancelled),
        ];
        let cell = [&trials[0], &trials[1], &trials[2]];
        for (metric, expected) in ["50%", "—", "—", "$1.50", "1.5s"].into_iter().enumerate() {
            s.grid.metric = metric;
            assert_eq!(cell_text(&s, &cell, 3).0, expected);
        }
    }

    #[test]
    fn projection_sorts_filters_and_keeps_the_correct_cell() {
        use TrialStatus::{Failed, Passed, Queued};
        let mut s = State::default();
        s.data.suites.insert("a".into(), "z".into());
        s.data.suites.insert("b".into(), "x".into());
        s.data.suites.insert("c".into(), "x".into());
        let mut trials = [
            trial("a", "", 0, Passed),
            trial("b", "", 0, Failed),
            trial("c", "", 0, Queued),
            trial("b", "", 0, Passed),
        ];
        trials[3].model = "oracle".into();
        for (sort, expected) in [
            ["b", "a", "c"],
            ["b", "c", "a"],
            ["b", "a", "c"],
            ["a", "b", "c"],
        ]
        .into_iter()
        .enumerate()
        {
            s.grid.sort = sort;
            let grid = Grid::project(&s, &trials);
            assert_eq!(grid.tasks, expected);
            assert_eq!(grid.cell(0, 0)[0].task_id, expected[0]);
        }
        s.query = "B P/M".into();
        let grid = Grid::project(&s, &trials);
        assert_eq!(grid.tasks, ["b"]);
        assert_eq!(grid.variants.len(), 1);
        assert_eq!(grid.cell(0, 0)[0].status, Failed);
        s.query = "oracle".into();
        assert_eq!(Grid::project(&s, &trials).tasks, ["b"]);
        s.grid.hide_oracle = true;
        assert!(Grid::project(&s, &trials).tasks.is_empty());
    }

    #[test]
    fn mods_get_their_own_column_and_attempts_sort() {
        use TrialStatus::{Failed, Passed};
        let trials = [
            trial("b", "x", 1, Failed),
            trial("b", "x", 0, Passed),
            trial("a", "y", 0, Passed),
        ];
        let grid = Grid::project(&State::default(), &trials);
        assert_eq!(grid.tasks, ["b", "a"]);
        assert_eq!(grid.variants.len(), 2);
        assert_eq!(grid.cell(0, 0)[0].attempt, 0);
        assert!(grid.cell(1, 0).is_empty());
    }

    #[test]
    fn opens_failure_then_cycles_chronologically_and_compares_distinct_runs() {
        use TrialStatus::{Cancelled, Failed, Passed, RunningAgent};
        let mut s = State::default();
        for (id, status) in [("current", Failed), ("other", Passed), ("empty", Cancelled)] {
            s.data.runs.push(tb_core::RunSummary {
                run_id: id.into(),
                ..Default::default()
            });
            let mut trials = vec![
                trial("a", "", 1, status),
                trial("b", "", 1, status),
                trial("c", "", 1, status),
            ];
            if id == "current" {
                trials[0].status = Passed;
                trials[1].status = RunningAgent;
                trials.push(trial("c", "", 0, Passed));
            }
            s.data.trials.insert(id.into(), trials);
        }
        assert_eq!(Grid::new(&s).tasks, ["c", "b", "a"]);
        assert_eq!(shape(&s), (3, 1, 2));
        assert_eq!(selected(&s).unwrap().status, Failed);
        s.attempt = 1;
        assert_eq!(selected(&s).unwrap().status, Passed);
        s.attempt = 0;
        s.grid.compare = true;
        assert_eq!(shape(&s), (3, 2, 2));
        s.col = 1;
        assert_eq!(selected_run(&s), 1);
        assert_eq!(selected(&s).unwrap().status, Passed);
    }

    #[test]
    fn inspector_fits_real_names_and_live_activity_at_96_and_120_columns() {
        use TrialStatus::{Failed, Passed, RunningAgent};
        let mut s = State::default();
        let mut failure = trial("eval-self-check-anti-cheat", "", 1, Failed);
        failure.error = Some("check, correct_solutions".into());
        s.data.runs.push(tb_core::RunSummary {
            status: RunStatus::Completed,
            total: 51,
            finished: 51,
            passed: 47,
            ..Default::default()
        });
        s.data.trials.insert(
            String::new(),
            vec![
                failure,
                trial("speculative-kv-cache-divergence", "", 1, Passed),
                trial("ci-flaky-and-rebase-recovery", "", 1, Passed),
            ],
        );
        let frame = |s: &State, width| {
            render(s, width, 24)
                .into_iter()
                .map(|line| line.into_iter().map(|(text, _)| text).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };
        for width in [92, 116] {
            let completed = frame(&s, width);
            for expected in [
                "check, correct_solutions",
                "speculative-kv-cache-divergence",
                "┃││",
                "47/51 (92%)",
            ] {
                assert!(completed.contains(expected), "{completed}");
            }
        }
        let run = &mut s.data.runs[0];
        run.status = RunStatus::Running;
        run.finished = 19;
        run.passed = 17;
        s.data.trials.get_mut("").unwrap()[2].status = RunningAgent;
        s.live_steps.insert(String::new(), 14);
        s.live_tools.insert(String::new(), "shell: pytest".into());
        s.connected = true;
        for width in [92, 116] {
            let running = frame(&s, width);
            assert!(running.contains("19/51"), "{running}");
            assert_eq!(
                running.matches("step 14 · shell: pytest").count(),
                1,
                "{running}"
            );
        }
        for (connected, offline, disk) in [
            (false, false, false),
            (true, true, false),
            (true, false, true),
        ] {
            s.connected = connected;
            s.offline = offline;
            s.data.from_disk = disk;
            let stale = frame(&s, 116);
            assert!(
                stale.contains("last known")
                    && !stale.contains("Active now")
                    && !stale.contains("ETA"),
                "{stale}"
            );
        }
    }

    #[test]
    fn summary_ignores_unscored_trials() {
        use TrialStatus::{Cancelled, Errored, Passed, RunningAgent};
        let trials = [
            trial("a", "", 0, Passed),
            trial("a", "", 1, Errored),
            trial("b", "", 0, Passed),
            trial("b", "", 1, Passed),
            trial("b", "", 2, RunningAgent),
            trial("c", "", 0, Cancelled),
        ];
        let grid = Grid::project(&State::default(), &trials);
        let summary = |metric| summarize(grid.cells.values().map(Vec::as_slice), metric, 2);
        let x = summary(0);
        assert_eq!((x.passed, x.scored), (3, 4));
        assert_eq!(x.rate, Some(0.75));
        assert_eq!(summary(1).rate, Some(1.0));
        assert_eq!(summary(2).rate, Some(0.5));
        assert_eq!(x.median_ms, Some(1500));
        assert_eq!(summarize([].into_iter(), 0, 2), Summary::default());
    }

    #[test]
    fn pass_pow_skips_underfilled_cells_even_after_filtering() {
        use TrialStatus::{Cancelled, Failed, Passed, Queued};
        let mut s = State::default();
        s.grid.metric = 2;
        let trials = [
            trial("full", "", 1, Passed),
            trial("full", "", 2, Failed),
            trial("full", "", 3, Passed),
            trial("partial", "", 1, Passed),
            trial("partial", "", 2, Passed),
            trial("partial", "", 3, Cancelled),
            trial("sparse", "", 1, Passed),
            trial("sparse", "", 2, Queued),
        ];
        for query in ["", "partial", "sparse"] {
            s.query = query.into();
            let grid = Grid::project(&s, &trials);
            let k = grid.depth[&0];
            assert_eq!(k, 3);
            let stats = summarize(grid.cells.values().map(Vec::as_slice), 2, k);
            assert_eq!(stats.rate, query.is_empty().then_some(0.0));
            assert_eq!(stats.eligible, usize::from(query.is_empty()));
            assert_eq!(
                cell_text(&s, grid.cell(0, 0), k).0,
                if query.is_empty() { "0%" } else { "—" }
            );
        }
        assert_eq!(rate(2, 3, 4, 3), Some(0.25));
    }

    #[test]
    fn compare_fits_three_runs_and_marks_hidden_columns() {
        let mut s = State::default();
        s.grid.compare = true;
        let task = "speculative-kv-cache-divergence";
        for index in 0..4 {
            let id = index.to_string();
            let mut record = trial(task, "", 1, TrialStatus::Passed);
            record.model = "deepseek-flash".into();
            s.data.trials.insert(id.clone(), vec![record]);
            s.data.runs.push(tb_core::RunSummary {
                run_id: id,
                status: RunStatus::Completed,
                ..Default::default()
            });
            if index < 2 {
                continue;
            }
            let frame = render(&s, 92, 24)
                .into_iter()
                .map(|line| line.into_iter().map(|(text, _)| text).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n");
            for text in [
                "› deepseek-flash",
                "#1 done 1/1",
                "#2 done 1/1",
                "#3 done 1/1",
                task,
            ] {
                assert!(frame.contains(text), "{frame}");
            }
            assert_eq!(frame.contains('→'), index == 3, "{frame}");
        }
    }

    #[test]
    fn text_is_sanitized_and_bounded() {
        assert_eq!(fit("\u{1b}[31mred\u{1b}[0m\r\u{7}", 10), "red");
        assert_eq!(fit("\u{1b}]0;title\u{7}ok", 10), "ok");
        assert_eq!(fit("abcdef", 4), "abc…");
        assert_eq!(fit("日本語", 4), "日…");
        assert_eq!(fit("abc", 0), "");
        for max in 0..12 {
            assert!(cols(&fit("日本 wide\ttext", max)) <= max);
        }
    }

    #[test]
    fn search_folds_case_on_char_boundaries() {
        assert_eq!(find_ci("naïve ERROR", "error"), Some(7..12));
        assert_eq!(find_ci("CAFÉ x", "é"), Some(3..5));
        assert_eq!(find_ci("abc", "abcd"), None);
    }

    #[test]
    fn units_do_not_round_up_a_scale() {
        assert_eq!(duration(59_999), "1m00s");
        assert_eq!(duration(184_600), "3m05s");
        assert_eq!(money(0.014), "$0.014");
        assert_eq!(money(0.00042), "$0.00042");
    }

    #[test]
    fn short_names_stay_distinct_and_columns_fit() {
        assert_eq!(
            short_names(&["claude-opus-5-6", "gpt-codex", "claude-x", "x"]),
            ["opus-5-6", "gpt-codex", "claude-x", "x"]
        );
        assert_eq!(visible(0, &[8, 8, 8], 24), 0..2);
        assert_eq!(visible(2, &[8, 8, 8], 24), 1..3);
        assert_eq!(visible(1, &[8, 8, 8], 0), 1..2);
    }

    #[test]
    fn windows_stay_in_bounds() {
        assert_eq!(window(0, 0, 5), 0..0);
        assert_eq!(window(9, 10, 4), 6..10);
        assert_eq!(window(5, 10, 4), 3..7);
    }
}
