//! Pareto: what accuracy costs. A frontier plot on the left, and on the right every run in
//! scope as a ranked roster over a plain-language reading of the selected one. Teal is the
//! selection and the frontier's own, cinnabar a failed attempt, and everything else is ink.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use rune::{Color, El, LineCap, ScrollSpec, Shape, Tx, canvas, col, el, icon, row, text};
use rune_ui::{Button, ButtonSize, EmptyState, Paint, Segmented, Toast, icons};
use tb_core::{ParetoPoint, RunStatus, TrialStatus, pareto_frontier, wilson_ci_95};

use super::Hint;
use crate::app::{App, Press, View};
use crate::data::{Dataset, Run, RunStats, Trial};
use crate::theme::verdict;
use crate::ui;

/// Advance of one CommitMono cell, in ems.
const CELL: f32 = 0.6;
const FIG: f32 = 11.0;
const NOTE: f32 = 11.5;
const LINE: f32 = 15.0;
/// The suite strip under the header.
const STRIP_H: f32 = 36.0;
/// Under this pane width the roster and the inspector go below the plot.
const STACK_AT: f32 = 1000.0;
const ROSTER_ROW: f32 = 30.0;
const ROSTER_HEAD: f32 = 34.0;
const SUITE_ROW: f32 = 24.0;
/// Inset of the right column's content.
const SIDE_PAD: f32 = 20.0;
/// An axis tick this close to the crosshair's own figure gives way to it.
const TICK_CLEAR: f32 = 18.0;
const MORE_W: f32 = 284.0;

const X: [&str; 3] = ["Cost/task", "Wall time", "Tokens"];
const Y: [&str; 3] = ["Pass@1", "Pass@k", "Pass^k"];
const SCALE: [&str; 2] = ["Log", "Linear"];
/// The rare toggles behind `More`: key and label.
const MORE: [(&str, &str); 4] = [
    ("more-wilson", "Wilson 95% CI whiskers"),
    ("more-oracle", "Oracle reference line"),
    ("more-partial", "Include partial and running runs"),
    ("more-singles", "Include 1-task runs"),
];

pub struct State {
    /// The selected run's id; the best completed run in scope until one is chosen.
    pub highlight: Option<String>,
    pub x_axis: usize,
    pub log: bool,
    y_axis: usize,
    wilson: bool,
    oracle: bool,
    partial: bool,
    singles: bool,
    suite: Option<String>,
    /// Runs taken off the chart, by id. They stay in the roster.
    hidden: BTreeSet<String>,
    /// The run under the pointer, on the plot or in the roster.
    peek: Option<String>,
    /// The cursor in the `More` popover while it is open.
    more: Option<usize>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            highlight: None,
            x_axis: 0,
            log: true,
            y_axis: 0,
            wilson: true,
            oracle: true,
            partial: true,
            singles: false,
            suite: None,
            hidden: BTreeSet::new(),
            peek: None,
            more: None,
        }
    }
}

impl State {
    fn x(&self) -> usize {
        self.x_axis.min(X.len() - 1)
    }
    /// The axis as its title: what one point's horizontal place is.
    fn x_title(&self) -> &'static str {
        ["cost/task", "median wall time", "tokens/task"][self.x()]
    }
    /// The axis as a column head.
    fn x_head(&self) -> &'static str {
        ["cost/task", "wall", "tokens"][self.x()]
    }
    /// The axis as what one pays in.
    fn x_noun(&self) -> &'static str {
        ["cost", "wall time", "tokens"][self.x()]
    }
    fn y_head(&self) -> &'static str {
        ["pass@1", "pass@k", "pass^k"][self.y_axis.min(2)]
    }
    fn format_x(&self, v: f64) -> String {
        match self.x() {
            1 => ui::dur(v.round() as u64),
            2 => tokens(v),
            _ => ui::usd(v),
        }
    }
    fn option(&mut self, i: usize) -> &mut bool {
        match i {
            0 => &mut self.wilson,
            1 => &mut self.oracle,
            2 => &mut self.partial,
            _ => &mut self.singles,
        }
    }
    fn option_on(&self, i: usize) -> bool {
        [self.wilson, self.oracle, self.partial, self.singles][i.min(3)]
    }
}

/// `812`, `41.2k`, `1.25M`.
fn tokens(v: f64) -> String {
    if v < 1_000.0 {
        format!("{v:.0}")
    } else if v < 1_000_000.0 {
        format!("{:.1}k", v / 1_000.0)
    } else {
        format!("{:.2}M", v / 1_000_000.0)
    }
}

/// Every suite a run attempted, in catalogue order, with the tasks attempted in each.
fn suite_counts(d: &Dataset) -> Vec<(&str, usize)> {
    let mut per: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for t in d.runs.iter().flat_map(|r| &r.trials) {
        per.entry(d.suite_of(&t.rec.task_id))
            .or_default()
            .insert(&t.rec.task_id);
    }
    let mut names = d.suites();
    if per.contains_key("other") && !names.contains(&"other") {
        names.push("other");
    }
    names
        .into_iter()
        .filter_map(|n| per.get(n).map(|tasks| (n, tasks.len())))
        .collect()
}

/// One run as the figures need it.
struct Item<'a> {
    index: usize,
    run: Cow<'a, Run>,
    x: f64,
    y: f64,
    ci: Option<[f64; 2]>,
    stats: RunStats,
    label: String,
    total_tasks: usize,
    measured_tasks: u64,
}

impl Item<'_> {
    fn complete(&self) -> bool {
        self.run.status == RunStatus::Completed
            && self.stats.scored == self.stats.trials
            && self.measured_tasks == self.total_tasks as u64
    }
    /// `14/17`: tasks measured of tasks attempted.
    fn coverage(&self) -> String {
        format!("{}/{}", self.measured_tasks, self.total_tasks)
    }
    fn attempts(&self) -> String {
        let cancelled = self
            .run
            .trials
            .iter()
            .filter(|t| t.rec.status == TrialStatus::Cancelled)
            .count();
        let mut copy = format!("{}/{} passed", self.stats.passed, self.stats.scored);
        if cancelled > 0 {
            copy.push_str(&format!(" · {cancelled} cancelled"));
        }
        copy
    }
    /// Why a run that is not complete is not: `running`, `cancelled`, `partial`.
    fn state(&self, offline: bool) -> &'static str {
        match self.run.status {
            RunStatus::Running if offline => "was running",
            RunStatus::Completed => "partial",
            status => status.as_str(),
        }
    }
}

fn is_oracle(r: &Run) -> bool {
    r.harness == "oracle" || r.model == "oracle"
}

#[derive(Default)]
struct Counts {
    unscored: usize,
    ineligible: usize,
    singles: usize,
    partial: usize,
}

fn model_name(run: &Run) -> &str {
    let model = ui::short_model(&run.model);
    if model.is_empty() { &run.name } else { model }
}

/// The model's short name, and the run's `#id` only where two runs in sight share it.
fn run_label(run: &Run, shared: bool) -> String {
    let model = model_name(run);
    if !shared {
        return model.to_owned();
    }
    let id = ui::short_id(&run.id);
    let suffix = id.get(id.len().saturating_sub(4)..).unwrap_or(id);
    format!("{model} #{suffix}")
}

// Keep traces and log buffers out of the filtered projection. Run::stats and all
// three small multiples consume the same records, including partially graded runs.
fn project<'a>(d: &'a Dataset, r: &'a Run, suite: Option<&str>) -> Cow<'a, Run> {
    let Some(suite) = suite else {
        return Cow::Borrowed(r);
    };
    let trials = r
        .trials
        .iter()
        .filter(|t| d.suite_of(&t.rec.task_id) == suite)
        .map(|t| Trial {
            rec: tb_core::TrialRecord {
                task_id: t.rec.task_id.clone(),
                status: t.rec.status,
                cost_usd: t.rec.cost_usd,
                agent_ms: t.wall_ms(),
                tokens_in: t.rec.tokens_in,
                tokens_out: t.rec.tokens_out,
                ..Default::default()
            },
            ..Default::default()
        })
        .collect();
    Cow::Owned(Run {
        id: r.id.clone(),
        name: r.name.clone(),
        model: r.model.clone(),
        harness: r.harness.clone(),
        status: r.status,
        k: r.k,
        started_unix: r.started_unix,
        trials,
        ..Default::default()
    })
}

/// Everything the page draws from: the runs in scope, best first, and the oracle beside them.
struct Scope<'a> {
    roster: Vec<Item<'a>>,
    oracle: Vec<Item<'a>>,
    counts: Counts,
    /// Distinct tasks the roster's runs scored between them.
    tasks: usize,
}

impl Scope<'_> {
    /// A finished run that met only some of the tasks the others did: `4 tasks`. Its score is
    /// real, but it is not a score on the same bench.
    fn narrow(&self, i: &Item) -> Option<String> {
        (i.complete() && i.total_tasks < self.tasks).then(|| plural(i.total_tasks, "task"))
    }
}

fn tokens_per_task(run: &Run, stats: &RunStats) -> f64 {
    run.trials
        .iter()
        .map(|t| t.rec.tokens_in as f64 + t.rec.tokens_out as f64)
        .sum::<f64>()
        / stats.tasks.max(1) as f64
}

fn scope<'a>(d: &'a Dataset, st: &State) -> Scope<'a> {
    let mut counts = Counts::default();
    let all = d.runs.iter().enumerate().filter_map(|(index, r)| {
        let run = project(d, r, st.suite.as_deref());
        if st.suite.is_some() && run.trials.is_empty() {
            return None;
        }
        let stats = run.stats();
        if stats.scored == 0 {
            counts.unscored += usize::from(!is_oracle(r));
            return None;
        }
        let x = match st.x() {
            1 => stats.median_wall_ms as f64,
            2 => tokens_per_task(&run, &stats),
            _ => stats.cost_per_task,
        };
        let Some(y) = (match st.y_axis {
            1 => stats.pass_at_k,
            2 => stats.pass_pow_k,
            _ => Some(stats.pass_at_1),
        }) else {
            counts.ineligible += usize::from(!is_oracle(r));
            return None;
        };
        let measured_tasks = if st.y_axis == 0 {
            stats.tasks
        } else {
            stats.eligible_tasks
        };
        let total_tasks = run
            .trials
            .iter()
            .map(|t| &t.rec.task_id)
            .collect::<BTreeSet<_>>()
            .len();
        let ci = if st.y_axis == 0 {
            Some(stats.wilson)
        } else {
            // A task is one any/all observation. With more than k trials
            // the combinatorial estimator isn't a binary observation.
            let k = u64::from(run.k.max(1));
            let mut counts = tally(&run);
            counts.retain(|_, (n, _)| *n >= k);
            counts.values().all(|&(n, _)| n == k).then(|| {
                let successes = counts
                    .values()
                    .filter(|&&(n, c)| if st.y_axis == 1 { c > 0 } else { c == n })
                    .count();
                let interval = wilson_ci_95(successes as u64, measured_tasks);
                [interval.low, interval.high]
            })
        };
        Some(Item {
            index,
            run,
            stats,
            label: String::new(),
            x,
            y,
            ci,
            total_tasks,
            measured_tasks,
        })
    });
    let (oracle, mut roster): (Vec<_>, Vec<_>) = all.partition(|i| is_oracle(&i.run));
    // A one-task run says little beside a sweep, but it is never all there is to hide.
    if st.suite.is_none() && roster.iter().any(|i| i.stats.tasks > 1) {
        counts.singles = roster.iter().filter(|i| i.stats.tasks == 1).count();
        if !st.singles {
            roster.retain(|i| i.stats.tasks > 1);
        }
    }
    counts.partial = roster.iter().filter(|i| !i.complete()).count();
    if !st.partial {
        roster.retain(Item::complete);
    }
    // Ranked: what finished before what did not, then the better score, then the cheaper.
    roster.sort_by(|a, b| {
        b.complete()
            .cmp(&a.complete())
            .then(b.y.total_cmp(&a.y))
            .then(a.x.total_cmp(&b.x))
            .then(a.index.cmp(&b.index))
    });
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for i in &roster {
        *seen
            .entry(model_name(&d.runs[i.index]).to_owned())
            .or_default() += 1;
    }
    for i in &mut roster {
        let run = &d.runs[i.index];
        i.label = run_label(run, seen[model_name(run)] > 1);
    }
    let tasks = roster
        .iter()
        .flat_map(|i| &i.run.trials)
        .filter(|t| t.scored())
        .map(|t| t.rec.task_id.as_str())
        .collect::<BTreeSet<_>>()
        .len();
    Scope {
        roster,
        oracle,
        counts,
        tasks,
    }
}

/// What is on the chart: places in the roster, left to right, and the frontier among them.
struct Standing {
    shown: Vec<usize>,
    frontier: Vec<usize>,
}

fn standing(roster: &[Item], st: &State) -> Standing {
    let mut shown: Vec<usize> = (0..roster.len())
        .filter(|&n| !st.hidden.contains(&roster[n].run.id))
        .collect();
    shown.sort_by(|&a, &b| roster[a].x.total_cmp(&roster[b].x).then(a.cmp(&b)));
    let points: Vec<ParetoPoint> = shown
        .iter()
        .filter(|&&n| roster[n].complete())
        .map(|&n| ParetoPoint {
            id: n.to_string(),
            accuracy: roster[n].y,
            cost_usd: Some(roster[n].x),
            wall_ms: None,
        })
        .collect();
    let frontier = pareto_frontier(&points)
        .iter()
        .filter_map(|f| f.id.parse().ok())
        .collect();
    Standing { shown, frontier }
}

/// Where the selection is in the roster: the chosen run, else the best one on the chart.
fn selected(st: &State, roster: &[Item]) -> Option<usize> {
    st.highlight
        .as_ref()
        .and_then(|id| roster.iter().position(|i| &i.run.id == id))
        .or_else(|| {
            roster
                .iter()
                .position(|i| !st.hidden.contains(&i.run.id))
                .or_else(|| (!roster.is_empty()).then_some(0))
        })
}

/// How a run stands against the frontier, in a sentence, a second line where there is a step
/// up to name, and the run it is best compared with.
struct Tradeoff {
    line: String,
    next: Option<String>,
    neighbor: Option<usize>,
}

/// `10.5×`, `240×`.
fn times(ratio: f64) -> String {
    if ratio < 100.0 {
        format!("{ratio:.1}\u{d7}")
    } else {
        format!("{ratio:.0}\u{d7}")
    }
}

/// `+37 pts`, `−3 pts`, `same score`: the gap between two scores as each is printed, so the
/// sentence agrees with the figures beside it.
fn points(to: f64, from: f64) -> String {
    let pts = (to * 100.0).round() as i64 - (from * 100.0).round() as i64;
    match pts {
        0 => "same score".to_owned(),
        1.. => format!("+{pts} pts"),
        _ => format!("\u{2212}{} pts", -pts),
    }
}

fn tradeoff(st: &State, roster: &[Item], stand: &Standing, at: usize) -> Tradeoff {
    let me = &roster[at];
    let noun = st.x_noun();
    // Failing a neighbour on the frontier: the best other finished run on the chart.
    let best = stand
        .frontier
        .iter()
        .rev()
        .copied()
        .find(|&n| n != at)
        .or_else(|| {
            (0..roster.len()).find(|&n| n != at && roster[n].complete() && stand.shown.contains(&n))
        });
    if st.hidden.contains(&me.run.id) {
        return Tradeoff {
            line: "Hidden from the chart · Space shows it again".to_owned(),
            next: None,
            neighbor: best,
        };
    }
    if !me.complete() {
        let lead = if me.run.live() {
            "In progress"
        } else {
            "Partial"
        };
        return Tradeoff {
            line: format!(
                "{lead} · {} tasks scored (not yet on completed frontier)",
                me.coverage()
            ),
            next: None,
            neighbor: best,
        };
    }
    // A step up the frontier: what it gains, and what that costs.
    let step = |from: &Item, to: &Item| {
        let price = if from.x > 0.0 {
            format!(
                "at {} {noun} ({} \u{2192} {})",
                times(to.x / from.x),
                st.format_x(from.x),
                st.format_x(to.x)
            )
        } else {
            format!("for {} more {noun}", st.format_x(to.x - from.x))
        };
        (points(to.y, from.y), price)
    };
    if let Some(place) = stand.frontier.iter().position(|&n| n == at) {
        let below = place.checked_sub(1).map(|i| stand.frontier[i]);
        let above = stand.frontier.get(place + 1).copied();
        let next = above.map(|n| {
            let up = &roster[n];
            let (gain, price) = step(me, up);
            format!("Next up: {} · {gain} {price}", up.label)
        });
        let line = match below {
            Some(n) => {
                let cheaper = &roster[n];
                let (gain, price) = step(cheaper, me);
                format!("{gain} over {} {price}", cheaper.label)
            }
            None => {
                let lead = match (st.x(), above.is_some()) {
                    (_, false) if stand.frontier.len() == 1 && stand.shown.len() > 1 => {
                        "Dominates every other run on the chart"
                    }
                    (_, false) => "Only completed run on the chart",
                    (1, _) => "Fastest model on the frontier",
                    (2, _) => "Leanest model on the frontier",
                    _ => "Cheapest model on the frontier",
                };
                let unit = ["/task", " median", " tokens/task"][st.x()];
                format!("{lead} · {}{unit}", st.format_x(me.x))
            }
        };
        return Tradeoff {
            line,
            next,
            neighbor: below.or(above).or(best),
        };
    }
    // Dominated: by the best frontier run that costs no more.
    let by = stand
        .frontier
        .iter()
        .copied()
        .filter(|&n| roster[n].x <= me.x && roster[n].y >= me.y)
        .max_by(|&a, &b| roster[a].y.total_cmp(&roster[b].y));
    let Some(by) = by else {
        return Tradeoff {
            line: "Off the frontier".to_owned(),
            next: None,
            neighbor: best,
        };
    };
    let over = &roster[by];
    let extra = if over.x <= 0.0 || (me.x / over.x - 1.0).abs() < 0.005 {
        format!("same {noun}")
    } else if me.x / over.x >= 2.0 {
        format!("{} {noun}", times(me.x / over.x))
    } else {
        format!("+{:.0}% {noun}", (me.x / over.x - 1.0) * 100.0)
    };
    Tradeoff {
        line: format!(
            "Dominated by {} ({}, {extra})",
            over.label,
            points(me.y, over.y)
        ),
        next: None,
        neighbor: Some(by),
    }
}

fn cycle(at: usize, n: usize, back: bool) -> usize {
    if back { (at + n - 1) % n } else { (at + 1) % n }
}

/// Filters the whole page to `suite`, or back to every suite.
fn set_suite(s: &mut App, suite: Option<String>, tx: &mut Tx) {
    s.pareto.suite = suite;
    let key = match &s.pareto.suite {
        Some(name) => format!("pareto-suite-{name}"),
        None => "pareto-suite-all".to_owned(),
    };
    tx.scroll_into_view_in("pareto-suites", key);
    tx.instant();
}

fn step_suite(s: &mut App, back: bool, tx: &mut Tx) {
    let names: Vec<String> = suite_counts(&s.data)
        .into_iter()
        .map(|(n, _)| n.to_owned())
        .collect();
    // `All suites` is the first stop.
    let at = s
        .pareto
        .suite
        .as_ref()
        .and_then(|now| names.iter().position(|n| n == now))
        .map_or(0, |i| i + 1);
    let to = cycle(at, names.len() + 1, back);
    set_suite(s, to.checked_sub(1).map(|i| names[i].clone()), tx);
}

fn select(s: &mut App, id: String, tx: &mut Tx) {
    tx.scroll_into_view_in("roster-rows", format!("roster-{id}"));
    s.pareto.highlight = Some(id);
    tx.instant();
}

fn toggle_hidden(s: &mut App, id: &str, tx: &mut Tx) {
    if !s.pareto.hidden.remove(id) {
        s.pareto.hidden.insert(id.to_owned());
    }
    tx.instant();
}

fn open(s: &mut App, run: usize, tx: &mut Tx) {
    s.reveal_run(run);
    tx.instant();
}

/// `d`: the selected run as candidate against its frontier neighbour, in Diff Lab.
fn diff_neighbor(s: &mut App, tx: &mut Tx) {
    let pair = {
        let sc = scope(&s.data, &s.pareto);
        let stand = standing(&sc.roster, &s.pareto);
        selected(&s.pareto, &sc.roster).and_then(|at| {
            let near = tradeoff(&s.pareto, &sc.roster, &stand, at).neighbor?;
            Some((sc.roster[near].index, sc.roster[at].index))
        })
    };
    match pair {
        Some((a, b)) => {
            s.diff.set(a, b);
            s.go(View::Diff);
            tx.instant();
        }
        None => s.toast(
            Toast::new("No other completed run on the chart to compare"),
            tx,
        ),
    }
}

pub fn on_key(s: &mut App, press: Press, tx: &mut Tx) -> bool {
    if let Some(at) = s.pareto.more {
        let last = MORE.len() - 1;
        match press {
            Press::Down | Press::Tab => s.pareto.more = Some(cycle(at, MORE.len(), false)),
            Press::Up => s.pareto.more = Some(cycle(at, MORE.len(), true)),
            Press::Home => s.pareto.more = Some(0),
            Press::End => s.pareto.more = Some(last),
            Press::Enter | Press::Char(' ') => {
                let on = s.pareto.option(at);
                *on = !*on;
            }
            Press::Esc | Press::Char('o') => {
                s.pareto.more = None;
                tx.blur();
            }
            _ => return false,
        }
        tx.instant();
        return true;
    }
    let st = &mut s.pareto;
    match press {
        Press::Char('o') => st.more = Some(0),
        Press::Char(c @ ('y' | 'Y')) => st.y_axis = cycle(st.y_axis.min(2), Y.len(), c == 'Y'),
        Press::Char(c @ ('x' | 'X')) => st.x_axis = cycle(st.x(), X.len(), c == 'X'),
        Press::Char('L') => st.log = !st.log,
        Press::Char(c @ ('s' | 'S')) => {
            step_suite(s, c == 'S', tx);
            return true;
        }
        Press::Char('d') => {
            diff_neighbor(s, tx);
            return true;
        }
        _ => return on_selection_key(s, press, tx),
    }
    tx.instant();
    true
}

/// The keys that move or act on the selected run.
fn on_selection_key(s: &mut App, press: Press, tx: &mut Tx) -> bool {
    let (to, run) = {
        let sc = scope(&s.data, &s.pareto);
        let Some(at) = selected(&s.pareto, &sc.roster) else {
            return false;
        };
        let stand = standing(&sc.roster, &s.pareto);
        let last = sc.roster.len() - 1;
        // Along the horizontal axis, among what is on the chart; a hidden run steps back on.
        let along = |by: isize| {
            let place = stand.shown.iter().position(|&n| n == at);
            match place {
                Some(i) => {
                    let to = (i as isize + by).clamp(0, stand.shown.len() as isize - 1);
                    stand.shown.get(to as usize).copied()
                }
                None => stand.shown.first().copied(),
            }
            .unwrap_or(at)
        };
        let to = match press {
            Press::Up => at.saturating_sub(1),
            Press::Down => (at + 1).min(last),
            Press::Left => along(-1),
            Press::Right => along(1),
            Press::Home => 0,
            Press::End => last,
            Press::Enter | Press::Char(' ') => at,
            _ => return false,
        };
        (sc.roster[to].run.id.clone(), sc.roster[to].index)
    };
    match press {
        Press::Enter => open(s, run, tx),
        Press::Char(' ') => {
            s.pareto.highlight = Some(to.clone());
            toggle_hidden(s, &to, tx);
        }
        _ => select(s, to, tx),
    }
    true
}

/// States of the page for headless frames: a suite, a run taken off the chart, `More` open.
pub fn scene(s: &mut App, name: &str) {
    match name {
        "suite" => s.pareto.suite = Some("perf-extreme".to_owned()),
        "hidden" => {
            let top = scope(&s.data, &s.pareto)
                .roster
                .first()
                .map(|i| i.run.id.clone());
            s.pareto.hidden.extend(top);
        }
        "more" => s.pareto.more = Some(0),
        _ => {}
    }
}

pub fn hints(s: &App) -> Vec<Hint> {
    if s.pareto.more.is_some() {
        return vec![
            (&["j", "k"], "option"),
            (&["\u{21b5}"], "toggle"),
            (&["Esc"], "close"),
        ];
    }
    vec![
        (&["j", "k"], "model"),
        (&["Space"], "show or hide"),
        (&["s"], "suite"),
        (&["y"], "y axis"),
        (&["x"], "x axis"),
        (&["\u{21e7}", "L"], "scale"),
        (&["o"], "more"),
        (&["d"], "diff"),
        (&["\u{21b5}"], "open run"),
    ]
}

fn plural(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

/// A key cap and the control it cycles.
fn control(p: Paint, cap: &str, control: El) -> El {
    row()
        .gap(7.0)
        .center_y()
        .child(ui::keys(p, &format!("cap-{cap}"), &[cap]))
        .child(control)
}

fn controls(s: &App, p: Paint) -> Vec<El> {
    let st = &s.pareto;
    let open = st.more.is_some();
    vec![
        control(
            p,
            "Y",
            Segmented::new("pareto-y", &Y, Some(st.y_axis.min(2)))
                .compact(true)
                .label("Vertical axis")
                .on_pick(|s: &mut App, i, tx| {
                    s.pareto.y_axis = i;
                    tx.instant();
                })
                .build(p),
        ),
        control(
            p,
            "X",
            Segmented::new("pareto-x", &X, Some(st.x()))
                .compact(true)
                .label("Horizontal axis")
                .on_pick(|s: &mut App, i, tx| {
                    s.pareto.x_axis = i;
                    tx.instant();
                })
                .build(p),
        ),
        control(
            p,
            "\u{21e7}L",
            Segmented::new("pareto-scale", &SCALE, Some(usize::from(!st.log)))
                .compact(true)
                .label("Horizontal scale")
                .on_pick(|s: &mut App, i, tx| {
                    s.pareto.log = i == 0;
                    tx.instant();
                })
                .build(p),
        ),
        ui::tactile(row(), p)
            .key("pareto-more")
            .role("button")
            .label("More plot options")
            .expanded(open)
            .h(26.0)
            .pl(8.0)
            .pr(4.0)
            .radius(p.round(4.0))
            .center_y()
            .gap(7.0)
            .on_press(|s: &mut App, tx: &mut Tx| {
                on_key(s, Press::Char('o'), tx);
            })
            .child(
                text("More")
                    .font(ui::sans(p, 12.5, 500.0))
                    .color(if open { p.accent() } else { p.text() })
                    .nowrap(),
            )
            .child(ui::keys(p, "cap-more", &["O"])),
    ]
}

/// The benchmark suites as a strip of tabs: one press filters the whole page.
fn suite_strip(s: &App, p: Paint) -> El {
    let counts = suite_counts(&s.data);
    let total: usize = counts.iter().map(|(_, n)| n).sum();
    let tab = |key: String, name: &str, n: usize, suite: Option<String>| {
        let on = s.pareto.suite == suite;
        ui::tactile(row(), p)
            .key(key)
            .role("tab")
            .label(format!("{name}, {}", plural(n, "task")))
            .a11y_selected(on)
            .h(STRIP_H)
            .px(9.0)
            .gap(5.0)
            .center_y()
            .border_sides(
                [0.0, 0.0, 2.0, 0.0],
                if on {
                    p.accent()
                } else {
                    p.accent().alpha(0.0)
                },
            )
            .on_press(move |s: &mut App, tx: &mut Tx| set_suite(s, suite.clone(), tx))
            .child(
                text(name.to_owned())
                    .font(ui::fig(p, NOTE))
                    .color(if on { p.text() } else { p.muted() })
                    .nowrap(),
            )
            .child(
                text(format!("({n})"))
                    .font(ui::fig(p, NOTE))
                    .color(if on { p.muted() } else { p.faint() })
                    .nowrap(),
            )
    };
    let mut tabs = row()
        .key("pareto-suites")
        .role("tablist")
        .label("Benchmark suite")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .h(STRIP_H)
        .gap(2.0)
        .scroll_x()
        .child(tab(
            "pareto-suite-all".to_owned(),
            "All suites",
            total,
            None,
        ));
    for (name, n) in counts {
        tabs = tabs.child(tab(
            format!("pareto-suite-{name}"),
            name,
            n,
            Some(name.to_owned()),
        ));
    }
    row()
        .key("pareto-strip")
        .w_full()
        .h(STRIP_H)
        .px(ui::PAD)
        .gap(8.0)
        .center_y()
        .child(ui::keys(p, "cap-suite", &["S"]))
        .child(tabs)
}

/// A square that is ticked or is not.
fn check(p: Paint, on: bool) -> El {
    row()
        .size(14.0, 14.0)
        .radius(p.round(2.0))
        .border(1.0, if on { p.muted() } else { p.spec.border_strong })
        .center()
        .children(on.then(|| icon(&icons::CHECK, 10.0).color(p.text()).a11y_hidden()))
}

/// The rare toggles, under the `More` button.
fn more(s: &App, p: Paint, at: usize) -> El {
    let mut list = col()
        .key("pareto-more-list")
        .role("menu")
        .label("More plot options")
        .w(MORE_W)
        .py(6.0);
    for (i, (key, name)) in MORE.into_iter().enumerate() {
        let on = s.pareto.option_on(i);
        list = list.child(
            ui::tactile(row(), p)
                .key(key)
                .role("menuitemcheckbox")
                .label(format!("{name}: {}", if on { "on" } else { "off" }))
                .a11y_selected(on)
                .w_full()
                .h(30.0)
                .px(12.0)
                .gap(10.0)
                .center_y()
                .fill(if i == at {
                    p.k.c.hover
                } else {
                    p.accent().alpha(0.0)
                })
                .on_press(move |s: &mut App, tx: &mut Tx| {
                    s.pareto.more = Some(i);
                    let on = s.pareto.option(i);
                    *on = !*on;
                    tx.instant();
                })
                .children((i == at).then(|| {
                    el().key("select-bar")
                        .absolute(0.0, 7.0)
                        .size(2.0, 16.0)
                        .fill(p.accent())
                        .inert()
                        .a11y_hidden()
                }))
                .child(check(p, on))
                .child(
                    text(name)
                        .font(ui::sans(p, 12.5, 450.0))
                        .color(if on { p.text() } else { p.muted() })
                        .nowrap(),
                ),
        );
    }
    ui::well(p, list).fill(p.spec.bg_control)
}

pub fn view(s: &App, p: Paint) -> El {
    let (pane_w, pane_h) = (s.pane_w(), s.pane_h());
    let st = &s.pareto;
    let sc = scope(&s.data, st);
    let stand = standing(&sc.roster, st);
    let at = selected(st, &sc.roster);
    let stacked = pane_w < STACK_AT;
    let hair = p.hair.max(0.5);

    let tasks = sc.tasks;
    let mut rest = format!(
        " · {} · {}",
        plural(sc.roster.len(), "run"),
        plural(tasks, "task")
    );
    let off = sc.roster.len() - stand.shown.len();
    if off > 0 {
        rest.push_str(&format!(" · {off} hidden"));
    }
    if sc.counts.singles > 0 && !st.singles {
        rest.push_str(&format!(
            " · {} left out",
            plural(sc.counts.singles, "one-task run")
        ));
    }
    if sc.counts.partial > 0 && !st.partial {
        rest.push_str(&format!(" · {} partial left out", sc.counts.partial));
    }
    if sc.counts.ineligible > 0 {
        rest.push_str(&format!(" · {} below k", sc.counts.ineligible));
    }
    let headline = row()
        .key("pareto-headline")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .center_y()
        .child(ui::word(
            p,
            &format!("{} on frontier", stand.frontier.len()),
            if stand.frontier.is_empty() {
                p.muted()
            } else {
                p.text()
            },
        ))
        .child(
            text(rest)
                .font(ui::fig(p, NOTE))
                .color(p.muted())
                .truncate()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        );
    let mut page = col().key("pareto-page").w_full().h_full().min_h(0.0);
    let mut used = ui::BAR_H + STRIP_H + 2.0 * hair;
    if stacked {
        // No room beside the title: the controls take a row of their own.
        page = page
            .child(ui::header_with(
                p,
                "pareto-head",
                View::Pareto.title(),
                headline,
                Vec::new(),
            ))
            .child(
                row()
                    .key("pareto-axes")
                    .w_full()
                    .h(STRIP_H)
                    .px(ui::PAD)
                    .gap(14.0)
                    .center_y()
                    .children(controls(s, p)),
            );
        used += STRIP_H;
    } else {
        let trailing = controls(s, p).into_iter().map(|c| c.ml(4.0)).collect();
        page = page.child(ui::header_with(
            p,
            "pareto-head",
            View::Pareto.title(),
            headline,
            trailing,
        ));
    }
    page = page
        .child(ui::hrule(p))
        .child(suite_strip(s, p))
        .child(ui::hrule(p));
    let avail = (pane_h - used).max(0.0);

    let body = match at {
        None => vacant(s, p, &sc),
        Some(at) if stacked => {
            let w = (pane_w - 2.0 * ui::PAD).max(320.0);
            let plot_h = (avail * 0.66).clamp(300.0, 440.0);
            ui::scroller(
                p,
                col()
                    .key("pareto-scroll")
                    .w_full()
                    .grow(1.0)
                    .min_h(0.0)
                    .scroll(ScrollSpec::default())
                    .instant_changes()
                    .child(el().key("hero").px(ui::PAD).pt(14.0).pb(6.0).child(plot(
                        s,
                        p,
                        &sc,
                        &stand,
                        Some(at),
                        [w, plot_h],
                    )))
                    .child(ui::hrule(p))
                    .child(roster(s, p, &sc, &stand, at, pane_w, None))
                    .child(ui::hrule(p))
                    .child(inspector(s, p, &sc, &stand, at, pane_w, 5)),
            )
        }
        Some(at) => {
            let side_w = (pane_w * 0.38).clamp(420.0, 540.0).round();
            let w = pane_w - side_w - 1.0 - 2.0 * ui::PAD;
            let rows = ROSTER_HEAD + ROSTER_ROW * sc.roster.len() as f32 + 8.0;
            // The roster keeps its rows in sight until the inspector would lose its own.
            let roster_h = rows.min((avail * 0.42).max(ROSTER_HEAD + 3.0 * ROSTER_ROW));
            // What the inspector always says, and so how many failing tasks fit under it.
            let suites = suite_counts(&s.data).len().max(1) as f32;
            let fixed = 330.0 + SUITE_ROW * suites;
            let weak_rows = ((avail - roster_h - fixed) / SUITE_ROW)
                .floor()
                .clamp(0.0, 8.0);
            row()
                .key("pareto-columns")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .items_stretch()
                .instant_changes()
                .child(el().key("hero").px(ui::PAD).pt(16.0).child(plot(
                    s,
                    p,
                    &sc,
                    &stand,
                    Some(at),
                    [w, avail - 26.0],
                )))
                .child(ui::vrule(p))
                .child(
                    col()
                        .key("pareto-side")
                        .w(side_w)
                        .h(avail)
                        .child(roster(s, p, &sc, &stand, at, side_w, Some(roster_h)))
                        .child(ui::hrule(p))
                        .child(ui::scroller(
                            p,
                            col()
                                .key("inspector-scroll")
                                .w_full()
                                .grow(1.0)
                                .min_h(0.0)
                                .scroll(ScrollSpec::default())
                                .child(inspector(
                                    s,
                                    p,
                                    &sc,
                                    &stand,
                                    at,
                                    side_w,
                                    weak_rows as usize,
                                )),
                        )),
                )
        }
    };
    let mut root = el()
        .key("pareto")
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(page.child(body));
    if let Some(cursor) = st.more {
        let top = if stacked {
            ui::BAR_H + STRIP_H - 3.0
        } else {
            ui::BAR_H - 5.0
        };
        root = root
            .child(
                el().key("more-scrim")
                    .absolute(0.0, 0.0)
                    .size(pane_w, pane_h)
                    .label("Close plot options")
                    .on_press(|s: &mut App| s.pareto.more = None),
            )
            .child(more(s, p, cursor).absolute((pane_w - ui::PAD - MORE_W).max(ui::PAD), top));
    }
    root
}

/// Nothing in scope to draw: say which filter emptied it.
fn vacant(s: &App, p: Paint, sc: &Scope) -> El {
    let st = &s.pareto;
    let running = s.data.runs.iter().any(Run::live);
    let (title, why) = if sc.counts.ineligible > 0 {
        (
            "Not enough attempts for k",
            "Switch the Y axis to Pass@1, or wait for k scored attempts on one task.",
        )
    } else if sc.counts.partial > 0 && !st.partial {
        (
            "No completed runs",
            "Turn on Include partial and running runs in More [o] to see what has been scored so far.",
        )
    } else if st.suite.is_some() {
        (
            "Nothing scored in this suite",
            "Press s for the next suite, or pick All suites.",
        )
    } else if !sc.oracle.is_empty() {
        (
            "Only the oracle has run",
            "The oracle is the reference line. Run a model to put a point under it.",
        )
    } else if running {
        (
            "Nothing scored yet",
            "The first graded attempt draws the first point.",
        )
    } else {
        (
            "Nothing scored yet",
            "The plot needs at least one graded attempt. Start a run to draw it.",
        )
    };
    col()
        .key("pareto-vacant")
        .w_full()
        .grow(1.0)
        .center()
        .child(
            EmptyState::new("pareto-empty", &icons::CHART, title)
                .description(why)
                .hint(&["N"])
                .build(p),
        )
}

fn mono_w(copy: &str, size: f32) -> f32 {
    copy.chars().count() as f32 * size * CELL
}

/// Figures at an absolute place, starting at `x`.
fn at_left(p: Paint, copy: impl Into<String>, x: f32, y: f32, size: f32, ink: Color) -> El {
    text(copy.into())
        .font(ui::fig(p, size))
        .color(ink)
        .nowrap()
        .absolute(x, y)
}

/// Figures at an absolute place, ending at `x`.
fn at_right(p: Paint, copy: impl Into<String>, x: f32, y: f32, size: f32, ink: Color) -> El {
    let copy = copy.into();
    let x = x - mono_w(&copy, size);
    at_left(p, copy, x, y, size, ink)
}

fn at_mid(p: Paint, copy: impl Into<String>, x: f32, y: f32, size: f32, ink: Color) -> El {
    let copy = copy.into();
    let x = x - mono_w(&copy, size) / 2.0;
    at_left(p, copy, x, y, size, ink)
}

fn disc(shape: Shape, [x, y]: [f32; 2], r: f32, ink: Color) -> Shape {
    shape.rounded_rect([x - r, y - r, 2.0 * r, 2.0 * r], r, ink)
}

fn dashed(mut shape: Shape, points: &[[f32; 2]], ink: Color) -> Shape {
    for pair in points.windows(2) {
        let [a, b] = [pair[0], pair[1]];
        let len = (b[0] - a[0]).hypot(b[1] - a[1]);
        let mut d = 0.0;
        while d < len {
            let at = |d: f32| {
                let t = d.min(len) / len;
                [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]
            };
            shape = shape.line(at(d), at(d + 4.0), 1.25, LineCap::Butt, ink);
            d += 8.0;
        }
    }
    shape
}

// ---------------------------------------------------------------------------------------------
// Scales

/// A cost or time axis, log or linear.
#[derive(Clone, Copy, Debug)]
struct Axis {
    lo: f64,
    hi: f64,
    log: bool,
    from: f32,
    to: f32,
}

impl Axis {
    fn at(&self, v: f64) -> f32 {
        let t = if self.log {
            let v = v.max(self.lo);
            (v / self.lo).ln() / (self.hi / self.lo).ln()
        } else {
            (v - self.lo) / (self.hi - self.lo)
        };
        self.from + t.clamp(0.0, 1.0) as f32 * (self.to - self.from)
    }
}

/// Cost axis over the positive costs in `costs`, with `room` points past the dearest for its label.
fn cost_axis(costs: &[f64], linear: bool, room: f32, from: f32, to: f32) -> Axis {
    let used = f64::from(1.0 - room / (to - from).max(1.0)).clamp(0.5, 0.95);
    let paid = || costs.iter().copied().filter(|c| c.is_finite() && *c > 0.0);
    let max = paid().fold(0.0, f64::max);
    let min = paid().fold(f64::INFINITY, f64::min);
    if max <= 0.0 {
        return Axis {
            lo: 0.0,
            hi: 1.0,
            log: false,
            from,
            to,
        };
    }
    if linear {
        Axis {
            lo: 0.0,
            hi: max / used,
            log: false,
            from,
            to,
        }
    } else {
        let lo = min / 1.6;
        Axis {
            lo,
            hi: lo * (max / lo).powf(1.0 / used),
            log: true,
            from,
            to,
        }
    }
}

/// 1, 2, 5 per decade inside the axis, or round linear steps.
fn cost_ticks(a: &Axis) -> Vec<f64> {
    if a.log {
        let (first, last) = (a.lo.log10().floor() as i32, a.hi.log10().ceil() as i32);
        return (first..=last)
            .flat_map(|e| [1.0, 2.0, 5.0].map(|m| m * 10f64.powi(e)))
            .filter(|v| (a.lo..=a.hi).contains(v))
            .collect();
    }
    let raw = (a.hi - a.lo) / 6.0;
    let mag = 10f64.powf(raw.log10().floor());
    let step = [1.0, 2.0, 5.0, 10.0]
        .map(|m| m * mag)
        .into_iter()
        .find(|s| *s >= raw)
        .unwrap_or(raw);
    (0..=12)
        .map(|i| f64::from(i) * step)
        .take_while(|v| *v <= a.hi)
        .collect()
}

/// A tick's dollars, cents always and more places only where it needs them: `$0.005`, `$2.00`.
fn tick_usd(v: f64) -> String {
    let mut s = format!("{v:.5}");
    let cents = s.find('.').map_or(s.len(), |dot| dot + 3);
    s.truncate(s.trim_end_matches('0').len().max(cents));
    format!("${s}")
}

/// A circle's outline as a closed stroke.
fn ring(shape: Shape, [x, y]: [f32; 2], r: f32, width: f32, ink: Color) -> Shape {
    let points: Vec<[f32; 2]> = (0..=28)
        .map(|i| {
            let a = i as f32 / 28.0 * std::f32::consts::TAU;
            [x + r * a.cos(), y + r * a.sin()]
        })
        .collect();
    shape.stroke(points, width, ink)
}

/// A circle's outline in eight dashes: a run that is not finished.
fn dashed_ring(mut shape: Shape, [x, y]: [f32; 2], r: f32, ink: Color) -> Shape {
    for dash in 0..8 {
        let from = dash as f32 / 8.0 * std::f32::consts::TAU;
        let points: Vec<[f32; 2]> = (0..=3)
            .map(|i| {
                let a = from + i as f32 / 3.0 * std::f32::consts::TAU / 16.0;
                [x + r * a.cos(), y + r * a.sin()]
            })
            .collect();
        shape = shape.stroke(points, 1.25, ink);
    }
    shape
}

/// Round times inside a wall-clock axis, and how each reads: `30 s`, `2 min`, `1 h`.
fn time_ticks(a: &Axis) -> Vec<f64> {
    const LADDER: [f64; 18] = [
        1e3, 2e3, 5e3, 1e4, 2e4, 3e4, 6e4, 1.2e5, 1.8e5, 3e5, 6e5, 1.2e6, 1.8e6, 3.6e6, 7.2e6,
        1.08e7, 2.16e7, 4.32e7,
    ];
    if a.log {
        return LADDER
            .into_iter()
            .filter(|v| (a.lo..=a.hi).contains(v))
            .collect();
    }
    let raw = (a.hi - a.lo) / 6.0;
    let step = LADDER.into_iter().find(|s| *s >= raw).unwrap_or(raw);
    (0..=12)
        .map(|i| f64::from(i) * step)
        .take_while(|v| *v <= a.hi)
        .collect()
}

fn time_tick(ms: f64) -> String {
    let secs = (ms / 1000.0).round() as u64;
    match secs {
        0..=59 => format!("{secs} s"),
        60..=3599 if secs.is_multiple_of(60) => format!("{} min", secs / 60),
        60..=3599 => format!("{}m {:02}s", secs / 60, secs % 60),
        _ if secs.is_multiple_of(3600) => format!("{} h", secs / 3600),
        _ => format!("{}h {:02}m", secs / 3600, secs % 3600 / 60),
    }
}

/// The horizontal axis's ticks, and each as it reads.
fn x_ticks(st: &State, a: &Axis) -> Vec<(f64, String)> {
    match st.x() {
        1 => time_ticks(a)
            .into_iter()
            .map(|v| (v, time_tick(v)))
            .collect(),
        2 => cost_ticks(a)
            .into_iter()
            .map(|v| (v, if v == 0.0 { "0".to_owned() } else { tokens(v) }))
            .collect(),
        _ => cost_ticks(a)
            .into_iter()
            .map(|v| (v, tick_usd(v)))
            .collect(),
    }
}

// ---------------------------------------------------------------------------------------------
// The frontier plot

type Rect = [f32; 4];

/// From a point to its label: past the whisker's cap, and air after that.
const CLEAR: f32 = 14.0;

fn overlap(a: Rect, b: Rect) -> f32 {
    let w = (a[0] + a[2]).min(b[0] + b[2]) - a[0].max(b[0]);
    let h = (a[1] + a[3]).min(b[1] + b[3]) - a[1].max(b[1]);
    if w > 0.0 && h > 0.0 { w * h } else { 0.0 }
}

/// [`place`], tried again with whatever found no room moved to the front of the queue. Labels
/// keep off the whiskers as they do off the points, unless that would leave one out.
fn place_all(
    points: &[([f32; 2], [f32; 2])],
    frame: Rect,
    solid: &[Rect],
    whiskers: &[Rect],
    soft: &[Rect],
) -> Vec<Option<[f32; 2]>> {
    let missing = |spots: &[Option<[f32; 2]>]| spots.iter().filter(|s| s.is_none()).count();
    let mut order: Vec<usize> = (0..points.len()).collect();
    let mut best = vec![None; points.len()];
    let clear: Vec<Rect> = solid.iter().chain(whiskers).copied().collect();
    let crossed: Vec<Rect> = soft.iter().chain(whiskers).copied().collect();
    for turn in 0..12 {
        let (solid, soft) = if turn < 6 {
            (clear.as_slice(), soft)
        } else {
            (solid, crossed.as_slice())
        };
        let queue: Vec<_> = order
            .iter()
            .filter_map(|&i| points.get(i).copied())
            .collect();
        let mut spots = vec![None; points.len()];
        for (&i, spot) in order.iter().zip(place(&queue, frame, solid, soft)) {
            spots[i] = spot;
        }
        if turn == 0 || missing(&spots) < missing(&best) {
            best.clone_from(&spots);
        }
        if missing(&best) == 0 {
            break;
        }
        order.sort_by_key(|&i| spots[i].is_some());
    }
    best
}

/// Places a `size` box beside each point, clear of the frame, the other boxes and `solid`
/// marks, and off the `soft` ones where it can be. A box with no clear place is `None`.
fn place(
    points: &[([f32; 2], [f32; 2])],
    frame: Rect,
    solid: &[Rect],
    soft: &[Rect],
) -> Vec<Option<[f32; 2]>> {
    let mut taken: Vec<Rect> = Vec::new();
    points
        .iter()
        .map(|&([x, y], [w, h])| {
            let mut best: Option<(f32, Rect)> = None;
            for reach in [0.0f32, 8.0, 17.0, 26.0, 36.0, 48.0] {
                let (right, left) = (x + CLEAR, x - CLEAR - w);
                let spots = [
                    [right, y - h / 2.0 - reach],
                    [right, y - h / 2.0 + reach],
                    [left, y - h / 2.0 - reach],
                    [left, y - h / 2.0 + reach],
                ];
                for (i, [bx, by]) in spots.into_iter().enumerate() {
                    let b = [bx, by, w, h];
                    let inside = bx >= frame[0]
                        && by >= frame[1]
                        && bx + w <= frame[0] + frame[2]
                        && by + h <= frame[1] + frame[3];
                    if !inside || taken.iter().chain(solid).any(|r| overlap(b, *r) > 0.0) {
                        continue;
                    }
                    let crossed: f32 = soft.iter().map(|r| overlap(b, *r)).sum();
                    let score = crossed * 4.0 + reach * 2.0 + i as f32;
                    if best.is_none_or(|(s, _)| score < s) {
                        best = Some((score, b));
                    }
                }
            }
            best.map(|(_, b)| {
                taken.push([b[0] - 4.0, b[1] - 2.0, b[2] + 8.0, b[3] + 4.0]);
                [b[0], b[1]]
            })
        })
        .collect()
}

/// The best accuracy money buys so far: flat until the next frontier run, then up to it.
fn steps(points: &[[f32; 2]]) -> Vec<[f32; 2]> {
    let mut out: Vec<[f32; 2]> = Vec::new();
    for &[x, y] in points {
        if let Some(&[_, py]) = out.last()
            && py != y
        {
            out.push([x, py]);
        }
        out.push([x, y]);
    }
    out
}

/// What is written beside a point: its name, and for a run that is not finished how far it got.
fn point_lines(s: &App, sc: &Scope, i: &Item) -> Vec<String> {
    let mut lines = vec![i.label.clone()];
    if !i.complete() {
        lines.push(format!("{} · {}", i.state(s.offline()), i.coverage()));
    } else if let Some(narrow) = sc.narrow(i) {
        lines.push(format!("{narrow} of {}", sc.tasks));
    }
    lines
}

/// The one line under the plot: the frontier by name, or why there is none to draw.
fn frontier_note(s: &App, sc: &Scope, stand: &Standing, room: f32) -> String {
    let st = &s.pareto;
    let complete = stand
        .shown
        .iter()
        .filter(|&&n| sc.roster[n].complete())
        .count();
    match complete {
        0 if stand.shown.is_empty() => {
            "Every run is hidden · Space shows the selected one again".to_owned()
        }
        0 => "No completed run on the chart · unfinished runs are drawn hollow and never ranked"
            .to_owned(),
        1 if st.suite.is_none() && sc.counts.singles > 0 && !st.singles => {
            "1 completed multi-task run · run another model, or turn on Include 1-task runs in More [o], to draw a frontier".to_owned()
        }
        1 => "1 completed run · run another model to draw a frontier".to_owned(),
        _ => {
            let names: Vec<&str> = stand
                .frontier
                .iter()
                .map(|&n| sc.roster[n].label.as_str())
                .collect();
            let lead = ["cheapest", "fastest", "leanest"][st.x()];
            let all = format!("Frontier, {lead} first: {}", names.join(" \u{2192} "));
            let plain = format!("Frontier: {}", names.join(" \u{2192} "));
            if let Some(fits) = [all, plain].into_iter().find(|c| mono_w(c, FIG) <= room) {
                return fits;
            }
            // No room for every name: the two ends, and how many stand between them.
            format!(
                "Frontier: {} \u{2192} {} more \u{2192} {}",
                names[0],
                names.len() - 2,
                names[names.len() - 1]
            )
        }
    }
}

fn plot(
    s: &App,
    p: Paint,
    sc: &Scope,
    stand: &Standing,
    at: Option<usize>,
    [w, h]: [f32; 2],
) -> El {
    let st = &s.pareto;
    let hair = p.hair.max(0.5);
    let v = verdict(p);
    let (left, right, top, base) = (50.0, w - 12.0, 38.0, h - 66.0);
    // Every mark is centred on a pixel, so a hairline through it is one row of them.
    let snap = |v: f32| v.floor() + 0.5;
    let (top, base) = (snap(top), snap(base));
    let y = |a: f64| snap(base - a.clamp(0.0, 1.0) as f32 * (base - top));

    let drawn: Vec<(usize, &Item)> = stand.shown.iter().map(|&n| (n, &sc.roster[n])).collect();
    let xs: Vec<f64> = drawn.iter().map(|(_, i)| i.x).collect();
    let label_w = |i: &Item| {
        point_lines(s, sc, i)
            .iter()
            .map(|l| mono_w(l, FIG))
            .fold(0.0, f32::max)
    };
    let room = drawn
        .iter()
        .max_by(|a, b| a.1.x.total_cmp(&b.1.x))
        .map_or(0.0, |(_, i)| label_w(i) + CLEAR + 4.0);
    let axis = cost_axis(&xs, !st.log, room, left + 16.0, right);
    let xy = |i: &Item| [snap(axis.at(i.x)), y(i.y)];
    let on_frontier = |n: usize| stand.frontier.contains(&n);
    let line: Vec<[f32; 2]> = steps(
        &stand
            .frontier
            .iter()
            .map(|&n| xy(&sc.roster[n]))
            .collect::<Vec<_>>(),
    );
    // The crosshair belongs to the selection, and only while it is on the chart.
    let hi = at
        .filter(|a| stand.shown.contains(a))
        .map(|a| &sc.roster[a]);
    let chosen = |i: &Item| hi.is_some_and(|h| h.index == i.index);

    let mut shape = Shape::new();
    let mut marks = Vec::new();
    let grid = p.spec.border.alpha(0.6);
    for a in [0.0, 0.2, 0.4, 0.6, 0.8, 1.0] {
        let ty = y(a);
        shape = shape
            .line([left + 16.0, ty], [right, ty], hair, LineCap::Butt, grid)
            .line(
                [left, ty],
                [left + 5.0, ty],
                1.0,
                LineCap::Butt,
                p.spec.border_strong,
            );
        if !hi.is_some_and(|i| (xy(i)[1] - ty).abs() < TICK_CLEAR) {
            marks.push(at_right(
                p,
                ui::pct(a),
                left - 7.0,
                ty - 8.0,
                FIG,
                p.muted(),
            ));
        }
    }
    let ticks = if xs.is_empty() {
        Vec::new()
    } else {
        x_ticks(st, &axis)
    };
    let mut tick_edge = 0.0;
    for (t, copy) in &ticks {
        let tx = snap(axis.at(*t));
        shape = shape
            .line([tx, top], [tx, base], hair, LineCap::Butt, grid)
            .line(
                [tx, base + 6.0],
                [tx, base + 11.0],
                1.0,
                LineCap::Butt,
                p.spec.border_strong,
            );
        let half = mono_w(copy, FIG) / 2.0;
        let x = tx.min(w - half);
        let clash = hi.is_some_and(|i| {
            let reach = half + mono_w(&st.format_x(i.x), FIG) / 2.0 + 8.0;
            (xy(i)[0] - x).abs() < reach.max(TICK_CLEAR)
        });
        if !clash && x - half >= tick_edge {
            marks.push(at_mid(p, copy.clone(), x, base + 13.0, FIG, p.muted()));
            tick_edge = x + half + 10.0;
        }
    }
    // Range frame: each axis is drawn only as far as the data reaches.
    let span = |vals: &mut dyn Iterator<Item = f32>| {
        vals.fold(None, |s: Option<(f32, f32)>, v| {
            Some(s.map_or((v, v), |(a, b)| (a.min(v), b.max(v))))
        })
    };
    if let Some((a, b)) = span(&mut drawn.iter().map(|(_, i)| xy(i)[0])) {
        shape = shape.line(
            [a, base + 6.0],
            [b, base + 6.0],
            1.0,
            LineCap::Butt,
            p.muted(),
        );
    }
    if let Some((a, b)) = span(&mut drawn.iter().map(|(_, i)| xy(i)[1])) {
        shape = shape.line(
            [left + 5.0, a],
            [left + 5.0, b],
            1.0,
            LineCap::Butt,
            p.muted(),
        );
    }

    // The axis titles: what is up, and what is across.
    let mut soft: Vec<Rect> = Vec::new();
    let y_title = format!("{} \u{2191}", st.y_head());
    let mut solid: Vec<Rect> = vec![[left, top - 28.0, mono_w(&y_title, FIG) + 8.0, 18.0]];
    marks.push(at_left(p, y_title, left + 5.0, top - 26.0, FIG, p.muted()));
    let x_title = format!(
        "{}, {} \u{2192}",
        st.x_title(),
        if st.log { "log" } else { "linear" }
    );
    let note_w = (right - left - mono_w(&x_title, FIG) - 29.0).max(120.0);
    marks.push(at_right(p, x_title, right, base + 36.0, FIG, p.muted()));

    // The reference ceiling.
    if st.oracle
        && let Some(o) = sc
            .oracle
            .iter()
            .filter(|o| o.complete())
            .max_by_key(|o| o.run.started_unix)
    {
        let oy = y(o.y);
        shape = dashed(shape, &[[left + 16.0, oy], [right, oy]], p.muted());
        solid.push([left, oy - 1.0, right - left, 2.0]);
        let copy = format!("oracle {}", ui::pct(o.y));
        let copy_w = mono_w(&copy, FIG);
        solid.push([right - copy_w - 4.0, oy - 17.0, copy_w + 4.0, 16.0]);
        marks.push(at_right(p, copy, right, oy - 17.0, FIG, p.muted()));
    }

    if let Some(i) = hi {
        let [x, py] = xy(i);
        let ink = p.accent().alpha(0.55);
        shape = shape
            .line([left + 5.0, py], [x, py], hair.max(1.0), LineCap::Butt, ink)
            .line([x, py], [x, base + 6.0], hair.max(1.0), LineCap::Butt, ink);
        soft.push([left, py - 1.0, x - left, 2.0]);
        soft.push([x - 1.0, py, 2.0, base - py]);
        marks.push(
            at_right(p, ui::pct(i.y), left - 7.0, py - 8.0, FIG, p.accent()).key("readout-y"),
        );
        let copy = st.format_x(i.x);
        let half = mono_w(&copy, FIG) / 2.0;
        marks.push(
            at_mid(
                p,
                copy,
                x.clamp(left + half, w - half),
                base + 13.0,
                FIG,
                p.accent(),
            )
            .key("readout-x"),
        );
    }

    let ink_of = |n: usize, i: &Item| {
        if chosen(i) {
            p.accent()
        } else if on_frontier(n) {
            p.text()
        } else {
            p.faint()
        }
    };
    let mut whiskers: Vec<Rect> = Vec::new();
    if st.wilson {
        // Whiskers go under the frontier; their caps still show where a riser covers the stem.
        for (n, i) in &drawn {
            let x = xy(i)[0];
            let Some(interval) = i.ci else {
                continue;
            };
            let [lo, up] = interval.map(y);
            let ink = ink_of(*n, i).alpha(if chosen(i) { 0.7 } else { 0.45 });
            shape = if i.complete() {
                shape.line([x, lo], [x, up], 1.0, LineCap::Butt, ink)
            } else {
                dashed(shape, &[[x, lo], [x, up]], ink)
            };
            for end in [lo, up] {
                shape = shape.line([x - 3.0, end], [x + 3.0, end], 1.0, LineCap::Butt, ink);
            }
            whiskers.push([x - 9.0, up - 4.0, 18.0, lo - up + 8.0]);
        }
    }
    if line.len() > 1 {
        shape = shape.stroke(line.clone(), 1.5, p.text());
    }
    for pair in line.windows(2) {
        let [a, b] = [pair[0], pair[1]];
        soft.push([
            a[0].min(b[0]) - 2.0,
            a[1].min(b[1]) - 2.0,
            (a[0] - b[0]).abs() + 4.0,
            (a[1] - b[1]).abs() + 4.0,
        ]);
    }

    let ground = crate::theme::work_surface(p);
    let mut pulses = Vec::new();
    // A selected point stays visible even when several runs coincide.
    let mut dots = drawn.clone();
    dots.sort_by_key(|(_, i)| chosen(i));
    for (n, i) in &dots {
        let at = xy(i);
        let ink = ink_of(*n, i);
        solid.push([at[0] - 7.0, at[1] - 7.0, 14.0, 14.0]);
        if st.peek.as_deref() == Some(i.run.id.as_str()) && !chosen(i) {
            shape = ring(shape, at, 9.0, 1.0, p.muted());
        }
        if !i.complete() {
            // Hollow and dashed: scored so far, not a finished result.
            shape = disc(shape, at, 5.0, ground);
            shape = dashed_ring(shape, at, 5.0, if chosen(i) { ink } else { p.muted() });
            if i.run.live() && !s.offline() {
                pulses.push(ui::live_dot(v.live, 3.0).absolute(at[0] - 1.5, at[1] - 1.5));
            }
            continue;
        }
        if chosen(i) {
            shape = ring(shape, at, 9.0, 1.25, p.accent().alpha(0.45));
            shape = disc(shape, at, 5.0, ink);
        } else if on_frontier(*n) {
            shape = disc(shape, at, 4.5, ground);
            shape = disc(shape, at, 3.5, ink);
        } else {
            shape = disc(shape, at, 3.0, ink);
        }
    }

    // The selection is labelled first, then the frontier, so crowding costs the least.
    let mut order: Vec<&(usize, &Item)> = drawn.iter().collect();
    order.sort_by_key(|(n, i)| (!chosen(i), !on_frontier(*n)));
    let boxes: Vec<([f32; 2], [f32; 2])> = order
        .iter()
        .map(|(_, i)| {
            (
                xy(i),
                [label_w(i), point_lines(s, sc, i).len() as f32 * LINE],
            )
        })
        .collect();
    let spots = place_all(
        &boxes,
        [
            left + 16.0,
            top - 16.0,
            right - left - 16.0,
            base - top + 16.0,
        ],
        &solid,
        &whiskers,
        &soft,
    );
    for (((n, i), spot), (point, size)) in order.iter().zip(spots).zip(&boxes) {
        let Some([bx, by]) = spot else {
            continue;
        };
        let peeked = st.peek.as_deref() == Some(i.run.id.as_str());
        let name = if chosen(i) {
            p.accent()
        } else if on_frontier(*n) || peeked {
            p.text()
        } else {
            p.muted()
        };
        // A label on the left reads up to its point.
        let flush = |c: El| {
            if bx < point[0] {
                c.items_end()
            } else {
                c.items_start()
            }
        };
        let mut copy = flush(col().w_full());
        for (l, line) in point_lines(s, sc, i).into_iter().enumerate() {
            let mut f = ui::fig(p, FIG);
            f.line_height = LINE;
            copy = copy.child(
                text(line)
                    .font(f)
                    .color(if l == 0 { name } else { p.muted() })
                    .nowrap(),
            );
        }
        marks.push(
            pick(p, col(), i)
                .key(format!("label-{}", i.run.id))
                .absolute(bx, by)
                .w(size[0])
                .h(size[1])
                .child(copy),
        );
    }
    // The dots answer the pointer too, over a target larger than the mark.
    for (_, i) in &dots {
        let [x, py] = xy(i);
        marks.push(
            pick(p, el(), i)
                .key(format!("dot-{}", i.run.id))
                .absolute(x - 11.0, py - 11.0)
                .size(22.0, 22.0)
                .radius(11.0),
        );
    }
    let note = frontier_note(s, sc, stand, note_w);
    marks.push(
        text(note)
            .key("frontier-note")
            .font(ui::fig(p, FIG))
            .color(if stand.frontier.len() > 1 {
                p.muted()
            } else {
                p.text()
            })
            .truncate()
            .absolute(left + 5.0, base + 36.0)
            .w(note_w),
    );

    el().key("scatter")
        .role("img")
        .label(format!(
            "{} against {} for {}",
            st.y_head(),
            st.x_title(),
            plural(drawn.len(), "run")
        ))
        .w(w)
        .h(h)
        .child(
            canvas(shape.view_box(w, h))
                .absolute(0.0, 0.0)
                .size(w, h)
                .a11y_hidden(),
        )
        .children(pulses)
        .children(marks)
}

/// Follows the pointer onto a run and off it again.
fn peeking(target: El, id: &str) -> El {
    let id = id.to_owned();
    target.on_hover_change(move |s: &mut App, over: bool, tx: &mut Tx| {
        if over {
            s.pareto.peek = Some(id.clone());
        } else if s.pareto.peek.as_ref() == Some(&id) {
            s.pareto.peek = None;
        }
        tx.instant();
    })
}

/// A press selects the run; pressing the selected run opens it.
fn pick(p: Paint, target: El, i: &Item) -> El {
    let id = i.run.id.clone();
    let said = format!("{} · {} · {}", i.label, ui::pct(i.y), i.attempts());
    peeking(ui::tactile(target, p), &id)
        .role("button")
        .label(format!("Select {said}"))
        .help(said)
        .on_press(move |s: &mut App, tx: &mut Tx| {
            if s.pareto.highlight.as_ref() == Some(&id) {
                if let Some(i) = s.data.run_index(&id) {
                    open(s, i, tx);
                }
            } else {
                select(s, id.clone(), tx);
            }
        })
}

// ---------------------------------------------------------------------------------------------
// The roster

/// A right-aligned figure in a column `w` wide.
fn figure(p: Paint, copy: String, w: f32, ink: Color) -> El {
    row()
        .w(w)
        .justify_end()
        .child(text(copy).font(ui::fig(p, NOTE)).color(ink).nowrap())
}

/// The three figure columns' widths: the score, the horizontal axis, and the one beside it.
const FIGS: [f32; 3] = [44.0, 68.0, 64.0];

/// Every run in scope, best first: ticked onto the chart or off it, and read across.
fn roster(
    s: &App,
    p: Paint,
    sc: &Scope,
    stand: &Standing,
    at: usize,
    w: f32,
    h: Option<f32>,
) -> El {
    let st = &s.pareto;
    let pad = if h.is_some() { SIDE_PAD } else { ui::PAD };
    // Beside the horizontal axis, the other thing a run costs.
    let third = if st.x() == 1 { "cost/task" } else { "wall" };
    let head = |copy: &str, w: f32| {
        row().w(w).justify_end().child(
            text(copy.to_owned())
                .font(ui::fig(p, 10.5))
                .color(p.faint())
                .nowrap(),
        )
    };
    let heading = row()
        .key("roster-head")
        .w_full()
        .h(ROSTER_HEAD)
        .px(pad)
        .gap(10.0)
        .center_y()
        .child(ui::eyebrow(p, "Models"))
        .child(
            text(format!(
                "{} of {} on chart",
                stand.shown.len(),
                sc.roster.len()
            ))
            .font(ui::fig(p, 10.5))
            .color(p.faint())
            .truncate()
            .grow(1.0)
            .shrink()
            .min_w(0.0),
        )
        .child(head(st.y_head(), FIGS[0]))
        .child(head(st.x_head(), FIGS[1]))
        .child(head(third, FIGS[2]));
    let mut rows = col().key("roster-rows").role("list").w_full();
    if let Some(h) = h {
        rows = rows
            .h((h - ROSTER_HEAD).max(ROSTER_ROW))
            .scroll(ScrollSpec::default());
    } else {
        rows = rows.pb(8.0);
    }
    for (n, i) in sc.roster.iter().enumerate() {
        let id = i.run.id.clone();
        let on = !st.hidden.contains(&id);
        let chosen = n == at;
        let frontier = stand.frontier.contains(&n);
        let name = if !on {
            p.faint()
        } else if chosen || frontier {
            p.text()
        } else {
            p.muted()
        };
        let figs = if on { p.text() } else { p.faint() };
        let quiet = if on { p.muted() } else { p.faint() };
        let toggle = {
            let id = id.clone();
            ui::tactile(row(), p)
                .key(format!("vis-{id}"))
                .role("checkbox")
                .label(format!(
                    "{} {} on the chart",
                    if on { "Hide" } else { "Show" },
                    i.label
                ))
                .a11y_selected(on)
                .size(24.0, 24.0)
                .radius(p.round(3.0))
                .center()
                .on_press(move |s: &mut App, tx: &mut Tx| toggle_hidden(s, &id, tx))
                .child(check(p, on))
        };
        // What the run is to the frontier, as a mark after its name.
        let tag = if !i.complete() {
            let mut tag = row().gap(5.0).center_y();
            if i.run.live() && !s.offline() {
                tag = tag.child(ui::live_dot(verdict(p).live, 5.0));
            }
            Some(tag.child(ui::word(p, &i.coverage(), quiet)))
        } else {
            // The name comes first: what it met is on the plot and in the inspector too.
            let room = w - 2.0 * pad - 24.0 - FIGS.iter().sum::<f32>() - 4.0 * 10.0 - 30.0;
            let narrow = sc
                .narrow(i)
                .filter(|n| mono_w(&i.label, NOTE) + mono_w(n, NOTE) <= room);
            (frontier || narrow.is_some()).then(|| {
                row()
                    .gap(7.0)
                    .center_y()
                    .children(frontier.then(|| {
                        row()
                            .key("frontier-mark")
                            .label("on the frontier")
                            .child(ui::dot(p.accent(), 5.0))
                    }))
                    .children(narrow.map(|n| ui::word(p, &n, quiet)))
            })
        };
        let third = if st.x() == 1 {
            ui::usd(i.stats.cost_per_task)
        } else {
            ui::dur(i.stats.median_wall_ms)
        };
        let select_id = id.clone();
        let line = peeking(ui::tactile(row(), p), &id)
            .key(format!("roster-{id}"))
            .role("listitem")
            .label(format!(
                "{} · {} {} · {}",
                i.label,
                st.y_head(),
                ui::pct(i.y),
                st.format_x(i.x)
            ))
            .a11y_selected(chosen)
            .w_full()
            .h(ROSTER_ROW)
            .pl(pad - 5.0)
            .pr(pad)
            .gap(10.0)
            .center_y()
            .fill(if chosen {
                p.k.c.hover
            } else {
                p.accent().alpha(0.0)
            })
            .on_press(move |s: &mut App, tx: &mut Tx| select(s, select_id.clone(), tx))
            .children(chosen.then(|| {
                el().key("select-bar")
                    .absolute(0.0, 0.0)
                    .size(2.0, ROSTER_ROW)
                    .fill(p.accent())
                    .inert()
                    .a11y_hidden()
            }))
            .child(toggle)
            .child(
                row()
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .gap(8.0)
                    .center_y()
                    .child(
                        text(i.label.clone())
                            .font(ui::fig(p, NOTE))
                            .color(name)
                            .truncate()
                            .shrink()
                            .min_w(0.0),
                    )
                    .children(tag),
            )
            .child(figure(p, ui::pct(i.y), FIGS[0], figs))
            .child(figure(p, st.format_x(i.x), FIGS[1], figs))
            .child(figure(p, third, FIGS[2], quiet));
        rows = rows.child(line);
    }
    let rows = if h.is_some() {
        ui::scroller(p, rows)
    } else {
        rows
    };
    col()
        .key("roster")
        .w(w)
        .children(h.map(|_| el().h(0.0)))
        .child(heading)
        .child(rows)
}

// ---------------------------------------------------------------------------------------------
// The inspector

/// Attempts and passes per task, scored attempts only.
fn tally(run: &Run) -> BTreeMap<&str, (u64, u64)> {
    let mut out: BTreeMap<&str, (u64, u64)> = BTreeMap::new();
    for t in run.trials.iter().filter(|t| t.scored()) {
        let e = out.entry(&t.rec.task_id).or_default();
        e.0 += 1;
        e.1 += u64::from(t.passed());
    }
    out
}

/// One suite of one run: each attempt as an upright tick, task by task, then the score.
fn suite_row(s: &App, p: Paint, run: &Run, suite: &str, w: f32) -> El {
    let d = &s.data;
    let v = verdict(p);
    let on = s.pareto.suite.as_deref() == Some(suite);
    let dim = s.pareto.suite.is_some() && !on;
    // Task by task in the order the run met them, attempts together.
    let mut by_task: Vec<(&str, Vec<&Trial>)> = Vec::new();
    for t in run
        .trials
        .iter()
        .filter(|t| d.suite_of(&t.rec.task_id) == suite)
    {
        match by_task.iter_mut().find(|(id, _)| *id == t.rec.task_id) {
            Some((_, list)) => list.push(t),
            None => by_task.push((&t.rec.task_id, vec![t])),
        }
    }
    let (mut scored, mut passed, mut total) = (0, 0, 0);
    for t in by_task.iter().flat_map(|(_, list)| list) {
        total += 1;
        scored += usize::from(t.scored());
        passed += usize::from(t.passed());
    }
    const NAME_W: f32 = 124.0;
    const FIG_W: f32 = 92.0;
    let room = (w - NAME_W - FIG_W - 20.0).max(40.0);
    // The widest tick that lets every attempt stand: 3 on 5, 2 on 3, or a hairline each.
    let groups = by_task.len().saturating_sub(1) as f32;
    let (tick, pitch, gap) = [(3.0, 5.0, 4.0), (2.0, 3.0, 3.0), (1.0, 2.0, 2.0)]
        .into_iter()
        .find(|(_, pitch, gap)| total as f32 * pitch + groups * gap <= room)
        .unwrap_or((1.0, (room / total.max(1) as f32).max(1.0), 0.0));
    let tall = 14.0;
    let mut shape = Shape::new();
    let mut live = Vec::new();
    let mut x = 0.0;
    for (_, list) in &by_task {
        for t in list {
            let mid = x + tick / 2.0;
            if t.live() && !s.offline() {
                live.push(
                    el().absolute(x, 0.0)
                        .size(tick, tall)
                        .fill(v.live)
                        .looping(rune::LoopSpec::opacity(1.6, 0.0, 1.0, 0.35))
                        .a11y_hidden(),
                );
            } else {
                let (ink, from) = if t.scored() && !t.passed() {
                    (v.fail, 0.0)
                } else if t.passed() {
                    (p.muted(), 0.0)
                } else {
                    // Never graded: a stub where its result would stand.
                    (p.spec.border_strong, tall - 5.0)
                };
                shape = shape.line([mid, from], [mid, tall], tick, LineCap::Butt, ink);
            }
            x += pitch;
        }
        x += gap;
    }
    let drawn = (x - gap - (pitch - tick)).clamp(1.0, room);
    let figure = if scored == 0 {
        row()
            .w(FIG_W)
            .justify_end()
            .child(ui::word(p, "\u{2013}", p.faint()))
    } else {
        row()
            .w(FIG_W)
            .justify_end()
            .gap(8.0)
            .child(ui::word(
                p,
                &ui::pct(passed as f64 / scored as f64),
                if dim { p.muted() } else { p.text() },
            ))
            .child(row().w(42.0).justify_end().child(ui::word(
                p,
                &format!("{passed}/{scored}"),
                p.muted(),
            )))
    };
    let name = suite.to_owned();
    ui::tactile(row(), p)
        .key(format!("suite-row-{suite}"))
        .role("button")
        .label(format!(
            "{suite}: {passed} of {scored} attempts passed. {}",
            if on {
                "Showing every suite again"
            } else {
                "Filter Pareto to this suite"
            }
        ))
        .a11y_selected(on)
        .w_full()
        .h(SUITE_ROW)
        .gap(10.0)
        .center_y()
        .on_press(move |s: &mut App, tx: &mut Tx| {
            let to = (s.pareto.suite.as_deref() != Some(name.as_str())).then(|| name.clone());
            set_suite(s, to, tx);
        })
        .child(
            row().w(NAME_W).child(
                text(suite.to_owned())
                    .font(ui::fig(p, NOTE))
                    .color(if on {
                        p.accent()
                    } else if dim {
                        p.faint()
                    } else {
                        p.muted()
                    })
                    .truncate(),
            ),
        )
        .child(
            row().grow(1.0).min_w(0.0).child(
                el().key("units")
                    .label(format!("{total} attempts"))
                    .size(drawn, tall)
                    .opacity(if dim { 0.55 } else { 1.0 })
                    .child(
                        canvas(shape.view_box(drawn, tall))
                            .absolute(0.0, 0.0)
                            .size(drawn, tall)
                            .a11y_hidden(),
                    )
                    .children(live),
            ),
        )
        .child(figure)
}

/// The selected run, read out: where it stands, suite by suite, how reliable, and where to go.
fn inspector(
    s: &App,
    p: Paint,
    sc: &Scope,
    stand: &Standing,
    at: usize,
    w: f32,
    weak_rows: usize,
) -> El {
    let st = &s.pareto;
    let me = &sc.roster[at];
    let run = &s.data.runs[me.index];
    let pad = if w < STACK_AT { SIDE_PAD } else { ui::PAD };
    let inner = w - 2.0 * pad;
    let trade = tradeoff(st, &sc.roster, stand, at);
    let on_frontier = stand.frontier.contains(&at);

    let mut context = vec![ui::short_id(&run.id).to_owned()];
    if !run.harness.is_empty() {
        context.push(run.harness.clone());
    }
    if !run.mod_name.is_empty() && run.mod_name != "none" {
        context.push(run.mod_name.clone());
    }
    context.push(format!(
        "{} ago",
        ui::age(s.data.now_unix, run.started_unix)
    ));
    let title = row()
        .key("inspector-title")
        .w_full()
        .gap(10.0)
        .center_y()
        .child(
            text(model_name(run).to_owned())
                .role("heading")
                .level(2)
                .font(ui::title(p, 15.0))
                .color(p.text())
                .truncate()
                .shrink()
                .min_w(0.0),
        )
        .children(on_frontier.then(|| ui::dot(p.accent(), 6.0)))
        .child(
            text(context.join(" · "))
                .font(ui::fig(p, FIG))
                .color(p.muted())
                .truncate()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        );
    let callout = col()
        .w_full()
        .gap(3.0)
        .child(
            text(trade.line.clone())
                .key("tradeoff")
                .font(ui::sans(p, 13.5, 500.0))
                .color(p.text())
                .w_full()
                .wrap(),
        )
        .children(sc.narrow(me).map(|_| {
            text(format!(
                "Scored on {} of the {} tasks in scope · press s to compare suite by suite",
                me.total_tasks, sc.tasks
            ))
            .key("tradeoff-narrow")
            .font(ui::sans(p, 12.5, 400.0))
            .color(p.muted())
            .w_full()
            .wrap()
        }))
        .children(trade.next.clone().map(|next| {
            text(next)
                .key("tradeoff-next")
                .font(ui::sans(p, 12.5, 400.0))
                .color(p.muted())
                .w_full()
                .wrap()
        }));

    let mut suites = col().key("suite-rows").w_full();
    for (suite, _) in suite_counts(&s.data) {
        if run
            .trials
            .iter()
            .any(|t| s.data.suite_of(&t.rec.task_id) == suite)
        {
            suites = suites.child(suite_row(s, p, run, suite, inner));
        }
    }
    let legend = row()
        .gap(6.0)
        .center_y()
        .child(el().size(3.0, 10.0).fill(p.muted()).a11y_hidden())
        .child(ui::word(p, "pass", p.muted()))
        .child(el().w(4.0))
        .child(el().size(3.0, 10.0).fill(verdict(p).fail).a11y_hidden())
        .child(ui::word(p, "fail", p.muted()));

    let k = run.k.max(1);
    let mut facts = vec![format!("pass@1 {}", ui::rate(me.stats.pass_at_1))];
    if k > 1
        && let (Some(any), Some(all)) = (me.stats.pass_at_k, me.stats.pass_pow_k)
    {
        facts.push(format!("pass@{k} {}", ui::rate(any)));
        facts.push(format!("pass^{k} {}", ui::rate(all)));
    }
    let [lo, up] = me.stats.wilson;
    facts.push(format!("95% CI [{lo:.2}\u{2013}{up:.2}]"));

    let has_neighbor = trade.neighbor.is_some();
    let actions = row()
        .key("inspector-actions")
        .w_full()
        .gap(8.0)
        .center_y()
        .child(
            Button::new("Open run")
                .key("pareto-open")
                .size(ButtonSize::Small)
                .shortcut_caps(&["\u{21b5}"])
                .on_press_tx(|s: &mut App, tx: &mut Tx| {
                    on_key(s, Press::Enter, tx);
                })
                .build(p),
        )
        .child(
            Button::new("Diff vs neighbor")
                .key("pareto-diff")
                .size(ButtonSize::Small)
                .shortcut_caps(&["D"])
                .disabled(!has_neighbor)
                .help(match trade.neighbor {
                    Some(n) => format!("Compare against {}", sc.roster[n].label),
                    None => "No other completed run on the chart".to_owned(),
                })
                .on_press_tx(diff_neighbor)
                .build(p),
        );

    col()
        .key("inspector")
        .w(w)
        .px(pad)
        .pt(14.0)
        .pb(16.0)
        .gap(12.0)
        .child(title)
        .child(callout)
        .child(ui::section(
            p,
            "by-suite",
            if st.suite.is_some() {
                "By suite · press one to clear"
            } else {
                "By suite · press one to filter"
            },
            Some(legend),
            suites,
        ))
        .child(ui::section(
            p,
            "reliability",
            "Reliability",
            Some(ui::word(p, &me.attempts(), p.muted())),
            ui::dotted(p, &facts, p.text()),
        ))
        .children((weak_rows > 0).then(|| weakest(s, p, me, inner, weak_rows)))
        .child(actions)
}

/// The tasks the run fails most, worst first: each attempt a tick, and a press opens the trace.
fn weakest(s: &App, p: Paint, me: &Item, w: f32, most: usize) -> El {
    let v = verdict(p);
    let run = &s.data.runs[me.index];
    let mut tasks: Vec<(&str, u64, u64)> = tally(&me.run)
        .into_iter()
        .filter(|(_, (n, c))| c < n)
        .map(|(task, (n, c))| (task, c, n))
        .collect();
    tasks.sort_by(|a, b| {
        (a.1 * b.2)
            .cmp(&(b.1 * a.2))
            .then(b.2.cmp(&a.2))
            .then(a.0.cmp(b.0))
    });
    let failing = tasks.len();
    let trailing = (failing > 0).then(|| {
        ui::word(
            p,
            &if failing > most {
                format!("{most} of {failing} tasks")
            } else {
                plural(failing, "task")
            },
            p.muted(),
        )
    });
    let mut rows = col().key("weak-rows").w_full();
    if tasks.is_empty() {
        rows = rows.child(row().h(SUITE_ROW).center_y().child(ui::word(
            p,
            "Every scored attempt passed",
            p.muted(),
        )));
    }
    for (task, passed, scored) in tasks.into_iter().take(most) {
        let attempts: Vec<&Trial> = run.trials_for(task).map(|(_, t)| t).collect();
        let mut shape = Shape::new();
        let tall = 12.0;
        for (n, t) in attempts.iter().enumerate() {
            let x = n as f32 * 5.0 + 1.5;
            let (ink, from) = if t.live() && !s.offline() {
                (v.live, 0.0)
            } else if t.scored() && !t.passed() {
                (v.fail, 0.0)
            } else if t.passed() {
                (p.muted(), 0.0)
            } else {
                (p.spec.border_strong, tall - 5.0)
            };
            shape = shape.line([x, from], [x, tall], 3.0, LineCap::Butt, ink);
        }
        let ticks_w = (attempts.len() as f32 * 5.0 - 2.0).max(1.0);
        let (index, id) = (me.index, task.to_owned());
        rows = rows.child(
            ui::tactile(row(), p)
                .key(format!("weak-{task}"))
                .role("button")
                .label(format!(
                    "{task}: {passed} of {scored} attempts passed. Open its trace"
                ))
                .w_full()
                .h(SUITE_ROW)
                .gap(10.0)
                .center_y()
                .on_press(move |s: &mut App, tx: &mut Tx| {
                    let trial = s.data.runs.get(index).and_then(|r| r.representative(&id));
                    if let Some(trial) = trial {
                        s.select_run(index);
                        s.open_trial(index, trial, tx);
                    }
                })
                .child(
                    text(task.to_owned())
                        .font(ui::fig(p, NOTE))
                        .color(p.muted())
                        .truncate()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                )
                .child(
                    canvas(shape.view_box(ticks_w, tall))
                        .size(ticks_w, tall)
                        .a11y_hidden(),
                )
                .child(row().w(42.0).justify_end().child(ui::word(
                    p,
                    &format!("{passed}/{scored}"),
                    p.muted(),
                ))),
        );
    }
    let _ = w;
    ui::section(p, "weakest", "Where it fails", trailing, rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn demo() -> App {
        let mut app = App::demo();
        app.view = View::Pareto;
        app
    }

    fn runtime(app: App, size: (f32, f32)) -> rune::Runtime<App> {
        let mut rt = rune::Runtime::new(app, crate::app::view, size, rune::Env::new(true, 1.));
        rt.frame(0.);
        rt.frame(0.2);
        rt
    }

    fn rect(rt: &rune::Runtime<App>, key: &str) -> [f32; 4] {
        rt.elements()
            .iter()
            .find(|e| !e.exiting && e.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("{key} missing"))
            .rect
    }

    fn label_of(sc: &Scope, id: &str) -> String {
        sc.roster
            .iter()
            .find(|i| i.run.id == id)
            .unwrap()
            .label
            .clone()
    }

    #[test]
    fn labels_never_overlap_each_other_or_the_frame() {
        let frame = [0.0, 0.0, 600.0, 300.0];
        let points: Vec<_> = (0..12)
            .map(|i| {
                (
                    [40.0 + 45.0 * i as f32, 150.0 + (i % 3) as f32 * 9.0],
                    [120.0, 30.0],
                )
            })
            .collect();
        let spots = place(&points, frame, &[], &[]);
        let boxes: Vec<Rect> = spots
            .iter()
            .flatten()
            .map(|s| [s[0], s[1], 120.0, 30.0])
            .collect();
        assert!(boxes.len() >= 4);
        for (i, a) in boxes.iter().enumerate() {
            assert!(a[0] >= 0.0 && a[1] >= 0.0 && a[0] + a[2] <= 600.0 && a[1] + a[3] <= 300.0);
            for b in &boxes[i + 1..] {
                assert_eq!(overlap(*a, *b), 0.0);
            }
        }
    }

    #[test]
    fn a_crowded_label_gets_a_second_try() {
        // The first box takes the only row the second fits in, until the second goes first.
        let points = [
            ([150.0, 50.0], [100.0, 30.0]),
            ([170.0, 16.0], [130.0, 30.0]),
        ];
        let frame = [0.0, 0.0, 200.0, 120.0];
        assert!(
            place_all(&points, frame, &[], &[], &[])
                .iter()
                .all(Option::is_some)
        );
    }

    #[test]
    fn a_run_is_named_by_its_model_and_numbered_only_beside_a_namesake() {
        let d = crate::demo::dataset();
        let sc = scope(&d, &State::default());
        assert_eq!(label_of(&sc, "r-0417"), "deepseek-v4.1-flash");
        assert_eq!(label_of(&sc, "r-0419"), "claude-opus-5");
        assert_eq!(label_of(&sc, "r-0411"), "gpt-6.3-astra #0411");
        assert_eq!(label_of(&sc, "r-0418"), "gpt-6.3-astra #0418");
        // With its namesake out of scope the number goes too.
        let mut alone = crate::demo::dataset();
        alone.runs.retain(|r| r.id != "r-0418");
        assert_eq!(
            label_of(&scope(&alone, &State::default()), "r-0411"),
            "gpt-6.3-astra"
        );
    }

    #[test]
    fn sparse_runs_are_counted_and_single_task_runs_can_be_restored() {
        let mut d = crate::demo::dataset();
        let mut st = State::default();
        d.runs[0].trials.clear();
        d.runs[1].trials.truncate(1);
        let sc = scope(&d, &st);
        assert_eq!((sc.counts.unscored, sc.counts.singles), (1, 1));
        assert!(sc.roster.iter().all(|i| i.stats.tasks > 1));
        st.singles = true;
        assert_eq!(scope(&d, &st).roster.len(), sc.roster.len() + 1);
        // A lone one-task run is all there is, so it is never the thing left out.
        d.runs.truncate(2);
        assert_eq!(scope(&d, &State::default()).roster.len(), 1);
    }

    #[test]
    fn partial_runs_never_displace_completed_results() {
        let mut d = crate::demo::messy();
        let st = State::default();
        let sc = scope(&d, &st);
        let stand = standing(&sc.roster, &st);
        assert_eq!(selected(&st, &sc.roster), Some(0));
        assert_eq!(stand.frontier, vec![0]);
        assert!(sc.roster[0].complete());
        let cancelled = sc.roster.iter().find(|i| i.index == 2).unwrap();
        assert_eq!(cancelled.coverage(), "8/17");
        assert_eq!(cancelled.attempts(), "20/21 passed · 30 cancelled");
        assert!(!cancelled.complete());
        // Ranked after everything that finished, whatever it scored.
        let first_partial = sc.roster.iter().position(|i| !i.complete()).unwrap();
        assert!(sc.roster[first_partial..].iter().all(|i| !i.complete()));
        let off = State {
            partial: false,
            ..State::default()
        };
        assert!(scope(&d, &off).roster.iter().all(Item::complete));

        d.runs
            .retain(|r| r.live() || r.status == RunStatus::Cancelled);
        let sc = scope(&d, &st);
        assert!(standing(&sc.roster, &st).frontier.is_empty());
        for run in &mut d.runs {
            run.k = 4;
        }
        let high = State { y_axis: 2, ..st };
        let sc = scope(&d, &high);
        assert!(sc.roster.is_empty());
        assert_eq!(sc.counts.ineligible, 2);
    }

    #[test]
    fn the_frontier_climbs_and_leaves_the_oracle_out() {
        let d = crate::demo::dataset();
        let st = State::default();
        let sc = scope(&d, &st);
        assert_eq!(sc.oracle.len(), 1);
        assert_eq!(sc.roster.len() + sc.oracle.len(), d.runs.len());
        let stand = standing(&sc.roster, &st);
        assert_eq!(stand.frontier.len(), 3);
        for pair in stand.frontier.windows(2) {
            let (a, b) = (&sc.roster[pair[0]], &sc.roster[pair[1]]);
            assert!(a.y < b.y && a.x < b.x);
        }
        assert!(stand.frontier.iter().all(|&n| sc.roster[n].complete()));
        // Left to right on the chart is cheapest to dearest.
        assert!(
            stand
                .shown
                .windows(2)
                .all(|w| sc.roster[w[0]].x <= sc.roster[w[1]].x)
        );
    }

    #[test]
    fn a_suite_recomputes_the_frontier_the_roster_and_both_axes() {
        let mut d = crate::demo::dataset();
        let source = d
            .runs
            .iter()
            .position(|r| !r.live() && !is_oracle(r))
            .unwrap();
        let suite = d.suite_of(&d.runs[source].trials[0].rec.task_id).to_owned();
        d.runs[source].trials[0].rec.tokens_in = 12345;
        let mut expected = d.runs[source].clone();
        expected
            .trials
            .retain(|t| d.suite_of(&t.rec.task_id) == suite);
        assert!(expected.trials.len() < d.runs[source].trials.len());
        let stats = expected.stats();
        let mut st = State {
            suite: Some(suite),
            ..State::default()
        };
        for (x, value) in [
            stats.cost_per_task,
            stats.median_wall_ms as f64,
            tokens_per_task(&expected, &stats),
        ]
        .into_iter()
        .enumerate()
        {
            st.x_axis = x;
            for (y, rate) in [
                stats.pass_at_1,
                stats.pass_at_k.unwrap(),
                stats.pass_pow_k.unwrap(),
            ]
            .into_iter()
            .enumerate()
            {
                st.y_axis = y;
                let sc = scope(&d, &st);
                assert!(sc.roster.iter().all(|i| !is_oracle(&i.run)));
                let point = sc.roster.iter().find(|i| i.index == source).unwrap();
                assert_eq!((point.x, point.y), (value, rate));
                assert_eq!(point.total_tasks, 4);
                let [lo, hi] = point.ci.unwrap();
                assert!(lo <= rate && hi >= rate);
            }
        }
        // Each suite ranks the runs its own way.
        let whole = scope(&d, &State::default());
        let ranks: BTreeSet<Vec<usize>> = suite_counts(&d)
            .into_iter()
            .map(|(name, _)| {
                let st = State {
                    suite: Some(name.to_owned()),
                    ..State::default()
                };
                scope(&d, &st).roster.iter().map(|i| i.index).collect()
            })
            .collect();
        assert!(ranks.len() > 1);
        assert_eq!(whole.roster.len(), 5);
    }

    #[test]
    fn suites_are_counted_in_catalogue_order() {
        let d = crate::demo::dataset();
        assert_eq!(
            suite_counts(&d),
            [
                ("systems-hard", 4),
                ("perf-extreme", 4),
                ("git-review-loop", 3),
                ("debug-nightmare", 3),
                ("agent-craft", 3),
            ]
        );
    }

    #[test]
    fn the_tradeoff_reads_in_plain_words_for_every_standing() {
        let d = crate::demo::dataset();
        let st = State::default();
        let sc = scope(&d, &st);
        let stand = standing(&sc.roster, &st);
        let of = |id: &str| {
            let at = sc.roster.iter().position(|i| i.run.id == id).unwrap();
            tradeoff(&st, &sc.roster, &stand, at)
        };
        let top = of("r-0411");
        assert_eq!(
            top.line,
            "+37 pts over deepseek-v4.1-flash at 10.5\u{d7} cost ($0.087 \u{2192} $0.91)"
        );
        assert!(top.next.is_none());
        let cheapest = of("r-0416");
        assert_eq!(
            cheapest.line,
            "Cheapest model on the frontier · $0.046/task"
        );
        assert!(
            cheapest
                .next
                .as_deref()
                .unwrap()
                .starts_with("Next up: deepseek-v4.1-flash · +14 pts at 1.9\u{d7} cost")
        );
        let dominated = of("r-0418");
        assert_eq!(
            dominated.line,
            "Dominated by gpt-6.3-astra #0411 (\u{2212}3 pts, +8% cost)"
        );
        assert_eq!(
            dominated.neighbor.map(|n| sc.roster[n].run.id.as_str()),
            Some("r-0411")
        );
        assert_eq!(
            of("r-0419").line,
            "In progress · 14/17 tasks scored (not yet on completed frontier)"
        );

        // The same standing in the other currencies.
        let wall = State {
            x_axis: 1,
            ..State::default()
        };
        let sc = scope(&d, &wall);
        let stand = standing(&sc.roster, &wall);
        let first = stand.frontier[0];
        assert!(
            tradeoff(&wall, &sc.roster, &stand, first)
                .line
                .starts_with("Fastest model on the frontier · ")
        );
        // Hidden: said so, and nothing else claimed.
        let mut hidden = State::default();
        hidden.hidden.insert("r-0411".to_owned());
        let sc = scope(&d, &hidden);
        let stand = standing(&sc.roster, &hidden);
        let at = sc.roster.iter().position(|i| i.run.id == "r-0411").unwrap();
        assert!(
            tradeoff(&hidden, &sc.roster, &stand, at)
                .line
                .starts_with("Hidden from the chart")
        );
        assert_eq!(points(0.5, 0.5), "same score");
        assert_eq!(times(24.44), "24.4\u{d7}");
        assert_eq!(times(240.4), "240\u{d7}");
    }

    #[test]
    fn a_run_that_met_fewer_tasks_says_so_wherever_it_is_ranked() {
        let mut s = demo();
        // A four-task spot check beside seventeen-task sweeps.
        let suite = "systems-hard";
        let keep: Vec<String> = s
            .data
            .tasks
            .iter()
            .filter(|t| t.suite == suite)
            .map(|t| t.id.clone())
            .collect();
        let run = s.data.runs.iter_mut().find(|r| r.id == "r-0417").unwrap();
        run.trials.retain(|t| keep.contains(&t.rec.task_id));
        let sc = scope(&s.data, &s.pareto);
        let spot = sc.roster.iter().find(|i| i.run.id == "r-0417").unwrap();
        assert_eq!((sc.tasks, spot.total_tasks), (17, 4));
        assert_eq!(sc.narrow(spot).as_deref(), Some("4 tasks"));
        assert_eq!(
            point_lines(&s, &sc, spot),
            ["deepseek-v4.1-flash", "4 tasks of 17"]
        );
        let whole = sc.roster.iter().find(|i| i.run.id == "r-0411").unwrap();
        assert_eq!(sc.narrow(whole), None);
        // In its own suite it is a whole run again.
        s.pareto.suite = Some(suite.to_owned());
        let sc = scope(&s.data, &s.pareto);
        assert!(sc.roster.iter().all(|i| sc.narrow(i).is_none()));
    }

    #[test]
    fn hiding_a_run_takes_it_off_the_chart_and_redraws_the_frontier() {
        let d = crate::demo::dataset();
        let mut st = State::default();
        let all = scope(&d, &st);
        let before = standing(&all.roster, &st);
        st.hidden.insert("r-0411".to_owned());
        let sc = scope(&d, &st);
        let after = standing(&sc.roster, &st);
        // Still in the roster, off the chart, and its runner-up inherits the frontier.
        assert_eq!(sc.roster.len(), all.roster.len());
        assert_eq!(after.shown.len(), before.shown.len() - 1);
        let ids = |s: &Standing| -> Vec<&str> {
            s.frontier
                .iter()
                .map(|&n| sc.roster[n].run.id.as_str())
                .collect()
        };
        assert_eq!(ids(&before), ["r-0416", "r-0417", "r-0411"]);
        assert_eq!(ids(&after), ["r-0416", "r-0417", "r-0418"]);
    }

    #[test]
    fn every_key_does_its_one_thing() {
        use Press::*;
        let mut s = demo();
        let mut tx = Tx::default();
        let mut key = |s: &mut App, k: Press| assert!(on_key(s, k, &mut tx), "{k:?}");
        // Axes and scale.
        key(&mut s, Char('y'));
        key(&mut s, Char('y'));
        assert_eq!(s.pareto.y_axis, 2);
        key(&mut s, Char('Y'));
        assert_eq!(s.pareto.y_axis, 1);
        key(&mut s, Char('x'));
        assert_eq!(s.pareto.x_axis, 1);
        key(&mut s, Char('X'));
        key(&mut s, Char('X'));
        assert_eq!(s.pareto.x_axis, 2);
        assert!(s.pareto.log);
        key(&mut s, Char('L'));
        assert!(!s.pareto.log);
        // Suites, round and back.
        key(&mut s, Char('s'));
        assert_eq!(s.pareto.suite.as_deref(), Some("systems-hard"));
        key(&mut s, Char('S'));
        assert_eq!(s.pareto.suite, None);
        key(&mut s, Char('S'));
        assert_eq!(s.pareto.suite.as_deref(), Some("agent-craft"));
        key(&mut s, Char('s'));
        assert_eq!(s.pareto.suite, None);
        // More: every option, by keyboard alone.
        key(&mut s, Char('o'));
        for _ in 0..MORE.len() {
            key(&mut s, Enter);
            key(&mut s, Down);
        }
        assert_eq!(s.pareto.more, Some(0));
        key(&mut s, Up);
        key(&mut s, Char(' '));
        key(&mut s, Esc);
        let st = &s.pareto;
        assert!(st.more.is_none());
        assert!(!st.wilson && !st.oracle && !st.partial && !st.singles);
        // `h` and `l` stay with the selection, never the scale.
        assert!(!on_key(&mut s, Tab, &mut tx));
    }

    #[test]
    fn the_roster_and_the_axis_are_two_ways_through_the_same_runs() {
        use Press::*;
        let mut s = demo();
        let mut tx = Tx::default();
        let ranked: Vec<String> = scope(&s.data, &s.pareto)
            .roster
            .iter()
            .map(|i| i.run.id.clone())
            .collect();
        assert_eq!(ranked[0], "r-0411");
        // j walks the ranking to its end, and k back.
        for id in &ranked[1..] {
            assert!(on_key(&mut s, Down, &mut tx));
            assert_eq!(s.pareto.highlight.as_ref(), Some(id));
        }
        assert!(on_key(&mut s, Down, &mut tx));
        assert_eq!(s.pareto.highlight.as_ref(), ranked.last());
        assert!(on_key(&mut s, Home, &mut tx));
        assert_eq!(s.pareto.highlight.as_ref(), Some(&ranked[0]));
        // h and l walk the horizontal axis.
        assert!(on_key(&mut s, Left, &mut tx));
        assert_eq!(s.pareto.highlight.as_deref(), Some("r-0417"));
        assert!(on_key(&mut s, Left, &mut tx));
        assert_eq!(s.pareto.highlight.as_deref(), Some("r-0416"));
        assert!(on_key(&mut s, Left, &mut tx));
        assert_eq!(s.pareto.highlight.as_deref(), Some("r-0416"));
        for _ in 0..8 {
            assert!(on_key(&mut s, Right, &mut tx));
        }
        assert_eq!(s.pareto.highlight.as_deref(), Some("r-0419"));
        // Space hides it where it stands and shows it again; the arrows step round it.
        assert!(on_key(&mut s, Char(' '), &mut tx));
        assert!(s.pareto.hidden.contains("r-0419"));
        assert_eq!(s.pareto.highlight.as_deref(), Some("r-0419"));
        assert!(on_key(&mut s, Char(' '), &mut tx));
        assert!(s.pareto.hidden.is_empty());
    }

    #[test]
    fn d_opens_the_diff_against_the_frontier_neighbour() {
        let mut s = demo();
        let mut tx = Tx::default();
        let index = |s: &App, id: &str| s.data.run_index(id).unwrap();
        // The best run against the frontier run below it.
        assert!(on_key(&mut s, Press::Char('d'), &mut tx));
        assert_eq!(s.view, View::Diff);
        assert_eq!(
            (s.diff.a, s.diff.b),
            (index(&s, "r-0417"), index(&s, "r-0411"))
        );
        // A dominated run against the run that dominates it.
        s.view = View::Pareto;
        s.pareto.highlight = Some("r-0418".to_owned());
        assert!(on_key(&mut s, Press::Char('d'), &mut tx));
        assert_eq!(
            (s.diff.a, s.diff.b),
            (index(&s, "r-0411"), index(&s, "r-0418"))
        );
        // Nothing to compare: it says so and stays.
        let mut s = demo();
        s.data.runs.retain(|r| r.id == "r-0411");
        assert!(on_key(&mut s, Press::Char('d'), &mut tx));
        assert_eq!(s.view, View::Pareto);
    }

    #[test]
    fn a_single_point_still_draws_and_says_what_would_make_a_frontier() {
        let mut s = demo();
        s.data.runs.retain(|r| r.id == "r-0411" || is_oracle(r));
        let sc = scope(&s.data, &s.pareto);
        let stand = standing(&sc.roster, &s.pareto);
        assert_eq!(
            frontier_note(&s, &sc, &stand, 900.0),
            "1 completed run · run another model to draw a frontier"
        );
        assert_eq!(
            tradeoff(&s.pareto, &sc.roster, &stand, 0).line,
            "Only completed run on the chart · $0.91/task"
        );
        // With one-task runs left out, the note names the switch that brings them back.
        let mut s = demo();
        s.data.runs.retain(|r| !is_oracle(r) && !r.live());
        for r in s.data.runs.iter_mut().skip(1) {
            r.trials.truncate(1);
        }
        let sc = scope(&s.data, &s.pareto);
        let stand = standing(&sc.roster, &s.pareto);
        let note = frontier_note(&s, &sc, &stand, 900.0);
        assert!(note.starts_with("1 completed multi-task run"), "{note}");
        assert!(note.contains("Include 1-task runs in More [o]"), "{note}");
        let rt = runtime(s, crate::app::WINDOW);
        assert!(rect(&rt, "scatter")[2] > 300.0);
        assert!(rect(&rt, "frontier-note")[2] > 100.0);
    }

    #[test]
    fn the_plot_and_the_side_column_share_the_pane_and_stack_when_it_is_narrow() {
        for (size, stacked) in [
            ((1440., 900.), false),
            ((1280., 820.), false),
            ((960., 640.), true),
        ] {
            let rt = runtime(demo(), size);
            let head = rect(&rt, "pareto-head");
            let plot = rect(&rt, "scatter");
            let side = rect(&rt, "roster");
            let card = rect(&rt, "inspector");
            assert_eq!(plot[0], head[0] + ui::PAD, "{size:?}");
            if stacked {
                assert!(side[1] >= plot[1] + plot[3], "{size:?}");
                assert!(card[1] >= side[1] + side[3], "{size:?}");
                assert_eq!(side[2], head[2]);
            } else {
                // Side by side: the plot gets the larger share, and nothing overlaps.
                assert!(plot[0] + plot[2] <= side[0], "{size:?}");
                assert!(plot[2] > side[2] * 1.3, "{size:?}");
                assert!(card[1] >= side[1] + side[3], "{size:?}");
                assert!((side[0] + side[2] - head[0] - head[2]).abs() < 0.5);
                assert!(card[1] + card[3] <= size.1, "{size:?} inspector is cut off");
            }
        }
    }

    #[test]
    fn no_axis_tick_stands_within_reach_of_the_crosshair_readout() {
        for id in ["r-0411", "r-0418", "r-0417", "r-0416"] {
            for log in [true, false] {
                let mut app = demo();
                app.pareto.highlight = Some(id.to_owned());
                app.pareto.log = log;
                let rt = runtime(app, crate::app::WINDOW);
                let els = rt.elements();
                let plot = els
                    .iter()
                    .find(|e| e.key.as_deref() == Some("scatter"))
                    .unwrap();
                let inside: Vec<_> = els
                    .iter()
                    .filter(|e| {
                        e.path.starts_with(&plot.path) && e.text.is_some() && e.key.is_none()
                    })
                    .collect();
                let (ry, rx) = (rect(&rt, "readout-y"), rect(&rt, "readout-x"));
                for e in inside {
                    let t = e.text.as_deref().unwrap();
                    let centre = [e.rect[0] + e.rect[2] / 2.0, e.rect[1] + e.rect[3] / 2.0];
                    if t.ends_with('%') && e.rect[0] < ry[0] + ry[2] {
                        let gap = (centre[1] - ry[1] - ry[3] / 2.0).abs();
                        assert!(gap >= TICK_CLEAR, "{id} {t} is {gap} from the y readout");
                    }
                    if t.starts_with('$') && (e.rect[1] - rx[1]).abs() < 1.0 {
                        let gap = (centre[0] - rx[0] - rx[2] / 2.0).abs();
                        assert!(gap >= TICK_CLEAR, "{id} {t} is {gap} from the x readout");
                    }
                }
            }
        }
    }

    #[test]
    fn every_attempt_is_one_tick_in_its_suite() {
        let rt = runtime(demo(), crate::app::WINDOW);
        let d = &rt.state.data;
        let run = d.runs.iter().find(|r| r.id == "r-0411").unwrap();
        for (suite, tasks) in suite_counts(d) {
            let n = run
                .trials
                .iter()
                .filter(|t| d.suite_of(&t.rec.task_id) == suite)
                .count();
            assert_eq!(n, tasks * 3, "{suite}");
            let row = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(&format!("suite-row-{suite}")))
                .unwrap();
            let units = rt
                .elements()
                .into_iter()
                .find(|e| e.path.starts_with(&row.path) && e.key.as_deref() == Some("units"))
                .unwrap();
            assert_eq!(
                units.label.as_deref(),
                Some(format!("{n} attempts").as_str())
            );
            // 3 wide on a pitch of 5, a gap of 4 between tasks.
            let want = n as f32 * 5.0 - 2.0 + (tasks - 1) as f32 * 4.0;
            assert!(
                (units.rect[2] - want).abs() < 0.5,
                "{suite} {}",
                units.rect[2]
            );
        }
    }

    #[test]
    fn every_shape_of_data_draws() {
        let p = crate::theme::instrument(true, rune_ui::Density::Compact, 2.0);
        let draw = |edit: &dyn Fn(&mut App)| {
            let mut s = App::demo();
            edit(&mut s);
            for linear in [false, true] {
                for x in 0..X.len() {
                    for y in 0..Y.len() {
                        s.pareto.log = !linear;
                        s.pareto.x_axis = x;
                        s.pareto.y_axis = y;
                        let _ = view(&s, p);
                        let _ = hints(&s);
                    }
                }
            }
        };
        draw(&|_| {});
        draw(&|s| s.data = Dataset::default());
        draw(&|s| s.data.runs.truncate(1));
        draw(&|s| s.data.runs.retain(is_oracle));
        draw(&|s| s.data.runs.retain(|r| !is_oracle(r)));
        draw(&|s| s.data.tasks.clear());
        draw(&|s| s.data.runs.iter_mut().for_each(|r| r.trials.clear()));
        draw(&|s| s.data.runs[1].trials.clear());
        draw(&|s| s.data.runs[1].trials.truncate(1));
        draw(&|s| s.pareto.highlight = Some("gone".into()));
        draw(&|s| s.pareto.suite = Some("perf-extreme".into()));
        draw(&|s| s.pareto.suite = Some("gone".into()));
        draw(&|s| s.pareto.more = Some(2));
        draw(&|s| {
            s.pareto.hidden = s.data.runs.iter().map(|r| r.id.clone()).collect();
        });
        draw(&|s| s.win.set((960.0, 640.0)));
        draw(&|s| {
            for t in s.data.runs.iter_mut().skip(2).flat_map(|r| &mut r.trials) {
                t.rec.cost_usd = 0.0;
            }
        });
        draw(&|s| {
            let runs = s.data.runs.clone();
            for n in 0..8 {
                s.data.runs.extend(runs.iter().cloned().map(|mut r| {
                    r.id = format!("{}-{n}", r.id);
                    r
                }));
            }
        });
    }

    #[test]
    fn ticks_read_as_money_time_and_tokens() {
        assert_eq!(tick_usd(0.05), "$0.05");
        assert_eq!(tick_usd(0.005), "$0.005");
        assert_eq!(tick_usd(0.5), "$0.50");
        assert_eq!(tick_usd(2.0), "$2.00");
        assert_eq!(tick_usd(20.0), "$20.00");
        assert_eq!(time_tick(30_000.0), "30 s");
        assert_eq!(time_tick(300_000.0), "5 min");
        assert_eq!(time_tick(90_000.0), "1m 30s");
        assert_eq!(time_tick(7_200_000.0), "2 h");
        assert_eq!(tokens(812.0), "812");
        assert_eq!(tokens(41_230.0), "41.2k");
        assert_eq!(tokens(1_250_000.0), "1.25M");
        let axis = Axis {
            lo: 140_000.0,
            hi: 560_000.0,
            log: true,
            from: 0.0,
            to: 400.0,
        };
        assert_eq!(time_ticks(&axis), [180_000.0, 300_000.0]);
    }
}
