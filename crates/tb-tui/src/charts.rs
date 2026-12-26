//! Chart statistics plus the two Pareto renderers: a device-pixel PNG for Kitty
//! terminals and a Braille canvas everywhere else. Both share scales and label
//! placement, so they always tell the same story.

use crate::app::{Line, State};
use crate::views::analytics::Options;
use flate2::{Compression, Crc, write::ZlibEncoder};
use opentui::prelude::{App, Color, ImageView, Widget};
use rune_font::{Cmap, FontRef, GlyphScratch, OutlineSink};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    sync::LazyLock,
};
use tb_core::{ParetoPoint, TrialRecord, TrialStatus, pareto_frontier, pass_at_k, pass_pow_k};

/// The palette roles charts draw with.
#[derive(Clone, Copy)]
pub(crate) struct Ink {
    pub bg: Color,
    pub ink: Color,
    pub muted: Color,
    pub accent: Color,
    pub pass: Color,
    pub warn: Color,
}

impl Ink {
    pub fn of(s: &State) -> Self {
        let p = s.palette();
        Self {
            bg: p.bg,
            ink: p.ink,
            muted: p.muted,
            accent: p.accent,
            pass: p.pass,
            warn: p.warn,
        }
    }
}

// ---------------------------------------------------------------------------
// Statistics

/// Attempts and passes of one task.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Tally {
    pub n: u64,
    pub c: u64,
}

impl Tally {
    pub fn add(&mut self, passed: bool) {
        self.n += 1;
        self.c += u64::from(passed);
    }

    pub fn rate(self) -> f64 {
        if self.n == 0 {
            0.0
        } else {
            self.c as f64 / self.n as f64
        }
    }
}

/// One model × harness × mod combination.
#[derive(Clone, Debug, Default)]
pub(crate) struct Cell {
    pub label: String,
    pub provisional: bool,
    planned_tasks: usize,
    planned_k: u64,
    /// Oracle and noop runs calibrate tasks. They are not contestants.
    pub reference: bool,
    pub total: Tally,
    pub tasks: BTreeMap<String, Tally>,
    /// Mean over attempts with a recorded cost.
    pub cost: Option<f64>,
    total_cost: Option<f64>,
    tokens: f64,
    /// Ascending wall seconds of attempts with recorded timings.
    pub wall: Vec<f64>,
    pub timed_out: usize,
}

impl Cell {
    pub fn coverage(&self) -> (usize, usize) {
        (self.tasks.len(), self.planned_tasks)
    }

    pub(crate) fn require_depth(&mut self, k: u64) {
        self.planned_k = self.planned_k.max(k);
        self.provisional |= self.tasks.values().any(|t| t.n < self.planned_k);
    }

    /// `(pass@k, pass^k)` for k = 1.., averaged over tasks. Stops at the
    /// smallest attempt count so every k averages the same set of tasks.
    pub fn curves(&self) -> Vec<(f64, f64)> {
        let depth = self.tasks.values().map(|t| t.n).min().unwrap_or(0);
        let tasks = self.tasks.len() as f64;
        (1..=depth)
            .map(|k| {
                let (any, all) = self.tasks.values().fold((0.0, 0.0), |(any, all), t| {
                    (
                        any + pass_at_k(t.n, t.c, k).unwrap_or(0.0),
                        all + pass_pow_k(t.n, t.c, k).unwrap_or(0.0),
                    )
                });
                (any / tasks, all / tasks)
            })
            .collect()
    }
}

/// Whether a trial has a verdict, and which. `None` while live or cancelled.
pub(crate) fn verdict(t: &TrialRecord) -> Option<bool> {
    match t.status {
        TrialStatus::Passed => Some(true),
        TrialStatus::Failed | TrialStatus::Errored | TrialStatus::TimedOut => Some(false),
        _ => None,
    }
}

pub(crate) fn wall_secs(t: &TrialRecord) -> f64 {
    (t.setup_ms as f64 + t.agent_ms as f64 + t.verify_ms as f64) / 1e3
}

/// Model, harness, mod name, mod digest.
type Key<'a> = (&'a str, &'a str, &'a str, &'a str);

/// Shortest names that still tell every combination apart.
fn labels(keys: &[Key]) -> Vec<String> {
    let distinct = |f: &dyn Fn(usize) -> String| {
        (0..keys.len()).map(f).collect::<BTreeSet<_>>().len() == keys.len()
    };
    let base = |m: &str| m.rsplit('/').next().unwrap_or(m).to_owned();
    let models: BTreeSet<_> = keys.iter().map(|k| k.0).collect();
    let bases: BTreeSet<_> = models.iter().map(|m| crate::labels::model(m)).collect();
    let model = |i: usize| match keys[i].0 {
        "" => keys[i].1.to_owned(),
        m if bases.len() == models.len() => crate::labels::model(m).to_owned(),
        m => m.to_owned(),
    };
    let harness = |i: usize| match keys[i] {
        ("", ..) => model(i),
        (_, h, ..) => format!("{} · {h}", model(i)),
    };
    let stack = |i: usize| match keys[i].2 {
        "" => harness(i),
        m => format!("{} · {}", harness(i), base(m)),
    };
    let digest = |i: usize| {
        let short: String = keys[i].3.chars().take(7).collect();
        format!("{} · {short}", stack(i))
    };
    let pick: &dyn Fn(usize) -> String = if distinct(&model) {
        &model
    } else if distinct(&harness) {
        &harness
    } else if distinct(&stack) {
        &stack
    } else {
        &digest
    };
    (0..keys.len())
        .map(|i| pick(i).chars().filter(|c| !c.is_control()).collect())
        .collect()
}

/// Groups scored trials, best pass rate first, then cheapest.
pub(crate) fn group<'a>(trials: impl Iterator<Item = &'a TrialRecord>) -> Vec<Cell> {
    let mut groups: BTreeMap<Key, (Cell, Tally, f64)> = BTreeMap::new();
    let mut planned = BTreeMap::<&str, BTreeMap<Key, u64>>::new();
    let mut k = 1;
    for t in trials {
        let key: Key = (
            t.model.as_str(),
            t.harness.as_str(),
            t.mod_name.as_str(),
            t.mod_digest.as_str(),
        );
        let count = planned
            .entry(&t.task_id)
            .or_default()
            .entry(key)
            .or_default();
        *count += 1;
        k = k.max(*count).max(u64::from(t.attempt));
        let Some(passed) = verdict(t) else { continue };
        let (cell, costed, cost) = groups.entry(key).or_default();
        cell.reference = matches!(t.harness.as_str(), "oracle" | "noop");
        cell.total.add(passed);
        cell.tokens += t.tokens_in as f64 + t.tokens_out as f64;
        cell.tasks.entry(t.task_id.clone()).or_default().add(passed);
        cell.timed_out += usize::from(t.status == TrialStatus::TimedOut);
        let known = !matches!(t.cost_source.as_str(), "" | "unknown" | "none");
        if t.cost_usd.is_finite() && (t.cost_usd > 0.0 || (known && t.cost_usd == 0.0)) {
            costed.add(true);
            *cost += t.cost_usd;
        }
        let wall = wall_secs(t);
        if wall > 0.0 {
            cell.wall.push(wall);
        }
    }
    let names = labels(&groups.keys().copied().collect::<Vec<_>>());
    let mut cells: Vec<Cell> = groups
        .into_values()
        .zip(names)
        .map(|((mut cell, costed, cost), label)| {
            cell.label = label;
            cell.planned_tasks = planned.len();
            cell.provisional = cell.tasks.len() != planned.len();
            cell.require_depth(k);
            cell.total_cost = (costed.n == cell.total.n).then_some(cost);
            cell.cost = if costed.n > 0 {
                Some(cost / costed.n as f64)
            } else {
                None
            };
            cell.wall.sort_by(f64::total_cmp);
            cell
        })
        .collect();
    cells.sort_by(|a, b| {
        let cost = |c: &Cell| c.cost.unwrap_or(f64::INFINITY);
        a.reference
            .cmp(&b.reference)
            .then(b.total.rate().total_cmp(&a.total.rate()))
            .then(cost(a).total_cmp(&cost(b)))
            .then_with(|| a.label.cmp(&b.label))
    });
    cells
}

/// Keep runs distinct even when they repeat the exact same model and harness.
/// Only a completed, fully scored plan can contribute to the solid frontier.
pub(crate) fn comparison(s: &State) -> Vec<Cell> {
    let mut plot = Vec::new();
    let (selected, _) = s.plot.cells(s.trials(), &s.data.suites);
    let Some(active) = s.data.runs.get(s.run) else {
        return selected;
    };
    let Some(first) = selected.first() else {
        return selected;
    };
    let k = first.planned_k;
    let mut append = |i: usize, mut cells: Vec<Cell>| {
        let run = &s.data.runs[i];
        let partial = run.status != tb_core::RunStatus::Completed
            || crate::labels::scored(s, i) as u64 != run.total;
        for c in &mut cells {
            c.provisional |= partial;
            let (_, total) = c.coverage();
            let depth = if s.plot.y == Score::One { 1 } else { k };
            let done = c.tasks.values().filter(|t| t.n >= depth).count();
            let coverage = if c.provisional {
                format!(" {done}/{total}")
            } else {
                String::new()
            };
            c.label = format!("{} #{}{coverage}", c.label, i + 1);
        }
        plot.extend(cells);
    };
    append(s.run, selected);
    for (i, run) in s.data.runs.iter().enumerate() {
        if run.run_id == active.run_id || !crate::labels::comparable(s, s.run, i) {
            continue;
        }
        let (cells, _) = s.plot.cells(s.records(i), &s.data.suites);
        if cells
            .first()
            .is_some_and(|c| c.planned_k == k || s.plot.y == Score::One)
        {
            append(i, cells);
        }
    }
    plot
}

/// Drops oracle/noop unless that is all there is.
pub(crate) fn contestants(cells: &[Cell]) -> Vec<&Cell> {
    let real: Vec<_> = cells.iter().filter(|c| !c.reference).collect();
    if real.is_empty() {
        cells.iter().collect()
    } else {
        real
    }
}

/// Linearly interpolated quantile of ascending values.
pub(crate) fn quantile(sorted: &[f64], q: f64) -> Option<f64> {
    let last = sorted.len().checked_sub(1)?;
    let at = q.clamp(0.0, 1.0) * last as f64;
    let (lo, hi) = (sorted[at.floor() as usize], sorted[at.ceil() as usize]);
    Some(lo + (hi - lo) * at.fract())
}

/// Log-spaced bin edges covering `sorted`, or `None` without data.
pub(crate) fn log_range(sorted: &[f64]) -> Option<(f64, f64)> {
    let (lo, hi) = (*sorted.first()?, *sorted.last()?);
    Some(if hi / lo < 1.05 {
        (lo / 1.25, hi * 1.25)
    } else {
        (lo, hi)
    })
}

pub(crate) fn log_bins(values: &[f64], (lo, hi): (f64, f64), bins: usize) -> Vec<usize> {
    let mut out = vec![0; bins.max(1)];
    let last = out.len() - 1;
    for v in values {
        let at = (v / lo).ln() / (hi / lo).ln() * out.len() as f64;
        out[(at.max(0.0) as usize).min(last)] += 1;
    }
    out
}

// ---------------------------------------------------------------------------
// Formatting

pub(crate) fn percent(v: f64) -> String {
    format!("{:.0}%", v * 100.0)
}

pub(crate) fn money(v: f64) -> String {
    match v {
        0.0 => "$0".into(),
        v if v < 0.01 => format!("${v:.4}"),
        v if v < 1.0 => format!("${v:.3}"),
        v if v < 100.0 => format!("${v:.2}"),
        v => format!("${v:.0}"),
    }
}

pub(crate) fn duration(secs: f64) -> String {
    if secs < 0.9995 {
        return format!("{:.0}ms", secs * 1e3);
    }
    if secs < 59.95 {
        return format!("{secs:.1}s");
    }
    let s = secs.round() as u64;
    if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{}h{:02}m", s / 3600, s % 3600 / 60)
    }
}

/// `$` tick without trailing zeros.
fn tick_money(v: f64) -> String {
    let text = format!("{v:.6}");
    format!("${}", text.trim_end_matches('0').trim_end_matches('.'))
}

// ---------------------------------------------------------------------------
// Pareto geometry

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    /// Vertex of the convex frontier.
    Hull,
    /// Undominated, but a mix of two hull models beats it on average.
    Pareto,
    Dominated,
    Partial,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Axis {
    Cost,
    Total,
    Wall,
    Tokens,
}
impl Axis {
    pub fn label(self) -> &'static str {
        match self {
            Self::Cost => "$/attempt",
            Self::Total => "total $",
            Self::Wall => "median wall",
            Self::Tokens => "tokens/attempt",
        }
    }
    pub fn value(self, c: &Cell) -> Option<f64> {
        match self {
            Self::Cost => c.cost,
            Self::Total => c.total_cost,
            Self::Wall => quantile(&c.wall, 0.5),
            Self::Tokens => (c.tokens > 0.).then_some(c.tokens / c.total.n as f64),
        }
    }
    pub(crate) fn tick(self, v: f64) -> String {
        match self {
            Self::Cost | Self::Total => tick_money(v),
            Self::Wall => duration(v),
            Self::Tokens if v >= 1000. => format!("{:.1}k", v / 1000.),
            Self::Tokens => format!("{v:.0}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Score {
    One,
    Any,
    All,
}
impl Score {
    pub(crate) fn depth(self, cells: &[Cell]) -> u64 {
        if self == Self::One {
            return 1;
        }
        contestants(cells)
            .into_iter()
            .map(|c| c.planned_k)
            .max()
            .unwrap_or(1)
    }
    pub fn label(self, cells: &[Cell]) -> String {
        let k = self.depth(cells);
        match self {
            Self::One => "pass@1".into(),
            Self::Any => format!("pass@k ({k})"),
            Self::All => format!("pass^k ({k})"),
        }
    }
    pub(crate) fn value(self, c: &Cell, k: u64) -> Option<f64> {
        let estimate = if self == Self::All {
            pass_pow_k
        } else {
            pass_at_k
        };
        let mut eligible = 0;
        let sum: f64 = c
            .tasks
            .values()
            .filter(|t| t.n >= k)
            .filter_map(|t| estimate(t.n, t.c, k))
            .inspect(|_| eligible += 1)
            .sum();
        (eligible > 0).then(|| sum / f64::from(eligible))
    }
}

struct Point {
    label: String,
    cost: f64,
    acc: f64,
    rank: Rank,
    ci: Option<tb_core::Interval>,
}

struct Scatter {
    /// Hull first, so frontier labels get the best positions.
    points: Vec<Point>,
    hull: Vec<(f64, f64)>,
    log_x: bool,
    axis: Axis,
    x: (f64, f64),
    y: (f64, f64),
}

/// Upper convex hull of undominated points sorted by cost. Computed in dollars,
/// where a straight segment is a real cost/accuracy trade between two models.
fn convex_frontier(frontier: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let mut hull: Vec<(f64, f64)> = Vec::new();
    for &p in frontier {
        if hull.last().is_some_and(|l| p.1 <= l.1) {
            continue;
        }
        while let [.., a, b] = hull[..] {
            if (b.0 - a.0) * (p.1 - a.1) - (b.1 - a.1) * (p.0 - a.0) < 0.0 {
                break;
            }
            hull.pop();
        }
        hull.push(p);
    }
    hull
}

fn nice_step(span: f64, count: f64) -> f64 {
    let raw = span / count;
    let mag = 10f64.powf(raw.log10().floor());
    [1.0, 2.0, 5.0]
        .into_iter()
        .map(|m| m * mag)
        .find(|s| *s >= raw * 0.999)
        .unwrap_or(10.0 * mag)
}

impl Scatter {
    fn configured(cells: &[Cell], o: &Options) -> Option<Self> {
        let k = o.y.depth(cells);
        let costed: Vec<_> = contestants(cells)
            .into_iter()
            .filter_map(|c| Some((c, o.x.value(c)?, o.y.value(c, k)?)))
            .collect();
        if costed.is_empty() {
            return None;
        }
        let candidates: Vec<ParetoPoint> = costed
            .iter()
            .enumerate()
            .filter(|(_, (c, _, _))| !c.provisional)
            .map(|(i, (_, cost, acc))| ParetoPoint {
                id: i.to_string(),
                accuracy: *acc,
                cost_usd: Some(*cost),
                wall_ms: None,
            })
            .collect();
        let frontier = pareto_frontier(&candidates);
        let undominated: BTreeSet<&str> = frontier.iter().map(|p| p.id.as_str()).collect();
        let hull = convex_frontier(
            &frontier
                .iter()
                .map(|p| (p.cost_usd.unwrap_or(0.0), p.accuracy))
                .collect::<Vec<_>>(),
        );
        let mut points: Vec<Point> = costed
            .iter()
            .enumerate()
            .map(|(i, &(c, cost, acc))| {
                // Wilson requires observed binary outcomes, not fractional
                // estimates from overlapping subsets of uneven attempt sets.
                let ci = if !o.ci {
                    None
                } else if k == 1
                    && c.tasks
                        .values()
                        .all(|t| t.n * c.tasks.len() as u64 == c.total.n)
                {
                    Some(tb_core::wilson_ci_95(c.total.c, c.total.n))
                } else if c.tasks.values().all(|t| t.n == k) {
                    let n = c.tasks.len() as u64;
                    Some(tb_core::wilson_ci_95((acc * n as f64).round() as u64, n))
                } else {
                    None
                };
                Point {
                    ci,
                    label: c.label.clone(),
                    cost,
                    acc,
                    rank: if c.provisional {
                        Rank::Partial
                    } else if hull.contains(&(cost, acc)) {
                        Rank::Hull
                    } else if undominated.contains(i.to_string().as_str()) {
                        Rank::Pareto
                    } else {
                        Rank::Dominated
                    },
                }
            })
            .collect();
        points.sort_by_key(|p| p.rank);

        let min = points.iter().map(|p| p.cost).fold(f64::INFINITY, f64::min);
        let max = points.iter().map(|p| p.cost).fold(0.0, f64::max);
        // A free model has no place on a log axis.
        let log_x = min > 0.0 && o.log;
        let x = if log_x {
            (min / 1.4, max * 1.4)
        } else if max > 0.0 {
            (0.0, max * 1.12)
        } else {
            (0.0, 0.01)
        };
        let low = points
            .iter()
            .map(|p| p.ci.map_or(p.acc, |v| v.low))
            .fold(1.0, f64::min);
        let high = points
            .iter()
            .map(|p| p.ci.map_or(p.acc, |v| v.high))
            .fold(0.0, f64::max);
        let mut y = (
            ((low * 10.0 - 0.5).floor() / 10.0).max(0.0),
            ((high * 10.0 + 0.5).ceil() / 10.0).min(1.0),
        );
        if y.1 - y.0 < 0.2 {
            y = if y.1 >= 0.2 {
                (y.1 - 0.2, y.1)
            } else {
                (0.0, 0.2)
            };
        }
        Some(Self {
            axis: o.x,
            points,
            hull,
            log_x,
            x,
            y,
        })
    }

    fn title(&self) -> String {
        format!(
            "{}{}",
            self.axis.label(),
            if self.log_x { ", log" } else { ", linear" }
        )
    }

    fn intervals(&self) -> impl Iterator<Item = [(f64, f64); 2]> + '_ {
        self.points.iter().filter_map(|p| {
            p.ci.map(|ci| [self.unit(p.cost, ci.low), self.unit(p.cost, ci.high)])
        })
    }

    /// Data to the unit square, y pointing down.
    fn unit(&self, cost: f64, acc: f64) -> (f64, f64) {
        let (lo, hi) = self.x;
        let x = if self.log_x {
            (cost / lo).ln() / (hi / lo).ln()
        } else {
            (cost - lo) / (hi - lo)
        };
        (x, 1.0 - (acc - self.y.0) / (self.y.1 - self.y.0))
    }

    /// The hull as a unit-square polyline. Trades bend on a log axis.
    fn path(&self) -> Vec<(f64, f64)> {
        let steps = if self.log_x { 48 } else { 1 };
        let mut out: Vec<_> = self
            .hull
            .first()
            .map(|p| self.unit(p.0, p.1))
            .into_iter()
            .collect();
        for w in self.hull.windows(2) {
            out.extend((1..=steps).map(|i| {
                let t = i as f64 / steps as f64;
                // Even spacing on screen, not in dollars.
                let cost = if self.log_x {
                    w[0].0 * (w[1].0 / w[0].0).powf(t)
                } else {
                    w[1].0
                };
                let share = (cost - w[0].0) / (w[1].0 - w[0].0);
                self.unit(cost, w[0].1 + (w[1].1 - w[0].1) * share)
            }));
        }
        out
    }

    fn x_ticks(&self) -> Vec<(f64, String)> {
        let (lo, hi) = self.x;
        let values: Vec<f64> = if self.log_x && hi / lo <= 3.0 {
            let step = nice_step(hi - lo, 6.);
            ((lo / step).ceil() as i64..=(hi / step).floor() as i64)
                .map(|n| n as f64 * step)
                .collect()
        } else if self.log_x {
            let decades = lo.log10().floor() as i32..=hi.log10().ceil() as i32;
            let mantissas: &[f64] = if hi / lo > 300.0 {
                &[1.0]
            } else if hi / lo < 8. {
                &[1., 1.5, 2., 3., 5., 7.]
            } else {
                &[1.0, 3.0]
            };
            decades
                .flat_map(|d| mantissas.iter().map(move |m| m * 10f64.powi(d)))
                .filter(|v| (lo..=hi).contains(v))
                .collect()
        } else {
            let step = nice_step(hi, 5.0);
            (0..=(hi / step) as usize)
                .map(|i| i as f64 * step)
                .collect()
        };
        values
            .into_iter()
            .map(|v| (self.unit(v, 0.0).0, self.axis.tick(v)))
            .collect()
    }

    fn y_ticks(&self, count: f64) -> Vec<(f64, String)> {
        let (lo, hi) = self.y;
        let step = nice_step(hi - lo, count).max(0.05);
        let first = (lo / step - 1e-9).ceil() as usize;
        (first..=(hi / step + 1e-9) as usize)
            .map(|i| i as f64 * step)
            .map(|v| (self.unit(self.x.1, v).1, percent(v)))
            .collect()
    }
}

#[derive(Clone, Copy)]
struct Rect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Rect {
    fn hits(&self, o: &Rect) -> bool {
        self.x < o.x + o.w && o.x < self.x + self.w && self.y < o.y + o.h && o.y < self.y + self.h
    }

    fn holds(&self, (x, y): (f64, f64), pad: f64) -> bool {
        x > self.x - pad
            && x < self.x + self.w + pad
            && y > self.y - pad
            && y < self.y + self.h + pad
    }
}

impl Rect {
    fn distance(&self, (x, y): (f64, f64)) -> f64 {
        let dx = (self.x - x).max(x - self.x - self.w).max(0.0);
        let dy = (self.y - y).max(y - self.y - self.h).max(0.0);
        dx.hypot(dy)
    }

    fn widen(self, by: f64) -> Self {
        Self {
            x: self.x - by,
            w: self.w + by * 2.0,
            ..self
        }
    }
}

/// Greedy direct labelling. Labels never leave `bounds`, touch each other or
/// cover a point. When they can, they avoid the frontier line and spots that
/// would read as another point's name. `None` means no
/// spot was free within `rings` label heights.
fn place(
    points: &[(f64, f64)],
    widths: &[f64],
    h: f64,
    gap: f64,
    rings: i32,
    bounds: Rect,
    path: &[(f64, f64)],
) -> Vec<Option<Rect>> {
    let mut placed: Vec<Option<Rect>> = Vec::with_capacity(points.len());
    for (&(px, py), &w) in points.iter().zip(widths) {
        let mut best: Option<(f64, Rect)> = None;
        for ring in 0..=rings {
            for down in [true, false] {
                let dy = f64::from(if down { ring } else { -ring }) * h;
                for (side, x) in [px + gap, px - gap - w, px - w / 2.0]
                    .into_iter()
                    .enumerate()
                {
                    let r = Rect {
                        x: x.floor(),
                        y: (py - h / 2.0 + dy).round(),
                        w,
                        h,
                    };
                    let inside = r.x >= bounds.x
                        && r.y >= bounds.y
                        && r.x + r.w <= bounds.x + bounds.w
                        && r.y + r.h <= bounds.y + bounds.h;
                    if !inside
                        || placed.iter().flatten().any(|o| r.widen(gap * 0.6).hits(o))
                        || points.iter().any(|&p| r.holds(p, gap * 0.4))
                    {
                        continue;
                    }
                    let clearance = r.widen(gap * 0.5);
                    let crossed = path
                        .iter()
                        .filter(|p| clearance.holds(**p, 0.0))
                        .count()
                        .min(6);
                    let own = r.distance((px, py));
                    let astray = points.iter().any(|&p| p != (px, py) && r.distance(p) < own);
                    let score = f64::from(ring) * 2.0
                        + side as f64 * 0.5
                        + crossed as f64 * 3.0
                        + if astray { 8.0 } else { 0.0 };
                    if best.is_none_or(|(s, _)| score < s) {
                        best = Some((score, r));
                    }
                }
            }
        }
        placed.push(best.map(|(_, r)| r));
    }
    placed
}

/// Fills in a polyline so that `place` notices every crossing.
fn dense(path: &[(f64, f64)], step: f64) -> Vec<(f64, f64)> {
    let mut out = Vec::new();
    for w in path.windows(2) {
        let (dx, dy) = (w[1].0 - w[0].0, w[1].1 - w[0].1);
        let n = (dx.hypot(dy) / step).ceil().max(1.0) as usize;
        out.extend((0..=n).map(|i| {
            let t = i as f64 / n as f64;
            (w[0].0 + dx * t, w[0].1 + dy * t)
        }));
    }
    out
}

// ---------------------------------------------------------------------------
// Braille

/// Terminal canvas: 2×4 Braille dots per character, with text on top.
pub(crate) struct Canvas {
    cols: usize,
    rows: usize,
    dots: Vec<(u8, Color)>,
    text: Vec<Option<(char, Color)>>,
}

impl Canvas {
    pub fn new(cols: usize, rows: usize) -> Self {
        let (cols, rows) = (cols.max(1), rows.max(1));
        Self {
            cols,
            rows,
            dots: vec![(0, Color::TRANSPARENT); cols * rows],
            text: vec![None; cols * rows],
        }
    }

    /// Strokes between unit-square coordinates.
    pub fn stroke(&mut self, a: (f64, f64), b: (f64, f64), color: Color) {
        const BITS: [[u8; 2]; 4] = [[0x01, 0x08], [0x02, 0x10], [0x04, 0x20], [0x40, 0x80]];
        let (w, h) = ((self.cols * 2 - 1) as f64, (self.rows * 4 - 1) as f64);
        let n = ((b.0 - a.0).abs() * w).max((b.1 - a.1).abs() * h).ceil() as usize;
        for i in 0..=n {
            let t = i as f64 / n.max(1) as f64;
            let x = ((a.0 + (b.0 - a.0) * t).clamp(0.0, 1.0) * w).round() as usize;
            let y = ((a.1 + (b.1 - a.1) * t).clamp(0.0, 1.0) * h).round() as usize;
            let dot = &mut self.dots[y / 4 * self.cols + x / 2];
            *dot = (dot.0 | BITS[y % 4][x % 2], color);
        }
    }

    pub fn write(&mut self, col: usize, row: usize, text: &str, color: Color) {
        for (i, ch) in text.chars().enumerate() {
            if col + i < self.cols && row < self.rows {
                self.text[row * self.cols + col + i] = Some((ch, color));
            }
        }
    }

    /// The character cell containing a unit-square coordinate.
    pub fn cell(&self, (x, y): (f64, f64)) -> (usize, usize) {
        let at = |v: f64, n: usize| (v.clamp(0.0, 1.0) * (n - 1) as f64).round() as usize;
        (at(x, self.cols * 2) / 2, at(y, self.rows * 4) / 4)
    }

    pub fn lines(&self) -> Vec<Line> {
        self.dots
            .chunks(self.cols)
            .zip(self.text.chunks(self.cols))
            .map(|(dots, text)| {
                let mut line: Line = Vec::new();
                for (&(bits, color), over) in dots.iter().zip(text) {
                    let (ch, color) = over.unwrap_or_else(|| match bits {
                        0 => (' ', color),
                        b => (char::from_u32(0x2800 + u32::from(b)).unwrap_or(' '), color),
                    });
                    match line.last_mut() {
                        Some((s, c)) if *c == color || ch == ' ' => s.push(ch),
                        _ => line.push((ch.to_string(), color)),
                    }
                }
                line
            })
            .collect()
    }
}

/// Pareto scatter as exactly `height` text lines.
pub(crate) fn braille(
    cells: &[Cell],
    o: &Options,
    ink: Ink,
    width: usize,
    height: usize,
) -> Vec<Line> {
    const GUTTER: usize = 6;
    let height = height.max(4);
    let Some(s) = Scatter::configured(cells, o) else {
        let mut out = vec![Vec::new(); height];
        out[height / 2] = vec![(empty_reason(cells, o), ink.muted)];
        return out;
    };
    let mut canvas = Canvas::new(width.saturating_sub(GUTTER).max(12), height - 1);
    let path = s.path();
    let mut faint = ink.muted;
    faint.r = faint.r.midpoint(ink.bg.r);
    faint.g = faint.g.midpoint(ink.bg.g);
    faint.b = faint.b.midpoint(ink.bg.b);
    for [a, b] in s.intervals() {
        canvas.stroke(a, b, faint);
    }
    for w in path.windows(2) {
        canvas.stroke(w[0], w[1], ink.accent);
    }
    let marks: Vec<(usize, usize)> = s
        .points
        .iter()
        .map(|p| canvas.cell(s.unit(p.cost, p.acc)))
        .collect();
    let limit = (canvas.cols / 2).max(8);
    let names: Vec<String> = s
        .points
        .iter()
        .map(|p| clip_text(&p.label, limit))
        .collect();
    let boxes = place(
        &marks
            .iter()
            .map(|&(x, y)| (x as f64 + 0.5, y as f64 + 0.5))
            .collect::<Vec<_>>(),
        &names
            .iter()
            .map(|n| n.chars().count() as f64)
            .collect::<Vec<_>>(),
        1.0,
        1.5,
        2,
        Rect {
            x: 0.0,
            y: 0.0,
            w: canvas.cols as f64,
            h: canvas.rows as f64,
        },
        &dense(&path, 0.5 / canvas.cols as f64)
            .into_iter()
            .map(|p| canvas.cell(p))
            .map(|(x, y)| (x as f64 + 0.5, y as f64 + 0.5))
            .collect::<Vec<_>>(),
    );
    // Give each point a cell of clearance from the Braille frontier.
    for &(x, y) in &marks {
        canvas.write(x.saturating_sub(1), y, "   ", ink.muted);
    }
    // Reverse order leaves frontier marks on top of coincident ones.
    for (((point, &(x, y)), name), rect) in s.points.iter().zip(&marks).zip(&names).zip(boxes).rev()
    {
        let (mark, color, text) = match point.rank {
            Rank::Hull => ("●", ink.accent, ink.ink),
            Rank::Pareto => ("○", ink.ink, ink.ink),
            Rank::Dominated => ("•", ink.muted, ink.muted),
            Rank::Partial => ("◌", ink.muted, ink.muted),
        };
        canvas.write(x, y, mark, color);
        if let Some(r) = rect {
            canvas.write(r.x as usize, r.y as usize, name, text);
        }
    }

    let mut gutter = vec![String::new(); canvas.rows];
    for (y, label) in s.y_ticks((canvas.rows as f64 / 3.0).clamp(2.0, 5.0)) {
        gutter[canvas.cell((0.0, y)).1] = label;
    }
    let mut out: Vec<Line> = canvas
        .lines()
        .into_iter()
        .zip(gutter)
        .map(|(plot, tick)| {
            let mut line = vec![(format!("{tick:>4}  "), ink.muted)];
            line.extend(plot);
            line
        })
        .collect();

    let title = &s.title();
    let mut axis = vec![' '; canvas.cols];
    let mut put = |at: usize, text: &str| {
        let end = at + text.chars().count();
        // Keep a blank on both sides so ticks never run together.
        let clear = end <= axis.len()
            && axis[at.saturating_sub(1)..(end + 1).min(axis.len())]
                .iter()
                .all(|c| *c == ' ');
        if clear {
            for (slot, ch) in axis[at..end].iter_mut().zip(text.chars()) {
                *slot = ch;
            }
        }
    };
    put(canvas.cols.saturating_sub(title.chars().count()), title);
    for (x, label) in s.x_ticks() {
        let col = canvas.cell((x, 0.0)).0;
        put(col.saturating_sub(label.chars().count() / 2), &label);
    }
    out.push(vec![(
        format!("{}{}", " ".repeat(GUTTER), axis.iter().collect::<String>()),
        ink.muted,
    )]);
    out
}

pub(crate) fn clip_text(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    if max > 0 {
        out.push('…');
    }
    out
}

fn empty_reason(cells: &[Cell], o: &Options) -> String {
    if !cells.is_empty() {
        format!("no {} data", o.x.label())
    } else {
        "no scored trials yet".into()
    }
}

// ---------------------------------------------------------------------------
// PNG

const FONT_DATA: &[u8] = include_bytes!("../assets/CommitMono-500.ttf");

struct Face {
    font: FontRef<'static>,
    cmap: Cmap<'static>,
    /// Ems per font unit.
    unit: f64,
    /// Advance of every glyph, in ems.
    advance: f64,
}

static FACE: LazyLock<Option<Face>> = LazyLock::new(|| {
    let font = FontRef::from_data(FONT_DATA).ok()?;
    let cmap = font.cmap().ok()?;
    let advance = font.advance_width(cmap.map('0')?, None, &[])?;
    let unit = 1.0 / f64::from(font.head().ok()?.units_per_em);
    Some(Face {
        font,
        cmap,
        unit,
        advance: f64::from(advance) * unit,
    })
});

/// Flattened glyph contours, y up, in pixels.
#[derive(Default)]
struct Outline {
    edges: Vec<((f64, f64), (f64, f64))>,
    start: (f64, f64),
    pen: (f64, f64),
}

impl Outline {
    fn edge(&mut self, to: (f64, f64)) {
        self.edges.push((self.pen, to));
        self.pen = to;
    }
}

impl OutlineSink for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        self.start = (x.into(), y.into());
        self.pen = self.start;
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.edge((x.into(), y.into()));
    }

    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        // Degree elevation, so one flattener serves both kinds of curve.
        let (px, py) = (self.pen.0 as f32, self.pen.1 as f32);
        let near = |from: f32, c: f32| from + (c - from) * 2.0 / 3.0;
        self.curve_to(near(px, cx), near(py, cy), near(x, cx), near(y, cy), x, y);
    }

    fn curve_to(&mut self, ax: f32, ay: f32, bx: f32, by: f32, x: f32, y: f32) {
        const STEPS: u32 = 8;
        let from = self.pen;
        for i in 1..=STEPS {
            let t = f64::from(i) / f64::from(STEPS);
            let u = 1.0 - t;
            let at = |p: f64, a: f32, b: f32, q: f32| {
                u * u * u * p
                    + 3.0 * u * u * t * f64::from(a)
                    + 3.0 * u * t * t * f64::from(b)
                    + t * t * t * f64::from(q)
            };
            self.edge((at(from.0, ax, bx, x), at(from.1, ay, by, y)));
        }
    }

    fn close(&mut self) {
        self.edge(self.start);
    }
}

struct Raster {
    w: usize,
    h: usize,
    rgba: Vec<u8>,
}

impl Raster {
    fn new(w: usize, h: usize, bg: Color) -> Self {
        Self {
            w,
            h,
            rgba: [bg.r, bg.g, bg.b, 255].repeat(w * h),
        }
    }

    fn blend(&mut self, x: isize, y: isize, c: Color, alpha: f64) {
        if x < 0 || y < 0 || x as usize >= self.w || y as usize >= self.h {
            return;
        }
        let at = (y as usize * self.w + x as usize) * 4;
        let alpha = alpha.clamp(0.0, 1.0);
        for (dst, src) in self.rgba[at..at + 3].iter_mut().zip([c.r, c.g, c.b]) {
            *dst = (f64::from(src) * alpha + f64::from(*dst) * (1.0 - alpha)).round() as u8;
        }
    }

    /// Antialiased round-capped polyline. Coverage is merged before blending,
    /// so joints do not darken.
    fn stroke(&mut self, path: &[(f64, f64)], width: f64, c: Color, alpha: f64) {
        let reach = width / 2.0 + 1.0;
        let mut cover: BTreeMap<(isize, isize), f64> = BTreeMap::new();
        for w in path.windows(2) {
            let ((ax, ay), (bx, by)) = (w[0], w[1]);
            let (dx, dy) = (bx - ax, by - ay);
            let len2 = (dx * dx + dy * dy).max(1e-9);
            let y0 = ((ay.min(by) - reach).floor() as isize).max(0);
            let y1 = ((ay.max(by) + reach).ceil() as isize).min(self.h as isize - 1);
            for y in y0..=y1 {
                // Only visit the part of the row near the segment.
                let (mut lo, mut hi) = (ax.min(bx), ax.max(bx));
                if dy.abs() > 1e-9 {
                    let at = |yy: f64| ax + dx * ((yy - ay) / dy).clamp(0.0, 1.0);
                    let (p, q) = (at(y as f64 - reach), at(y as f64 + reach));
                    (lo, hi) = (p.min(q), p.max(q));
                }
                for x in (lo - reach).floor() as isize..=(hi + reach).ceil() as isize {
                    let (px, py) = (x as f64 - ax, y as f64 - ay);
                    let t = ((px * dx + py * dy) / len2).clamp(0.0, 1.0);
                    let near = (px - dx * t).hypot(py - dy * t);
                    let a = (width / 2.0 + 0.5 - near).clamp(0.0, 1.0);
                    if a > 0.0 {
                        let slot = cover.entry((x, y)).or_default();
                        *slot = slot.max(a);
                    }
                }
            }
        }
        for ((x, y), a) in cover {
            self.blend(x, y, c, a * alpha);
        }
    }

    fn disc(&mut self, (cx, cy): (f64, f64), radius: f64, c: Color) {
        let r = radius.ceil() as isize + 1;
        for dy in -r..=r {
            for dx in -r..=r {
                let (x, y) = (cx.round() as isize + dx, cy.round() as isize + dy);
                let near = (x as f64 - cx).hypot(y as f64 - cy);
                self.blend(x, y, c, radius + 0.5 - near);
            }
        }
    }

    /// Fills an outline by the nonzero rule, its origin at `(x, baseline)`.
    /// Coverage is exact across and sampled down each pixel.
    fn fill(&mut self, x: f64, baseline: f64, glyph: &Outline, c: Color) {
        const SUB: usize = 8;
        let ends = || glyph.edges.iter().flat_map(|(a, b)| [*a, *b]);
        let bound = |f: fn(f64, f64) -> f64, init: f64, v: fn((f64, f64)) -> f64| {
            ends().map(v).fold(init, f)
        };
        let left = (x + bound(f64::min, f64::INFINITY, |p| p.0)).floor();
        let right = (x + bound(f64::max, f64::NEG_INFINITY, |p| p.0)).ceil();
        let top = (baseline - bound(f64::max, f64::NEG_INFINITY, |p| p.1)).floor();
        let bottom = (baseline - bound(f64::min, f64::INFINITY, |p| p.1)).ceil();
        if !(left < right && top < bottom) {
            return;
        }
        for y in top as isize..bottom as isize {
            let mut row = vec![0.0; (right - left) as usize];
            for sub in 0..SUB {
                let at = baseline - (y as f64 + (sub as f64 + 0.5) / SUB as f64);
                let mut cuts: Vec<(f64, i32)> = glyph
                    .edges
                    .iter()
                    .filter(|(a, b)| (a.1 <= at) != (b.1 <= at))
                    .map(|(a, b)| {
                        let t = (at - a.1) / (b.1 - a.1);
                        let cross = x + a.0 + (b.0 - a.0) * t - left;
                        (cross, if b.1 > a.1 { 1 } else { -1 })
                    })
                    .collect();
                cuts.sort_by(|a, b| a.0.total_cmp(&b.0));
                let mut winding = 0;
                for pair in cuts.windows(2) {
                    winding += pair[0].1;
                    if winding == 0 {
                        continue;
                    }
                    let (from, to) = (pair[0].0, pair[1].0);
                    for (i, cover) in row
                        .iter_mut()
                        .enumerate()
                        .take(to.ceil() as usize)
                        .skip(from as usize)
                    {
                        let inside = to.min(i as f64 + 1.0) - from.max(i as f64);
                        *cover += inside.max(0.0) / SUB as f64;
                    }
                }
            }
            for (i, cover) in row.into_iter().enumerate().filter(|(_, a)| *a > 0.0) {
                self.blend(left as isize + i as isize, y, c, cover);
            }
        }
    }

    /// Draws text whose line box starts at `(x, y)`.
    fn text(&mut self, x: f64, y: f64, size: f64, text: &str, c: Color) {
        let Some(face) = FACE.as_ref() else { return };
        let baseline = (y + size * 0.95).round();
        let scale = (size * face.unit) as f32;
        let mut scratch = GlyphScratch::default();
        for (i, ch) in text.chars().enumerate() {
            // Characters the font lacks draw as its .notdef box.
            let gid = face.cmap.map(ch).unwrap_or_default();
            let mut glyph = Outline::default();
            let drawn = face
                .font
                .outline_glyph_scaled(gid, &[], scale, &mut scratch, &mut glyph);
            if drawn.is_ok() {
                let pen = x + i as f64 * face.advance * size;
                self.fill(pen, baseline, &glyph, c);
            }
        }
    }

    fn png(&self) -> Vec<u8> {
        let mut raw = Vec::with_capacity(self.rgba.len() + self.h);
        for row in self.rgba.chunks(self.w * 4) {
            raw.push(0);
            raw.extend_from_slice(row);
        }
        let mut z = ZlibEncoder::new(Vec::new(), Compression::fast());
        // Writing to a Vec cannot fail.
        let _ = z.write_all(&raw);
        let data = z.finish().unwrap_or_default();

        let mut header = Vec::with_capacity(13);
        header.extend_from_slice(&(self.w as u32).to_be_bytes());
        header.extend_from_slice(&(self.h as u32).to_be_bytes());
        header.extend_from_slice(&[8, 6, 0, 0, 0]);
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        for (kind, body) in [(b"IHDR", &header), (b"IDAT", &data), (b"IEND", &Vec::new())] {
            out.extend_from_slice(&(body.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(body);
            let mut crc = Crc::new();
            crc.update(kind);
            crc.update(body);
            out.extend_from_slice(&crc.sum().to_be_bytes());
        }
        out
    }
}

fn text_width(size: f64, text: &str) -> f64 {
    let advance = FACE.as_ref().map_or(0.6, |f| f.advance);
    advance * size * text.chars().count() as f64
}

/// Pareto scatter as an RGBA PNG of exactly `width` × `height` (at least 160 × 96).
fn raster(cells: &[Cell], o: &Options, ink: Ink, width: usize, height: usize) -> Vec<u8> {
    let (w, h) = (width.max(160), height.max(96));
    let mut img = Raster::new(w, h, ink.bg);
    let (wf, hf) = (w as f64, h as f64);
    let size = (hf / 18.0).min(wf / 44.0).clamp(11.0, 30.0).round();
    let Some(s) = Scatter::configured(cells, o) else {
        let text = &empty_reason(cells, o);
        let x = ((wf - text_width(size, text)) / 2.0).max(size);
        img.text(x, (hf - size) / 2.0, size, text, ink.muted);
        return img.png();
    };
    let line = size * 1.25;
    let left = text_width(size, "100%") + size * 1.3;
    let plot = Rect {
        x: left,
        y: line * 1.4,
        w: wf - left - size,
        h: hf - line * 3.0,
    };
    let at = |(x, y): (f64, f64)| (plot.x + x * plot.w, plot.y + y * plot.h);
    let hair = (size / 16.0).max(1.0);

    img.text(size * 0.5, 0.0, size, &o.y.label(cells), ink.muted);
    for (y, label) in s.y_ticks((plot.h / size / 3.0).clamp(2.0, 5.0)) {
        let y = at((0.0, y)).1;
        let x = plot.x - size * 0.6 - text_width(size, &label);
        img.text(x, y - line / 2.0, size, &label, ink.muted);
    }
    let title = &s.title();
    let base = plot.y + plot.h;
    let title_x = wf - size - text_width(size, title);
    img.text(title_x, base + size * 0.35, size, title, ink.muted);
    let mut free = 0.0;
    for (x, label) in s.x_ticks() {
        let x = at((x, 0.0)).0;
        let tw = text_width(size, &label);
        let start = x - tw / 2.0;
        if start >= free && start + tw + size < title_x {
            img.text(start, base + size * 0.35, size, &label, ink.muted);
            free = start + tw + size;
        }
    }

    let path: Vec<(f64, f64)> = s.path().into_iter().map(at).collect();
    for pair in s.intervals() {
        img.stroke(&pair.map(at), hair, ink.muted, 0.42);
    }
    img.stroke(&path, (size / 7.0).max(1.5), ink.accent, 0.9);

    let marks: Vec<(f64, f64)> = s.points.iter().map(|p| at(s.unit(p.cost, p.acc))).collect();
    let limit = ((plot.w / 2.0 / text_width(size, "0")) as usize).max(8);
    let names: Vec<String> = s
        .points
        .iter()
        .map(|p| clip_text(&p.label, limit))
        .collect();
    let boxes = place(
        &marks,
        &names
            .iter()
            .map(|n| text_width(size, n))
            .collect::<Vec<_>>(),
        line,
        size * 0.75,
        5,
        Rect {
            x: plot.x,
            y: 0.0,
            w: plot.w + size * 0.8,
            h: base,
        },
        &dense(&path, size / 2.0),
    );
    let radius = size * 0.34;
    for ((point, &(x, y)), rect) in s.points.iter().zip(&marks).zip(&boxes).rev() {
        // A label pushed away from its point needs a leader.
        if let Some(r) = rect.filter(|r| (r.y + r.h / 2.0 - y).abs() > line * 1.5) {
            let end = (
                x.clamp(r.x, r.x + r.w),
                if r.y > y { r.y } else { r.y + r.h },
            );
            img.stroke(&[(x, y), end], hair, ink.muted, 0.6);
        }
        // A ground-coloured ring separates marks from the frontier line.
        img.disc((x, y), radius * 1.45, ink.bg);
        match point.rank {
            Rank::Hull => img.disc((x, y), radius, ink.accent),
            Rank::Pareto => {
                img.disc((x, y), radius, ink.ink);
                img.disc((x, y), radius * 0.55, ink.bg);
            }
            Rank::Dominated => img.disc((x, y), radius * 0.75, ink.muted),
            Rank::Partial => {
                img.disc((x, y), radius, ink.muted);
                img.disc((x, y), radius * 0.7, ink.bg);
            }
        }
    }
    for ((point, name), rect) in s.points.iter().zip(&names).zip(&boxes) {
        if let Some(r) = rect {
            let color = if matches!(point.rank, Rank::Dominated | Rank::Partial) {
                ink.muted
            } else {
                ink.ink
            };
            img.text(r.x, r.y, size, name, color);
        }
    }
    img.png()
}

/// Pareto chart of the selected run for a Kitty `ImageView`.
pub(crate) fn png(s: &State, width: usize, height: usize) -> Vec<u8> {
    let cells = comparison(s);
    raster(&cells, &s.plot, Ink::of(s), width, height)
}

/// Device pixels behind an image slot, so the PNG maps 1:1 with no resampling.
pub(crate) fn pixel_size(app: &App, img: &ImageView) -> (usize, usize) {
    let (cols, rows) = app.size();
    let (cols, rows) = (f64::from(cols.max(1)), f64::from(rows.max(1)));
    let (cell_w, cell_h) = app.session().resolution().map_or((16.0, 32.0), |(w, h)| {
        (f64::from(w) / cols, f64::from(h) / rows)
    });
    let r = img.rect();
    let px = |cells: f64, unit: f64| (cells * unit).round() as usize;
    // Before the first layout the slot is empty; the resize render replaces this.
    if r.width < 1.0 || r.height < 1.0 {
        return (960, 420);
    }
    (
        px(f64::from(r.width), cell_w).clamp(160, 3840),
        px(f64::from(r.height), cell_h).clamp(96, 2160),
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn cells(trials: &[TrialRecord]) -> Vec<Cell> {
        group(trials.iter())
    }
    impl Scatter {
        fn new(trials: &[TrialRecord]) -> Option<Self> {
            Self::configured(&cells(trials), &Options::default())
        }
    }
    fn pareto_braille(t: &[TrialRecord], ink: Ink, w: usize, h: usize) -> Vec<Line> {
        braille(&cells(t), &Options::default(), ink, w, h)
    }

    pub(crate) const INK: Ink = Ink {
        bg: Color::hex(0x101315),
        ink: Color::hex(0xE6ECEF),
        muted: Color::hex(0x8C9AA3),
        accent: Color::hex(0x2DD4BF),
        pass: Color::hex(0x34D399),
        warn: Color::hex(0xFBBF24),
    };

    pub(crate) fn trial(model: &str, task: &str, passed: bool, cost: f64) -> TrialRecord {
        TrialRecord {
            model: model.into(),
            harness: "opencode".into(),
            task_id: task.into(),
            status: if passed {
                TrialStatus::Passed
            } else {
                TrialStatus::Failed
            },
            agent_ms: 1000 + (cost * 1e5) as u64,
            cost_usd: cost,
            cost_source: "reported".into(),
            ..Default::default()
        }
    }

    /// `passes` of ten attempts, five on each of two tasks.
    pub(crate) fn model(name: &str, passes: usize, cost: f64) -> Vec<TrialRecord> {
        (0..10)
            .map(|i| {
                let task = if i % 2 == 0 { "sys/a" } else { "web/b" };
                trial(name, task, i < passes, cost)
            })
            .collect()
    }

    pub(crate) fn field() -> Vec<TrialRecord> {
        [
            model("x/haiku", 4, 0.01),
            model("x/mini", 5, 0.05),
            model("x/sonnet", 8, 0.1),
            model("x/opus", 9, 0.3),
            model("x/waste", 6, 0.25),
        ]
        .concat()
    }

    fn text(lines: &[Line]) -> String {
        lines
            .iter()
            .map(|l| l.iter().map(|s| s.0.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn hull_is_convex_and_ranks_points() {
        let hull = convex_frontier(&[(0.0, 0.2), (1.0, 0.3), (2.0, 0.8), (4.0, 0.9)]);
        assert_eq!(hull, [(0.0, 0.2), (2.0, 0.8), (4.0, 0.9)]);
        // Collinear and duplicate points add no vertices.
        let line = [(0.0, 0.0), (1.0, 0.5), (1.0, 0.5), (2.0, 1.0)];
        assert_eq!(convex_frontier(&line), [(0.0, 0.0), (2.0, 1.0)]);

        let s = Scatter::new(&field()).unwrap();
        let rank = |n: &str| s.points.iter().find(|p| p.label == n).unwrap().rank;
        assert_eq!(rank("haiku"), Rank::Hull);
        assert_eq!(rank("sonnet"), Rank::Hull);
        assert_eq!(rank("opus"), Rank::Hull);
        assert_eq!(rank("mini"), Rank::Pareto);
        assert_eq!(rank("waste"), Rank::Dominated);
        assert!(s.log_x);
        for p in s.path() {
            assert!((0.0..=1.0).contains(&p.0) && (0.0..=1.0).contains(&p.1));
        }
    }

    #[test]
    fn partial_sweep_cannot_displace_the_completed_frontier() {
        use tb_core::{RunStatus, RunSummary};
        let mut state = State::default();
        for (id, status, mut trials) in [
            ("partial", RunStatus::Cancelled, model("fast", 10, 0.01)),
            ("finished", RunStatus::Completed, model("steady", 6, 0.2)),
            (
                "smoke",
                RunStatus::Completed,
                vec![trial("smoke", "sys/a", true, 0.001)],
            ),
        ] {
            if status == RunStatus::Cancelled {
                for trial in trials.iter_mut().filter(|t| t.task_id == "web/b") {
                    trial.status = TrialStatus::Cancelled;
                }
            }
            state.data.runs.push(RunSummary {
                run_id: id.into(),
                status,
                total: trials.len() as u64,
                ..Default::default()
            });
            state.data.trials.insert(id.into(), trials);
        }
        let cells = comparison(&state);
        assert_eq!(cells.len(), 2);
        assert!(cells[0].label.contains("1/2"));
        let plot = Scatter::configured(&cells, &state.plot).unwrap();
        assert_eq!(plot.hull.len(), 1);
        assert!((plot.hull[0].1 - 0.6).abs() < 1e-9);
        assert_eq!(plot.points[1].rank, Rank::Partial);
        assert!(plot.points[0].label.contains("steady"));
    }

    #[test]
    fn incomplete_tasks_do_not_lower_k_or_enter_the_pass_power_mean() {
        let mut trials = model("m", 10, 0.1);
        trials[1].status = TrialStatus::Failed;
        trials[3].status = TrialStatus::Cancelled;
        let group = cells(&trials);
        assert_eq!(Score::All.depth(&group), 5);
        assert_eq!(Score::All.value(&group[0], 5), Some(1.0));
        assert!(group[0].provisional);
    }

    #[test]
    fn axes_use_observed_totals_and_common_attempt_depth() {
        let mut trials = model("a", 6, 0.5);
        for t in &mut trials {
            t.tokens_in = 123;
            t.tokens_out = 17;
        }
        let group = cells(&trials);
        let c = &group[0];
        assert_eq!(Axis::Cost.value(c), Some(0.5));
        assert_eq!(Axis::Total.value(c), Some(5.));
        assert_eq!(Axis::Wall.value(c), Some(51.));
        assert_eq!(Axis::Tokens.value(c), Some(140.));
        assert_eq!(Score::Any.depth(&group), 5);
        assert_eq!(Score::Any.value(c, 5), Some(1.));
        assert_eq!(Score::All.value(c, 5), Some(0.));
        trials.push(trial("b", "sys/a", true, 0.));
        let group = cells(&trials);
        assert_eq!(Score::All.depth(&group), 5);
        assert_eq!(Score::All.value(&group[0], 5), None);
        let mut opts = Options::default();
        let plot = Scatter::configured(&group, &opts).unwrap();
        assert!(!plot.log_x);
        assert!(plot.intervals().count() > 0);
        opts.ci = false;
        assert_eq!(
            Scatter::configured(&group, &opts)
                .unwrap()
                .intervals()
                .count(),
            0
        );
    }

    #[test]
    fn cells_skip_unscored_and_unknown_costs() {
        let mut trials = model("a", 5, 0.0);
        for t in &mut trials {
            t.cost_source.clear();
        }
        trials.push(TrialRecord {
            status: TrialStatus::Cancelled,
            ..trial("a", "sys/a", false, 9.0)
        });
        trials.push(TrialRecord {
            status: TrialStatus::RunningAgent,
            ..trial("b", "sys/a", false, 9.0)
        });
        let got = cells(&trials);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].total, Tally { n: 10, c: 5 });
        assert_eq!(got[0].cost, None);
        assert!(Scatter::new(&trials).is_none());
        // A reported $0 is a real price.
        assert_eq!(cells(&model("free", 5, 0.0))[0].cost, Some(0.0));
    }

    #[test]
    fn oracle_never_sets_the_frontier() {
        let mut trials = field();
        let mut oracle = model("", 10, 0.0);
        for t in &mut oracle {
            t.harness = "oracle".into();
        }
        trials.extend(oracle.clone());
        let s = Scatter::new(&trials).unwrap();
        assert!(s.points.iter().all(|p| p.label != "oracle"));
        assert_eq!(Scatter::new(&oracle).unwrap().points[0].label, "oracle");
    }

    #[test]
    fn labels_grow_only_when_ambiguous() {
        let k = [("x/a", "pi", "", ""), ("x/b", "pi", "", "")];
        assert_eq!(labels(&k), ["a", "b"]);
        let k = [("x/a", "pi", "", ""), ("y/a", "pi", "", "")];
        assert_eq!(labels(&k), ["x/a", "y/a"]);
        let k = [("x/a", "codex", "", ""), ("x/a", "pi", "", "")];
        assert_eq!(labels(&k), ["a · codex", "a · pi"]);
        let k = [("x/a", "pi", "m", "1"), ("x/a", "pi", "m", "2")];
        assert_eq!(labels(&k), ["a · pi · m · 1", "a · pi · m · 2"]);
    }

    #[test]
    fn reliability_curves_fan_out_from_pass_at_1() {
        let curves = cells(&model("m", 6, 0.1))[0].curves();
        assert_eq!(curves.len(), 5);
        assert!((curves[0].0 - 0.6).abs() < 1e-9 && (curves[0].1 - 0.6).abs() < 1e-9);
        assert!(
            curves
                .windows(2)
                .all(|w| w[1].0 >= w[0].0 && w[1].1 <= w[0].1)
        );
        // An uneven task caps k rather than silently leaving the average.
        let mut uneven = model("m", 6, 0.1);
        uneven.push(trial("m", "sys/c", true, 0.1));
        assert_eq!(cells(&uneven)[0].curves().len(), 1);
    }

    #[test]
    fn labels_do_not_collide() {
        let points: Vec<_> = (0..12)
            .map(|i| {
                (
                    200.0 + f64::from(i % 4) * 9.0,
                    100.0 + f64::from(i / 4) * 7.0,
                )
            })
            .collect();
        let bounds = Rect {
            x: 0.0,
            y: 0.0,
            w: 500.0,
            h: 300.0,
        };
        let boxes = place(&points, &[80.0; 12], 14.0, 8.0, 8, bounds, &[]);
        let got: Vec<_> = boxes.into_iter().flatten().collect();
        assert!(got.len() >= 8, "{}", got.len());
        for (i, a) in got.iter().enumerate() {
            assert!(got[i + 1..].iter().all(|b| !a.hits(b)));
            assert!(points.iter().all(|p| !a.holds(*p, 0.0)));
        }
    }

    #[test]
    fn labels_stay_nearest_their_own_point() {
        let points = [(100.0, 80.0), (165.0, 95.0), (420.0, 80.0)];
        let bounds = Rect {
            x: 0.0,
            y: 0.0,
            w: 500.0,
            h: 300.0,
        };
        let boxes = place(&points, &[230.0, 90.0, 240.0], 24.0, 12.0, 5, bounds, &[]);
        for (i, r) in boxes.iter().enumerate() {
            let r = r.unwrap();
            let own = r.distance(points[i]);
            assert!(points.iter().all(|p| r.distance(*p) >= own), "label {i}");
        }
    }

    #[test]
    fn braille_labels_points_directly() {
        for (w, h) in [(100, 16), (48, 10), (10, 2)] {
            let lines = pareto_braille(&field(), INK, w, h);
            assert_eq!(lines.len(), h.max(4));
            assert!(
                lines
                    .iter()
                    .all(|l| { l.iter().map(|s| s.0.chars().count()).sum::<usize>() <= w.max(18) })
            );
        }
        let plot = text(&pareto_braille(&field(), INK, 100, 16));
        for name in ["haiku", "mini", "sonnet", "opus", "waste", "$/attempt, log"] {
            assert!(plot.contains(name), "{name}\n{plot}");
        }
        assert!(plot.chars().any(|c| ('\u{2801}'..='\u{28ff}').contains(&c)));
        assert!(text(&pareto_braille(&[], INK, 80, 10)).contains("no scored trials"));
    }

    #[test]
    fn png_is_well_formed() {
        assert!(FACE.is_some());
        for (trials, w, h) in [(field(), 1200, 520), (vec![], 640, 200), (field(), 1, 1)] {
            let png = raster(&cells(&trials), &Options::default(), INK, w, h);
            assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
            let word = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
            let (w, h) = (w.max(160), h.max(96));
            assert_eq!((word(16), word(20)), (w, h));
            let mut raw = Vec::new();
            let mut z = flate2::write::ZlibDecoder::new(&mut raw);
            z.write_all(&png[41..41 + word(33)]).unwrap();
            z.finish().unwrap();
            assert_eq!(raw.len(), h * (w * 4 + 1));
            assert_eq!(&png[png.len() - 4..], [0xae, 0x42, 0x60, 0x82]);
        }
    }

    #[test]
    fn quantiles_bins_and_units() {
        assert_eq!(quantile(&[], 0.5), None);
        assert_eq!(quantile(&[1.0, 2.0, 4.0], 0.75), Some(3.0));
        assert_eq!(log_bins(&[1.0, 10.0, 100.0], (1.0, 100.0), 2), [1, 2]);
        let one = [3.0];
        assert_eq!(log_bins(&one, log_range(&one).unwrap(), 3), [0, 1, 0]);
        assert_eq!(duration(0.34), "340ms");
        assert_eq!(duration(59.96), "1m00s");
        assert_eq!(duration(3725.0), "1h02m");
        assert_eq!(money(0.0142), "$0.014");
        assert_eq!(tick_money(0.05), "$0.05");
        assert_eq!(tick_money(10.0), "$10");
    }
}
