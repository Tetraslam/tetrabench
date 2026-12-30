//! Run Diff Lab: a baseline and a candidate, task by task. Did B regress, is it more than
//! noise, and which tasks flipped.

mod estimate;
use estimate::{Estimate, Metric};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;

use rune::{Color, El, ScrollSpec, Tx, col, el, row, text};
use rune_ui::{EmptyState, Paint, ScrubNumber, Segmented, icons, interact, ornament};
use tb_core::{GateResult, RunDiff, TaskDiff, TaskFlip, TaskOutcome, TrialStatus, Verdict};

use super::Hint;
use crate::app::{App, Press};
use crate::data::{Dataset, Run, Trial};

use crate::ui::{self, PAD};

const SCRUB: &str = "diff-samples";
const LEVELS: [usize; 3] = [90, 95, 99];
const FILTERS: [&str; 6] = [
    "All",
    "Flips",
    "Regressed",
    "Improved",
    "Rate changes",
    "Unchanged",
];
struct Controls {
    option: Option<usize>,
    picker: Option<(bool, usize)>,
    samples: ScrubNumber,
    confidence: usize,
    metric: Metric,
    filter: usize,
}
impl Default for Controls {
    fn default() -> Self {
        Self {
            option: None,
            picker: None,
            samples: ScrubNumber::new(10_000., 1_000., 50_000., 250.)
                .expect("valid bootstrap range")
                .decimals(0),
            confidence: 1,
            metric: Metric::Rate,
            filter: 0,
        }
    }
}
impl Controls {
    fn visible(&self, g: usize) -> bool {
        match self.filter {
            0 => true,
            1 => g < 2,
            n => n == g + 2,
        }
    }
}

/// Fixed, so the same pair of runs always reads the same interval.
const SEED: u64 = 0x7e7a_be7c;

const SCROLL: &str = "diff-scroll";
/// The cursor's place on the summary row of the unchanged tasks. No task id has a colon.
const UNCHANGED: &str = "group:unchanged";
const EXCLUDED: &str = "group:excluded";
const MINUS: &str = "\u{2212}";

const COL_TASK: f32 = 224.0;
/// Below this pane width run and attempt details are abbreviated.
const ROOMY_AT: f32 = 900.0;
/// Below this pane width the two sides of an inspection stack.
const SIDE_BY_SIDE_AT: f32 = 640.0;
const FLIP_H: f32 = 40.0;
const COL_PASS: f32 = 54.0;
const COL_COST: f32 = 82.0;
const COL_WALL: f32 = 86.0;
const COL_GAP: f32 = 12.0;
/// Few enough that an open comparison leaves the other flips in sight.
const DIFF_LINES: usize = 8;
const GROUP_H: f32 = 38.0;
const HEAD_H: f32 = 32.0;

/// Which row's evidence is on show.
#[derive(Clone, Debug, Default, PartialEq)]
enum Open {
    /// The first regression, or the largest rate change if no verdict flipped.
    #[default]
    Auto,
    None,
    Task(String),
}

/// What a comparison was computed from. A live run gains scored trials without changing its id.
#[derive(Clone, Debug, PartialEq)]
struct PairKey {
    a: String,
    b: String,
    observations: (u64, u64),
    samples: usize,
    level: usize,
    metric: Metric,
}

/// One computed comparison, with its tasks in the order the table lists them.
struct Lab {
    key: PairKey,
    diff: RunDiff,
    estimate: Estimate,
    groups: [Vec<usize>; 4],
}

impl Lab {
    fn compute(key: PairKey, a: &Run, b: &Run) -> Self {
        // Build the task pairs once. Only bootstrap the selected metric.
        let diff = RunDiff::compute(&a.records(), &b.records(), 0, SEED);
        let estimate = Estimate::compute(a, b, &diff, key.metric, key.samples, key.level);
        let mut groups: [Vec<usize>; 4] = Default::default();
        for (i, t) in diff.tasks.iter().enumerate() {
            groups[match t.flip {
                TaskFlip::Regression => 0,
                TaskFlip::Improvement => 1,
                _ if t.a.pass_rate() != t.b.pass_rate() => 2,
                TaskFlip::UnchangedPass | TaskFlip::UnchangedFail => 3,
            }]
            .push(i);
        }
        let moved = |i: usize| {
            diff.tasks
                .get(i)
                .map_or(0.0, |t| (t.b.pass_rate() - t.a.pass_rate()).abs())
        };
        for flips in &mut groups {
            flips.sort_by(|&x, &y| moved(y).total_cmp(&moved(x)));
        }
        Self {
            key,
            diff,
            groups,
            estimate,
        }
    }

    fn group(&self, g: usize) -> impl Iterator<Item = &str> {
        self.groups[g]
            .iter()
            .filter_map(|&i| self.diff.tasks.get(i))
            .map(|t| t.task_id.as_str())
    }

    /// Where the cursor can stand, top to bottom: the flips, the unchanged tasks' summary row,
    /// and those tasks themselves while it is open.
    fn stops(&self, unchanged: bool, controls: &Controls) -> Vec<&str> {
        let mut out: Vec<&str> = (0..3)
            .filter(|&g| controls.visible(g))
            .flat_map(|g| self.group(g))
            .collect();
        if controls.visible(3) && !self.groups[3].is_empty() {
            out.push(UNCHANGED);
            if unchanged {
                out.extend(self.group(3));
            }
        }
        if controls.filter == 0 && self.excluded() > 0 {
            out.push(EXCLUDED);
        }
        out
    }

    fn excluded(&self) -> usize {
        self.diff.only_in_a.len() + self.diff.only_in_b.len()
    }

    fn first_regression(&self) -> Option<&str> {
        self.groups[0]
            .first()
            .and_then(|&i| self.diff.tasks.get(i))
            .map(|t| t.task_id.as_str())
    }

    fn rate_shift(&self) -> Option<&str> {
        if self.diff.regressions + self.diff.improvements > 0 {
            return None;
        }
        self.group(2).next()
    }
}

#[derive(Default)]
pub struct State {
    controls: Controls,
    pub a: usize,
    pub b: usize,
    /// Manual comparisons stay pinned even if more results arrive.
    picked: bool,
    /// The task under the cursor; the first listed when unset or gone.
    cursor: Option<String>,
    open: Open,
    trace: Option<bool>,
    unchanged: bool,
    excluded: bool,
    /// Heights as last laid out: the table with its head and foot, and the open comparison.
    table_h: f32,
    panel_h: f32,
    cache: RefCell<Option<Rc<Lab>>>,
}

impl State {
    pub fn tick(&mut self, tx: &mut Tx) -> bool {
        rune_ui::Tickable::tick(&mut self.controls.samples, tx.clock(), tx)
    }

    pub fn set(&mut self, a: usize, b: usize) {
        self.controls.picker = None;
        self.a = a;
        self.b = b;
        self.picked = true;
        self.cursor = None;
        self.open = Open::Auto;
        self.trace = None;
        self.unchanged = false;
        self.excluded = false;
        self.cache.replace(None);
    }

    fn stops<'a>(&self, lab: &'a Lab) -> Vec<&'a str> {
        lab.stops(self.unchanged, &self.controls)
    }

    fn cursor<'a>(&self, lab: &'a Lab) -> Option<&'a str> {
        let stops = self.stops(lab);
        stops
            .iter()
            .find(|t| Some(**t) == self.cursor.as_deref())
            .or_else(|| stops.first())
            .copied()
    }

    fn opened<'a>(&'a self, lab: &'a Lab) -> Option<&'a str> {
        match &self.open {
            Open::Auto => lab
                .first_regression()
                .filter(|_| self.controls.visible(0))
                .or_else(|| lab.rate_shift().filter(|_| self.controls.visible(2))),
            Open::None => None,
            Open::Task(t) => Some(t),
        }
    }
}

fn roomy(s: &App) -> bool {
    s.pane_w() >= ROOMY_AT
}

fn pair(s: &App) -> Option<(&Run, &Run)> {
    Some((s.data.runs.get(s.diff.a)?, s.data.runs.get(s.diff.b)?))
}

/// The comparison on screen, computed once per pair and per newly scored trial.
fn lab(s: &App) -> Option<Rc<Lab>> {
    let (a, b) = pair(s)?;
    let observations = |r: &Run| {
        let mut hash = DefaultHasher::new();
        for t in &r.trials {
            (
                &t.rec.task_id,
                t.scored(),
                t.passed(),
                t.wall_ms(),
                t.rec.cost_usd.to_bits(),
            )
                .hash(&mut hash);
        }
        hash.finish()
    };
    let controls = &s.diff.controls;
    // Drag previews update the field, not a 50,000-sample calculation per frame.
    let samples = if controls.samples.is_busy() {
        s.diff
            .cache
            .borrow()
            .as_ref()
            .map_or(10_000, |lab| lab.key.samples)
    } else {
        controls.samples.value().round() as usize
    };
    let key = PairKey {
        a: a.id.clone(),
        b: b.id.clone(),
        observations: (observations(a), observations(b)),
        samples,
        level: LEVELS[controls.confidence],
        metric: controls.metric,
    };
    if let Some(hit) = s.diff.cache.borrow().as_ref().filter(|l| l.key == key) {
        return Some(hit.clone());
    }
    let fresh = Rc::new(Lab::compute(key, a, b));
    s.diff.cache.replace(Some(fresh.clone()));
    Some(fresh)
}

fn scored_tasks(run: &Run) -> BTreeSet<&str> {
    run.trials
        .iter()
        .filter(|t| t.scored())
        .map(|t| t.rec.task_id.as_str())
        .collect()
}

/// Keep the selected candidate, even before its first score. Only the peer
/// needs scores in that case; the Lab still reports zero paired observations.
pub fn best_peer(data: &Dataset, run: usize) -> Option<usize> {
    let selected = data.runs.get(run)?;
    let mut tasks = scored_tasks(selected);
    if tasks.is_empty() {
        tasks.extend(selected.trials.iter().map(|t| t.rec.task_id.as_str()));
    }
    data.runs
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != run)
        .filter_map(|(i, peer)| {
            let shared = scored_tasks(peer).intersection(&tasks).count();
            (shared > 0).then_some((
                (
                    shared,
                    peer.model == selected.model,
                    peer.started_unix <= selected.started_unix,
                    !peer.live(),
                    peer.started_unix,
                ),
                i,
            ))
        })
        .max_by_key(|&(rank, _)| rank)
        .map(|(_, i)| i)
}

/// Match the unit of the bootstrap: distinct scored tasks, not attempts.
/// On ties prefer finished, same-model comparisons, then the newest pair.
fn latest_pair(data: &Dataset) -> Option<(usize, usize)> {
    let mut runs: Vec<_> = data
        .runs
        .iter()
        .enumerate()
        .map(|(i, r)| (i, r, scored_tasks(r)))
        .collect();
    runs.sort_by_key(|(_, r, _)| std::cmp::Reverse(r.started_unix));
    let mut best = None;
    for (pos, (b, candidate, right)) in runs.iter().enumerate() {
        for (a, base, left) in &runs[pos + 1..] {
            let rank = (
                left.intersection(right).count(),
                !base.live() && !candidate.live(),
                base.model == candidate.model,
                candidate.started_unix,
                base.started_unix,
            );
            if best.is_none_or(|(prev, _)| rank > prev) {
                best = Some((rank, (*a, *b)));
            }
        }
    }
    best.map(|(_, pair)| pair)
}

pub fn settle(s: &mut App) {
    // A refresh can reorder runs: follow the pair on screen by id, not by position.
    let ids = s
        .diff
        .cache
        .borrow()
        .as_ref()
        .map(|l| (l.key.a.clone(), l.key.b.clone()));
    if let Some((a, b)) = ids {
        if let (Some(a), Some(b)) = (s.data.run_index(&a), s.data.run_index(&b)) {
            s.diff.a = a;
            s.diff.b = b;
            if s.diff.picked
                || s.diff
                    .cache
                    .borrow()
                    .as_ref()
                    .is_some_and(|lab| lab.diff.tasks.len() > 1)
            {
                return;
            }
        } else {
            s.diff.picked = false;
        }
    }
    let n = s.data.runs.len();
    let valid = s.diff.a < n && s.diff.b < n;
    if valid && s.diff.picked {
        return;
    }
    match latest_pair(&s.data) {
        Some((a, b)) if (a, b) != (s.diff.a, s.diff.b) => {
            s.diff.set(a, b);
            s.diff.picked = false;
        }
        Some(_) => {}
        None => s.diff = State::default(),
    }
}

/// Puts the next run along in a slot.
fn cycle(s: &mut App, candidate: bool, by: isize) {
    let n = s.data.runs.len() as isize;
    if n == 0 {
        return;
    }
    let next = |at: usize| (at as isize + by).rem_euclid(n) as usize;
    let (a, b) = (s.diff.a, s.diff.b);
    if candidate {
        s.diff.set(a, next(b));
    } else {
        s.diff.set(next(a), b);
    }
}

fn swap(s: &mut App) {
    let (a, b) = (s.diff.a, s.diff.b);
    s.diff.set(b, a);
}

/// Opens or closes a task's inspection, and keeps the row and what opened under it in view.
fn toggle(s: &mut App, task: &str, tx: &mut Tx) {
    let Some(lab) = lab(s) else { return };
    let open = s.diff.opened(&lab) == Some(task);
    s.diff.trace = None;
    s.diff.cursor = Some(task.to_owned());
    s.diff.open = if open {
        Open::None
    } else {
        Open::Task(task.to_owned())
    };
    tx.instant();
    tx.scroll_into_view_in(SCROLL, format!("item-{task}"));
    // An inspection taller than the list would push its own row out of sight.
    tx.scroll_into_view_in(SCROLL, format!("row-{task}"));
}

/// Lists the unchanged tasks, or folds them back into their summary row.
fn toggle_unchanged(s: &mut App, tx: &mut Tx) {
    let Some(lab) = lab(s) else { return };
    s.diff.trace = None;
    let open = !s.diff.unchanged;
    s.diff.unchanged = open;
    s.diff.cursor = Some(UNCHANGED.to_owned());
    tx.instant();
    // Bring the first of them up over the pinned row, so opening it is seen to do something.
    if let Some(first) = lab.group(3).next().filter(|_| open) {
        tx.scroll_into_view_in(SCROLL, format!("item-{first}"));
    }
}

fn toggle_excluded(s: &mut App, tx: &mut Tx) {
    s.diff.trace = None;
    s.diff.excluded = !s.diff.excluded;
    s.diff.cursor = Some(EXCLUDED.to_owned());
    tx.instant();
    if s.diff.excluded {
        tx.scroll_into_view_in(SCROLL, "excluded");
    }
}

fn open_side(s: &mut App, task: &str, candidate: bool, tx: &mut Tx) {
    let at = if candidate { s.diff.b } else { s.diff.a };
    if let Some(trial) = s.data.runs.get(at).and_then(|r| attempt_index(r, task)) {
        s.open_trial(at, trial, tx);
    }
}

fn filter(s: &mut App, i: usize, tx: &mut Tx) {
    s.diff.controls.filter = i;
    s.diff.cursor = None;
    s.diff.trace = None;
    s.diff.open = Open::Auto;
    s.diff.unchanged = i == 5;
    tx.instant();
}

fn choose(s: &mut App, candidate: bool, index: usize) {
    if candidate {
        s.diff.set(s.diff.a, index);
    } else {
        s.diff.set(index, s.diff.b);
    }
}

fn options_key(s: &mut App, press: Press, tx: &mut Tx) -> bool {
    let c = &mut s.diff.controls;
    if press == Press::Char('o') {
        c.option = c.option.is_none().then_some(0);
        c.picker = None;
        s.diff.trace = None;
        tx.blur();
        return true;
    }
    let Some(i) = c.option else { return false };
    if let Some((candidate, at)) = c.picker {
        let n = s.data.runs.len();
        let to = match press {
            Press::Down | Press::Right | Press::Tab => (at + 1) % n,
            Press::Up | Press::Left => (at + n - 1) % n,
            Press::Home => 0,
            Press::End => n - 1,
            Press::Enter | Press::Esc => {
                c.picker = None;
                if press == Press::Enter && at < n {
                    choose(s, candidate, at);
                }
                tx.blur();
                return true;
            }
            _ => return false,
        };
        c.picker = Some((candidate, to));
        tx.scroll_into_view_in(
            "run-list",
            format!("run-{}-option-{to}", usize::from(candidate)),
        );
        return true;
    }
    let step = |at: usize, n: usize| {
        if press == Press::Left {
            (at + n - 1) % n
        } else {
            (at + 1) % n
        }
    };
    match press {
        Press::Esc => {
            c.option = None;
            tx.blur();
        }
        Press::Down | Press::Tab => c.option = Some((i + 1) % 7),
        Press::Up => c.option = Some((i + 6) % 7),
        Press::Left | Press::Right | Press::Enter => match i {
            0 | 2 if press == Press::Enter => {
                let index = if i == 0 { s.diff.a } else { s.diff.b };
                c.picker = Some((i == 2, index));
                tx.scroll_into_view_in("run-list", format!("run-{}-option-{index}", i / 2));
            }
            0 | 2 => cycle(s, i == 2, if press == Press::Left { -1 } else { 1 }),
            1 => swap(s),
            3 => c.metric = Metric::ALL[step(c.metric as usize, Metric::ALL.len())],
            4 => c
                .samples
                .set(c.samples.value() + if press == Press::Left { -250. } else { 250. }),
            5 => c.confidence = step(c.confidence, LEVELS.len()),
            _ => {
                let next = step(c.filter, FILTERS.len());
                filter(s, next, tx);
            }
        },
        _ => return false,
    }
    tx.instant();
    true
}

pub fn on_key(s: &mut App, press: Press, tx: &mut Tx) -> bool {
    if s.diff.controls.samples.is_busy() || s.data.runs.len() < 2 {
        return false;
    }
    if press == Press::Char('o')
        || (s.diff.controls.option.is_some()
            && !matches!(press, Press::Char('[' | ']' | 'a' | 'b' | 'A' | 'B' | 's')))
    {
        return options_key(s, press, tx);
    }
    let Some(lab) = lab(s) else {
        return false;
    };
    let cursor = s.diff.cursor(&lab).map(str::to_owned);
    let step = |by: isize| {
        let rows = s.diff.stops(&lab);
        let at = rows
            .iter()
            .position(|t| Some(*t) == cursor.as_deref())
            .unwrap_or(0);
        let to = at
            .saturating_add_signed(by)
            .min(rows.len().saturating_sub(1));
        rows.get(to).map(|t| (*t).to_owned())
    };
    let moved = match press {
        Press::Tab | Press::Left | Press::Right => {
            if let Some(task) = cursor.filter(|t| !matches!(t.as_str(), UNCHANGED | EXCLUDED)) {
                if s.diff.opened(&lab) != Some(&task) {
                    toggle(s, &task, tx);
                }
                s.diff.trace = match press {
                    Press::Left => Some(false),
                    Press::Right => Some(true),
                    _ => match s.diff.trace {
                        None => Some(false),
                        Some(false) => Some(true),
                        Some(true) => None,
                    },
                };
                tx.scroll_into_view_in(SCROLL, format!("panel-{task}"));
            } else if press == Press::Tab {
                return options_key(s, Press::Char('o'), tx);
            }
            return true;
        }
        Press::Enter if s.diff.trace.is_some() => {
            if let (Some(task), Some(side)) = (cursor, s.diff.trace.take()) {
                open_side(s, &task, side, tx);
            }
            return true;
        }
        Press::Down => step(1),
        Press::Up => step(-1),
        Press::Home => step(isize::MIN),
        Press::End => step(isize::MAX),
        Press::Enter => {
            match cursor {
                Some(row) if row == UNCHANGED => toggle_unchanged(s, tx),
                Some(row) if row == EXCLUDED => toggle_excluded(s, tx),
                Some(task) => toggle(s, &task, tx),
                None => {}
            }
            return true;
        }
        Press::Esc => {
            tx.blur();
            if s.diff.trace.take().is_some() {
                return true;
            }
            if s.diff.opened(&lab).is_none() {
                return false;
            }
            s.diff.open = Open::None;
            tx.instant();
            return true;
        }
        Press::Char(c @ ('[' | ']')) => {
            if let Some(task) = cursor {
                open_side(s, &task, c == ']', tx);
            }
            return true;
        }
        Press::Char(c @ ('a' | 'A' | 'b' | 'B')) => {
            let by = if c.is_ascii_lowercase() { 1 } else { -1 };
            cycle(s, c.eq_ignore_ascii_case(&'b'), by);
            tx.instant();
            return true;
        }
        Press::Char('s') => {
            swap(s);
            tx.instant();
            return true;
        }
        _ => return false,
    };
    if let Some(task) = moved {
        tx.instant();
        let key = match task.as_str() {
            EXCLUDED => "excluded".to_owned(),
            UNCHANGED => "unchanged".to_owned(),
            _ => format!("row-{task}"),
        };
        tx.scroll_into_view_in(SCROLL, key);
        s.diff.trace = None;
        s.diff.cursor = Some(task);
    }
    true
}

pub fn hints(s: &App) -> Vec<Hint> {
    if s.data.runs.len() < 2 {
        return vec![];
    }
    if s.diff.controls.picker.is_some() {
        return vec![
            (&["j", "k"], "run"),
            (&["Enter"], "choose"),
            (&["Esc"], "cancel"),
        ];
    }
    if s.diff.trace.is_some() {
        return vec![
            (&["h", "l"], "side"),
            (&["Enter"], "open trace"),
            (&["Esc"], "rows"),
        ];
    }
    if s.diff.controls.option.is_some() {
        return vec![
            (&["Tab"], "next option"),
            (&["h", "l"], "adjust"),
            (&["Enter"], "choose"),
            (&["Esc"], "close"),
        ];
    }
    let on_summary =
        lab(s).is_some_and(|l| matches!(s.diff.cursor(&l), Some(UNCHANGED | EXCLUDED)));
    vec![
        (
            &["\u{21b5}"],
            if on_summary {
                "show or fold"
            } else {
                "inspect"
            },
        ),
        (&["a", "b"], "pick runs"),
        (&["o"], "options"),
        (&["[", "]"], "trace A/B"),
    ]
}

pub fn view(s: &App, p: Paint) -> El {
    let page = col().key("diff").w_full().h_full().min_w(0.0).min_h(0.0);
    let two = s.data.runs.len() > 1;
    let (Some((a, b)), Some(lab), true) = (pair(s), lab(s), two) else {
        return page.child(centred(needs_two(p)));
    };
    let pair = col()
        .w_full()
        .child(pair_bar(s, p, a, b))
        .children(s.diff.controls.option.map(|_| controls(s, p)))
        .children(
            s.diff
                .controls
                .picker
                .map(|(candidate, at)| run_list(s, p, candidate, at)),
        )
        .child(ui::hrule(p));
    if lab.diff.tasks.is_empty() {
        return page.child(pair).child(centred(
            EmptyState::new(
                "diff-disjoint",
                &icons::LAYOUT_RIGHT,
                "No shared scored tasks",
            )
            .description(format!(
                "A ({}): {} scored · B ({}): {} scored. Press a or b to pick another run.",
                a.status,
                lab.diff.only_in_a.len(),
                b.status,
                lab.diff.only_in_b.len(),
            ))
            .build(p),
        ));
    }
    let mut coverage = format!(
        "{} weighted equally",
        plural(lab.diff.tasks.len(), "shared task", "shared tasks")
    );
    if lab.excluded() > 0 {
        coverage.push_str(&format!(
            " · {} excluded (A only: {}, B only: {})",
            lab.excluded(),
            lab.diff.only_in_a.len(),
            lab.diff.only_in_b.len()
        ));
    }
    page.child(
        col()
            .key("diff-header")
            .w_full()
            .px(PAD)
            .pt(PAD)
            .pb(12.)
            .gap(8.0)
            .child(finding(p, a, b, &lab))
            .child(ui::word(p, &coverage, p.muted()).truncate())
            .child(deltas(s, p, a, b, &lab)),
    )
    .child(pair)
    .child(table(s, p, a, b, &lab))
}

fn centred(inner: El) -> El {
    col().w_full().grow(1.0).min_h(0.0).center().child(inner)
}

fn needs_two(p: Paint) -> El {
    EmptyState::new("diff-empty", &icons::LAYOUT_RIGHT, "Diff needs two runs")
        .description("Run a suite twice, then compare the second run against the first.")
        .action(ui::code(p, "diff-cmd", "tb run @systems-hard -k 3", None, p.text()).w(300.0))
        .build(p)
}

// ---- the pair ----------------------------------------------------------------------------

fn focus(p: Paint, c: &Controls, i: usize, control: El) -> El {
    let ink = if c.option == Some(i) {
        p.accent()
    } else {
        p.spec.border.alpha(0.)
    };
    row()
        .pb(3.)
        .border_sides([0., 0., 2., 0.], ink)
        .child(control)
}

fn controls(s: &App, p: Paint) -> El {
    let c = &s.diff.controls;
    let values = row()
        .center_y()
        .gap(12.)
        .child(focus(
            p,
            c,
            3,
            Segmented::new(
                "diff-metric",
                &["Rate", "Cost", "Wall"],
                Some(c.metric as usize),
            )
            .label("Bootstrap metric")
            .compact(true)
            .on_pick(|s: &mut App, i, _| {
                s.diff.controls.option = Some(3);
                s.diff.controls.picker = None;
                s.diff.controls.metric = Metric::ALL[i];
            })
            .build(p),
        ))
        .child(ui::word(p, "Samples", p.muted()))
        .child(focus(
            p,
            c,
            4,
            c.samples
                .build(p, SCRUB, "Bootstrap samples", |s: &mut App| {
                    &mut s.diff.controls.samples
                })
                .w(92.),
        ))
        .child(focus(
            p,
            c,
            5,
            Segmented::new("diff-ci", &["90%", "95%", "99%"], Some(c.confidence))
                .label("Confidence level")
                .compact(true)
                .on_pick(|s: &mut App, i, _| {
                    s.diff.controls.option = Some(5);
                    s.diff.controls.picker = None;
                    s.diff.controls.confidence = i;
                })
                .build(p),
        ));
    let filters = Segmented::new("diff-filter", &FILTERS, Some(c.filter))
        .compact(true)
        .label("Show tasks")
        .on_pick(|s: &mut App, i, tx| {
            s.diff.controls.option = Some(6);
            s.diff.controls.picker = None;
            filter(s, i, tx);
        })
        .build(p);
    let bar = if s.pane_w() < 1080. {
        col().gap(5.)
    } else {
        row().center_y().gap(18.)
    };
    bar.key("diff-controls")
        .w_full()
        .px(PAD)
        .py(6.)
        .child(values)
        .child(focus(p, c, 6, filters))
}

fn run_list(s: &App, p: Paint, candidate: bool, at: usize) -> El {
    let mut list = col()
        .key("run-list")
        .w_full()
        .max_h(128.)
        .px(PAD)
        .scroll(ScrollSpec::default());
    for (i, r) in s.data.runs.iter().enumerate() {
        let ink = if at == i { p.accent() } else { p.text() };
        list = list.child(
            ui::tactile(row(), p)
                .key(format!("run-{}-option-{i}", usize::from(candidate)))
                .role("option")
                .label(r.id.clone())
                .a11y_selected(at == i)
                .h(32.)
                .w_full()
                .gap(12.)
                .center_y()
                .on_press(move |s: &mut App| choose(s, candidate, i))
                .child(ui::word(p, &r.id, ink))
                .child(
                    ui::word(
                        p,
                        &format!("{} · {} · {}", r.name, r.model, r.status),
                        p.muted(),
                    )
                    .truncate(),
                ),
        );
    }
    ui::scroller(p, list)
}

fn pair_bar(s: &App, p: Paint, a: &Run, b: &Run) -> El {
    let c = &s.diff.controls;
    let pick = |i: usize, r: &Run| {
        focus(
            p,
            c,
            i * 2,
            ui::tactile(row(), p)
                .key(format!("run-{i}-trigger"))
                .role("button")
                .label(if i == 0 {
                    "Baseline run"
                } else {
                    "Candidate run"
                })
                .h(30.)
                .center_y()
                .pr(6.)
                .gap(8.)
                .on_press(move |s: &mut App, tx: &mut Tx| {
                    let close = s
                        .diff
                        .controls
                        .picker
                        .is_some_and(|(side, _)| side == (i == 1));
                    s.diff.controls.option = Some(i * 2);
                    s.diff.controls.picker = None;
                    s.diff.trace = None;
                    if !close {
                        options_key(s, Press::Enter, tx);
                    }
                })
                .child(ui::word(p, ui::short_id(&r.id), p.text()))
                .child(ui::word(p, "⌄", p.muted())),
        )
    };
    let mid = ui::tactile(row(), p)
        .key("swap")
        .role("button")
        .label("Swap A and B")
        .w(52.)
        .h(30.)
        .center()
        .on_press(swap)
        .child(ui::word(p, "swap", p.muted()));
    let options = ui::tactile(row(), p)
        .key("diff-options")
        .role("button")
        .label("Comparison options")
        .expanded(c.option.is_some())
        .h(30.)
        .gap(8.)
        .pl(6.)
        .center_y()
        .on_press(|s: &mut App, tx: &mut Tx| {
            options_key(s, Press::Char('o'), tx);
        })
        .child(ui::word(
            p,
            if c.filter == 0 {
                "Options"
            } else {
                FILTERS[c.filter]
            },
            if c.option.is_some() {
                p.accent()
            } else {
                p.text()
            },
        ))
        .child(ui::keys(p, "option-key", &["o"]));
    let side = |i, r: &Run, action| {
        row()
            .w(0.)
            .grow(1.)
            .min_w(0.)
            .h_full()
            .center_y()
            .child(pick(i, r))
            .child(slot(s, p, r, i == 1))
            .child(action)
    };
    row()
        .key("pair")
        .w_full()
        .h(54.)
        .px(PAD)
        .items_stretch()
        .child(side(0, a, focus(p, c, 1, mid)).pr(16.))
        .child(ui::vrule(p))
        .child(side(1, b, options).pl(16.))
}

fn slot(s: &App, p: Paint, run: &Run, candidate: bool) -> El {
    let (key, label, cap) = if candidate {
        ("slot-b", "candidate", "b")
    } else {
        ("slot-a", "baseline", "a")
    };
    let st = run.stats();
    let mut slot = ui::tactile(row(), p)
        .key(key)
        .role("button")
        .label(format!(
            "{label}: {} {}, {} · {}, {}/{} passed. Pick the next run",
            run.id, run.name, run.model, run.harness, st.passed, st.scored
        ))
        .grow(1.0)
        .w(0.0)
        .min_w(0.0)
        .h_full()
        .px(8.)
        .gap(8.0)
        .center_y()
        .on_press(move |s: &mut App| cycle(s, candidate, 1))
        .child(ui::keys(p, "cap", &[cap]));
    if run.live() {
        slot = slot.child(ui::run_dot(p, s.offline(), 6.0));
    }
    let model = ui::short_model(&run.model);
    let title = if model.is_empty() { &run.name } else { model };
    let detail = if st.scored == 0 {
        run.status.to_string()
    } else {
        format!("{}/{} passed", st.passed, st.scored)
    };
    slot.child(
        text(title.to_owned())
            .font(p.strong())
            .color(p.text())
            .truncate()
            .min_w(0.)
            .grow(1.)
            .shrink(),
    )
    .children(roomy(s).then(|| ui::word(p, &detail, p.muted())))
}

// ---- the finding -------------------------------------------------------------------------

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The estimate is paired, unlike the whole-run rates beside the pickers.
fn finding_copy(lab: &Lab) -> (String, &'static str) {
    let e = &lab.estimate;
    let n = lab.diff.tasks.len();
    let delta = e.metric.format(e.delta);
    let head = match e.metric {
        Metric::Rate => format!(
            "Paired pass rate  A {:.1}% → B {:.1}%  ({delta})",
            100. * mean(&lab.diff, |t| t.a.pass_rate()),
            100. * mean(&lab.diff, |t| t.b.pass_rate())
        ),
        Metric::Cost => format!("Paired cost/task  B − A  {delta}"),
        Metric::Wall => format!("Paired wall/attempt  B − A  {delta}"),
    };
    let weight = match (e.metric, e.verdict) {
        _ if n < 2 => "Too few tasks for inference",
        (Metric::Rate, Verdict::Regressed) => "B regressed beyond noise",
        (Metric::Rate, Verdict::Improved) => "B improved beyond noise",
        _ if e.significant() => "Statistically significant",
        _ => "Not statistically significant",
    };
    (head, weight)
}

fn finding(p: Paint, a: &Run, b: &Run, lab: &Lab) -> El {
    let (head, note) = if a.id == b.id {
        (
            "A and B are the same run".to_owned(),
            "Every delta is zero. Press a or b to pick another.",
        )
    } else {
        finding_copy(lab)
    };
    row()
        .key("finding")
        .role("status")
        .w_full()
        .gap(12.0)
        .items_baseline()
        .child(text(head).font(ui::title(p, 21.0)).color(p.text()).nowrap())
        .child(
            text(note)
                .font(ui::sans(p, 13.0, 400.0))
                .color(p.muted())
                .truncate()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        )
}

fn signed(v: f64, places: usize) -> String {
    let body = format!("{:.places$}", v.abs());
    if body.bytes().all(|c| matches!(c, b'0' | b'.')) {
        body
    } else {
        format!("{}{body}", if v < 0.0 { MINUS } else { "+" })
    }
}

fn signed_dur(ms: f64) -> String {
    let whole = ms.abs().round() as u64;
    if whole == 0 {
        return "0 ms".to_owned();
    }
    format!("{}{}", if ms < 0.0 { MINUS } else { "+" }, ui::dur(whole))
}

/// A dollar delta to a tenth of a cent, so a column of them lines up: `+$0.052`, `$0.000`.
fn signed_usd(v: f64) -> String {
    let body = format!("{:.3}", v.abs());
    match body.as_str() {
        "0.000" => format!("${body}"),
        _ => format!("{}${body}", if v < 0.0 { MINUS } else { "+" }),
    }
}

fn p_copy(v: f64) -> String {
    if v < 0.001 {
        "< 0.001".to_owned()
    } else if v < 0.1 {
        format!("{v:.3}")
    } else {
        format!("{v:.2}")
    }
}

/// Mean over the shared tasks, each weighted equally, as the deltas are.
fn mean(d: &RunDiff, f: impl Fn(&TaskDiff) -> f64) -> f64 {
    d.tasks.iter().map(f).sum::<f64>() / d.tasks.len().max(1) as f64
}

/// What a run spent on one task, every attempt together: the `$ / task` of Runs and Pareto.
fn task_cost(run: &Run, task: &str) -> f64 {
    run.cell(task).cost_usd
}

/// `$ / task` of both runs over the tasks they share.
fn costs(a: &Run, b: &Run, d: &RunDiff) -> (f64, f64) {
    (
        mean(d, |t| task_cost(a, &t.task_id)),
        mean(d, |t| task_cost(b, &t.task_id)),
    )
}

fn deltas(s: &App, p: Paint, a: &Run, b: &Run, lab: &Lab) -> El {
    let d = &lab.diff;

    let e = &lab.estimate;
    let ink = if d.tasks.len() > 1
        && e.significant()
        && ((e.delta < 0. && e.metric == Metric::Rate)
            || (e.delta > 0. && e.metric != Metric::Rate))
    {
        p.danger()
    } else {
        p.text()
    };
    let (cost_a, cost_b) = costs(a, b, d);
    let rate = format!("pass rate {}", Metric::Rate.format(d.pass_rate.delta));
    let ci = format!(
        "paired {}% CI [{}, {}]",
        e.level,
        e.metric.format(e.ci.low),
        e.metric.format(e.ci.high)
    );
    let prob = p_copy(e.p);
    let probability = if prob.starts_with('<') {
        format!("p {prob}")
    } else {
        format!("p = {prob}")
    };
    let cost = format!("{} / task", signed_usd(cost_b - cost_a));
    let wall = format!("{} / attempt", signed_dur(d.wall_delta_ms));
    let line = || row().gap(if roomy(s) { 22.0 } else { 12.0 }).center_y();
    let metric = |key: &str, copy: String, color| {
        text(copy)
            .key(key.to_owned())
            .font(ui::fig(p, 12.5))
            .color(color)
            .nowrap()
    };
    let other = match e.metric {
        Metric::Rate => [cost, wall],
        Metric::Cost => [rate, wall],
        Metric::Wall => [rate, cost],
    };
    let flips = format!(
        "{} · {}",
        plural(d.regressions + d.improvements, "flip", "flips"),
        plural(lab.groups[2].len(), "rate-only change", "rate-only changes")
    );
    let mut stats = line().child(metric("d-primary", flips, p.text()));
    if d.tasks.len() > 1 {
        stats = stats
            .child(metric("d-ci", ci, ink))
            .child(metric("d-p", probability, p.muted()));
    }
    let [first, second] = other;
    let resources = line()
        .child(metric("d-first", first, p.muted()))
        .child(metric("d-second", second, p.muted()));
    let strip = if s.pane_w() < 900.0 {
        col().gap(4.0)
    } else {
        line()
    };
    strip.key("deltas").child(stats).child(resources)
}

// ---- the flip table ----------------------------------------------------------------------

// One grid for the header, paired rows and single-run rows. Only the failed gate flexes.
fn grid_row(base: El, [task, gate, a, b, cost, wall]: [El; 6]) -> El {
    let number =
        |key: &'static str, width, child| row().key(key).w(width).justify_end().child(child);
    base.w_full()
        .px(PAD)
        .gap(COL_GAP)
        .center_y()
        .child(row().key("task-cell").w(COL_TASK).child(task))
        .child(row().key("gate-cell").grow(1.).w(0.).min_w(0.).child(gate))
        .child(number("a-cell", COL_PASS, a))
        .child(number("b-cell", COL_PASS, b))
        .child(number("cost-cell", COL_COST, cost))
        .child(number("wall-cell", COL_WALL, wall))
}

fn table(s: &App, p: Paint, a: &Run, b: &Run, lab: &Lab) -> El {
    let d = &lab.diff;
    let head = grid_row(
        row().key("diff-head").h(HEAD_H),
        [
            "task",
            "failed gate",
            "A pass",
            "B pass",
            "Δ cost",
            "Δ wall",
        ]
        .map(|name| ui::eyebrow(p, name)),
    );

    let mut list = col()
        .key(SCROLL)
        .w_full()
        .pb(6.0)
        .instant_changes()
        .scroll(ScrollSpec::default());
    // Where each row ends, and the stretch the open comparison takes up.
    let (mut at, mut feet, mut flowing) = (0.0, Vec::new(), 0.0..0.0);
    let cursor = s.diff.cursor(lab);
    let opened = s.diff.opened(lab);
    // Folded, the unchanged tasks' row stands under the list rather than in it, so however far
    // the flips run the group is in sight.
    let mut folded = Vec::new();
    for (g, name) in ["Regressions", "Improvements", "Rate changes", "Unchanged"]
        .into_iter()
        .enumerate()
    {
        if !s.diff.controls.visible(g) || lab.groups[g].is_empty() {
            continue;
        }
        let what = if g == 2 { "same verdict" } else { "" };
        let head = group_head(p, name, what, lab.groups[g].len());
        if g < 3 {
            list = list.child(head);
            at += GROUP_H;
        } else {
            let open = s.diff.unchanged;
            let head = fold_head(p, head, open, cursor == Some(UNCHANGED), false);
            if !open {
                folded.push(head);
                continue;
            }
            list = list.child(head);
            at += GROUP_H;
        }
        for t in lab.groups[g].iter().filter_map(|&i| d.tasks.get(i)) {
            let here = cursor == Some(t.task_id.as_str());
            let open = opened == Some(t.task_id.as_str());
            let mut item = col()
                .key(format!("item-{}", t.task_id))
                .w_full()
                .child(flip_row(p, a, b, t, here, open));
            at += FLIP_H;
            feet.push(at);
            if open {
                item = item.child(ui::measured(inspection(s, p, a, b, &t.task_id), |s| {
                    &mut s.diff.panel_h
                }));
                flowing = at..at + s.diff.panel_h;
                at = flowing.end;
                feet.push(at);
            }
            list = list.child(item);
        }
    }
    if s.diff.controls.filter == 0 && lab.excluded() > 0 {
        let head = group_head(
            p,
            "Excluded tasks",
            "scored in one run only",
            lab.excluded(),
        );
        let head = fold_head(p, head, s.diff.excluded, cursor == Some(EXCLUDED), true);
        if s.diff.excluded {
            list = list.child(head);
            at += GROUP_H;
        } else {
            folded.push(head);
        }
    }
    for (name, run, ids, candidate) in [
        ("SCORED ONLY IN A", a, &d.only_in_a, false),
        ("SCORED ONLY IN B", b, &d.only_in_b, true),
    ] {
        if !s.diff.excluded || s.diff.controls.filter != 0 || ids.is_empty() {
            continue;
        }
        list = list.child(group_head(p, name, "not compared", ids.len()));
        at += GROUP_H;
        for id in ids {
            at += FLIP_H;
            feet.push(at);
            list = list.child(lone_row(p, run, id, candidate));
        }
    }
    if at == 0. && folded.is_empty() {
        list = list.child(row().px(PAD).py(12.).child(ui::word(
            p,
            "No tasks match this filter.",
            p.muted(),
        )));
    }
    // Keep a gutter above the pinned summary even on the first frame, before
    // the table and the open inspection have reported their measured heights.
    let (foot, mut gap) = if !folded.is_empty() {
        (GROUP_H * folded.len() as f32, 8.0)
    } else {
        (0.0, 0.0)
    };
    let room = s.diff.table_h - HEAD_H - p.hair.max(0.5) - foot - gap;
    if room > 0.0 && at > room {
        let shown = ui::whole_rows(&feet, flowing.clone(), room);
        gap += room - shown;
        list = list.h(shown);
        if flowing.contains(&room) {
            list = list.scroll_edge_fade(FLIP_H);
        }
    }
    let table = col()
        .key("flips")
        .w_full()
        .grow(1.0)
        .flex_basis(0.0)
        .min_h(0.0)
        .child(head)
        .child(ui::hrule(p))
        .child(ui::scroller(p, list.shrink().min_h(0.0)))
        .child(el().h(gap))
        .children(folded);
    ui::measured(table, |s| &mut s.diff.table_h)
}

fn fold_head(p: Paint, head: El, open: bool, here: bool, excluded: bool) -> El {
    let base = row()
        .key(if excluded { "excluded" } else { "unchanged" })
        .role("button")
        .label(if excluded {
            "Excluded tasks"
        } else {
            "Unchanged tasks"
        })
        .expanded(open)
        .w_full()
        .items_center();
    let base = if here {
        ornament::selected(base, p, 0.0)
    } else {
        interact::hover_row(base, p, 0.0)
    };
    base.press(p.k.c.pressed)
        .on_press(move |s: &mut App, tx: &mut Tx| {
            if excluded {
                toggle_excluded(s, tx)
            } else {
                toggle_unchanged(s, tx)
            }
        })
        .child(head.w(0.0).grow(1.0))
        .child(row().h(GROUP_H).pt(6.0).pr(PAD).center_y().child(ui::word(
            p,
            if open { "fold" } else { "show" },
            p.muted(),
        )))
}

fn group_head(p: Paint, name: &str, what: &str, n: usize) -> El {
    let mut r = row()
        .key(format!("group-{}", name.to_ascii_uppercase()))
        .role("heading")
        .level(2)
        .w_full()
        .h(GROUP_H)
        .pt(6.0)
        .px(PAD)
        .gap(10.0)
        .center_y()
        .child(
            text(name.to_owned())
                .font(ui::sans(p, 14.0, 600.0))
                .color(p.text())
                .nowrap(),
        )
        .child(ui::word(p, &n.to_string(), p.muted()));
    if !what.is_empty() {
        r = r.child(ui::word(p, what, p.muted()));
    }
    r.child(row().grow(1.0).min_w(0.0).child(ui::hrule(p)))
}

/// The gates that failed in the attempt a task opens on.
fn failed_gates(run: &Run, task: &str) -> String {
    let Some(t) = attempt(run, task) else {
        return String::new();
    };
    let names: Vec<&str> = t
        .gates()
        .into_iter()
        .filter(|(_, g)| !g.passed)
        .map(|(n, _)| n)
        .collect();
    if names.is_empty() && t.scored() && !t.passed() {
        return verdict_word(t).to_owned();
    }
    names.join(", ")
}

fn passes(p: Paint, o: &TaskOutcome, ink: Color) -> El {
    text(format!("{}/{}", o.passes, o.trials))
        .font(ui::fig(p, 12.5))
        .color(ink)
        .nowrap()
}

fn flip_row(p: Paint, a: &Run, b: &Run, t: &TaskDiff, here: bool, open: bool) -> El {
    let quiet = t.flip == TaskFlip::UnchangedPass;
    let (on_ink, on_muted) = ornament::selected_inks(p);
    let muted = if here { on_muted } else { p.muted() };
    let ink = match (here, quiet) {
        (true, _) => on_ink,
        (false, true) => p.muted(),
        (false, false) => p.text(),
    };
    let gate = match failed_gates(b, &t.task_id) {
        g if g.is_empty() => failed_gates(a, &t.task_id),
        g => g,
    };
    let base = row().key(format!("row-{}", t.task_id)).h(FLIP_H);
    let base = if here {
        ornament::selected(base, p, p.m.radii.md)
    } else {
        interact::hover_row(base, p, p.m.radii.md)
    };
    let id = t.task_id.clone();
    let delta = |copy: String, zero: bool| {
        text(copy)
            .font(ui::fig(p, 12.0))
            .color(if zero && !here { p.faint() } else { muted })
            .nowrap()
    };
    let cost = task_cost(b, &t.task_id) - task_cost(a, &t.task_id);
    let wall = t.b.mean_wall_ms - t.a.mean_wall_ms;
    let base = base
        .press(p.k.c.pressed)
        .role("row")
        .label(format!(
            "{}: A {}/{}, B {}/{}",
            t.task_id, t.a.passes, t.a.trials, t.b.passes, t.b.trials
        ))
        .a11y_selected(here)
        .expanded(open)
        .on_press(move |s: &mut App, tx: &mut Tx| toggle(s, &id, tx));
    grid_row(
        base,
        [
            text(t.task_id.clone())
                .font(if here || !quiet {
                    p.strong()
                } else {
                    p.row_title()
                })
                .color(ink)
                .truncate(),
            text(gate).font(ui::fig(p, 12.5)).color(muted).truncate(),
            passes(p, &t.a, muted),
            passes(
                p,
                &t.b,
                if t.flip == TaskFlip::Regression {
                    p.danger()
                } else {
                    muted
                },
            ),
            delta(signed_usd(cost), cost.abs() < 0.0005),
            delta(signed_dur(wall), wall.abs() < 0.5),
        ],
    )
}

/// A task only one run scored: listed, but no part of any figure above.
fn lone_row(p: Paint, run: &Run, task: &str, candidate: bool) -> El {
    let cell = run.cell(task);
    let outcome = TaskOutcome {
        trials: u64::from(cell.scored),
        passes: u64::from(cell.passes),
        ..Default::default()
    };
    let none = || ui::word(p, "\u{2013}", p.faint());
    let got = passes(p, &outcome, p.muted());
    let (left, right) = if candidate {
        (none(), got)
    } else {
        (got, none())
    };
    grid_row(
        row().key(format!("lone-{task}")).h(FLIP_H),
        [
            text(task.to_owned())
                .font(p.row_title())
                .color(p.muted())
                .truncate(),
            text(failed_gates(run, task))
                .font(ui::fig(p, 12.5))
                .color(p.muted())
                .truncate(),
            left,
            right,
            el(),
            el(),
        ],
    )
}

// ---- inline inspection -------------------------------------------------------------------

/// The gates of two attempts at one task. Both sides list them alike, so a failure reads across
/// to its twin.
struct Gates {
    /// Failed on either side: a row each.
    failed: Vec<String>,
    /// Failed on neither, so one line holds them all.
    held: Vec<String>,
}

fn message(g: &GateResult) -> Option<&str> {
    g.message.as_deref().filter(|m| !g.passed && !m.is_empty())
}

/// Every gate either attempt reported, by name.
fn paired_gates(a: Option<&Trial>, b: Option<&Trial>) -> Gates {
    let mut all: BTreeMap<&str, bool> = BTreeMap::new();
    for (name, g) in a.into_iter().chain(b).flat_map(Trial::gates) {
        *all.entry(name).or_default() |= !g.passed;
    }
    let of = |failed: bool| {
        all.iter()
            .filter(|(_, f)| **f == failed)
            .map(|(name, _)| (*name).to_owned())
            .collect()
    };
    Gates {
        failed: of(true),
        held: of(false),
    }
}

// A running retry or cancelled attempt isn't evidence for a scored flip.
fn attempt_index(run: &Run, task: &str) -> Option<usize> {
    run.trials_for(task)
        .filter(|(_, t)| t.scored())
        .min_by_key(|(_, t)| t.passed())
        .map(|(i, _)| i)
}

fn attempt<'a>(run: &'a Run, task: &str) -> Option<&'a Trial> {
    attempt_index(run, task).and_then(|i| run.trials.get(i))
}

fn patch_body(diff: &str) -> (&str, &str) {
    diff.split_once("\n@@ ")
        .and_then(|(header, _)| {
            let path = header.lines().last()?.strip_prefix("+++ ")?;
            Some((
                path.strip_prefix("b/").unwrap_or(path),
                &diff[header.len() + 1..],
            ))
        })
        .unwrap_or(("workspace diff", diff))
}

// Keep the first different source line aligned. Hunk counts and offsets
// often differ even when both solutions share the same opening lines.
fn preview_start(a: &str, b: &str, compact: bool) -> usize {
    let (left, a) = patch_body(a);
    let (right, b) = patch_body(b);
    if left != right || a == b {
        return 0;
    }
    let same = a
        .lines()
        .zip(b.lines())
        .take_while(|(l, r)| l == r || (l.starts_with("@@ ") && r.starts_with("@@ ")))
        .count();
    let context = if compact { 0 } else { DIFF_LINES / 2 };
    same.saturating_sub(context)
        .min(a.lines().count().min(b.lines().count()).saturating_sub(1))
}

fn inspection(s: &App, p: Paint, a: &Run, b: &Run, task: &str) -> El {
    let (ta, tb) = (attempt(a, task), attempt(b, task));
    let gates = paired_gates(ta, tb);
    let skip = ta.zip(tb).map_or(0, |(l, r)| {
        preview_start(&l.diff, &r.diff, s.pane_h() < 720.)
    });
    let left = side(s, p, a, task, &gates, false, skip);
    let right = side(s, p, b, task, &gates, true, skip);
    let rule = || ui::vrule(p);
    let panel = if s.pane_w() < SIDE_BY_SIDE_AT {
        col()
            .gap(12.0)
            .child(left.0.w_full())
            .child(left.1.w_full())
            .child(ui::hrule(p))
            .child(right.0.w_full())
            .child(right.1.w_full())
    } else {
        // Two bands, so both patches start on one line whichever side had more to say above.
        let band = |l: El, r: El| {
            row()
                .w_full()
                .items_stretch()
                .child(l.grow(1.0).w(0.0).pr(16.0))
                .child(rule())
                .child(r.grow(1.0).w(0.0).pl(16.0))
        };
        col()
            .child(band(left.0, right.0))
            .child(band(left.1.pt(8.0), right.1.pt(8.0)))
    };
    panel
        .key(format!("panel-{task}"))
        .w_full()
        .px(PAD)
        .pt(10.0)
        .pb(14.0)
        .fill(p.spec.bg_panel)
        .border_sides([p.hair.max(0.5), 0.0, p.hair.max(0.5), 0.0], p.spec.border)
}

fn verdict_word(t: &Trial) -> &'static str {
    match t.rec.status {
        TrialStatus::Passed => "passed",
        TrialStatus::Failed => "failed",
        TrialStatus::Errored => "errored",
        TrialStatus::TimedOut => "timed out",
        TrialStatus::Cancelled => "cancelled",
        TrialStatus::RunningAgent => "running",
        other => other.as_str(),
    }
}

/// One side of the comparison: how its attempt went, and what it changed.
fn side(
    s: &App,
    p: Paint,
    run: &Run,
    task: &str,
    pairs: &Gates,
    candidate: bool,
    skip: usize,
) -> (El, El) {
    let name = if candidate { "B" } else { "A" };
    let body = col().key(format!("side-{name}")).min_w(0.0).gap(4.0);
    let Some(t) = attempt(run, task) else {
        let none = ui::word(p, &format!("{} has no attempt here", run.id), p.muted());
        return (body.child(none), col());
    };

    let ink = if t.live() && !s.offline() {
        p.accent()
    } else {
        p.text()
    };
    let total = run.trials_for(task).count();
    let nth = run
        .trials_for(task)
        .position(|(_, x)| std::ptr::eq(x, t))
        .map_or(1, |i| i + 1);
    let wall = ui::dur(t.wall_ms());
    let facts = format!(
        "attempt {nth} of {total} · {wall} · {}",
        ui::usd(t.rec.cost_usd)
    );
    let wrap = s.pane_w() < 1100.;
    let id = task.to_owned();
    let head = row()
        .key("side-head")
        .w_full()
        .h(22.0)
        .gap(10.0)
        .center_y()
        .child(
            text(if candidate {
                "B · Candidate"
            } else {
                "A · Baseline"
            })
            .font(ui::sans(p, 13.0, 600.0))
            .color(p.text())
            .nowrap(),
        )
        .child(
            text(verdict_word(t))
                .font(ui::fig_strong(p, 12.5))
                .color(ink)
                .nowrap(),
        )
        .child(
            row()
                .grow(1.)
                .min_w(0.)
                .children((!wrap).then(|| ui::word(p, &facts, p.muted()))),
        )
        .child(
            ui::tactile(row(), p)
                .key("open-trace")
                .role("button")
                .label(format!("Open the trace of {name}"))
                .h(22.0)
                .gap(6.0)
                .center_y()
                .on_press(move |s: &mut App, tx: &mut Tx| open_side(s, &id, candidate, tx))
                .child(ui::word(
                    p,
                    "trace",
                    if s.diff.trace == Some(candidate) {
                        p.accent()
                    } else {
                        p.muted()
                    },
                ))
                .child(ui::keys(
                    p,
                    "trace-key",
                    if candidate { &["]"] } else { &["["] },
                )),
        );
    let head = if wrap {
        col()
            .gap(2.)
            .child(head)
            .child(ui::word(p, &facts, p.muted()))
    } else {
        head
    };
    let compact = s.pane_h() < 720.0;
    let gates = t.gates();
    let mut list = col().key("gates").w_full();
    if gates.is_empty() {
        let why = t
            .rec
            .error
            .as_deref()
            .unwrap_or("the verifier reported no gates");
        list = list.child(ui::word(p, why, p.muted()).truncate());
    }
    if !gates.is_empty() {
        let find = |name: &String| gates.iter().find(|(n, _)| n == name).map(|(_, g)| *g);
        for gate in &pairs.failed {
            list = list.child(gate_row(p, gate, find(gate)));
        }
        let held: Vec<String> = pairs
            .held
            .iter()
            .filter_map(|n| Some((n, ui::gate_reading(find(n)?))))
            .map(|(n, reading)| format!("{n} {reading}").trim_end().to_owned())
            .collect();
        if !held.is_empty() && (!compact || pairs.failed.is_empty()) {
            list = list.child(
                row()
                    .key("held")
                    .w_full()
                    .py(2.0)
                    .gap(10.0)
                    .child(row().w(32.0).child(ui::word(p, "pass", p.muted())))
                    .child(
                        ui::dotted(p, &held, p.muted())
                            .grow(1.0)
                            .shrink()
                            .flex_basis(0.0),
                    ),
            );
        }
    }
    let (plus, minus) = ui::diff_stat(&t.diff);
    let changes = col().key(format!("changes-{name}")).min_w(0.0).gap(6.0);
    let changes = if t.diff.is_empty() {
        changes.child(ui::word(p, "No patch recorded", p.muted()))
    } else {
        let (file, body) = patch_body(&t.diff);
        let start: usize = body.split_inclusive('\n').take(skip).map(str::len).sum();
        let patch = &body[start..];
        let lines = if compact { 3 } else { DIFF_LINES };
        changes
            .child(
                row()
                    .gap(8.0)
                    .center_y()
                    .child(ui::word(p, file, p.muted()).truncate().shrink().min_w(0.0))
                    .child(ui::word(p, "total", p.muted()))
                    .child(ui::word(p, &format!("+{plus}"), p.muted()))
                    .child(ui::word(p, &format!("{MINUS}{minus}"), p.text())),
            )
            .child(ui::code(p, "patch", patch, Some(lines), p.text()))
    };
    (body.child(head).child(list), changes)
}

fn gate_row(p: Paint, name: &str, g: Option<&GateResult>) -> El {
    let failed = g.is_some_and(|g| !g.passed);
    // A pass is the expected state and stays quiet; the failure is what the eye is here for.
    let (word, ink) = match g {
        Some(_) if failed => ("fail", p.text()),
        Some(_) => ("pass", p.muted()),
        None => ("\u{2013}", p.faint()),
    };
    let line = row()
        .w_full()
        .h(22.0)
        .gap(10.0)
        .center_y()
        .child(row().w(32.0).child(ui::word(p, word, ink)))
        .child(
            text(name.to_owned())
                .font(ui::fig(p, 12.0))
                .color(if failed { p.text() } else { p.muted() })
                .truncate()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        )
        .child(ui::word(
            p,
            &g.map(ui::gate_reading).unwrap_or_default(),
            p.muted(),
        ));
    let mut c = col().key(format!("gate-{name}")).w_full().child(line);
    if let Some(why) = g.and_then(message) {
        c = c.child(
            text(why.to_owned())
                .font(ui::fig(p, 11.5))
                .color(p.text())
                .wrap()
                .pl(42.0)
                .pb(3.0)
                .selectable(true),
        );
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(s: &App) -> (String, String) {
        pair(s).map(|(a, b)| (a.id.clone(), b.id.clone())).unwrap()
    }

    #[test]
    fn patch_previews_show_the_differing_write_before_the_fold() {
        let s = App::demo();
        let (a, b) = pair(&s).unwrap();
        let task = "wal-mvcc-crash-recovery";
        let left = &attempt(a, task).unwrap().diff;
        let right = &attempt(b, task).unwrap().diff;
        for (compact, count) in [(true, 3), (false, DIFF_LINES)] {
            let start = preview_start(left, right, compact);
            assert!(
                patch_body(left)
                    .1
                    .lines()
                    .skip(start)
                    .take(count)
                    .any(|l| l.contains("os.fsync"))
            );
            assert!(
                patch_body(right)
                    .1
                    .lines()
                    .skip(start)
                    .take(count)
                    .any(|l| l.contains("checkpoint()"))
            );
        }
    }

    #[test]
    fn header_and_all_rows_share_the_same_six_tracks() {
        for size in [(720., 540.), (960., 640.), (1440., 900.)] {
            let mut app = App::demo();
            app.view = crate::app::View::Diff;
            app.diff.unchanged = true;
            app.diff.excluded = true;
            let mut rt = rune::Runtime::new(app, crate::app::view, size, rune::Env::new(true, 1.));
            rt.frame(0.);
            rt.frame(0.2);
            let els = rt.elements();
            let rect = |key: &str| {
                els.iter()
                    .find(|e| e.key.as_deref() == Some(key))
                    .unwrap()
                    .rect
            };
            let head = rect("diff-head");
            for key in [
                "task-cell",
                "gate-cell",
                "a-cell",
                "b-cell",
                "cost-cell",
                "wall-cell",
            ] {
                let cells = els.iter().filter(|e| e.key.as_deref() == Some(key));
                let header = cells
                    .clone()
                    .find(|e| e.path.contains("/diff-head/"))
                    .unwrap()
                    .rect;
                assert!(cells.clone().count() > 1);
                for cell in cells {
                    assert_eq!(
                        (cell.rect[0], cell.rect[2]),
                        (header[0], header[2]),
                        "{} at {size:?}",
                        cell.path
                    );
                }
            }
            assert_eq!(rect("task-cell")[0], head[0] + PAD);
            let wall = rect("wall-cell");
            assert_eq!(wall[0] + wall[2], head[0] + head[2] - PAD);
            for (trigger, side) in [("run-0-trigger", "side-A"), ("run-1-trigger", "side-B")] {
                let title = els
                    .iter()
                    .find(|e| {
                        e.path.contains(&format!("/{side}/")) && e.path.ends_with("/side-head")
                    })
                    .unwrap();
                assert_eq!(rect(trigger)[0], title.rect[0]);
            }
        }
    }

    #[test]
    fn compact_summary_keeps_a_gutter_from_first_layout() {
        let mut app = App::demo();
        app.view = crate::app::View::Diff;
        let mut rt = rune::Runtime::new(
            app,
            crate::app::view,
            (960., 640.),
            rune::Env::new(true, 1.),
        );
        for time in [0., 0.1, 0.2] {
            rt.frame(time);
            let rect = |key: &str| {
                rt.elements()
                    .into_iter()
                    .find(|e| e.key.as_deref() == Some(key))
                    .unwrap()
                    .rect
            };
            let list = rect(SCROLL);
            assert!(list[1] + list[3] + 7.5 <= rect("unchanged")[1]);
        }
    }

    #[test]
    fn options_and_both_traces_are_keyboard_reachable() {
        use Press::*;
        let mut s = App::demo();
        let mut tx = Tx::default();
        let pair = (s.diff.a, s.diff.b);
        for key in [
            Char('o'),
            Enter,
            Down,
            Esc,
            Tab,
            Enter,
            Tab,
            Enter,
            End,
            Enter,
            Down,
            Right,
            Tab,
            Left,
            Tab,
            Right,
            Tab,
            Enter,
            Esc,
        ] {
            assert!(on_key(&mut s, key, &mut tx), "{key:?}");
        }
        assert_eq!((s.diff.a, s.diff.b), (pair.1, s.data.runs.len() - 1));
        let c = &s.diff.controls;
        assert!(c.option.is_none() && c.picker.is_none());
        assert_eq!(c.metric, Metric::Cost);
        assert_eq!((c.samples.value(), c.confidence, c.filter), (9750., 2, 1));
        s.diff.set(pair.0, pair.1);
        assert!(on_key(&mut s, Tab, &mut tx));
        assert_eq!(s.diff.trace, Some(false));
        assert!(on_key(&mut s, Right, &mut tx));
        assert_eq!(s.diff.trace, Some(true));
        assert!(on_key(&mut s, Enter, &mut tx));
        assert_eq!(s.traj.trial.map(|t| t.0), Some(pair.1));
    }

    #[test]
    fn direct_picks_select_arbitrary_runs_and_controls_drive_statistics() {
        let mut app = App::demo();
        app.view = crate::app::View::Diff;
        let mut rt = rune::Runtime::new(
            app,
            crate::app::view,
            crate::app::WINDOW,
            rune::Env::new(true, 1.),
        );
        rt.frame(0.);
        for key in [
            "run-0-trigger",
            "run-0-option-2",
            "run-1-trigger",
            "run-1-option-3",
            "diff-metric-1",
            "diff-ci-2",
            "diff-filter-1",
        ] {
            rt.click(key);
            rt.frame(0.2);
        }
        assert_eq!((rt.state.diff.a, rt.state.diff.b), (2, 3));
        let result = lab(&rt.state).unwrap();
        assert_eq!(result.estimate.level, 99);
        assert_eq!(result.estimate.metric, Metric::Cost);
        assert_eq!(rt.state.diff.controls.filter, 1);
    }

    #[test]
    fn opens_on_the_two_nightlies_with_the_first_regression_expanded() {
        let s = App::demo();
        assert_eq!(ids(&s), ("r-0411".to_owned(), "r-0418".to_owned()));
        let lab = lab(&s).unwrap();
        assert_eq!((lab.diff.regressions, lab.diff.improvements), (2, 1));
        assert_eq!(s.diff.cursor(&lab), lab.first_regression());
        assert_eq!(s.diff.opened(&lab), lab.first_regression());
        assert_eq!(lab.groups.iter().map(Vec::len).sum::<usize>(), 17);
    }

    #[test]
    fn keys_move_inspect_and_collapse() {
        let mut s = App::demo();
        let mut tx = Tx::default();
        let lab = lab(&s).unwrap();
        let rows: Vec<String> = s.diff.stops(&lab).into_iter().map(str::to_owned).collect();
        assert!(on_key(&mut s, Press::Up, &mut tx));
        assert_eq!(s.diff.cursor(&lab), Some(rows[0].as_str()));
        assert!(on_key(&mut s, Press::Down, &mut tx));
        assert_eq!(s.diff.cursor(&lab), Some(rows[1].as_str()));
        assert!(on_key(&mut s, Press::Enter, &mut tx));
        assert_eq!(s.diff.opened(&lab), Some(rows[1].as_str()));
        assert!(on_key(&mut s, Press::Esc, &mut tx));
        assert_eq!(s.diff.opened(&lab), None);
        assert!(!on_key(&mut s, Press::Esc, &mut tx));
        assert!(on_key(&mut s, Press::End, &mut tx));
        assert_eq!(s.diff.cursor(&lab), rows.last().map(String::as_str));
        assert!(on_key(&mut s, Press::Home, &mut tx));
        assert_eq!(s.diff.cursor(&lab), Some(rows[0].as_str()));
    }

    #[test]
    fn slots_cycle_both_ways_swap_and_open_the_right_side() {
        let mut s = App::demo();
        let mut tx = Tx::default();
        let start = (s.diff.a, s.diff.b);
        on_key(&mut s, Press::Char('a'), &mut tx);
        assert_ne!(s.diff.a, start.0);
        on_key(&mut s, Press::Char('A'), &mut tx);
        on_key(&mut s, Press::Char('b'), &mut tx);
        on_key(&mut s, Press::Char('B'), &mut tx);
        assert_eq!((s.diff.a, s.diff.b), start);
        on_key(&mut s, Press::Char('s'), &mut tx);
        assert_eq!((s.diff.b, s.diff.a), start);
        assert_eq!(lab(&s).unwrap().diff.regressions, 1);
        on_key(&mut s, Press::Char(']'), &mut tx);
        assert_eq!(s.traj.trial.map(|t| t.0), Some(s.diff.b));
        on_key(&mut s, Press::Char('['), &mut tx);
        assert_eq!(s.traj.trial.map(|t| t.0), Some(s.diff.a));
    }

    #[test]
    fn compare_uses_distinct_shared_scores_even_after_a_partial_refresh() {
        let mut s = App::demo();
        let run = |id: &str, time, tasks: &[&str], status| Run {
            id: id.to_owned(),
            started_unix: time,
            trials: tasks
                .iter()
                .map(|task| {
                    let mut t = Trial::default();
                    t.rec.task_id = task.to_string();
                    t.rec.status = status;
                    t
                })
                .collect(),
            ..Run::default()
        };
        s.diff = State::default();
        s.data.runs = vec![
            run("unscored", 4, &["x", "y", "z"], TrialStatus::Cancelled),
            run("smoke", 3, &["x"; 12], TrialStatus::Passed),
        ];
        settle(&mut s);
        assert!(lab(&s).unwrap().diff.tasks.is_empty());
        s.data
            .runs
            .push(run("candidate", 2, &["x", "y", "z"], TrialStatus::Passed));
        s.data
            .runs
            .push(run("baseline", 1, &["x", "y"], TrialStatus::Failed));
        settle(&mut s);
        assert_eq!((s.diff.a, s.diff.b), (3, 2));
        assert_eq!(best_peer(&s.data, 0), Some(2));
        assert_eq!(best_peer(&s.data, 2), Some(3));
        assert_eq!(best_peer(&s.data, 4), None);
        s.diff.set(1, 0);
        settle(&mut s);
        assert_eq!((s.diff.a, s.diff.b), (1, 0));
    }

    #[test]
    fn same_verdict_does_not_hide_a_rate_change() {
        let mut s = App::demo();
        s.data = crate::demo::messy();
        s.diff = State::default();
        settle(&mut s);
        let lab = lab(&s).unwrap();
        assert_eq!((s.diff.a, s.diff.b), (2, 1));
        assert_eq!(lab.diff.tasks.len(), 8);
        assert_eq!(s.diff.opened(&lab), Some("broken-tui-keybind-audit"));
        assert_eq!(s.diff.cursor(&lab), s.diff.opened(&lab));
        assert_eq!(lab.groups[2].len(), 2);
        assert_eq!(lab.excluded(), 9);
        assert_eq!(
            finding_copy(&lab).0,
            "Paired pass rate  A 95.8% → B 87.5%  (−8.3 pts)"
        );
        assert_eq!(s.diff.stops(&lab).last(), Some(&EXCLUDED));
        assert!(!s.diff.excluded);
        on_key(&mut s, Press::End, &mut Tx::default());
        on_key(&mut s, Press::Enter, &mut Tx::default());
        assert!(s.diff.excluded);
    }

    #[test]
    fn a_refresh_keeps_the_pair_by_id() {
        let mut s = App::demo();
        let before = ids(&s);
        let _ = lab(&s);
        s.data.runs.reverse();
        settle(&mut s);
        assert_eq!(ids(&s), before);
    }

    #[test]
    fn filters_change_the_cursor_and_rows_without_changing_the_estimate() {
        let mut s = App::demo();
        let initial = lab(&s).unwrap();
        for (filter, count) in [(1, 3), (2, 2), (3, 1), (4, initial.groups[2].len()), (5, 1)] {
            s.diff.controls.filter = filter;
            assert_eq!(s.diff.stops(&initial).len(), count);
            assert!(Rc::ptr_eq(&initial, &lab(&s).unwrap()));
        }
        assert_eq!(s.diff.cursor(&initial), Some(UNCHANGED));
        assert_eq!(s.diff.opened(&initial), None);
    }

    #[test]
    fn paired_metrics_use_shared_tasks_and_react_to_settings_and_corrections() {
        let mut s = App::demo();
        let initial = lab(&s).unwrap();
        assert_eq!(initial.key.samples, 10_000);
        let (a, b) = pair(&s).unwrap();
        let reference = RunDiff::compute(&a.records(), &b.records(), 10_000, SEED);
        assert_eq!(initial.estimate.ci, reference.pass_rate.ci95);
        assert_eq!(initial.estimate.p, reference.pass_rate.p_value);
        assert_eq!(initial.estimate.verdict, reference.verdict);
        s.diff.controls.samples.set(0.);
        let (a, b) = pair(&s).unwrap();
        let (left, right) = costs(a, b, &initial.diff);
        for (metric, delta) in [
            (Metric::Rate, initial.diff.pass_rate.delta),
            (Metric::Cost, right - left),
            (Metric::Wall, initial.diff.wall_delta_ms),
        ] {
            s.diff.controls.metric = metric;
            let [low, mid, high] = [0, 1, 2].map(|index| {
                s.diff.controls.confidence = index;
                let result = lab(&s).unwrap();
                assert_eq!(result.key.samples, 1_000);
                assert!((result.estimate.delta - delta).abs() < 1e-9);
                result
            });
            assert!(low.estimate.ci.low >= mid.estimate.ci.low);
            assert!(mid.estimate.ci.low >= high.estimate.ci.low);
            assert!(low.estimate.ci.high <= mid.estimate.ci.high);
            assert!(mid.estimate.ci.high <= high.estimate.ci.high);
            assert_eq!(low.estimate.p, high.estimate.p);
        }
        let old = lab(&s).unwrap();
        s.data.runs[s.diff.b].trials[0].rec.agent_ms += 1000;
        assert!(lab(&s).unwrap().estimate.delta > old.estimate.delta);
        s.diff.controls.samples.set(90_000.);
        assert_eq!(lab(&s).unwrap().key.samples, 50_000);
    }

    #[test]
    fn thin_data_never_panics() {
        for keep in [0, 1, 2] {
            let mut s = App::demo();
            s.data.runs.truncate(keep);
            for r in &mut s.data.runs {
                r.trials.clear();
            }
            settle(&mut s);
            let p = crate::theme::instrument(true, rune_ui::Density::Compact, 2.0);
            let _ = view(&s, p);
            for press in [Press::Down, Press::Enter, Press::Esc, Press::Char('a')] {
                on_key(&mut s, press, &mut Tx::default());
            }
            let _ = view(&s, p);
        }
    }

    #[test]
    fn noise_is_called_noise() {
        let s = App::demo();
        let (head, note) = finding_copy(&lab(&s).unwrap());
        assert!(head.starts_with("Paired pass rate  A "));
        assert!(head.ends_with("pts)"));
        assert_eq!(note, "Not statistically significant");
        assert_eq!(signed(-0.0196, 2), "\u{2212}0.02");
        assert_eq!(signed(-0.001, 2), "0.00");
        assert_eq!(signed_usd(0.11), "+$0.110");
        assert_eq!(signed_usd(-0.0521), "\u{2212}$0.052");
        assert_eq!(signed_usd(0.0001), "$0.000");
    }

    #[test]
    fn a_task_costs_here_what_it_costs_in_runs() {
        let s = App::demo();
        let (a, b) = pair(&s).unwrap();
        let (cost_a, cost_b) = costs(a, b, &lab(&s).unwrap().diff);
        assert!((cost_a - a.stats().cost_per_task).abs() < 1e-9);
        assert!((cost_b - b.stats().cost_per_task).abs() < 1e-9);
    }

    #[test]
    fn the_unchanged_tasks_fold_into_one_row_that_enter_opens() {
        let mut s = App::demo();
        let mut tx = Tx::default();
        let lab = lab(&s).unwrap();
        let folded = s.diff.stops(&lab).len();
        assert_eq!(s.diff.stops(&lab).last(), Some(&UNCHANGED));
        on_key(&mut s, Press::End, &mut tx);
        assert_eq!(s.diff.cursor(&lab), Some(UNCHANGED));
        on_key(&mut s, Press::Enter, &mut tx);
        assert_eq!(s.diff.stops(&lab).len(), folded + lab.groups[3].len());
        on_key(&mut s, Press::Down, &mut tx);
        assert_eq!(s.diff.cursor(&lab), lab.group(3).next());
        on_key(&mut s, Press::Up, &mut tx);
        on_key(&mut s, Press::Enter, &mut tx);
        assert_eq!(s.diff.stops(&lab).len(), folded);
        // Even when nothing flips, the summary starts folded.
        let b = s.diff.b;
        s.diff.set(b, b);
        let same = super::lab(&s).unwrap();
        assert_eq!(s.diff.stops(&same), [UNCHANGED]);
    }
}
