//! Runs rail and the model x task pass/fail grid.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

use opentui::prelude::Color;
use tb_core::{RunStatus, RunSummary, TrialRecord, TrialStatus, pass_pow_k, wilson_ci_95};

use crate::app::{Line, State};

const RAIL: usize = 38;
const RAIL_MIN_WIDTH: usize = 100;
const GAP: usize = 2;

/// One matrix column. Harness and mod stack are part of the identity so that
/// ablation runs never pool two different configurations into one pass rate.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Variant<'a> {
    model: &'a str,
    harness: &'a str,
    mod_name: &'a str,
    mod_digest: &'a str,
}

impl<'a> Variant<'a> {
    fn of(t: &'a TrialRecord) -> Self {
        Self {
            model: &t.model,
            harness: &t.harness,
            mod_name: &t.mod_name,
            mod_digest: &t.mod_digest,
        }
    }
}

/// Tasks and variants are sorted, so live updates never move the selection.
struct Grid<'a> {
    tasks: Vec<&'a str>,
    variants: Vec<Variant<'a>>,
    cells: BTreeMap<(usize, usize), Vec<&'a TrialRecord>>,
}

impl<'a> Grid<'a> {
    fn new(trials: &'a [TrialRecord]) -> Self {
        let tasks: BTreeSet<_> = trials.iter().map(|t| t.task_id.as_str()).collect();
        let variants: BTreeSet<_> = trials.iter().map(Variant::of).collect();
        let tasks: Vec<_> = tasks.into_iter().collect();
        let variants: Vec<_> = variants.into_iter().collect();
        let mut cells: BTreeMap<_, Vec<&TrialRecord>> = BTreeMap::new();
        for t in trials {
            if let (Ok(row), Ok(col)) = (
                tasks.binary_search(&t.task_id.as_str()),
                variants.binary_search(&Variant::of(t)),
            ) {
                cells.entry((row, col)).or_default().push(t);
            }
        }
        for cell in cells.values_mut() {
            cell.sort_by_key(|t| t.attempt);
        }
        Self {
            tasks,
            variants,
            cells,
        }
    }

    fn cell(&self, row: usize, col: usize) -> &[&'a TrialRecord] {
        self.cells.get(&(row, col)).map_or(&[], Vec::as_slice)
    }

    fn cursor(&self, s: &State) -> (usize, usize) {
        (
            s.row.min(self.tasks.len().saturating_sub(1)),
            s.col.min(self.variants.len().saturating_sub(1)),
        )
    }

    /// Two header lines per column; the second only names what differs.
    fn labels(&self) -> Vec<(&'a str, String)> {
        let first = self.variants.first();
        let harness = self
            .variants
            .iter()
            .any(|v| Some(v.harness) != first.map(|f| f.harness));
        let mods = self
            .variants
            .iter()
            .any(|v| Some(v.mod_digest) != first.map(|f| f.mod_digest));
        self.variants
            .iter()
            .map(|v| {
                let (provider, tail) = v.model.rsplit_once('/').unwrap_or(("", v.model));
                let ambiguous = self.variants.iter().any(|o| {
                    o.model != v.model && o.model.rsplit('/').next().unwrap_or(o.model) == tail
                });
                let mut parts = Vec::new();
                if ambiguous && !provider.is_empty() {
                    parts.push(provider.to_owned());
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

/// Statuses that count toward a pass rate, matching `RunDiff::compute`.
fn scored(t: &TrialRecord) -> bool {
    t.status.is_terminal() && t.status != TrialStatus::Cancelled
}

fn passed(t: &TrialRecord) -> bool {
    t.status == TrialStatus::Passed
}

pub(super) fn live(t: &TrialRecord) -> bool {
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
    /// Mean over cells, so an uneven number of attempts does not reweight tasks.
    pass_1: Option<f64>,
    /// `(k, pass^k)`, where `k` is the attempt count every scored cell has.
    pass_pow: Option<(u64, f64)>,
    mean_cost: Option<f64>,
    median_ms: Option<u64>,
}

fn summarize<'a>(cells: impl Iterator<Item = &'a [&'a TrialRecord]>) -> Summary {
    let mut out = Summary::default();
    let (mut counts, mut walls, mut cost) = (Vec::new(), Vec::new(), 0.0);
    for cell in cells {
        let (mut n, mut c) = (0, 0);
        for t in cell.iter().filter(|t| scored(t)) {
            n += 1;
            c += u64::from(passed(t));
            cost += t.cost_usd;
            walls.push(wall_ms(t));
        }
        if n > 0 {
            counts.push((n, c));
        }
    }
    let Some(k) = counts.iter().map(|c| c.0).min() else {
        return out;
    };
    let cells = counts.len() as f64;
    out.scored = counts.iter().map(|c| c.0).sum();
    out.passed = counts.iter().map(|c| c.1).sum();
    out.pass_1 = Some(
        counts
            .iter()
            .map(|&(n, c)| c as f64 / n as f64)
            .sum::<f64>()
            / cells,
    );
    let pow = counts.iter().filter_map(|&(n, c)| pass_pow_k(n, c, k));
    out.pass_pow = Some((k, pow.sum::<f64>() / cells));
    out.mean_cost = Some(cost / out.scored as f64);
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
    let grid = Grid::new(s.trials());
    let (row, col) = grid.cursor(s);
    let cell = grid.cell(row, col);
    cell.get(s.attempt.min(cell.len().saturating_sub(1)))
        .copied()
}

/// `(tasks, columns, attempts in the current cell)`.
pub(crate) fn shape(s: &State) -> (usize, usize, usize) {
    let grid = Grid::new(s.trials());
    let (row, col) = grid.cursor(s);
    (
        grid.tasks.len(),
        grid.variants.len(),
        grid.cell(row, col).len(),
    )
}

pub(crate) fn render(s: &State, width: usize, height: usize) -> Vec<Line> {
    let p = s.palette();
    if s.data.runs.is_empty() {
        let mut lines = vec![Row::new(width, p.ink).put("no runs yet", p.ink).done()];
        lines.push(
            Row::new(width, p.ink)
                .put("start one with ", p.muted)
                .put("tb run @systems --oracle", p.accent)
                .done(),
        );
        lines.truncate(height);
        return lines;
    }
    if width < RAIL_MIN_WIDTH {
        return main_pane(s, width, height);
    }
    let rail = rail(s, RAIL, height);
    let main = main_pane(s, width - RAIL - 3, height);
    beside(rail, main, RAIL, height, p.muted)
}

fn rail(s: &State, width: usize, height: usize) -> Vec<Line> {
    let p = s.palette();
    let runs = &s.data.runs;
    let current = s.run.min(runs.len() - 1);
    let mut lines = vec![
        Row::new(width, p.ink)
            .put("runs", p.muted)
            .right(&format!("{}/{}", current + 1, runs.len()), p.muted)
            .done(),
    ];
    for i in window(current, runs.len(), height.saturating_sub(1)) {
        let run = &runs[i];
        let on = i == current;
        let (glyph, color) = run_mark(s, run);
        let rate = if run.finished == 0 {
            "-".into()
        } else {
            format!(
                "{:.0}%",
                100.0 * run.passed as f64 / run.finished.max(1) as f64
            )
        };
        let tail = format!(
            "{rate:>4} {:>7} {:>4}",
            money(run.cost_usd),
            age(run.started_at.as_deref())
        );
        let mut row = Row::new(width, p.ink);
        row.put(if on { "▌" } else { " " }, p.accent)
            .put(glyph, color)
            .put(" ", p.ink);
        row.put(
            &fit(run_name(run), width.saturating_sub(4 + cols(&tail))),
            if on { p.accent } else { p.ink },
        );
        lines.push(row.right(&tail, if on { p.ink } else { p.muted }).done());
    }
    lines.truncate(height);
    lines
}

fn run_name(run: &RunSummary) -> &str {
    if run.name.is_empty() {
        &run.run_id
    } else {
        &run.name
    }
}

fn run_mark(s: &State, run: &RunSummary) -> (&'static str, Color) {
    let p = s.palette();
    match run.status {
        RunStatus::Queued => ("○", p.muted),
        RunStatus::Running => (pulse(s), p.accent),
        RunStatus::Completed if run.passed == run.total => ("●", p.pass),
        RunStatus::Completed => ("●", p.warn),
        RunStatus::Failed => ("×", p.fail),
        RunStatus::Cancelled => ("-", p.muted),
    }
}

/// Both frames are drawn, so the live state never relies on color alone.
pub(super) fn pulse(s: &State) -> &'static str {
    if s.pulse { "◉" } else { "◎" }
}

fn main_pane(s: &State, width: usize, height: usize) -> Vec<Line> {
    let p = s.palette();
    let grid = Grid::new(s.trials());
    let run_index = s.run.min(s.data.runs.len() - 1);
    let run = &s.data.runs[run_index];
    let (glyph, color) = run_mark(s, run);
    let mut title = Row::new(width, p.ink);
    let progress = format!(
        "{} {}/{}  {}",
        run.status,
        run.finished,
        run.total,
        money(run.cost_usd)
    );
    title.put(glyph, color).put(" ", p.ink).put(
        &fit(run_name(run), width.saturating_sub(cols(&progress) + 4)),
        p.ink,
    );
    let mut lines = vec![title.right(&progress, p.muted).done()];
    if grid.tasks.is_empty() {
        let text = if run.status.is_terminal() {
            "no trials recorded for this run"
        } else {
            "waiting for the first trial"
        };
        lines.push(Row::new(width, p.ink).put(text, p.muted).done());
        lines.truncate(height);
        return lines;
    }
    lines.push(summary_line(s, &grid, width));
    lines.push(rule(width, p.muted));

    let (row, col) = grid.cursor(s);
    let labels = grid.labels();
    let detailed = labels.iter().any(|l| !l.1.is_empty());
    // Drop secondary evidence before the grid itself on short terminals.
    let show_cell = height >= 12;
    let show_columns = height >= 18;
    let reserved = lines.len()
        + 1
        + usize::from(detailed)
        + if show_columns { 4 } else { 0 }
        + if show_cell { 4 } else { 0 };
    let compact = show_cell && grid.tasks.len() + reserved > height;
    let body = height
        .saturating_sub(reserved - usize::from(compact))
        .max(1);
    let visible_rows = window(row, grid.tasks.len(), body);

    let longest = grid.tasks.iter().map(|t| cols(t)).max().unwrap_or(0);
    let mut names: Vec<&str> = labels.iter().map(|l| l.0).collect();
    let mut widths = column_widths(&names, &labels);
    let mut task_width = longest.clamp(8, 40);
    let all = |task: usize, widths: &[usize]| {
        task + 1 + widths.iter().map(|w| w + GAP).sum::<usize>() <= width
    };
    // To keep every column visible, shorten model names, then task names.
    if !all(task_width, &widths) {
        names = short_names(&names);
        widths = column_widths(&names, &labels);
    }
    if !all(task_width, &widths) {
        task_width = task_width.min(24);
    }
    task_width = task_width.min(width.saturating_sub(widths[col] + GAP + 1).max(8));
    let shown = visible(col, &widths, width.saturating_sub(task_width + 1));
    // Right edge of each visible column.
    let ends: Vec<_> = widths[shown.clone()]
        .iter()
        .scan(task_width + 1, |end, w| {
            *end += w + GAP;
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
    let corner = match (hidden, detailed) {
        (0, _) if visible_rows.len() < grid.tasks.len() => format!(
            "{}–{}/{} tasks",
            visible_rows.start + 1,
            visible_rows.end,
            grid.tasks.len()
        ),
        (0, _) => "task".into(),
        (n, false) => format!("task  (+{n} models)"),
        (n, true) => format!("task  (+{n} columns)"),
    };
    head.put(" ", p.ink).put(&fit(&corner, task_width), p.muted);
    for (slot, c) in shown.clone().enumerate() {
        let color = if c == col { p.accent } else { p.ink };
        place(&mut head, slot, names[c], color);
    }
    lines.push(head.done());
    if detailed {
        let mut sub = Row::new(width, p.ink);
        for (slot, c) in shown.clone().enumerate() {
            place(&mut sub, slot, &labels[c].1, p.muted);
        }
        lines.push(sub.done());
    }

    for r in visible_rows {
        let on = r == row;
        let mut line = Row::new(width, p.ink);
        line.put(if on { "▌" } else { " " }, p.accent).put(
            &fit(grid.tasks[r], task_width),
            if on { p.accent } else { p.ink },
        );
        for (slot, c) in shown.clone().enumerate() {
            let (text, color) = cell_text(s, grid.cell(r, c));
            if on && c == col {
                // Brackets sit outside the value so digits stay aligned.
                line.to(ends[slot].saturating_sub(cols(&text) + 1))
                    .put("[", p.accent)
                    .put(&text, color)
                    .put("]", p.accent);
            } else {
                place(&mut line, slot, &text, color);
            }
        }
        lines.push(line.done());
    }

    if show_columns {
        lines.push(rule(width, p.muted));
        let stats: Vec<_> = shown
            .clone()
            .map(|c| summarize((0..grid.tasks.len()).map(|r| grid.cell(r, c))))
            .collect();
        type Figure = fn(&Summary) -> Option<String>;
        let figures: [(&str, Figure); 3] = [
            ("pass@1", |x| x.pass_1.map(|v| format!("{v:.2}"))),
            ("$/task", |x| x.mean_cost.map(money)),
            ("median wall", |x| x.median_ms.map(duration)),
        ];
        for (name, figure) in figures {
            let mut line = Row::new(width, p.ink);
            line.put(" ", p.ink).put(&fit(name, task_width), p.muted);
            for (slot, x) in stats.iter().enumerate() {
                let text = figure(x).unwrap_or_else(|| "-".into());
                place(&mut line, slot, &text, p.ink);
            }
            lines.push(line.done());
        }
    }
    if show_cell {
        if !compact {
            lines.push(rule(width, p.muted));
        }
        lines.extend(cell_detail(s, &grid, row, col, width));
    }
    lines.truncate(height);
    lines
}

fn column_widths(names: &[&str], labels: &[(&str, String)]) -> Vec<usize> {
    names
        .iter()
        .zip(labels)
        .map(|(name, l)| cols(name).max(cols(&l.1)).clamp(8, 18))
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
    let x = summarize(grid.cells.values().map(Vec::as_slice));
    let mut row = Row::new(width, p.ink);
    if x.scored == 0 {
        return row.put("no scored trials yet", p.muted).done();
    }
    let ci = wilson_ci_95(x.passed, x.scored);
    let mut items = Vec::new();
    if let Some(v) = x.pass_1 {
        items.push(("pass@1".to_owned(), format!("{v:.2}")));
    }
    // With one attempt pass^1 repeats pass@1.
    if let Some((k, v)) = x.pass_pow.filter(|v| v.0 > 1) {
        items.push((format!("pass^{k}"), format!("{v:.2}")));
    }
    items.push(("95% CI".into(), format!("{:.2}-{:.2}", ci.low, ci.high)));
    items.push(("$/task".into(), x.mean_cost.map_or("-".into(), money)));
    items.push(("median".into(), x.median_ms.map_or("-".into(), duration)));
    items.push(("passed".into(), format!("{}/{}", x.passed, x.scored)));
    for (label, value) in items {
        let lead = if row.used == 0 { 0 } else { 3 };
        if row.used + lead + cols(&label) + 1 + cols(&value) > width {
            break;
        }
        let at = row.used + lead;
        row.to(at)
            .put(&label, p.muted)
            .put(" ", p.ink)
            .put(&value, p.ink);
    }
    row.done()
}

/// Agent steps of a running trial, known only while its trace is loaded.
fn cell_text(s: &State, cell: &[&TrialRecord]) -> (String, Color) {
    let p = s.palette();
    if cell.is_empty() {
        return ("·".into(), p.muted);
    }
    if let Some(t) = cell.iter().find(|t| live(t)) {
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
    let c = cell.iter().filter(|t| passed(t)).count();
    let color = match c {
        0 => p.fail,
        c if c == n => p.pass,
        _ => p.warn,
    };
    (format!("{:.2}", c as f64 / n as f64), color)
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
    let current = s.attempt.min(cell.len() - 1);
    let mut attempts = Row::new(width, p.ink);
    attempts.put("attempt ", p.muted);
    for i in window(current, cell.len(), (width / 14).max(1)) {
        let t = cell[i];
        let on = i == current;
        attempts
            .put(if on { "[" } else { " " }, p.accent)
            .put(&format!("{} ", t.attempt), if on { p.ink } else { p.muted })
            .put(t.status.as_str(), status_color(s, t.status))
            .put(if on { "]" } else { " " }, p.accent);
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

/// Joins two panes with a hairline.
pub(super) fn beside(
    left: Vec<Line>,
    right: Vec<Line>,
    left_width: usize,
    height: usize,
    color: Color,
) -> Vec<Line> {
    let (mut left, mut right) = (left.into_iter(), right.into_iter());
    (0..height)
        .map(|_| {
            let mut line = left.next().unwrap_or_default();
            let used: usize = line.iter().map(|s| cols(&s.0)).sum();
            let pad = " ".repeat(left_width.saturating_sub(used));
            line.push((format!("{pad} │ "), color));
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

fn age(started: Option<&str>) -> String {
    let Some(at) = started.and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()) else {
        return "-".into();
    };
    let secs = (chrono::Utc::now() - at.to_utc()).num_seconds().max(0);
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
    fn mods_get_their_own_column_and_attempts_sort() {
        use TrialStatus::{Failed, Passed};
        let trials = [
            trial("b", "x", 1, Failed),
            trial("b", "x", 0, Passed),
            trial("a", "y", 0, Passed),
        ];
        let grid = Grid::new(&trials);
        assert_eq!(grid.tasks, ["a", "b"]);
        assert_eq!(grid.variants.len(), 2);
        assert_eq!(grid.cell(1, 0)[0].attempt, 0);
        assert!(grid.cell(0, 0).is_empty());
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
        let grid = Grid::new(&trials);
        let x = summarize(grid.cells.values().map(Vec::as_slice));
        assert_eq!((x.passed, x.scored), (3, 4));
        assert_eq!(x.pass_1, Some(0.75));
        assert_eq!(x.pass_pow, Some((2, 0.5)));
        assert_eq!(x.mean_cost, Some(0.5));
        assert_eq!(x.median_ms, Some(1500));
        assert_eq!(summarize([].into_iter()), Summary::default());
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
        assert_eq!(visible(0, &[8, 8, 8], 20), 0..2);
        assert_eq!(visible(2, &[8, 8, 8], 20), 1..3);
        assert_eq!(visible(1, &[8, 8, 8], 0), 1..2);
    }

    #[test]
    fn windows_stay_in_bounds() {
        assert_eq!(window(0, 0, 5), 0..0);
        assert_eq!(window(9, 10, 4), 6..10);
        assert_eq!(window(5, 10, 4), 3..7);
    }
}
