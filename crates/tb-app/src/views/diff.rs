//! Run Diff Lab: a baseline and a candidate, task by task. Did B regress, is it more than
//! noise, and which tasks flipped.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use rune::{Color, El, ScrollSpec, Shape, Tx, canvas, col, el, row, text};
use rune_ui::{EmptyState, Paint, icons, interact, ornament};
use tb_core::{GateResult, PairedBootstrap, RunDiff, TaskDiff, TaskFlip, TaskOutcome, TrialStatus};

use super::Hint;
use crate::app::{App, Press};
use crate::data::{Dataset, Run, Trial};
use crate::theme::verdict;
use crate::ui::{self, PAD};

const RESAMPLES: usize = 10_000;
/// Fixed, so the same pair of runs always reads the same interval.
const SEED: u64 = 0x7e7a_be7c;

const SCROLL: &str = "diff-scroll";
/// The cursor's place on the summary row of the unchanged tasks. No task id has a colon.
const UNCHANGED: &str = "group:unchanged";
const MINUS: &str = "\u{2212}";

const COL_TASK: f32 = 224.0;
/// Below this pane width the table drops its suite column and notes are set short.
const ROOMY_AT: f32 = 900.0;
/// Below this pane width the two sides of an inspection stack.
const SIDE_BY_SIDE_AT: f32 = 640.0;
const COL_SUITE: f32 = 108.0;
const COL_SLOPE: f32 = 92.0;
const COL_PASS: f32 = 34.0;
const COL_COST: f32 = 62.0;
const COL_WALL: f32 = 74.0;
const COL_GAP: f32 = 12.0;
/// Few enough that an open comparison leaves the other flips in sight.
const DIFF_LINES: usize = 8;
const GROUP_H: f32 = 32.0;
const HEAD_H: f32 = 26.0;

/// Which row's evidence is on show.
#[derive(Clone, Debug, Default, PartialEq)]
enum Open {
    /// The first regression, if there is one.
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
    scored: (usize, usize),
}

/// One computed comparison, with its tasks in the order the table lists them.
struct Lab {
    key: PairKey,
    diff: RunDiff,
    groups: [Vec<usize>; 3],
}

impl Lab {
    fn compute(key: PairKey, a: &Run, b: &Run) -> Self {
        let diff = RunDiff::compute(&a.records(), &b.records(), RESAMPLES, SEED);
        let mut groups: [Vec<usize>; 3] = Default::default();
        for (i, t) in diff.tasks.iter().enumerate() {
            groups[match t.flip {
                TaskFlip::Regression => 0,
                TaskFlip::Improvement => 1,
                TaskFlip::UnchangedPass | TaskFlip::UnchangedFail => 2,
            }]
            .push(i);
        }
        let moved = |i: usize| {
            diff.tasks
                .get(i)
                .map_or(0.0, |t| (t.b.pass_rate() - t.a.pass_rate()).abs())
        };
        for flips in &mut groups[..2] {
            flips.sort_by(|&x, &y| moved(y).total_cmp(&moved(x)));
        }
        groups[2].sort_by_key(|&i| {
            diff.tasks
                .get(i)
                .is_some_and(|t| t.flip == TaskFlip::UnchangedPass)
        });
        Self { key, diff, groups }
    }

    fn group(&self, g: usize) -> impl Iterator<Item = &str> {
        self.groups[g]
            .iter()
            .filter_map(|&i| self.diff.tasks.get(i))
            .map(|t| t.task_id.as_str())
    }

    /// Where the cursor can stand, top to bottom: the flips, the unchanged tasks' summary row,
    /// and those tasks themselves while it is open.
    fn stops(&self, unchanged: bool) -> Vec<&str> {
        let mut out: Vec<&str> = self.group(0).chain(self.group(1)).collect();
        if !self.groups[2].is_empty() {
            out.push(UNCHANGED);
            if unchanged {
                out.extend(self.group(2));
            }
        }
        out
    }

    fn first_regression(&self) -> Option<&str> {
        self.groups[0]
            .first()
            .and_then(|&i| self.diff.tasks.get(i))
            .map(|t| t.task_id.as_str())
    }
}

#[derive(Default)]
pub struct State {
    pub a: usize,
    pub b: usize,
    /// The pair was chosen, by hand or by `settle`, rather than being the default.
    picked: bool,
    /// The task under the cursor; the first listed when unset or gone.
    cursor: Option<String>,
    open: Open,
    /// Whether the unchanged tasks are listed; unset, only when nothing flipped.
    unchanged: Option<bool>,
    /// Heights as last laid out: the table with its head and foot, and the open comparison.
    table_h: f32,
    panel_h: f32,
    cache: RefCell<Option<Rc<Lab>>>,
}

impl State {
    pub fn set(&mut self, a: usize, b: usize) {
        self.a = a;
        self.b = b;
        self.picked = true;
        self.cursor = None;
        self.open = Open::Auto;
        self.unchanged = None;
        self.cache.replace(None);
    }

    fn unchanged_open(&self, lab: &Lab) -> bool {
        self.unchanged
            .unwrap_or_else(|| lab.groups[0].is_empty() && lab.groups[1].is_empty())
    }

    fn stops<'a>(&self, lab: &'a Lab) -> Vec<&'a str> {
        lab.stops(self.unchanged_open(lab))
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
            Open::Auto => lab.first_regression(),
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
    let scored = |r: &Run| r.trials.iter().filter(|t| t.scored()).count();
    let key = PairKey {
        a: a.id.clone(),
        b: b.id.clone(),
        scored: (scored(a), scored(b)),
    };
    if let Some(hit) = s.diff.cache.borrow().as_ref().filter(|l| l.key == key) {
        return Some(hit.clone());
    }
    let fresh = Rc::new(Lab::compute(key, a, b));
    s.diff.cache.replace(Some(fresh.clone()));
    Some(fresh)
}

/// The newest finished run with an earlier one on its model; failing that, the newest run with
/// any run before it. Returned as `(baseline, candidate)`.
fn latest_pair(data: &Dataset) -> Option<(usize, usize)> {
    let mut newest: Vec<usize> = (0..data.runs.len()).collect();
    newest.sort_by_key(|&i| std::cmp::Reverse(data.runs.get(i).map(|r| r.started_unix)));
    let find = |finished: bool, same_model: bool| {
        newest.iter().find_map(|&b| {
            let run = data.runs.get(b)?;
            let a = data.previous_of(b)?;
            let base = data.runs.get(a)?;
            ((!finished || !run.live()) && (!same_model || base.model == run.model))
                .then_some((a, b))
        })
    };
    find(true, true)
        .or_else(|| find(true, false))
        .or_else(|| find(false, false))
}

pub fn settle(s: &mut App) {
    // A refresh can reorder runs: follow the pair on screen by id, not by position.
    let ids = s
        .diff
        .cache
        .borrow()
        .as_ref()
        .map(|l| (l.key.a.clone(), l.key.b.clone()));
    if let Some((a, b)) = ids
        && let (Some(a), Some(b)) = (s.data.run_index(&a), s.data.run_index(&b))
    {
        s.diff.a = a;
        s.diff.b = b;
    }
    let n = s.data.runs.len();
    let valid = s.diff.a < n && s.diff.b < n;
    if valid && s.diff.picked {
        return;
    }
    match latest_pair(&s.data) {
        Some((a, b)) => s.diff.set(a, b),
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
    let open = !s.diff.unchanged_open(&lab);
    s.diff.unchanged = Some(open);
    s.diff.cursor = Some(UNCHANGED.to_owned());
    tx.instant();
    // Bring the first of them up over the pinned row, so opening it is seen to do something.
    if let Some(first) = lab.group(2).next().filter(|_| open) {
        tx.scroll_into_view_in(SCROLL, format!("item-{first}"));
    }
}

fn open_side(s: &mut App, task: &str, candidate: bool, tx: &mut Tx) {
    let at = if candidate { s.diff.b } else { s.diff.a };
    if let Some(trial) = s.data.runs.get(at).and_then(|r| r.representative(task)) {
        s.open_trial(at, trial, tx);
    }
}

pub fn on_key(s: &mut App, press: Press, tx: &mut Tx) -> bool {
    let Some(lab) = lab(s).filter(|_| s.data.runs.len() > 1) else {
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
        Press::Down => step(1),
        Press::Up => step(-1),
        Press::Home => step(isize::MIN),
        Press::End => step(isize::MAX),
        Press::Enter => {
            match cursor {
                Some(row) if row == UNCHANGED => toggle_unchanged(s, tx),
                Some(task) => toggle(s, &task, tx),
                None => {}
            }
            return true;
        }
        Press::Esc => {
            if s.diff.opened(&lab).is_none() {
                return false;
            }
            s.diff.open = Open::None;
            tx.instant();
            return true;
        }
        Press::Char(c @ ('o' | 'O')) => {
            if let Some(task) = cursor {
                open_side(s, &task, c == 'o', tx);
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
        tx.scroll_into_view_in(SCROLL, format!("row-{task}"));
        s.diff.cursor = Some(task);
    }
    true
}

pub fn hints(s: &App) -> Vec<Hint> {
    if s.data.runs.len() < 2 {
        return vec![];
    }
    let on_summary = lab(s).is_some_and(|l| s.diff.cursor(&l) == Some(UNCHANGED));
    vec![
        (&["j", "k"], "move"),
        (
            &["\u{21b5}"],
            if on_summary {
                "show or fold"
            } else {
                "inspect"
            },
        ),
        (&["a", "b"], "pick runs"),
        (&["s"], "swap"),
        (&["o"], "open trace"),
    ]
}

pub fn view(s: &App, p: Paint) -> El {
    let page = col()
        .key("diff")
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .child(ui::header(
            p,
            "diff-header",
            "Diff Lab",
            "B against A",
            vec![],
        ))
        .child(ui::hrule(p));
    let two = s.data.runs.len() > 1;
    let (Some((a, b)), Some(lab), true) = (pair(s), lab(s), two) else {
        return page.child(centred(needs_two(p)));
    };
    let page = page.child(pair_bar(s, p, a, b)).child(ui::hrule(p));
    if lab.diff.tasks.is_empty() {
        return page.child(centred(
            EmptyState::new("diff-disjoint", &icons::LAYOUT_RIGHT, "No shared tasks")
                .description(format!(
                    "{} scored {} tasks and {} scored {}, with none in common. Press a or b to pick another run.",
                    a.id,
                    lab.diff.only_in_a.len(),
                    b.id,
                    lab.diff.only_in_b.len(),
                ))
                .build(p),
        ));
    }
    page.child(finding(p, a, b, &lab.diff))
        .child(deltas(s, p, a, b, &lab.diff))
        .child(ui::hrule(p))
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

fn pair_bar(s: &App, p: Paint, a: &Run, b: &Run) -> El {
    let mid = ui::tactile(col(), p)
        .key("swap")
        .role("button")
        .label("Swap A and B")
        .w(if roomy(s) { 64.0 } else { 46.0 })
        .h_full()
        .center()
        .gap(3.0)
        .on_press(swap)
        .child(ui::keys(p, "swap-key", &["s"]))
        .child(ui::word(p, "swap", p.muted()));
    row()
        .key("pair")
        .w_full()
        .h(66.0)
        .items_stretch()
        .child(slot(s, p, a, false))
        .child(ui::vrule(p))
        .child(mid)
        .child(ui::vrule(p))
        .child(slot(s, p, b, true))
}

fn slot(s: &App, p: Paint, run: &Run, candidate: bool) -> El {
    let (key, label, cap) = if candidate {
        ("slot-b", "candidate", "b")
    } else {
        ("slot-a", "baseline", "a")
    };
    let st = run.stats();
    let mut top = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(ui::keys(p, "cap", &[cap]))
        .child(ui::eyebrow(p, label))
        .child(ui::word(p, &run.id, p.muted()))
        .child(ui::word(
            p,
            &format!("{} ago", ui::age(s.data.now_unix, run.started_unix)),
            p.muted(),
        ));
    if run.live() {
        let stale = s.offline();
        top = top.child(ui::run_dot(p, stale, 6.0)).child(ui::word(
            p,
            &format!("{}/{} scored", st.scored, st.trials),
            if stale { p.muted() } else { verdict(p).live },
        ));
    }
    let facts = format!("{} \u{b7} {}", run.model, run.harness);
    let name = row()
        .w_full()
        .gap(10.0)
        .items_baseline()
        .child(
            text(run.name.clone())
                .font(ui::sans(p, 14.0, 600.0))
                .color(p.text())
                .nowrap(),
        )
        .child(
            text(facts)
                .font(ui::fig(p, 11.5))
                .color(p.muted())
                .truncate()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        );
    let rate = if st.scored == 0 {
        "\u{2013}".to_owned()
    } else {
        format!("{:.1}%", st.pass_at_1 * 100.0)
    };
    ui::tactile(row(), p)
        .key(key)
        .role("button")
        .label(format!(
            "{label}: {} {}. Pick the next run",
            run.id, run.name
        ))
        .grow(1.0)
        .w(0.0)
        .min_w(0.0)
        .h_full()
        .px(PAD)
        .gap(10.0)
        .center_y()
        .on_press(move |s: &mut App| cycle(s, candidate, 1))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(4.0)
                .child(top)
                .child(name),
        )
        .child(
            col()
                .items_end()
                .child(
                    text(rate)
                        .font(ui::fig_strong(p, 18.0))
                        .color(p.text())
                        .nowrap(),
                )
                .child(ui::word(
                    p,
                    &format!("{}/{}", st.passed, st.scored),
                    p.muted(),
                )),
        )
}

// ---- the finding -------------------------------------------------------------------------

/// Which way an interval clears zero, if it does.
fn clears_zero(b: &PairedBootstrap) -> Option<bool> {
    if b.n_pairs == 0 {
        None
    } else if b.ci95.low > 0.0 {
        Some(true)
    } else if b.ci95.high < 0.0 {
        Some(false)
    } else {
        None
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The flips in words, and whether the overall change is more than noise.
fn finding_copy(d: &RunDiff) -> (String, &'static str) {
    let flips = match (d.regressions, d.improvements) {
        (0, 0) => "No task flipped".to_owned(),
        (r, 0) => format!("B regressed on {}", plural(r, "task", "tasks")),
        (0, i) => format!("B improved on {}", plural(i, "task", "tasks")),
        (r, i) => format!(
            "B regressed on {} and improved on {i}",
            plural(r, "task", "tasks")
        ),
    };
    let still = d.pass_rate.delta.abs() < 1e-9;
    let weight = match clears_zero(&d.pass_rate) {
        _ if still => "The overall pass rate did not move.",
        None => "The overall change is within noise.",
        Some(_) if d.pass_rate.p_value >= 0.05 => {
            "Borderline: the interval excludes zero, the p-value does not agree."
        }
        Some(true) => "The overall gain is significant.",
        Some(false) => "The overall drop is significant.",
    };
    (flips, weight)
}

fn finding(p: Paint, a: &Run, b: &Run, d: &RunDiff) -> El {
    let (head, note) = if a.id == b.id {
        (
            "A and B are the same run".to_owned(),
            "Every delta is zero. Press a or b to pick another.",
        )
    } else {
        finding_copy(d)
    };
    row()
        .key("finding")
        .role("status")
        .w_full()
        .px(PAD)
        .pt(14.0)
        .gap(12.0)
        .items_baseline()
        .child(text(head).font(ui::title(p, 18.0)).color(p.text()).nowrap())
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

fn deltas(s: &App, p: Paint, a: &Run, b: &Run, d: &RunDiff) -> El {
    let v = verdict(p);
    let boot = &d.pass_rate;
    let ink = match clears_zero(boot) {
        Some(true) => v.pass,
        Some(false) => v.fail,
        None => p.text(),
    };
    let from_to = |a: String, b: String| format!("{a} \u{2192} {b}");
    let rate = ui::stat_ink(
        p,
        "d-rate",
        "\u{394} pass rate",
        &signed(boot.delta * 100.0, 1),
        "pts",
        &from_to(
            format!("{:.1}%", mean(d, |t| t.a.pass_rate()) * 100.0),
            format!("{:.1}%", mean(d, |t| t.b.pass_rate()) * 100.0),
        ),
        ink,
    )
    .min_w(96.0);
    let (ci_label, ci_w, rail) = if roomy(s) {
        ("paired bootstrap 95% CI", 180.0, 104.0)
    } else {
        ("bootstrap 95% CI", 148.0, 72.0)
    };
    let ci = col()
        .key("d-ci")
        .grow(1.2)
        .min_w(ci_w)
        .gap(3.0)
        .child(ui::eyebrow(p, ci_label))
        .child(
            row()
                .h(32.0)
                .center_y()
                .child(
                    text(format!(
                        "[{}, {}]",
                        signed(boot.ci95.low * 100.0, 0),
                        signed(boot.ci95.high * 100.0, 0)
                    ))
                    .font(ui::fig_strong(p, 16.0))
                    .color(ink)
                    .nowrap(),
                )
                .gap(5.0)
                .child(ui::word(p, "pts", p.muted())),
        )
        .child(zero_interval(p, boot, rail, ink));
    let note = if s.pane_w() >= 1000.0 {
        format!(
            "n = {} task pairs, {} resamples",
            boot.n_pairs,
            ui::thousands(boot.n_resamples as u64)
        )
    } else {
        format!("{} pairs", boot.n_pairs)
    };
    let p_value = ui::stat(p, "d-p", "p-value", &p_copy(boot.p_value), "", &note).grow(1.7);
    let (cost_a, cost_b) = costs(a, b, d);
    let cost = ui::stat(
        p,
        "d-cost",
        "\u{394} cost / task",
        &signed_usd(cost_b - cost_a),
        "",
        &from_to(ui::usd(cost_a), ui::usd(cost_b)),
    )
    .min_w(94.0);
    let wall = ui::stat(
        p,
        "d-wall",
        "\u{394} wall / attempt",
        &signed_dur(d.wall_delta_ms),
        "",
        &from_to(
            ui::dur(mean(d, |t| t.a.mean_wall_ms).round() as u64),
            ui::dur(mean(d, |t| t.b.mean_wall_ms).round() as u64),
        ),
    )
    .min_w(100.0);
    col()
        .w_full()
        .px(PAD)
        .pt(12.0)
        .pb(14.0)
        .child(ui::stat_strip(
            p,
            "deltas",
            vec![rate, ci, p_value, cost, wall],
        ))
}

/// The interval against zero, on a scale just wide enough to hold it, its ends labelled in
/// points as the figure over it is.
fn zero_interval(p: Paint, b: &PairedBootstrap, w: f32, ink: Color) -> El {
    const H: f32 = 12.0;
    let reach = b.ci95.low.abs().max(b.ci95.high.abs());
    let scale = [0.05, 0.1, 0.25, 0.5]
        .into_iter()
        .find(|s| reach <= *s)
        .unwrap_or(1.0);
    let x = |v: f64| ((v / scale).clamp(-1.0, 1.0) as f32 + 1.0) / 2.0 * w;
    let (lo, hi) = (x(b.ci95.low), x(b.ci95.high));
    let shape = Shape::new()
        .rect([0.0, H / 2.0 - 0.5, w, 1.0], p.spec.border)
        .rect([w / 2.0 - 0.5, 0.0, 1.0, H], p.spec.border_strong)
        .rect(
            [lo, H / 2.0 - 1.0, (hi - lo).max(1.0), 2.0],
            ink.alpha(0.55),
        )
        .rect([x(b.delta) - 1.0, 1.0, 2.0, H - 2.0], ink);
    let end = |copy: String| text(copy).font(ui::fig(p, 10.5)).color(p.muted()).nowrap();
    let points = scale * 100.0;
    row()
        .h(16.0)
        .gap(6.0)
        .center_y()
        .child(end(format!("{MINUS}{points:.0}")))
        .child(canvas(shape.view_box(w, H)).size(w, H).a11y_hidden())
        .child(end(format!("+{points:.0}")))
}

// ---- the flip table ----------------------------------------------------------------------

fn figure_cell(w: f32, child: El) -> El {
    row().w(w).justify_end().child(child)
}

fn table(s: &App, p: Paint, a: &Run, b: &Run, lab: &Lab) -> El {
    let d = &lab.diff;
    let head = row()
        .key("diff-head")
        .w_full()
        .h(HEAD_H)
        .px(PAD)
        .gap(COL_GAP)
        .center_y()
        .child(row().w(COL_TASK).child(ui::eyebrow(p, "task")))
        .child(evidence(
            s,
            ui::eyebrow(p, "failed gate"),
            ui::eyebrow(p, "suite"),
        ))
        .child(row().w(COL_SLOPE).child(ui::eyebrow(p, "pass rate")))
        .child(figure_cell(COL_PASS, ui::eyebrow(p, "A")))
        .child(figure_cell(COL_PASS, ui::eyebrow(p, "B")))
        .child(figure_cell(COL_COST, ui::eyebrow(p, "\u{394} cost")))
        .child(figure_cell(COL_WALL, ui::eyebrow(p, "\u{394} wall")));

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
    let mut folded = None;
    let titles = [
        ("REGRESSIONS", "pass \u{2192} fail"),
        ("IMPROVEMENTS", "fail \u{2192} pass"),
        ("UNCHANGED", ""),
    ];
    for (g, (name, what)) in titles.into_iter().enumerate() {
        let what = if g == 2 {
            format!("{} fail, {} pass", d.unchanged_fail, d.unchanged_pass)
        } else {
            what.to_owned()
        };
        let head = group_head(p, name, &what, lab.groups[g].len());
        if g < 2 || lab.groups[g].is_empty() {
            list = list.child(head);
            at += GROUP_H;
            if lab.groups[g].is_empty() {
                feet.push(at);
            }
        } else {
            let open = s.diff.unchanged_open(lab);
            let head = unchanged_head(p, head, open, cursor == Some(UNCHANGED));
            if !open {
                folded = Some(head);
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
                .child(flip_row(s, p, a, b, t, here, open));
            at += ui::ROW_H;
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
    for (name, run, ids) in [
        ("ONLY IN A", a, &d.only_in_a),
        ("ONLY IN B", b, &d.only_in_b),
    ] {
        if ids.is_empty() {
            continue;
        }
        list = list.child(group_head(p, name, "not compared", ids.len()));
        at += GROUP_H;
        for id in ids {
            at += ui::ROW_H;
            feet.push(at);
            list = list.child(lone_row(s, p, run, id, name == "ONLY IN B"));
        }
    }
    let foot = if folded.is_some() { GROUP_H } else { 0.0 };
    let room = s.diff.table_h - HEAD_H - 1.0 - foot;
    let mut gap = 0.0;
    if room > 0.0 && at > room {
        let shown = ui::whole_rows(&feet, flowing.clone(), room);
        gap = room - shown;
        list = list.h(shown);
        if flowing.contains(&room) {
            list = list.scroll_edge_fade(ui::ROW_H);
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

/// The unchanged tasks' heading, which is also the row that lists or folds them.
fn unchanged_head(p: Paint, head: El, open: bool, here: bool) -> El {
    let base = row()
        .key("unchanged")
        .role("button")
        .label("Unchanged tasks")
        .expanded(open)
        .w_full()
        .items_center();
    let base = if here {
        ornament::selected(base, p, 0.0)
    } else {
        interact::hover_row(base, p, 0.0)
    };
    base.press(p.k.c.pressed)
        .on_press(toggle_unchanged)
        .child(head.w(0.0).grow(1.0))
        .child(row().h(32.0).pt(6.0).pr(PAD).center_y().child(ui::word(
            p,
            if open { "fold" } else { "show" },
            p.muted(),
        )))
}

fn group_head(p: Paint, name: &str, what: &str, n: usize) -> El {
    let mut r = row()
        .key(format!("group-{name}"))
        .role("heading")
        .level(2)
        .w_full()
        .h(32.0)
        .pt(6.0)
        .px(PAD)
        .gap(10.0)
        .center_y()
        .child(ui::eyebrow(p, name).color(if n == 0 { p.faint() } else { p.text() }))
        .child(
            text(n.to_string())
                .font(ui::fig_strong(p, 12.0))
                .color(if n == 0 { p.faint() } else { p.text() })
                .nowrap(),
        );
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

fn passes(p: Paint, o: &TaskOutcome, quiet: Color) -> El {
    let ink = if o.passes < o.trials {
        ui::heat(p, Some(o.pass_rate())).0
    } else {
        quiet
    };
    text(format!("{}/{}", o.passes, o.trials))
        .font(ui::fig(p, 12.5))
        .color(ink)
        .nowrap()
}

/// Where the pass rate went: a tick at A, a dot at B, on a 0 to 1 rail.
fn slope(p: Paint, t: &TaskDiff) -> El {
    const H: f32 = 12.0;
    let v = verdict(p);
    let (a, b) = (t.a.pass_rate() as f32, t.b.pass_rate() as f32);
    let ink = if b < a {
        v.fail
    } else if b > a {
        v.pass
    } else {
        p.faint()
    };
    let x = |r: f32| 3.0 + r * (COL_SLOPE - 6.0);
    let mid = H / 2.0;
    let mut shape = Shape::new().rect([3.0, mid - 0.5, COL_SLOPE - 6.0, 1.0], p.spec.border);
    if a != b {
        shape = shape
            .rect(
                [x(a.min(b)), mid - 1.0, x(a.max(b)) - x(a.min(b)), 2.0],
                ink,
            )
            .rect([x(a) - 1.0, mid - 4.0, 2.0, 8.0], ink);
    }
    shape = shape.rounded_rect([x(b) - 3.0, mid - 3.0, 6.0, 6.0], 3.0, ink);
    canvas(shape.view_box(COL_SLOPE, H))
        .size(COL_SLOPE, H)
        .a11y_hidden()
}

fn flip_row(s: &App, p: Paint, a: &Run, b: &Run, t: &TaskDiff, here: bool, open: bool) -> El {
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
    let base = row()
        .key(format!("row-{}", t.task_id))
        .w_full()
        .h(ui::ROW_H)
        .px(PAD)
        .gap(COL_GAP)
        .center_y();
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
    base.press(p.k.c.pressed)
        .role("row")
        .label(format!(
            "{}: A {}/{}, B {}/{}",
            t.task_id, t.a.passes, t.a.trials, t.b.passes, t.b.trials
        ))
        .a11y_selected(here)
        .expanded(open)
        .on_press(move |s: &mut App, tx: &mut Tx| toggle(s, &id, tx))
        .child(
            row().w(COL_TASK).child(
                text(t.task_id.clone())
                    .font(if here || !quiet {
                        p.strong()
                    } else {
                        p.row_title()
                    })
                    .color(ink)
                    .truncate(),
            ),
        )
        .child(evidence(
            s,
            text(gate).font(ui::fig(p, 11.5)).color(muted).truncate(),
            suite(s, &t.task_id).font(ui::fig(p, 11.5)).color(muted),
        ))
        .child(slope(p, t))
        .child(figure_cell(COL_PASS, passes(p, &t.a, muted)))
        .child(figure_cell(COL_PASS, passes(p, &t.b, muted)))
        .child(figure_cell(
            COL_COST,
            delta(signed_usd(cost), cost.abs() < 0.0005),
        ))
        .child(figure_cell(
            COL_WALL,
            delta(signed_dur(wall), wall.abs() < 0.5),
        ))
}

/// What failed, then the suite where the pane has room for both.
fn evidence(s: &App, gate: El, suite: El) -> El {
    let cell = row()
        .grow(1.0)
        .w(0.0)
        .min_w(0.0)
        .gap(COL_GAP)
        .center_y()
        .child(row().grow(1.0).w(0.0).min_w(0.0).child(gate));
    if !roomy(s) {
        return cell;
    }
    cell.child(row().w(COL_SUITE).child(suite))
}

fn suite(s: &App, task: &str) -> El {
    text(s.data.suite_of(task).to_owned()).truncate()
}

/// A task only one run scored: listed, but no part of any figure above.
fn lone_row(s: &App, p: Paint, run: &Run, task: &str, candidate: bool) -> El {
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
    row()
        .key(format!("lone-{task}"))
        .w_full()
        .h(ui::ROW_H)
        .px(PAD)
        .gap(COL_GAP)
        .center_y()
        .child(
            row().w(COL_TASK).child(
                text(task.to_owned())
                    .font(p.row_title())
                    .color(p.muted())
                    .truncate(),
            ),
        )
        .child(evidence(
            s,
            text(failed_gates(run, task))
                .font(ui::fig(p, 11.5))
                .color(p.muted())
                .truncate(),
            suite(s, task).font(ui::fig(p, 11.5)).color(p.muted()),
        ))
        .child(row().w(COL_SLOPE))
        .child(figure_cell(COL_PASS, left))
        .child(figure_cell(COL_PASS, right))
        .child(row().w(COL_COST))
        .child(row().w(COL_WALL))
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

fn attempt<'a>(run: &'a Run, task: &str) -> Option<&'a Trial> {
    run.representative(task).and_then(|i| run.trials.get(i))
}

fn inspection(s: &App, p: Paint, a: &Run, b: &Run, task: &str) -> El {
    let gates = paired_gates(attempt(a, task), attempt(b, task));
    let left = side(s, p, a, task, &gates, false);
    let right = side(s, p, b, task, &gates, true);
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
        _ => "running",
    }
}

/// One side of the comparison: how its attempt went, and what it changed.
fn side(s: &App, p: Paint, run: &Run, task: &str, pairs: &Gates, candidate: bool) -> (El, El) {
    let name = if candidate { "B" } else { "A" };
    let body = col().key(format!("side-{name}")).min_w(0.0).gap(4.0);
    let Some(t) = attempt(run, task) else {
        let none = ui::word(p, &format!("{} has no attempt here", run.id), p.muted());
        return (body.child(none), col());
    };
    let v = verdict(p);
    let ink = if t.live() {
        if s.offline() { p.muted() } else { v.live }
    } else {
        ui::verdict_ink(p, v, t.scored().then(|| t.passed()))
    };
    let total = run.trials_for(task).count();
    let nth = run
        .trials_for(task)
        .position(|(_, x)| std::ptr::eq(x, t))
        .map_or(1, |i| i + 1);
    let wall = ui::dur(t.wall_ms());
    let facts = if roomy(s) {
        format!(
            "attempt {nth} of {total} \u{b7} {wall} \u{b7} {}",
            ui::usd(t.rec.cost_usd)
        )
    } else {
        format!("{nth} of {total} \u{b7} {wall}")
    };
    let id = task.to_owned();
    let head = row()
        .key("side-head")
        .w_full()
        .h(22.0)
        .gap(10.0)
        .center_y()
        .child(
            text(name)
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
            text(facts)
                .font(ui::fig(p, 11.5))
                .color(p.muted())
                .truncate()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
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
                .child(ui::word(p, "trace", p.muted()))
                .child(ui::keys(
                    p,
                    "trace-key",
                    if candidate { &["o"] } else { &["Shift", "o"] },
                )),
        );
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
        if !held.is_empty() {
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
        changes.child(ui::word(p, "workspace unchanged", p.muted()))
    } else {
        changes
            .child(
                row()
                    .gap(8.0)
                    .center_y()
                    .child(ui::eyebrow(p, "workspace diff"))
                    .child(ui::word(p, &format!("+{plus}"), v.pass))
                    .child(ui::word(p, &format!("{MINUS}{minus}"), v.fail)),
            )
            .child(ui::diff(p, "patch", &t.diff, Some(DIFF_LINES)))
    };
    (body.child(head).child(list), changes)
}

fn gate_row(p: Paint, name: &str, g: Option<&GateResult>) -> El {
    let v = verdict(p);
    let failed = g.is_some_and(|g| !g.passed);
    // A pass is the expected state and stays quiet; the failure is what the eye is here for.
    let (word, ink) = match g {
        Some(_) if failed => ("fail", v.fail),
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
                .color(v.fail)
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
        on_key(&mut s, Press::Char('o'), &mut tx);
        assert_eq!(s.traj.trial.map(|t| t.0), Some(s.diff.b));
        on_key(&mut s, Press::Char('O'), &mut tx);
        assert_eq!(s.traj.trial.map(|t| t.0), Some(s.diff.a));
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
        let (head, note) = finding_copy(&lab(&s).unwrap().diff);
        assert_eq!(head, "B regressed on 2 tasks and improved on 1");
        assert_eq!(note, "The overall change is within noise.");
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
        assert_eq!(s.diff.stops(&lab).len(), folded + lab.groups[2].len());
        on_key(&mut s, Press::Down, &mut tx);
        assert_eq!(s.diff.cursor(&lab), lab.group(2).next());
        on_key(&mut s, Press::Up, &mut tx);
        on_key(&mut s, Press::Enter, &mut tx);
        assert_eq!(s.diff.stops(&lab).len(), folded);
        // A run against itself flips nothing, so its tasks are all there is to list.
        let b = s.diff.b;
        s.diff.set(b, b);
        let same = super::lab(&s).unwrap();
        assert!(s.diff.unchanged_open(&same));
    }
}
