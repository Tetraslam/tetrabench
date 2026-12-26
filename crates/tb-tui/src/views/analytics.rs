//! Pareto & analytics: frontier, leaderboard, reliability, suites, latency.

use crate::{
    app::{Line, State},
    charts::{
        self, Canvas, Cell, Ink, Tally, clip_text, duration, log_bins, log_range, money, percent,
        quantile,
    },
};
use opentui::prelude::{Color, KeyEvent};
use std::collections::{BTreeMap, HashMap};
use tb_core::{RunSummary, TrialRecord, wilson_ci_95};

const MAX_TILES: usize = 6;
const MAX_RUNS: usize = 12;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Options {
    pub log: bool,
    pub x: charts::Axis,
    pub y: charts::Score,
    pub ci: bool,
    suite: Option<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            log: true,
            x: charts::Axis::Cost,
            y: charts::Score::One,
            ci: true,
            suite: None,
        }
    }
}

fn suite<'a>(task: &'a str, known: &'a Suites) -> Option<&'a str> {
    task.rsplit_once('/')
        .map(|(s, _)| s)
        .or_else(|| known.get(task).map(String::as_str))
}

pub(crate) fn key(s: &mut State, key: &KeyEvent) -> bool {
    use charts::{Axis::*, Score::*};
    if key.matches("x") {
        s.plot.x = match s.plot.x {
            Cost => Total,
            Total => Wall,
            Wall => Tokens,
            Tokens => Cost,
        };
    } else if key.matches("y") {
        s.plot.y = match s.plot.y {
            One => Any,
            Any => All,
            All => One,
        };
    } else if key.matches("l") {
        s.plot.log = !s.plot.log;
    } else if key.matches("c") {
        s.plot.ci = !s.plot.ci;
    } else if key.matches("s") {
        let next = s
            .trials()
            .iter()
            .filter_map(|t| suite(&t.task_id, &s.data.suites))
            .filter(|name| Some(*name) > s.plot.suite.as_deref())
            .min()
            .map(str::to_owned);
        s.plot.suite = next;
    } else {
        return false;
    }
    s.row = 0;
    true
}

impl Options {
    pub fn cells(&self, trials: &[TrialRecord], known: &Suites) -> (Vec<Cell>, usize) {
        let mut count = 0;
        let selected = trials
            .iter()
            .filter(|t| {
                self.suite
                    .as_deref()
                    .is_none_or(|name| suite(&t.task_id, known) == Some(name))
            })
            .inspect(|_| count += 1);
        (charts::group(selected), count)
    }
}

/// The visible slice, scrolled by `s.row`. With `s.kitty` the Pareto plot is
/// left out because the caller mounts it as an image above these lines.
pub(crate) fn render(s: &State, width: usize, height: usize) -> Vec<Line> {
    let lines = all(s, width, height);
    let top = s.row.min(lines.len().saturating_sub(height));
    lines.into_iter().skip(top).take(height).collect()
}

/// Largest useful `s.row`, for clamping scroll keys.
pub(crate) fn max_row(s: &State, width: usize, height: usize) -> usize {
    all(s, width, height).len().saturating_sub(height)
}

/// Task id to suite, for ids that do not already carry a `suite/` prefix.
type Suites = HashMap<String, String>;

fn all(s: &State, width: usize, height: usize) -> Vec<Line> {
    configured(
        s.trials(),
        &s.data.runs,
        &s.data.suites,
        Ink::of(s),
        (width, height),
        s.kitty,
        &s.plot,
    )
}

fn configured(
    trials: &[TrialRecord],
    runs: &[RunSummary],
    known: &Suites,
    ink: Ink,
    (width, height): (usize, usize),
    kitty: bool,
    options: &Options,
) -> Vec<Line> {
    let (cells, count) = options.cells(trials, known);
    let mut out: Vec<Line> = Vec::new();
    let controls = vec![
        (
            format!("x {}   y {}   ", options.x.label(), options.y.label(&cells)),
            ink.ink,
        ),
        (
            format!(
                "l {}   c Wilson {}   s {}",
                if options.log { "log" } else { "linear" },
                if options.ci { "on" } else { "off" },
                options.suite.as_deref().unwrap_or("all suites")
            ),
            ink.muted,
        ),
    ];
    out.push(controls);
    if cells.is_empty() {
        if options.suite.is_some() {
            out.push(vec![(
                "No scored trials in this suite. Press s to change suites.".into(),
                ink.muted,
            )]);
            return out.into_iter().map(|l| clip(l, width)).collect();
        }
        out.push(vec![("no scored trials in this run yet".into(), ink.ink)]);
        out.push(vec![
            ("start one with ".into(), ink.muted),
            ("tb run @systems --oracle".into(), ink.accent),
        ]);
    } else {
        let runners = charts::contestants(&cells);
        let available = runners.iter().any(|c| options.x.value(c).is_some());
        if available {
            out.push(vec![
                ("● frontier".into(), ink.accent),
                ("   ○ undominated   • dominated".into(), ink.muted),
            ]);
        }
        if !kitty {
            if available {
                // Leave the ranking intact and start reliability below the fold.
                let rows = height.saturating_sub(cells.len() + 5).clamp(8, 26);
                out.extend(charts::braille(&cells, options, ink, width, rows));
            } else {
                out.push(vec![(format!("no {} data", options.x.label()), ink.muted)]);
            }
        }
        section(&mut out, leaderboard(&cells, count, ink, width, options.ci));
        section(&mut out, reliability(&runners, ink, width));
        if width >= 112 {
            let half = (width - 4) / 2;
            let left = suites(&runners, known, ink, half);
            let right = latency(&runners, ink, half);
            section(&mut out, beside(left, right, half + 4));
        } else {
            section(&mut out, suites(&runners, known, ink, width));
            section(&mut out, latency(&runners, ink, width));
        }
    }
    if runs.iter().any(|r| r.finished > 0) {
        section(&mut out, run_table(runs, ink, width));
    }
    out.into_iter().map(|l| clip(l, width)).collect()
}

// ---------------------------------------------------------------------------
// Sections

fn leaderboard(cells: &[Cell], count: usize, ink: Ink, width: usize, show_ci: bool) -> Vec<Line> {
    let scored: u64 = cells.iter().map(|c| c.total.n).sum();
    let mut out = Vec::new();
    let strip = if width >= 86 && show_ci {
        width.saturating_sub(68).min(40)
    } else {
        0
    };
    let timing = width >= 60;
    // rank 4, passes 9, rate 6, interval 12, cost 9, latency 9
    let fixed = 40 + if timing { 9 } else { 0 } + if strip > 0 { strip + 2 } else { 0 };
    let name = name_width(cells.iter(), width.saturating_sub(fixed)).max(8);
    let mut head = format!("{:>9}{:>6}", "passed", "rate");
    if show_ci {
        head.push_str("  95% Wilson");
    }
    if strip > 0 {
        head.push_str(&format!("  {:<strip$}", "0%"));
        let end = head.len() - 4;
        head.replace_range(end.., "100%");
    }
    head.push_str(&format!("{:>9}", "$/task"));
    if timing {
        head.push_str(&format!("{:>9}", "p50"));
    }
    out.push(vec![
        (pad("leaderboard", name + 4), ink.ink),
        (head, ink.muted),
    ]);
    let mut rank = 0;
    for c in cells {
        let ci = wilson_ci_95(c.total.c, c.total.n);
        let (place, color) = if c.reference {
            ("ref".to_owned(), ink.muted)
        } else {
            rank += 1;
            (format!("{rank:>2}"), ink.ink)
        };
        let mut line = vec![
            (format!("{place:<4}"), ink.muted),
            (pad(&c.label, name), color),
            (format!("{:>9}", ratio(c.total)), ink.muted),
            (format!("{:>6}", percent(c.total.rate())), color),
        ];
        if show_ci {
            line.push((
                format!(
                    "{:>12}",
                    format!("{:.0}–{:.0}", ci.low * 100.0, ci.high * 100.0)
                ),
                ink.muted,
            ));
        }
        if strip > 0 {
            line.push(("  ".into(), ink.muted));
            line.extend(whisker(ci.low, c.total.rate(), ci.high, strip, ink));
        }
        line.push((format!("{:>9}", c.cost.map_or("—".into(), money)), color));
        if timing {
            let p50 = quantile(&c.wall, 0.5).map_or("—".into(), duration);
            line.push((format!("{p50:>9}"), ink.muted));
        }
        out.push(line);
    }
    if scored < count as u64 {
        out.push(vec![(format!("{scored}/{count} scored"), ink.muted)]);
    }
    out
}

/// Small multiples: pass@k climbs and pass^k falls away from a shared pass@1.
fn reliability(cells: &[&Cell], ink: Ink, width: usize) -> Vec<Line> {
    const ROWS: usize = 5;
    const GAP: usize = 3;
    let mut out = vec![title("reliability", ink)];
    let curves: Vec<(&Cell, Vec<(f64, f64)>)> = cells
        .iter()
        .map(|c| (*c, c.curves()))
        .filter(|(_, c)| c.len() > 1)
        .collect();
    if curves.is_empty() {
        out.push(vec![("needs 2 scored attempts per task".into(), ink.muted)]);
        return out;
    }
    let shown = curves.len().min(MAX_TILES);
    let across = ((width + GAP) / (34 + GAP)).clamp(1, if shown == 4 { 2 } else { 3 });
    let tile = ((width + GAP) / across).saturating_sub(GAP).min(60);
    for group in curves[..shown].chunks(across) {
        let mut row: Vec<Line> = Vec::new();
        for (i, (cell, curve)) in group.iter().enumerate() {
            let block = fan(cell, curve, ink, tile, ROWS);
            row = if i == 0 {
                block
            } else {
                beside(row, block, i * (tile + GAP))
            };
        }
        section(&mut out, row);
    }
    let hidden = curves.len() - shown;
    if hidden > 0 {
        out.push(vec![(format!("{hidden} more"), ink.muted)]);
    }
    out
}

fn fan(cell: &Cell, curve: &[(f64, f64)], ink: Ink, width: usize, rows: usize) -> Vec<Line> {
    let k = curve.len();
    let (first, last) = (curve[0].0, curve[k - 1]);
    let any = format!(" pass@{k} {}", percent(last.0));
    let all = format!(" pass^{k} {}", percent(last.1));
    let tail = any.chars().count().max(all.chars().count());
    let mut canvas = Canvas::new(width.saturating_sub(5 + tail).max(6), rows);
    let x = |i: usize| i as f64 / (k - 1) as f64;
    for (i, w) in curve.windows(2).enumerate() {
        canvas.stroke((x(i), 1.0 - w[0].1), (x(i + 1), 1.0 - w[1].1), ink.muted);
        canvas.stroke((x(i), 1.0 - w[0].0), (x(i + 1), 1.0 - w[1].0), ink.accent);
    }
    let row = |v: f64| canvas.cell((0.0, 1.0 - v)).1;
    let (start, mut top, mut bottom) = (row(first), row(last.0), row(last.1));
    // Equal ends still get two readable labels.
    if top == bottom {
        if bottom + 1 < rows {
            bottom += 1;
        } else {
            top -= 1;
        }
    }
    let mut out = vec![vec![(clip_text(&cell.label, width), ink.ink)]];
    out.extend(canvas.lines().into_iter().enumerate().map(|(r, plot)| {
        let lead = if r == start {
            percent(first)
        } else {
            String::new()
        };
        let mut line = vec![(format!("{lead:>4} "), ink.muted)];
        line.extend(plot);
        if r == top {
            line.push((any.clone(), ink.accent));
        } else if r == bottom {
            line.push((all.clone(), ink.muted));
        }
        line
    }));
    out
}

/// One bar per suite, or per suite and model when several compete. Tasks
/// of unknown suites are shown individually.
fn suites(cells: &[&Cell], known: &Suites, ink: Ink, width: usize) -> Vec<Line> {
    let mut groups: BTreeMap<&str, BTreeMap<usize, Tally>> = BTreeMap::new();
    let mut grouped = false;
    for (i, c) in cells.iter().enumerate() {
        for (task, tally) in &c.tasks {
            let suite = suite(task, known);
            grouped |= suite.is_some();
            let suite = suite.unwrap_or(task);
            let slot = groups
                .entry(suite.trim_start_matches('@'))
                .or_default()
                .entry(i)
                .or_default();
            slot.n += tally.n;
            slot.c += tally.c;
        }
    }
    let name = if grouped {
        "pass rate by suite"
    } else {
        "pass rate by task"
    };
    let mut out = vec![title(name, ink)];
    let solo = cells.len() == 1;
    let longest = if solo {
        groups.keys().map(|k| k.chars().count()).max().unwrap_or(0)
    } else {
        cells
            .iter()
            .map(|c| c.label.chars().count() + 2)
            .max()
            .unwrap_or(0)
    };
    // "100%" plus " 999/999"
    let label = longest.min(width.saturating_sub(24)).min(36);
    let room = width.saturating_sub(label + 16).clamp(4, 48);
    let bar_line = |out: &mut Vec<Line>, text: &str, color: Color, t: Tally| {
        let (full, rest) = bar(t.rate(), room);
        out.push(vec![
            (format!("{} ", pad(text, label)), color),
            (full, ink.pass),
            (rest, ink.muted),
            (format!("{:>5}", percent(t.rate())), ink.ink),
            (format!("{:>8}", ratio(t)), ink.muted),
        ]);
    };
    for (suite, rows) in &groups {
        if solo {
            for t in rows.values() {
                bar_line(&mut out, suite, ink.ink, *t);
            }
            continue;
        }
        out.push(vec![((*suite).to_owned(), ink.ink)]);
        for (i, t) in rows {
            bar_line(&mut out, &format!("  {}", cells[*i].label), ink.muted, *t);
        }
    }
    out
}

fn latency(cells: &[&Cell], ink: Ink, width: usize) -> Vec<Line> {
    const ROWS: usize = 4;
    let mut wall: Vec<f64> = cells.iter().flat_map(|c| c.wall.iter().copied()).collect();
    wall.sort_by(f64::total_cmp);
    let q = |v: &[f64], q: f64| quantile(v, q).map_or("—".into(), duration);
    let mut out = vec![title("latency", ink)];
    let Some(range) = log_range(&wall) else {
        out.push(vec![("no timings recorded".into(), ink.muted)]);
        return out;
    };
    out[0].push(("  log scale".into(), ink.muted));
    let plot = width
        .saturating_sub(1 + wall.len().to_string().len())
        .min(60);
    let bins = ((wall.len() as f64).sqrt() * 2.0).ceil().clamp(6.0, 20.0) as usize;
    let each = (plot / bins).max(1);
    let counts = log_bins(&wall, range, bins);
    let peak = counts.iter().copied().max().unwrap_or(1).max(1);
    for row in (0..ROWS).rev() {
        let mut text: String = counts
            .iter()
            .flat_map(|&n| {
                // Any trial at all leaves a visible sliver.
                let eighths = (n * ROWS * 8).div_ceil(peak);
                let ch = block(eighths.saturating_sub(row * 8).min(8));
                std::iter::repeat_n(ch, each)
            })
            .collect();
        if row == ROWS - 1 {
            text.push_str(&format!(" {peak}"));
        }
        out.push(vec![(text, ink.accent)]);
    }
    let span = each * bins;
    let (lo, hi) = (duration(range.0), duration(range.1));
    let mid = duration((range.0 * range.1).sqrt());
    let side = span.saturating_sub(mid.len()) / 2;
    let rest = span.saturating_sub(side + mid.len());
    out.push(vec![(format!("{lo:<side$}{mid}{hi:>rest$}"), ink.muted)]);
    out.push(vec![(
        format!(
            "p50 {}  p90 {}  p99 {}",
            q(&wall, 0.5),
            q(&wall, 0.9),
            q(&wall, 0.99)
        ),
        ink.ink,
    )]);
    if cells.len() > 1 {
        let name = name_width(cells.iter().copied(), width.saturating_sub(35)).min(32);
        let bins = width.saturating_sub(name + 17).clamp(6, 20);
        let offset = name + 1 + bins;
        out.push(vec![(
            format!("{:offset$}{:>8}{:>8}", "", "p50", "p90"),
            ink.muted,
        )]);
        for c in cells.iter().filter(|c| !c.wall.is_empty()) {
            let counts = log_bins(&c.wall, range, bins);
            let peak = counts.iter().copied().max().unwrap_or(1).max(1);
            let spark = counts
                .iter()
                .map(|n| block((n * 8).div_ceil(peak)))
                .collect();
            out.push(vec![
                (format!("{} ", pad(&c.label, name)), ink.muted),
                (spark, ink.accent),
                (format!("{:>8}", q(&c.wall, 0.5)), ink.ink),
                (format!("{:>8}", q(&c.wall, 0.9)), ink.muted),
            ]);
        }
    }
    let late: usize = cells.iter().map(|c| c.timed_out).sum();
    if late > 0 {
        out.push(vec![(format!("{late} timed out"), ink.warn)]);
    }
    out
}

fn run_table(runs: &[RunSummary], ink: Ink, width: usize) -> Vec<Line> {
    let rate = |r: &RunSummary| r.passed as f64 / r.finished as f64;
    let mut ranked: Vec<&RunSummary> = runs.iter().filter(|r| r.finished > 0).collect();
    ranked.sort_by(|a, b| {
        rate(b)
            .total_cmp(&rate(a))
            .then(b.finished.cmp(&a.finished))
            .then_with(|| b.started_at.cmp(&a.started_at))
    });
    let mut out = vec![title("runs by pass rate", ink)];
    let room = width.saturating_sub(34).min(36);
    let label = |r: &RunSummary| {
        if r.name.is_empty() {
            r.run_id.clone()
        } else {
            r.name.clone()
        }
    };
    let shown = &ranked[..ranked.len().min(MAX_RUNS)];
    let name = shown
        .iter()
        .map(|r| label(r).chars().count())
        .max()
        .unwrap_or(0)
        .min(room);
    for r in shown {
        let (full, rest) = bar(rate(r), 10);
        let t = Tally {
            n: r.finished,
            c: r.passed,
        };
        out.push(vec![
            (format!("{} ", pad(&label(r), name)), ink.ink),
            (full, ink.pass),
            (rest, ink.muted),
            (format!("{:>5}", percent(rate(r))), ink.ink),
            (format!("{:>9}", ratio(t)), ink.muted),
            (format!("{:>9}", money(r.cost_usd)), ink.muted),
        ]);
    }
    if ranked.len() > shown.len() {
        let more = ranked.len() - shown.len();
        out.push(vec![(format!("{more} more"), ink.muted)]);
    }
    out
}

// ---------------------------------------------------------------------------
// Line helpers

fn title(name: &str, ink: Ink) -> Line {
    vec![(name.to_owned(), ink.ink)]
}

fn section(out: &mut Vec<Line>, lines: Vec<Line>) {
    if !out.is_empty() {
        out.push(Vec::new());
    }
    out.extend(lines);
}

fn ratio(t: Tally) -> String {
    format!("{}/{}", t.c, t.n)
}

fn pad(text: &str, width: usize) -> String {
    format!("{:<width$}", clip_text(text, width))
}

fn name_width<'a>(cells: impl Iterator<Item = &'a Cell>, max: usize) -> usize {
    cells
        .map(|c| c.label.chars().count())
        .max()
        .unwrap_or(0)
        .min(max.max(8))
}

/// Vertical fill in eighths.
fn block(eighths: usize) -> char {
    [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'][eighths.min(8)]
}

/// Horizontal bar with eighth-cell precision, padded to a shared width.
fn bar(share: f64, width: usize) -> (String, String) {
    let eighths = (share.clamp(0.0, 1.0) * (width * 8) as f64).round() as usize;
    let mut full = "█".repeat(eighths / 8);
    if !eighths.is_multiple_of(8) {
        full.push(['▏', '▎', '▍', '▌', '▋', '▊', '▉'][eighths % 8 - 1]);
    }
    (full, " ".repeat(width - eighths.div_ceil(8)))
}

/// Interval with its estimate on a 0–100% track.
fn whisker(low: f64, at: f64, high: f64, width: usize, ink: Ink) -> Line {
    let col = |v: f64| (v.clamp(0.0, 1.0) * (width - 1) as f64).round() as usize;
    let (low, at, high) = (col(low), col(at), col(high));
    vec![
        (" ".repeat(low), ink.muted),
        ("─".repeat(at - low), ink.muted),
        ("●".into(), ink.accent),
        ("─".repeat(high - at), ink.muted),
        (" ".repeat(width - 1 - high), ink.muted),
    ]
}

fn len(line: &Line) -> usize {
    line.iter().map(|(s, _)| s.chars().count()).sum()
}

fn clip(line: Line, width: usize) -> Line {
    let mut left = width;
    line.into_iter()
        .map_while(|(text, color)| {
            let n = text.chars().count();
            let text = if n > left {
                clip_text(&text, left)
            } else {
                text
            };
            let keep = left > 0;
            left = left.saturating_sub(n);
            keep.then_some((text, color))
        })
        .collect()
}

/// Joins two blocks, the second starting at column `at`.
fn beside(left: Vec<Line>, right: Vec<Line>, at: usize) -> Vec<Line> {
    let rows = left.len().max(right.len());
    let (mut left, mut right) = (left.into_iter(), right.into_iter());
    (0..rows)
        .map(|_| {
            let mut line = clip(left.next().unwrap_or_default(), at.saturating_sub(1));
            if let Some(more) = right.next().filter(|l| !l.is_empty()) {
                let gap = at.saturating_sub(len(&line));
                line.push((" ".repeat(gap), more[0].1));
                line.extend(more);
            }
            line
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::charts::tests::{INK, field, model};
    use tb_core::TrialStatus;

    fn page(
        trials: &[TrialRecord],
        runs: &[RunSummary],
        known: &Suites,
        ink: Ink,
        width: usize,
        height: usize,
        kitty: bool,
    ) -> Vec<Line> {
        configured(
            trials,
            runs,
            known,
            ink,
            (width, height),
            kitty,
            &Options::default(),
        )
    }

    fn text(lines: &[Line]) -> String {
        lines
            .iter()
            .map(|l| l.iter().map(|s| s.0.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn runs() -> Vec<RunSummary> {
        vec![
            RunSummary {
                name: "nightly".into(),
                total: 20,
                finished: 20,
                passed: 14,
                cost_usd: 1.25,
                ..Default::default()
            },
            RunSummary {
                run_id: "queued-run".into(),
                total: 5,
                ..Default::default()
            },
        ]
    }

    #[test]
    fn selected_suite_filters_scored_attempts_before_aggregation() {
        let opts = Options {
            suite: Some("sys".into()),
            ci: false,
            ..Options::default()
        };
        let (cells, count) = opts.cells(&field(), &HashMap::new());
        assert_eq!(count, 25);
        assert!(
            cells
                .iter()
                .all(|c| c.tasks.len() == 1 && c.tasks.contains_key("sys/a"))
        );
        for (width, height) in [(96, 28), (120, 36)] {
            let lines = configured(
                &field(),
                &[],
                &HashMap::new(),
                INK,
                (width, height),
                false,
                &opts,
            );
            let shown = text(&lines[..height.min(lines.len())]);
            assert!(shown.contains("● frontier") && shown.contains("s sys"));
            assert!(!shown.contains("95% Wilson"));
        }
    }

    #[test]
    fn every_width_fits() {
        for width in [1, 20, 40, 64, 80, 96, 120, 200] {
            for kitty in [false, true] {
                for line in page(&field(), &runs(), &HashMap::new(), INK, width, 40, kitty) {
                    assert!(len(&line) <= width, "{width}: {}", text(&[line]));
                }
            }
        }
    }

    #[test]
    fn shows_every_section() {
        let shown = text(&page(
            &field(),
            &runs(),
            &HashMap::new(),
            INK,
            140,
            40,
            false,
        ));
        for part in [
            "pass rate",
            "leaderboard",
            "reliability",
            "pass rate by suite",
            "latency",
            "nightly",
            "14/20",
            "p90",
            "@5 ",
            "^5 ",
        ] {
            assert!(shown.contains(part), "{part}\n{shown}");
        }
        assert!(!shown.contains("queued-run"));
        let kitty = text(&page(
            &field(),
            &runs(),
            &HashMap::new(),
            INK,
            140,
            40,
            true,
        ));
        assert!(kitty.contains("leaderboard"));
    }

    #[test]
    fn empty_and_single_attempt_states() {
        assert!(text(&page(&[], &[], &HashMap::new(), INK, 80, 24, false)).contains("tb run"));
        let once = &model("m", 1, 0.1)[..2];
        assert!(
            text(&page(once, &[], &HashMap::new(), INK, 80, 24, false))
                .contains("2 scored attempts")
        );
    }

    #[test]
    fn bare_task_ids_and_timeouts() {
        let mut trials = model("m", 5, 0.1);
        for t in &mut trials {
            t.task_id = t.task_id.replace('/', "-");
        }
        trials[9].status = TrialStatus::TimedOut;
        let shown = text(&page(&trials, &[], &HashMap::new(), INK, 80, 40, true));
        assert!(shown.contains("pass rate by task") && shown.contains("sys-a"));
        assert!(shown.contains("1 timed out"));
        let known = HashMap::from(
            [("sys-a", "systems"), ("web-b", "web")].map(|(t, s)| (t.into(), s.into())),
        );
        let shown = text(&page(&trials, &[], &known, INK, 80, 40, true));
        assert!(shown.contains("pass rate by suite") && shown.contains("systems"));
    }

    #[test]
    fn bars_and_whiskers_keep_their_width() {
        for i in 0..=40 {
            let v = f64::from(i) / 40.0;
            let (full, rest) = bar(v, 7);
            assert_eq!(full.chars().count() + rest.chars().count(), 7);
            assert_eq!(len(&whisker(v / 2.0, v, 1.0, 24, INK)), 24);
        }
    }
}
