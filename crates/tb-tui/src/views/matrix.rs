//! Focused run inspector and opt-in cross-run comparison.

use std::{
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
}

pub(crate) fn key(s: &mut State, key: &KeyEvent) -> bool {
    if key.matches("m") {
        s.grid.metric = (s.grid.metric + 1) % METRICS.len();
        if s.grid.compare {
            s.col = 0;
            s.attempt = 0;
        }
        return true;
    }
    if key.matches("shift+c") {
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
    if runs.is_empty() {
        return vec![
            Row::new(width, p.ink)
                .put("No scored runs · H show all", p.muted)
                .done();
            height.min(1)
        ];
    }
    if width < 116 || s.grid.compare {
        return main_pane(s, width, height);
    }
    // Reserve 89 for the inspector: 31 task, 18 attempts/pass/gaps, 24 gate, 16 cost/wall.
    let rail = (width / 4).min(38).min(width - 92);
    let current = runs.iter().position(|&i| i == s.run).unwrap_or_default();
    let mut left = vec![
        Row::new(rail, p.ink)
            .put("Runs", p.ink)
            .right(
                if s.hide_unscored {
                    "H show all"
                } else {
                    "H hide empty"
                },
                p.muted,
            )
            .done(),
        vec![],
    ];
    for pos in window(current, runs.len(), height.saturating_sub(2) / 2) {
        let i = runs[pos];
        let run = &s.data.runs[i];
        let tail = age(run.started_at.as_deref());
        let mut row = Row::new(rail, p.ink);
        let color = if i == s.run { p.ink } else { p.muted };
        row.put(if i == s.run { "› " } else { "  " }, p.accent);
        let name = labels::title(s, i);
        let name = if run.name == "all" {
            name.split_once(" · ")
                .map_or(name.as_str(), |(model, _)| model)
        } else {
            &name
        };
        left.push(row.put(name, color).done());
        let mut detail = Row::new(rail, p.ink);
        detail.to(2);
        let status = match run.status {
            RunStatus::Running if snapshot(s) => {
                format!("last known {}/{}", run.finished, run.total)
            }
            RunStatus::Running => format!("{} {}/{} done", pulse(s), run.finished, run.total),
            RunStatus::Completed => format!("{}/{} passed", run.passed, run.total),
            RunStatus::Cancelled => format!("⊘ {}/{} scored", labels::scored(s, i), run.total),
            _ => run.status.to_string(),
        };
        left.push(
            detail
                .put(
                    &status,
                    if run.status == RunStatus::Running {
                        p.accent
                    } else {
                        p.muted
                    },
                )
                .right(&tail, p.muted)
                .done(),
        );
    }
    beside(
        left,
        main_pane(s, width - rail - 3, height),
        rail,
        height,
        p.muted,
    )
}

fn overview(s: &State, index: usize, width: usize, depth: Option<u64>) -> Vec<Line> {
    let p = s.palette();
    let run = &s.data.runs[index];
    let trials = s.records(index);
    let color = match run.status {
        RunStatus::Running => p.accent,
        RunStatus::Completed => p.pass,
        RunStatus::Failed => p.fail,
        RunStatus::Cancelled => p.warn,
        RunStatus::Queued => p.muted,
    };
    let mut head = Row::new(width, p.ink);
    let position = format!("[ ] run {}/{}", index + 1, s.data.runs.len());
    let stale = !run.status.is_terminal() && snapshot(s);
    let badge = if stale {
        format!("[last known: {}]  ", run.status)
    } else {
        format!("[{}]  ", run.status.to_string().to_uppercase())
    };
    head.put(&badge, if stale { p.warn } else { color });
    let room = width.saturating_sub(head.used + cols(&position) + 2);
    head.put(&fit(&labels::title(s, index), room.max(16)), p.ink);
    if head.used + cols(&position) < width {
        head.right(&position, p.muted);
    }
    let mut lines = vec![head.done()];
    let mut active = Vec::new();
    let mut failed = 0;
    let mut cancelled = 0;
    for t in trials {
        if live(t) {
            active.push(t);
        } else if t.status == TrialStatus::Cancelled {
            cancelled += 1;
        } else if scored(t) && !passed(t) {
            failed += 1;
        }
    }
    let k = depth.map_or_else(|| "–".into(), |k| k.to_string());
    let distinct = |field: fn(&TrialRecord) -> &str| {
        trials
            .iter()
            .map(field)
            .filter(|v| !v.is_empty())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
            .join(", ")
    };
    let harness = distinct(|t| &t.harness);
    let engine = distinct(|t| &t.engine_kind);
    let mut meta = Row::new(width, p.ink);
    let age = age(run.started_at.as_deref());
    let age = if age == "-" {
        String::new()
    } else {
        format!("{age} ago  ·  ")
    };
    let tail = format!("k={k}  ·  {age}{}", money(run.cost_usd));
    let config = [harness, engine]
        .into_iter()
        .filter(|v| !v.is_empty())
        .collect::<Vec<_>>()
        .join("  ·  ");
    meta.put(
        &fit(&config, width.saturating_sub(cols(&tail) + 2)),
        p.muted,
    )
    .right(&tail, p.ink);
    lines.push(meta.done());

    let total = run.total;
    let done = run.finished;
    let running = !run.status.is_terminal();
    let partial = !running && (cancelled > 0 || run.status == RunStatus::Cancelled);
    let progress_count = if running { done } else { run.passed };
    let denominator = if partial {
        labels::scored(s, index) as u64
    } else {
        total
    };
    let percent = if denominator == 0 {
        "—".into()
    } else {
        format!("{:.0}%", 100.0 * progress_count as f64 / denominator as f64)
    };
    let text = if running {
        format!("{done}/{total} done  {percent}")
    } else if partial {
        let result = if denominator == 0 {
            "— passed".into()
        } else {
            format!("{}/{denominator} passed ({percent})", run.passed)
        };
        format!("{denominator}/{total} scored · {result} · {cancelled} cancelled")
    } else {
        format!(
            "{}/{total} passed  {percent}  ·  {failed} failed",
            run.passed
        )
    };
    let bars = width.saturating_sub(cols(&text) + 2).min(56);
    let bar_count = if partial { denominator } else { done };
    let filled = (bar_count.min(total) * bars as u64 / total.max(1)) as usize;
    let passed = (run.passed.min(bar_count).min(total) * bars as u64 / total.max(1)) as usize;
    let mut progress = Row::new(width, p.ink);
    progress
        .put(&"█".repeat(passed), p.pass)
        .put(&"▓".repeat(filled - passed), p.fail)
        .put(&"░".repeat(bars - filled), p.muted)
        .to(if bars == 0 { 0 } else { bars + 2 })
        .put(&text, p.ink);
    lines.push(progress.done());
    if running {
        let left = total.saturating_sub(done);
        let queued = left.saturating_sub(active.len() as u64);
        let mut counts = Row::new(width, p.ink);
        counts
            .put(&format!("{} pass", run.passed), p.pass)
            .put(&format!("   {failed} fail"), p.fail)
            .put(&format!("   {} active", active.len()), p.accent)
            .put(&format!("   {queued} queued"), p.muted);
        if !stale {
            let eta = elapsed(run.started_at.as_deref())
                .filter(|_| done > 0)
                .map_or_else(
                    || "–".into(),
                    |secs| crate::charts::duration(secs as f64 * left as f64 / done as f64),
                );
            counts.right(&format!("ETA {eta}"), p.ink);
        }
        lines.push(counts.done());
        if !active.is_empty() && !stale {
            let mut strip = Row::new(width, p.ink);
            strip.put("Active now  ", p.accent);
            for (i, t) in active.iter().enumerate() {
                let item = format!(
                    "{} #{}  {}",
                    fit(&t.task_id, width / 3),
                    t.attempt,
                    activity(s, t)
                );
                if i > 0 && strip.used + cols(&item) + 10 > width {
                    strip.right(&format!(" +{}", active.len() - i), p.muted);
                    break;
                }
                if i > 0 {
                    strip.put("  ·  ", p.muted);
                }
                strip.put(&item, p.ink);
            }
            lines.push(strip.done());
        }
    }
    lines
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
    let mut lines = overview(s, run_index, width, grid.depth.get(&run_index).copied());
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
            controls.put("   o oracle off", p.warn);
        }
        controls.right(note, p.muted).done()
    };
    if !multi {
        lines.push(finish_controls(controls));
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
    let summary = !s.grid.compare && height >= 16;

    let (row, col) = grid.cursor(s);
    let labels = grid.labels(s);
    let detailed = labels.iter().any(|l| !l.1.is_empty());
    // Drop secondary evidence before the grid itself on short terminals.
    let show_cell = height >= 12;
    let reserved = lines.len()
        + 3
        + usize::from(detailed)
        + usize::from(summary)
        + if show_cell { 4 } else { 0 };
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
    if summary {
        lines.push(summary_line(s, &grid, width));
    }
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
    let (row, _) = grid.cursor(s);
    let show_cost = width >= 65;
    let end = width.saturating_sub(if show_cost { 16 } else { 0 });
    let task = grid
        .tasks
        .iter()
        .map(|name| cols(name))
        .max()
        .unwrap_or(0)
        .clamp(8, end.saturating_sub(42).max(end * 2 / 5).clamp(8, 48));
    let attempts = task + 3;
    let glyphs = grid
        .cells
        .values()
        .map(Vec::len)
        .max()
        .unwrap_or(0)
        .clamp(8, (end / 5).max(8));
    let pass = attempts + glyphs + 1;
    let reason = pass + 6;
    let mut head = Row::new(width, p.ink);
    let caption = if snapshot(s) && !s.data.runs[s.run].status.is_terminal() {
        "Gate / last known"
    } else if end.saturating_sub(reason) >= 26 {
        "Failing Gate / Live Status"
    } else {
        "Gate / Live"
    };
    head.put("  Task", p.muted)
        .to(attempts)
        .put("Attempts", p.muted)
        .to(pass)
        .put("Pass", p.muted)
        .to(reason)
        .put(&fit(caption, end.saturating_sub(reason)), p.muted);
    if show_cost {
        head.right("Cost    Wall", p.muted);
    }
    let mut lines = vec![head.done(), rule(width, p.muted)];
    for r in window(row, grid.tasks.len(), height.saturating_sub(2)) {
        let cell = grid.cell(r, 0);
        let on = r == row;
        let current = attempt_index(cell, if on { s.attempt } else { 0 });
        let mut line = Row::new(width, p.ink);
        line.put(if on { "› " } else { "  " }, p.accent)
            .put(&fit(grid.tasks[r], task), p.ink)
            .to(attempts);
        for i in window(current, cell.len(), glyphs.saturating_sub(2)) {
            let t = cell[i];
            let mark = match t.status {
                TrialStatus::Passed => "✓",
                TrialStatus::Failed => "✗",
                TrialStatus::Cancelled => "⊘",
                TrialStatus::Queued => "·",
                TrialStatus::Errored => "!",
                TrialStatus::TimedOut => "⏱",
                _ => "●",
            };
            let selected = on && i == current && cell.len() > 1;
            if selected {
                line.put("[", p.ink);
            }
            line.put(mark, status_color(s, t.status));
            if selected {
                line.put("]", p.ink);
            }
        }
        let n = cell.iter().filter(|t| scored(t)).count();
        let c = cell.iter().filter(|t| passed(t)).count();
        let value = if n == 0 {
            "–".into()
        } else {
            format!("{c}/{n}")
        };
        line.to(pass).put(
            &fit(&value, 7),
            if c < n {
                p.fail
            } else if n > 0 {
                p.pass
            } else {
                p.muted
            },
        );
        let t = cell[current];
        let what = if priority(t) == 0 {
            labels::reason(t).unwrap_or_else(|| t.status.as_str().into())
        } else if passed(t) {
            "ok".into()
        } else {
            activity(s, t)
        };
        line.to(reason).put(
            &fit(&what, end.saturating_sub(reason)),
            status_color(s, t.status),
        );
        if show_cost && !cell.iter().all(|t| t.status == TrialStatus::Queued) {
            let wall = cell
                .iter()
                .fold(0u64, |sum, t| sum.saturating_add(wall_ms(t)));
            let cost = money(cell.iter().map(|t| t.cost_usd).sum());
            line.to(width.saturating_sub(8 + cols(&cost)))
                .put(&cost, p.muted)
                .right(&duration(wall), p.muted);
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

fn summary_line(s: &State, grid: &Grid<'_>, width: usize) -> Line {
    let p = s.palette();
    let metric = if s.grid.metric < 3 { s.grid.metric } else { 0 };
    let k = grid.depth[&s.run];
    let x = summarize(grid.cells.values().map(Vec::as_slice), metric, k);
    let mut row = Row::new(width, p.ink);
    let Some(rate) = x.rate else {
        if matches!(metric, 1 | 2) {
            return row
                .put(
                    &format!("{} — no cells with {k} scored attempts", METRICS[metric]),
                    p.muted,
                )
                .done();
        }
        return row.put("no scored trials yet", p.muted).done();
    };
    let mut estimate = format!("{:.0}%", rate * 100.0);
    if matches!(metric, 1 | 2) && x.eligible < grid.cells.len() {
        estimate.push_str(&format!(" ({}/{} cells)", x.eligible, grid.cells.len()));
    }
    let items = [
        (METRICS[metric], estimate),
        ("passed", format!("{}/{}", x.passed, x.scored)),
        (
            "cost",
            money(grid.cells.values().flatten().map(|t| t.cost_usd).sum()),
        ),
        ("median", x.median_ms.map_or("-".into(), duration)),
    ];
    for (label, value) in items {
        let lead = if row.used == 0 { 0 } else { 3 };
        if row.used + lead + cols(label) + 1 + cols(&value) > width {
            break;
        }
        let at = row.used + lead;
        row.to(at)
            .put(label, p.muted)
            .put(" ", p.ink)
            .put(&value, p.ink);
    }
    row.done()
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
        1.0 => p.pass,
        _ => p.ink,
    };
    (format!("{:.0}%", 100.0 * value), color)
}

pub(super) fn status_color(s: &State, status: TrialStatus) -> Color {
    let p = s.palette();
    match status {
        TrialStatus::Passed => p.pass,
        TrialStatus::Failed | TrialStatus::Errored => p.fail,
        TrialStatus::TimedOut => p.warn,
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
                "ok",
                "█▓",
                "47/51 passed  92%",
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
            assert!(running.contains("19/51 done  37%"), "{running}");
            assert_eq!(
                running.matches("step 14 · shell: pytest").count(),
                2,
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
