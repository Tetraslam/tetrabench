//! Runs rail and the model x task pass/fail grid.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

use opentui::prelude::{Color, KeyEvent};
use tb_core::{RunStatus, RunSummary, TrialRecord, TrialStatus};

use crate::app::{Line, State};

const RAIL: usize = 32;
const RAIL_MIN_WIDTH: usize = RAIL + 3 + 76;
const GAP: usize = 4;
const METRICS: [&str; 5] = ["pass@1", "pass@k", "pass^k", "cost", "wall"];
const SORTS: [&str; 4] = ["name", "suite", "hardest", "easiest"];

#[derive(Debug, Default)]
pub(crate) struct Options {
    pub metric: usize,
    sort: usize,
    hide_oracle: bool,
}

pub(crate) fn key(s: &mut State, key: &KeyEvent) -> bool {
    if key.matches("m") {
        s.grid.metric = (s.grid.metric + 1) % METRICS.len();
        return true;
    }
    if key.matches("s") {
        s.grid.sort = (s.grid.sort + 1) % SORTS.len();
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

/// Rendering, movement and opening a trial all use the same projection.
struct Grid<'a> {
    tasks: Vec<&'a str>,
    variants: Vec<Variant<'a>>,
    cells: BTreeMap<(&'a str, Variant<'a>), Vec<&'a TrialRecord>>,
}

impl<'a> Grid<'a> {
    fn new(s: &'a State) -> Self {
        Self::project(s, s.trials())
    }

    fn project(s: &State, trials: &'a [TrialRecord]) -> Self {
        let terms: Vec<_> = s.query.split_whitespace().map(str::to_lowercase).collect();
        let mut cells = BTreeMap::<_, Vec<_>>::new();
        let mut tasks = BTreeSet::new();
        let mut variants = BTreeSet::new();
        for t in trials {
            if s.grid.hide_oracle && (t.harness == "oracle" || t.model == "oracle") {
                continue;
            }
            if !terms
                .iter()
                .all(|q| find_ci(&t.task_id, q).is_some() || find_ci(&t.model, q).is_some())
            {
                continue;
            }
            let variant = Variant::of(t);
            variants.insert(variant);
            tasks.insert(t.task_id.as_str());
            cells
                .entry((t.task_id.as_str(), variant))
                .or_default()
                .push(t);
        }
        for cell in cells.values_mut() {
            cell.sort_by_key(|t| t.attempt);
        }
        let mut tasks: Vec<_> = tasks.into_iter().collect();
        match s.grid.sort {
            1 => tasks.sort_by_key(|task| s.data.suites.get(*task)),
            2 | 3 => {
                // Equal weight per variant, unscored tasks last in both directions.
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
                    rates.get(*task).map_or(f64::INFINITY, |(sum, count)| {
                        let rate = sum / f64::from(*count);
                        if s.grid.sort == 2 { rate } else { -rate }
                    })
                };
                tasks.sort_by(|a, b| rank(a).total_cmp(&rank(b)));
            }
            _ => {}
        }
        Self {
            tasks,
            variants: variants.into_iter().collect(),
            cells,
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
    rate: Option<f64>,
    median_ms: Option<u64>,
}

/// Here k is the number of scored attempts in this cell: any vs. all.
fn rate(metric: usize, c: u64, n: u64) -> f64 {
    match metric {
        1 => f64::from(c > 0),
        2 => f64::from(c == n),
        _ => c as f64 / n as f64,
    }
}

fn summarize<'a>(cells: impl Iterator<Item = &'a [&'a TrialRecord]>, metric: usize) -> Summary {
    let mut out = Summary::default();
    let mut walls = Vec::new();
    let mut scored_cells = 0usize;
    let mut sum = 0.0;
    for cell in cells {
        let (mut n, mut c) = (0, 0);
        for t in cell.iter().filter(|t| scored(t)) {
            n += 1;
            c += u64::from(passed(t));
            walls.push(wall_ms(t));
        }
        if n > 0 {
            scored_cells += 1;
            sum += rate(metric, c, n);
            out.scored += n;
            out.passed += c;
        }
    }
    if scored_cells == 0 {
        return out;
    }
    out.rate = Some(sum / scored_cells as f64);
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
    cell.get(s.attempt.min(cell.len().saturating_sub(1)))
        .copied()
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
    if width < RAIL_MIN_WIDTH {
        return main_pane(s, width, height, false);
    }
    let rail = rail(s, RAIL, height);
    let main = main_pane(s, width - RAIL - 3, height, true);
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
        vec![],
    ];
    for i in window(current, runs.len(), height.saturating_sub(2)) {
        let run = &runs[i];
        let on = i == current;
        let mark = if on {
            "›"
        } else {
            match run.status {
                RunStatus::Queued => "○",
                RunStatus::Running => pulse(s),
                RunStatus::Completed => " ",
                RunStatus::Failed => "×",
                RunStatus::Cancelled => "-",
            }
        };
        let tail = age(run.started_at.as_deref());
        let mut row = Row::new(width, p.ink);
        let color = if on { p.ink } else { p.muted };
        row.put(mark, color).to(2).put(
            &fit(run_name(run), width.saturating_sub(4 + cols(&tail).max(4))),
            color,
        );
        lines.push(row.right(&tail, p.muted).done());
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

/// Both frames are drawn, so the live state never relies on color alone.
pub(super) fn pulse(s: &State) -> &'static str {
    if s.pulse { "◉" } else { "◎" }
}

fn main_pane(s: &State, width: usize, height: usize, has_rail: bool) -> Vec<Line> {
    let p = s.palette();
    let grid = Grid::new(s);
    let run_index = s.run.min(s.data.runs.len() - 1);
    let run = &s.data.runs[run_index];
    let mut title = Row::new(width, p.ink);
    if !has_rail {
        title.put(
            &format!("[ ] run {}/{}   ", run_index + 1, s.data.runs.len()),
            p.muted,
        );
    }
    let progress = if run.finished == run.total {
        run.status.to_string()
    } else {
        format!("{} {}/{}", run.status, run.finished, run.total)
    };
    title.put(
        &fit(
            run_name(run),
            width.saturating_sub(title.used + cols(&progress) + 2),
        ),
        p.ink,
    );
    let mut lines = vec![title.right(&progress, p.muted).done()];
    let mut controls = Row::new(width, p.ink);
    controls
        .put("m ", p.muted)
        .put(METRICS[s.grid.metric], p.accent)
        .put("   s ", p.muted)
        .put(SORTS[s.grid.sort], p.ink)
        .put("   o oracle ", p.muted)
        .put(if s.grid.hide_oracle { "off" } else { "on" }, p.ink);
    let note = match s.grid.metric {
        1 | 2 => "k = scored attempts per cell",
        3 => "total per cell",
        4 => "median per attempt",
        _ => "/ filter tasks or models",
    };
    lines.push(controls.right(note, p.muted).done());
    if grid.tasks.is_empty() {
        let text = if !s.trials().is_empty() {
            "no matches · Esc clears search · o toggles oracle"
        } else if run.status.is_terminal() {
            "no trials recorded for this run"
        } else {
            "waiting for the first trial"
        };
        lines.push(Row::new(width, p.ink).put(text, p.muted).done());
        lines.truncate(height);
        return lines;
    }
    lines.push(summary_line(s, &grid, width));
    lines.push(vec![]);

    let (row, col) = grid.cursor(s);
    let labels = grid.labels();
    let detailed = labels.iter().any(|l| !l.1.is_empty());
    // Drop secondary evidence before the grid itself on short terminals.
    let show_cell = height >= 12;
    let reserved = lines.len() + 2 + usize::from(detailed) + if show_cell { 4 } else { 0 };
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
    if !all(task_width, &widths) {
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
    head.put("  ", p.ink)
        .put(&fit(&corner, task_width), p.muted);
    for (slot, c) in shown.clone().enumerate() {
        let color = if c == col { p.ink } else { p.muted };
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

    lines.push(rule(width, p.muted));
    for r in visible_rows {
        let on = r == row;
        let mut line = Row::new(width, p.ink);
        line.put(if on { "› " } else { "  " }, p.ink)
            .put(&fit(grid.tasks[r], task_width), p.ink);
        for (slot, c) in shown.clone().enumerate() {
            let (text, color) = cell_text(s, grid.cell(r, c));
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
    let metric = if s.grid.metric < 3 { s.grid.metric } else { 0 };
    let x = summarize(grid.cells.values().map(Vec::as_slice), metric);
    let mut row = Row::new(width, p.ink);
    let Some(rate) = x.rate else {
        return row.put("no scored trials yet", p.muted).done();
    };
    let items = [
        (METRICS[metric], format!("{:.0}%", rate * 100.0)),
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
    if s.grid.metric == 3 {
        return (money(cell.iter().map(|t| t.cost_usd).sum()), p.ink);
    }
    if s.grid.metric == 4 {
        return (
            summarize([cell].into_iter(), 0)
                .median_ms
                .map_or("-".into(), duration),
            p.ink,
        );
    }
    let c = cell.iter().filter(|t| passed(t)).count();
    let value = rate(s.grid.metric, c as u64, n as u64);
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
    let current = s.attempt.min(cell.len() - 1);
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
    fn cancellations_count_only_toward_cost() {
        let mut s = State::default();
        let trials = [
            trial("a", "", 0, TrialStatus::Passed),
            trial("a", "", 1, TrialStatus::Failed),
            trial("a", "", 2, TrialStatus::Cancelled),
        ];
        let cell = [&trials[0], &trials[1], &trials[2]];
        for (metric, expected) in ["50%", "100%", "0%", "$1.50", "1.5s"]
            .into_iter()
            .enumerate()
        {
            s.grid.metric = metric;
            assert_eq!(cell_text(&s, &cell).0, expected);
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
            ["a", "b", "c"],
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
            assert_eq!(grid.cell(0, 1)[0].task_id, expected[0]);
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
        let grid = Grid::project(&State::default(), &trials);
        let summary = |metric| summarize(grid.cells.values().map(Vec::as_slice), metric);
        let x = summary(0);
        assert_eq!((x.passed, x.scored), (3, 4));
        assert_eq!(x.rate, Some(0.75));
        assert_eq!(summary(1).rate, Some(1.0));
        assert_eq!(summary(2).rate, Some(0.5));
        assert_eq!(x.median_ms, Some(1500));
        assert_eq!(summarize([].into_iter(), 0), Summary::default());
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
