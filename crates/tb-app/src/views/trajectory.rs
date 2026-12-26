//! Trajectory Inspector: one attempt read top to bottom, as the agent lived it. The trace holds
//! the page; the verifier's gates, timings and cost stand beside it as evidence.

mod controls;
pub mod find;
mod patch;

use rune::{
    Color, El, GrowthSpec, Key, KeyEvent, ScrollSpec, Shape, Span, TextEdit, TextHighlight, Tx,
    canvas, col, el, icon, rich, row, text,
};
use rune_ui::{
    EmptyState, Paint, SearchBar, SearchBarState, TabBar, TabItem, cycle_tab, icons, interact,
    ornament, surface,
};
use tb_core::{AtifStep, GateResult, StepKind, ToolCall, TrialStatus};

use super::Hint;
use crate::app::{App, Press};
use crate::client::{self, Req};
use crate::data::{self, Run, Trial};
use crate::theme::verdict;
use crate::ui;
use controls::{Rollouts, Trace};
use find::{Find, Terms};

const SEARCH: &str = "traj-search";
const SEARCH_INPUT: &str = "traj-search-input";
/// The evidence rail, right of the trace.
const RAIL_W: f32 = 272.0;
/// Below this width the rollout picker folds into the header.
const TRACE_MIN: f32 = 640.0;
/// The rollouts rail, left of the trace.
const ROLLOUTS_W: f32 = 328.0;
/// Below this window width the rollouts rail folds into a switcher in the header.
const ROLLOUTS_MIN_WIN: f32 = 1050.0;
const ROLLOUT_ROW: f32 = 48.0;
const ATTEMPT_W: f32 = 28.0;
const ROLLOUTS_SCROLL: &str = "rollouts-scroll";
/// Height of the line that says what a live attempt is doing.
const ACTIVITY_H: f32 = 34.0;
const NUM_W: f32 = 38.0;
/// The number gutter once a trial runs past the hour.
const NUM_W_HOURS: f32 = 52.0;
const KIND_W: f32 = 60.0;
const TRAIL_W: f32 = 72.0;
/// The most lines any one block lays out; the artifact on disk has the rest.
const MAX_LINES: usize = 4000;
const LOG_ROW: f32 = 18.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Timeline,
    Verifier,
    Diff,
    Logs,
}

impl Tab {
    const IDS: [&'static str; 4] = ["timeline", "verifier", "diff", "logs"];

    fn id(self) -> &'static str {
        match self {
            Self::Timeline => "timeline",
            Self::Verifier => "verifier",
            Self::Diff => "diff",
            Self::Logs => "logs",
        }
    }

    fn from_id(id: &str) -> Self {
        match id {
            "verifier" => Self::Verifier,
            "diff" => Self::Diff,
            "logs" => Self::Logs,
            _ => Self::Timeline,
        }
    }
}

pub struct State {
    /// Run index, then trial index within that run.
    pub trial: Option<(usize, usize)>,
    /// The selected step. May run past the end (a live trial opens on "the newest"); read it
    /// through `selected`.
    pub step: usize,
    /// Stick to the newest step of a live trial.
    pub follow: bool,
    pub tab: Tab,
    /// Whether the selected step shows its whole output.
    pub expanded: bool,
    pub preview_lines: usize,
    pub wrap: bool,
    pub wall_time: bool,
    expand_all: bool,
    log_step: Option<usize>,
    show_generated: bool,
    trace: Trace,
    rollouts: Rollouts,
    rollout_search: SearchBarState,
    pub search: SearchBarState,
    /// Steps that contain the query, in order.
    matches: Vec<usize>,
    /// What the query finds outside the open trace.
    pub find: Find,
    /// Whether the open timeline has been laid out and brought its selection into view.
    shown: bool,
    /// The rollouts rail is put away with `b`.
    pub rail_hidden: bool,
    /// Details temporarily replaces the rollout list without changing its preference.
    pub details: bool,
    /// A run picked in the rail whose rollouts have not arrived yet, by id.
    pub run: Option<String>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            trial: None,
            step: 0,
            follow: false,
            tab: Tab::Timeline,
            expanded: false,
            preview_lines: 6,
            wrap: true,
            wall_time: false,
            expand_all: false,
            log_step: None,
            show_generated: false,
            trace: Trace::All,
            rollouts: Rollouts::All,
            rollout_search: SearchBarState::default(),
            search: SearchBarState::default(),
            matches: Vec::new(),
            find: Find::default(),
            shown: false,
            rail_hidden: false,
            details: false,
            run: None,
        }
    }
}

impl State {
    pub fn open(&mut self, run: usize, trial: usize, live: bool) {
        *self = Self {
            trial: Some((run, trial)),
            step: if live { usize::MAX } else { 0 },
            follow: live,
            rail_hidden: self.rail_hidden,
            preview_lines: self.preview_lines,
            wrap: self.wrap,
            wall_time: self.wall_time,
            rollouts: self.rollouts,
            rollout_search: std::mem::take(&mut self.rollout_search),
            ..Self::default()
        };
    }

    fn query(&self) -> &str {
        self.search.query()
    }
}

/// Even with a wide sidebar, reserve enough space for the trace.
fn can_list(s: &App) -> bool {
    s.win.get().0 >= ROLLOUTS_MIN_WIN && s.pane_w() >= ROLLOUTS_W + TRACE_MIN
}

fn rollouts_shown(s: &App) -> bool {
    can_list(s) && !s.traj.rail_hidden && !s.traj.details && !s.data.runs.is_empty()
}

/// Width left for the trace and its evidence.
fn trace_w(s: &App) -> f32 {
    let rail = if rollouts_shown(s) {
        ROLLOUTS_W + 1.0
    } else {
        0.0
    };
    s.pane_w() - rail
}

/// Keep search results compact where the trace is narrow.
fn narrow(s: &App) -> bool {
    trace_w(s) < 912.0 || s.traj.details
}

fn toggle_details(s: &mut App, tx: &mut Tx) {
    s.traj.details = !s.traj.details;
    reveal_rollout(s, tx);
}

fn reveal_rollout(s: &App, tx: &mut Tx) {
    if rollouts_shown(s)
        && let Some((r, i)) = s.traj.trial
        && let Some(run) = s.data.runs.get(r)
        && run.trials.get(i).is_some_and(|t| s.traj.includes(t))
        && let Some(group) = visible_groups(s, run).position(|g| g.contains(&i))
    {
        tx.scroll_into_view_in(ROLLOUTS_SCROLL, group_key(group));
    }
}

/// The run the rollouts rail lists: one just picked, else the open attempt's.
fn rail_run(s: &App) -> Option<usize> {
    let picked = s.traj.run.as_ref().and_then(|id| s.data.run_index(id));
    picked.or(s.traj.trial.map(|t| t.0))
}

fn group_key(i: usize) -> String {
    format!("rollout-group-{i}")
}

/// Each row keeps its task name beside up to three attempts, even halfway through
/// a long series. Preserve the trial order used by the bracket keys.
fn rollout_groups(trials: &[Trial]) -> impl Iterator<Item = std::ops::Range<usize>> {
    trials
        .chunk_by(|a, b| a.rec.task_id == b.rec.task_id && a.rec.model == b.rec.model)
        .flat_map(|task| task.chunks(3))
        .scan(0, |index, attempts| {
            let start = *index;
            *index += attempts.len();
            Some(start..*index)
        })
}

fn current(s: &App) -> Option<(&Run, &Trial)> {
    let (r, t) = s.traj.trial?;
    let run = s.data.runs.get(r)?;
    Some((run, run.trials.get(t)?))
}

fn visible_groups<'a>(
    s: &'a App,
    run: &'a Run,
) -> impl Iterator<Item = std::ops::Range<usize>> + 'a {
    rollout_groups(&run.trials)
        .filter(|group| group.clone().any(|i| s.traj.includes(&run.trials[i])))
}

fn step_count(s: &App) -> usize {
    current(s).map_or(0, |(_, t)| t.steps.len())
}

fn visible_step(s: &App, at: usize, forward: bool) -> Option<usize> {
    let steps = &current(s)?.1.steps;
    let includes = |&i: &usize| s.traj.trace.includes(&steps[i]);
    if forward {
        (at..steps.len()).find(includes)
    } else {
        (0..steps.len().min(at.saturating_add(1))).rfind(includes)
    }
}

fn selected(s: &App) -> usize {
    let at = s.traj.step.min(step_count(s).saturating_sub(1));
    if s.traj.trace == Trace::All {
        return at;
    }
    visible_step(s, at, true)
        .or_else(|| visible_step(s, at, false))
        .unwrap_or(at)
}

fn scroll_key(trial: &Trial, tab: Tab) -> String {
    format!("traj-{}-{}", tab.id(), trial.rec.trial_id)
}

fn row_key(i: usize) -> String {
    format!("step-{i}")
}

// Search.

/// Recomputes the matches and moves to the first one at or after the selection.
fn research(s: &mut App) {
    find::typed(s);
    to_match(s);
}

fn to_match(s: &mut App) {
    let at = selected(s);
    let m = &s.traj.matches;
    if let Some(&to) = m.iter().find(|&&i| i >= at).or_else(|| m.first()) {
        if to != at {
            s.traj.expanded = false;
        }
        s.traj.step = to;
        s.traj.follow = false;
    }
}

fn clear_search(s: &mut App, tx: &mut Tx) {
    s.traj.search.clear_and_close(tx);
    s.traj.matches.clear();
    find::clear(s);
}

/// Steps to the next (`1`) or previous (`-1`) match, wrapping.
fn next_match(s: &mut App, by: isize, tx: &mut Tx) {
    let at = selected(s);
    let m = &s.traj.matches;
    let to = if by > 0 {
        m.iter().find(|&&i| i > at).or_else(|| m.first())
    } else {
        m.iter().rev().find(|&&i| i < at).or_else(|| m.last())
    };
    if let Some(&to) = to {
        s.traj.tab = Tab::Timeline;
        select(s, to, tx);
    }
}

fn field_key(s: &mut App, ev: &KeyEvent, tx: &mut Tx) -> bool {
    match ev.key {
        Key::Enter => {
            find::retry(s);
            if s.traj.matches.is_empty() {
                // Nothing to step through here: the best result is the next match.
                find::open(s, 0, tx);
            } else {
                next_match(s, if ev.mods.shift { -1 } else { 1 }, tx);
            }
            true
        }
        Key::Tab if !s.traj.find.rows.is_empty() => {
            s.traj.search.open = false;
            s.traj.find.focus = true;
            tx.blur();
            true
        }
        // Hand the keyboard back to the trace and keep the query lit.
        Key::Down | Key::Tab => {
            s.traj.search.open = false;
            tx.blur();
            true
        }
        _ => false,
    }
}

// Moving about.

fn select(s: &mut App, to: usize, tx: &mut Tx) {
    let Some(key) = current(s).map(|(_, t)| scroll_key(t, Tab::Timeline)) else {
        return;
    };
    let to = to.min(step_count(s).saturating_sub(1));
    if to != selected(s) {
        s.traj.expanded = false;
    }
    if s.traj.follow {
        s.traj.follow = false;
        tx.release_stick_bottom(key.clone());
    }
    s.traj.step = to;
    s.traj.find.let_go();
    tx.instant();
    tx.scroll_into_view_in(key, row_key(to));
}

/// A press selects a step; pressing the selected one opens or folds its output, as `Enter` does.
fn press_step(s: &mut App, i: usize, tx: &mut Tx) {
    if i == selected(s) {
        toggle_output(s, tx);
    } else {
        select(s, i, tx);
    }
}

fn toggle_output(s: &mut App, tx: &mut Tx) {
    s.traj.expanded = !s.traj.expanded;
    tx.instant();
}

fn follow(s: &mut App, on: bool, tx: &mut Tx) {
    let Some(key) = current(s).map(|(_, t)| scroll_key(t, Tab::Timeline)) else {
        return;
    };
    s.settings.defaults.follow = on;
    s.traj.follow = on;
    if on {
        s.traj.tab = Tab::Timeline;
        s.traj.step = usize::MAX;
        s.traj.expanded = false;
        tx.instant();
        tx.scroll_to_bottom_instant(key);
    } else {
        s.traj.step = selected(s);
        tx.release_stick_bottom(key);
    }
}

/// The attempt before or after this one at the same task, keeping the tab and the query, so
/// attempts can be flipped through on whichever evidence is being compared.
fn switch_attempt(s: &mut App, by: isize, tx: &mut Tx) {
    let (Some((run, trial)), Some((r, t))) = (s.traj.trial, current(s)) else {
        return;
    };
    let siblings: Vec<usize> = r.trials_for(&t.rec.task_id).map(|(i, _)| i).collect();
    let Some(at) = siblings.iter().position(|&i| i == trial) else {
        return;
    };
    if let Some(&to) = at.checked_add_signed(by).and_then(|i| siblings.get(i)) {
        open_attempt(s, run, to, tx);
    }
}

fn open_attempt(s: &mut App, run: usize, trial: usize, tx: &mut Tx) {
    let trace = s.traj.trace;
    let expand_all = s.traj.expand_all;
    let tab = s.traj.tab;
    let details = s.traj.details;
    let search = std::mem::take(&mut s.traj.search);
    let found = std::mem::take(&mut s.traj.find);
    s.open_trial(run, trial, tx);
    s.traj.trace = trace;
    s.traj.expand_all = expand_all;
    s.traj.tab = tab;
    s.traj.details = details;
    s.traj.search = search;
    s.traj.find = found;
    if !s.traj.query().is_empty() {
        find::sync(s);
        to_match(s);
    }
}

/// The attempt a run opens on from the rail: one running now, else the first failure, else the
/// first.
fn first_rollout(run: &Run) -> Option<usize> {
    let of = |f: &dyn Fn(&Trial) -> bool| run.trials.iter().position(f);
    of(&Trial::live)
        .or_else(|| of(&|t| t.scored() && !t.passed()))
        .or_else(|| of(&|_| true))
}

/// Opens a rollout from the rail or its keys, keeping the tab and the query.
fn open_rollout(s: &mut App, run: usize, trial: usize, tx: &mut Tx) {
    s.select_run(run);
    open_attempt(s, run, trial, tx);
    reveal_rollout(s, tx);
}

/// The rollout before or after the open one in its run, in the rail's order.
fn step_rollout(s: &mut App, by: isize, tx: &mut Tx) {
    let Some((run, trial)) = s.traj.trial else {
        return;
    };
    let Some(r) = s.data.runs.get(run) else {
        return;
    };
    let filtering = rollouts_shown(s);
    let visible = |&i: &usize| !filtering || s.traj.includes(&r.trials[i]);
    let next = if by > 0 {
        (trial.saturating_add(1)..r.trials.len()).find(visible)
    } else {
        (0..trial.min(r.trials.len())).rfind(visible)
    };
    if let Some(to) = next {
        open_rollout(s, run, to, tx);
    }
}

/// Shows `run` in the rail and opens its most telling rollout, asking for them when the run has
/// never been fetched.
fn set_run(s: &mut App, run: usize, tx: &mut Tx) {
    let Some(r) = s.data.runs.get(run) else {
        return;
    };
    match first_rollout(r) {
        Some(trial) => open_rollout(s, run, trial, tx),
        None => {
            let id = r.id.clone();
            s.select_run(run);
            s.send(Req::LoadRun(id.clone()));
            s.traj.trial = None;
            s.traj.details = false;
            s.traj.run = Some(id);
            tx.instant();
        }
    }
}

/// The run above or below the rail's, newest first.
fn step_run(s: &mut App, by: isize, tx: &mut Tx) {
    let n = s.data.runs.len();
    let at = rail_run(s).unwrap_or(s.runs.run);
    if let Some(to) = at.checked_add_signed(by).filter(|&to| to < n) {
        set_run(s, to, tx);
    }
}

/// A run's rollouts arrived: one picked in the rail while it was still empty opens now.
pub fn on_run(s: &mut App, tx: &mut Tx) {
    let Some(run) = s.traj.run.as_ref().and_then(|id| s.data.run_index(id)) else {
        return;
    };
    if s.traj.trial.is_none()
        && let Some(trial) = first_rollout(&s.data.runs[run])
    {
        let here = s.view;
        let back = s.back.clone();
        open_rollout(s, run, trial, tx);
        // Opening is not a request to come here; the rollouts may land while looking elsewhere.
        s.view = here;
        s.back = back;
    }
}

/// Agent output streamed into the open attempt.
pub fn on_log(s: &mut App, tx: &mut Tx) {
    if let Some((_, trial)) = current(s)
        && s.traj.follow
        && s.traj.tab == Tab::Logs
    {
        tx.scroll_to_bottom_instant(scroll_key(trial, Tab::Logs));
    }
}

/// A step arrived or was filled in on the open attempt.
pub fn on_stream(s: &mut App, tx: &mut Tx) {
    let Some((_, trial)) = current(s) else {
        return;
    };
    let key = scroll_key(trial, Tab::Timeline);
    let terms = Terms::parse(s.traj.query());
    let last = trial.steps.len().checked_sub(1);
    if let Some(i) = last {
        let matched = s.traj.trace.includes(&trial.steps[i]) && terms.in_step(&trial.steps[i]);
        match (s.traj.matches.last() == Some(&i), matched) {
            (false, true) => s.traj.matches.push(i),
            (true, false) => {
                s.traj.matches.pop();
            }
            _ => {}
        }
    }
    if s.traj.follow {
        s.traj.step = last.unwrap_or(0);
        s.traj.expanded = false;
        tx.instant();
        tx.scroll_to_bottom_instant(key);
    }
}

pub fn scene_search(s: &mut App, q: &str) {
    s.traj.search.open = true;
    s.traj.search.edit = TextEdit::new(q);
    s.traj.tab = Tab::Timeline;
    research(s);
    if s.traj.matches.is_empty() {
        let terms = Terms::parse(q);
        let found = s.data.runs.iter().enumerate().find_map(|(r, run)| {
            let holds = |t: &Trial| t.steps.iter().any(|step| terms.in_step(step));
            run.trials.iter().position(holds).map(|t| (r, t))
        });
        if found.is_some() {
            s.traj.trial = found;
            s.traj.step = 0;
            research(s);
        }
    }
}

pub fn scene_live(s: &mut App) {
    let live = s.data.runs.iter().enumerate().find_map(|(r, run)| {
        let t = run.trials.iter().position(Trial::live)?;
        run.live().then_some((r, t))
    });
    if let Some((r, t)) = live {
        s.traj.open(r, t, s.settings.defaults.follow);
        s.traj.step = selected(s);
    }
}

/// The open attempt on its Logs tab, with output its agent might have printed.
pub fn scene_agent_output(s: &mut App) {
    let Some((r, t)) = s.traj.trial else {
        return;
    };
    let trial = &mut s.data.runs[r].trials[t];
    for i in 0..trial.steps.len() {
        let line = format!("[step {}] {}", i + 1, log_line(&trial.steps[i]));
        trial.push_agent_log(&line);
    }
    s.traj.tab = Tab::Logs;
}

pub fn on_key(s: &mut App, press: Press, tx: &mut Tx) -> bool {
    if press == Press::Esc {
        if s.traj.rollout_search.open {
            s.traj.rollout_search.clear_and_close(tx);
            return true;
        }
        let open = s.traj.search.is_active();
        if open {
            clear_search(s, tx);
        } else if s.traj.rollout_search.is_active() && rollouts_shown(s) {
            s.traj.rollout_search.clear_and_close(tx);
            return true;
        } else if s.traj.details {
            toggle_details(s, tx);
            return true;
        }
        return open;
    }
    // Search opens with or without a trial under it.
    if press == Press::Char('/') {
        s.traj.tab = Tab::Timeline;
        s.traj.search.open_and_focus(SEARCH_INPUT, tx);
        return true;
    }
    // A key that got here was not typed in the field.
    s.traj.search.open = false;
    if find::on_key(s, press, tx) {
        return true;
    }
    // The rail's keys work whatever is open, and with nothing open.
    match press {
        Press::Char('b') => {
            s.traj.rail_hidden = rollouts_shown(s);
            s.traj.details = false;
            reveal_rollout(s, tx);
            tx.instant();
            return true;
        }
        Press::Char('<') => {
            step_run(s, -1, tx);
            return true;
        }
        Press::Char('>') => {
            step_run(s, 1, tx);
            return true;
        }
        _ => {}
    }
    let Some((_, trial)) = current(s) else {
        return false;
    };
    let live = trial.live();
    let page = scroll_key(trial, s.traj.tab);
    let on_trace = s.traj.tab == Tab::Timeline;
    let at = selected(s);
    match press {
        Press::Char('i') => toggle_details(s, tx),
        Press::Down if on_trace => select(s, visible_step(s, at + 1, true).unwrap_or(at), tx),
        Press::Up if on_trace => select(
            s,
            visible_step(s, at.saturating_sub(1), false).unwrap_or(at),
            tx,
        ),
        Press::Home if on_trace => select(s, visible_step(s, 0, true).unwrap_or(at), tx),
        Press::End if on_trace && live => follow(s, true, tx),
        Press::End if on_trace => select(s, visible_step(s, usize::MAX, false).unwrap_or(at), tx),
        Press::Char('e') if on_trace => controls::expand(s, tx),
        Press::Down => tx.scroll_page(page, 1),
        Press::Up => tx.scroll_page(page, -1),
        Press::Home => tx.scroll_to_instant(page, 0.0, 0.0),
        Press::End => tx.scroll_to_bottom_instant(page),
        Press::Enter if on_trace => toggle_output(s, tx),
        Press::Tab | Press::Right => set_tab(s, cycle_tab(&Tab::IDS, s.traj.tab.id(), 1)),
        Press::Left => set_tab(s, cycle_tab(&Tab::IDS, s.traj.tab.id(), -1)),
        Press::Char('f') if live => {
            let on = !s.traj.follow;
            follow(s, on, tx);
        }
        Press::Char('[') => step_rollout(s, -1, tx),
        Press::Char(']') => step_rollout(s, 1, tx),
        Press::Char('-') => switch_attempt(s, -1, tx),
        Press::Char('=') => switch_attempt(s, 1, tx),
        Press::Char('m') if !s.traj.matches.is_empty() => next_match(s, 1, tx),
        Press::Char('M') if !s.traj.matches.is_empty() => next_match(s, -1, tx),
        _ => return false,
    }
    true
}

fn set_tab(s: &mut App, id: &str) {
    s.traj.tab = Tab::from_id(id);
}

pub fn hints(s: &App) -> Vec<Hint> {
    let results = !s.traj.find.rows.is_empty();
    if s.traj.search.open {
        let mut out: Vec<Hint> = Vec::new();
        if !s.traj.matches.is_empty() {
            out.push((&["↵"], "next match"));
            out.push((&["⇧", "↵"], "previous"));
        } else if results {
            out.push((&["↵"], "open the best"));
        }
        if results {
            out.push((&["Tab"], "elsewhere"));
        }
        out.push((&["↓"], "to the trace"));
        out.push((&["Esc"], "clear"));
        return out;
    }
    if s.traj.find.focus {
        return vec![
            (&["↵"], "open"),
            (&["a"], find::scope_hint(s)),
            (&["Tab"], "to the trace"),
            (&["Esc"], "clear"),
        ];
    }
    let Some((_, trial)) = current(s) else {
        return vec![(&["1"], "runs")];
    };
    let mut out: Vec<Hint> = Vec::new();
    if s.traj.tab == Tab::Timeline {
        out.push((
            &["↵"],
            if s.traj.expanded ^ s.traj.expand_all {
                "fold output"
            } else {
                "full output"
            },
        ));
    }
    if s.traj.query().is_empty() {
        if trial.live() {
            out.push((&["f"], if s.traj.follow { "pause" } else { "follow" }));
        } else {
            out.push((&["/"], "search"));
        }
        out.push((
            &["i"],
            if s.traj.details {
                "hide details"
            } else {
                "details"
            },
        ));
    } else {
        if !s.traj.matches.is_empty() {
            out.push((&["m"], "next match"));
        }
        if results {
            out.push((&["o"], "elsewhere"));
        }
        out.push((&["Esc"], "clear"));
    }
    out
}

// Drawing.

pub fn view(s: &App, p: Paint) -> El {
    let pane = col()
        .key("traj-pane")
        .grow(1.0)
        .shrink()
        .w(0.0)
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .on_layout_tx(|s: &mut App, _, tx| {
            let first = !std::mem::replace(&mut s.traj.shown, true);
            if !first {
                return;
            }
            if s.traj.trial.is_some() {
                tx.instant();
                reveal_rollout(s, tx);
            }
            // A trial opened on a step further down starts with that step in view.
            if s.traj.step > 0
                && !s.traj.follow
                && let Some((_, t)) = current(s)
            {
                tx.instant();
                tx.scroll_into_view_in(scroll_key(t, Tab::Timeline), row_key(selected(s)));
            }
        });
    let mut frame = row()
        .key("traj")
        .w_full()
        .h_full()
        .min_h(0.0)
        .items_stretch();
    if rollouts_shown(s) {
        frame = frame.child(rollouts(s, p)).child(ui::vrule(p));
    }
    let Some((run, trial)) = current(s) else {
        let mut bar = row()
            .key("traj-toolbar")
            .w_full()
            .h(ui::BAR_H)
            .px(ui::PAD)
            .gap(12.0)
            .center_y()
            .child(el().grow(1.0));
        if !rollouts_shown(s) && rail_run(s).is_some() {
            bar = bar.child(switcher(s, p));
        }
        let waiting = s.traj.run.is_some();
        let empty = if waiting {
            quiet_line(p, "loading this run's rollouts", true)
        } else {
            EmptyState::new("no-trial", &icons::TERMINAL, "No attempt open")
                .description("Press 1 for the matrix, then Enter on a cell to read its attempt.")
                .hint(&["1"])
                .build(p)
        };
        return frame.child(
            pane.child(bar.child(search_field(s, p)))
                .child(ui::hrule(p))
                .children(find::strip(s, p))
                .child(col().w_full().grow(1.0).min_h(0.0).center().child(empty)),
        );
    };
    let body = match s.traj.tab {
        Tab::Timeline => timeline(s, p, trial),
        Tab::Verifier => lit(s, p, verifier(p, trial)),
        Tab::Diff => lit(s, p, patch::view(p, trial, s.traj.show_generated)),
        Tab::Logs => logs(s, p, trial),
    };
    let mut main = col()
        .key(format!("traj-body-{}", s.traj.tab.id()))
        .instant_changes()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .min_h(0.0)
        .children((s.traj.tab == Tab::Timeline).then(|| controls::trace(s, p)))
        .children(
            (matches!(s.traj.tab, Tab::Timeline | Tab::Diff)
                && trial.rec.status.is_terminal()
                && !trial.passed())
            .then(|| failure_line(p, trial, s.data.now_unix)),
        )
        .children(find::strip(s, p))
        .child(body);
    if trial.live() {
        main = main.child(ui::hrule(p)).child(activity(s, p, trial));
    }
    let mut split = row()
        .key("traj-split")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .items_stretch()
        .child(main);
    if s.traj.details {
        split = split
            .child(ui::vrule(p))
            .child(rail(p, run, trial, s.data.now_unix));
    }
    frame.child(
        pane.child(head(s, p, run, trial))
            .child(ui::hrule(p))
            .child(toolbar(s, p, trial))
            .child(ui::hrule(p))
            .child(split),
    )
}

// The rollouts rail.

/// A small square button that is a glyph.
fn glyph_button(p: Paint, key: &str, glyph: &str, said: &str, on: bool) -> El {
    let b = p
        .corner(row().key(key.to_owned()), p.m.radii.sm)
        .role("button")
        .label(said.to_owned())
        .help(said.to_owned())
        .size(24.0, 24.0)
        .center()
        .child(
            text(glyph.to_owned())
                .font(ui::fig(p, 13.0))
                .color(if on { p.text() } else { p.faint() })
                .nowrap(),
        );
    if on {
        ui::tactile(b, p)
    } else {
        b.disabled(true)
    }
}

fn run_title(run: &Run) -> String {
    let title = super::runs::summary::title(run);
    if title.is_empty() || title.eq_ignore_ascii_case("all") {
        let count = run.task_ids().len();
        format!("{count} task{}", if count == 1 { "" } else { "s" })
    } else {
        title
    }
}

/// Which run this is, and the way to the ones either side of it.
fn run_picker(s: &App, p: Paint, at: usize, run: &Run) -> El {
    let n = s.data.runs.len();
    let st = run.stats();
    let score = if st.scored == 0 {
        format!("{} unscored", st.trials)
    } else {
        format!("{}/{} pass", st.passed, st.scored)
    };
    let title = run_title(run);
    let mut name = row().gap(7.0).items_baseline().min_w(0.0).child(
        text(title.clone())
            .font(ui::title(p, 13.5))
            .color(p.text())
            .truncate()
            .shrink()
            .min_w(0.0),
    );
    if let Some(mark) = super::runs::id_mark(s, p, run) {
        name = name.child(mark);
    }
    let mut facts = row().gap(6.0).center_y();
    if run.live() {
        facts = facts.child(ui::run_dot(p, s.offline(), 5.0));
    }
    facts = facts.child(ui::word(p, &score, p.muted())).child(ui::word(
        p,
        &format!("\u{b7} run {}/{n}", at + 1),
        p.faint(),
    ));
    row()
        .key("run-picker")
        .role("group")
        .label(format!("Run {title}"))
        .w_full()
        .h(ui::BAR_H + 12.0)
        .pl(ui::PAD - 4.0)
        .pr(8.0)
        .gap(2.0)
        .center_y()
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(1.0)
                .child(name)
                .child(facts),
        )
        .child(
            glyph_button(p, "traj-run-prev", "\u{2190}", "Newer run", at > 0)
                .on_press(|s: &mut App, tx: &mut Tx| step_run(s, -1, tx)),
        )
        .child(
            glyph_button(p, "traj-run-next", "\u{2192}", "Older run", at + 1 < n)
                .on_press(|s: &mut App, tx: &mut Tx| step_run(s, 1, tx)),
        )
}

fn rollouts(s: &App, p: Paint) -> El {
    let v = verdict(p);
    let base = col()
        .key("rollouts")
        .w(ROLLOUTS_W)
        .h_full()
        .min_h(0.0)
        .fill(p.spec.bg_panel);
    let Some((at, run)) = rail_run(s)
        .or(Some(s.runs.run))
        .and_then(|i| Some((i, s.data.runs.get(i)?)))
    else {
        return base;
    };
    let n = run.trials.len();
    // Share headings only when each column means the same attempt throughout.
    let groups: Vec<_> = visible_groups(s, run).collect();
    let filtering = s.traj.rollouts != Rollouts::All || !s.traj.rollout_search.query().is_empty();
    let columns = groups.first().filter(|_| !filtering).filter(|first| {
        groups.iter().all(|group| {
            run.trials[group.clone()]
                .iter()
                .map(|t| t.rec.attempt)
                .eq(run.trials[(*first).clone()].iter().map(|t| t.rec.attempt))
        })
    });
    let shared = columns.is_some();
    let live = run.trials.iter().filter(|t| t.live()).count();
    let mut tally = row().gap(8.0).center_y();
    if live > 0 {
        tally = tally.child(if s.offline() {
            ui::word(p, &format!("{live} stale"), p.muted())
        } else {
            ui::word(p, &format!("{live} live"), v.live)
        });
    }
    tally = tally.child(ui::word(p, &n.to_string(), p.muted()));
    let label = row()
        .key("rollouts-head")
        .w_full()
        .h(30.0)
        .pl(ui::PAD - 4.0)
        .pr(10.0)
        .gap(8.0)
        .center_y()
        .child(ui::eyebrow(p, "rollouts"))
        .child(tally)
        .child(
            ui::tactile(
                p.corner(row().key("rollouts-hide"), p.m.radii.sm)
                    .role("button")
                    .label("Hide the rollouts rail")
                    .help("Hide rollouts  B")
                    .size(24.0, 24.0)
                    .center(),
                p,
            )
            .on_press(|s: &mut App, tx: &mut Tx| {
                s.traj.rail_hidden = true;
                tx.instant();
            })
            .child(
                icon(&icons::LAYOUT_LEFT, 13.0)
                    .color(p.muted())
                    .a11y_hidden(),
            ),
        )
        .child(el().grow(1.0))
        .children(columns.map(|group| {
            row().children(
                run.trials[group.clone()]
                    .iter()
                    .map(|t| {
                        row().w(ATTEMPT_W).center().child(ui::word(
                            p,
                            &format!("a{}", t.rec.attempt),
                            p.muted(),
                        ))
                    })
                    .collect::<Vec<_>>(),
            )
        }));
    let list: El = if groups.is_empty() {
        let copy = if n > 0 {
            "no matching rollouts"
        } else if s.traj.run.is_some() || run.live() {
            "loading rollouts"
        } else {
            "no rollouts recorded"
        };
        col().w_full().grow(1.0).min_h(0.0).child(
            row()
                .w_full()
                .h(ROLLOUT_ROW)
                .pl(ui::PAD - 4.0)
                .center_y()
                .child(ui::word(p, copy, p.muted())),
        )
    } else {
        // A revealed row can sit flush with either edge. Keep its marks at full contrast.
        ui::scroller(
            p,
            col()
                .key(ROLLOUTS_SCROLL)
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(
                    col()
                        .key("rollout-rows")
                        .w_full()
                        .instant_changes()
                        .growth(GrowthSpec::default())
                        .virtual_rows(
                            groups.len(),
                            ROLLOUT_ROW,
                            |_: &App, i| group_key(i).into(),
                            move |s: &App, i| rollout_row(s, p, at, i, groups[i].clone(), shared),
                        )
                        .virtual_rows_version(&run.id),
                ),
        )
    };
    base.child(run_picker(s, p, at, run))
        .child(ui::hrule(p))
        .child(controls::rollouts(s, p))
        .child(label)
        .child(list)
}

/// A steady ring distinguishes live attempts even without color or motion.
fn rollout_mark(s: &App, p: Paint, t: &Trial) -> El {
    let v = verdict(p);
    let slot = |mark: El| row().w(14.0).h(14.0).center().child(mark);
    let glyph =
        |symbol: &'static str, ink| slot(text(symbol).font(ui::fig_strong(p, 14.0)).color(ink));
    match t.rec.status {
        _ if t.live() && s.offline() => slot(ui::stale_dot(p, 12.0)),
        TrialStatus::Preparing => glyph("P", v.live),
        TrialStatus::Grading => glyph("G", v.live),
        TrialStatus::RunningAgent => slot(
            row()
                .key("live-ring")
                .size(12.0, 12.0)
                .radius(6.0)
                .border(1.5, v.live)
                .center()
                .child(ui::live_dot(v.live, 5.0)),
        ),
        TrialStatus::Passed => slot(icon(&icons::CHECK, 14.0).color(v.pass).a11y_hidden()),
        TrialStatus::Failed => glyph("×", v.fail),
        TrialStatus::TimedOut => slot(icon(&icons::CLOCK, 13.0).color(v.warn).a11y_hidden()),
        TrialStatus::Errored => glyph("!", v.fail),
        TrialStatus::Cancelled => slot(el().size(8.0, 8.0).fill(p.muted())),
        TrialStatus::Queued => slot(el().size(8.0, 8.0).radius(4.0).border(1.0, p.muted())),
    }
}

fn task_name(id: &str) -> &str {
    id.rsplit('/').find(|part| !part.is_empty()).unwrap_or(id)
}

fn rollout_row(
    s: &App,
    p: Paint,
    run: usize,
    group: usize,
    indices: std::ops::Range<usize>,
    shared: bool,
) -> El {
    let Some(trials) = s
        .data
        .runs
        .get(run)
        .and_then(|r| r.trials.get(indices.clone()))
    else {
        return el();
    };
    let shown = trials.iter().filter(|t| s.traj.includes(t));
    let selected = s
        .traj
        .trial
        .and_then(|(r, i)| (r == run && indices.contains(&i)).then(|| &trials[i - indices.start]))
        .filter(|t| s.traj.includes(t));
    let Some(lead) = selected
        .or_else(|| shown.clone().find(|t| t.live()))
        .or_else(|| shown.clone().find(|t| t.scored() && !t.passed()))
        .or_else(|| shown.clone().next())
    else {
        return el();
    };
    let on = selected.is_some();
    let (word, ink, live) = status_word(p, lead);
    let (word, ink) = if live && s.offline() {
        ("stale", p.muted())
    } else {
        (word, ink)
    };
    let (label, ink) = if shown.clone().all(|t| t.scored())
        && shown.clone().any(|t| t.passed() != lead.passed())
    {
        (
            format!(
                "{}/{} passed",
                shown.clone().filter(|t| t.passed()).count(),
                shown.clone().count()
            ),
            verdict(p).warn,
        )
    } else if shown.clone().any(|t| t.rec.status != lead.rec.status) {
        (format!("a{} {word}", lead.rec.attempt), ink)
    } else {
        (word.to_owned(), ink)
    };
    let model = ui::short_model(&lead.rec.model);
    let model = if model.is_empty() {
        &lead.rec.harness
    } else {
        model
    };
    let mut line = row()
        .key(group_key(group))
        .w_full()
        .h(ROLLOUT_ROW)
        .pl(ui::PAD - 4.0)
        .pr(10.0)
        .center_y()
        .child(rollout_target(
            interact::hover_row(
                col().h(40.0).grow(1.0).shrink().min_w(0.0).pt(2.0).gap(2.0),
                p,
                0.0,
            )
            .child(
                text(task_name(&lead.rec.task_id).to_owned())
                    .font(if on { p.strong() } else { p.row_title() })
                    .color(if on { p.accent() } else { p.text() })
                    .truncate()
                    .w_full(),
            )
            .child(
                row()
                    .w_full()
                    .gap(8.0)
                    .center_y()
                    .child(ui::word(p, &label, ink))
                    .child(
                        text(model.to_owned())
                            .font(ui::fig(p, 11.5))
                            .color(p.muted())
                            .truncate()
                            .shrink()
                            .min_w(0.0),
                    ),
            ),
            p,
            lead,
        ));
    for (i, trial) in indices.zip(trials) {
        if !s.traj.includes(trial) {
            continue;
        }
        line = line.child(rollout_attempt(s, p, run, i, trial, shared));
    }
    line
}

fn rollout_target(target: El, p: Paint, t: &Trial) -> El {
    let (word, _, _) = status_word(p, t);
    let id = t.rec.trial_id.clone();
    let label = format!(
        "{} · {} · a{} · {word}",
        t.rec.task_id, t.rec.model, t.rec.attempt
    );
    target
        .press(p.k.c.pressed)
        .role("button")
        .label(label.clone())
        .on_press(move |s: &mut App, tx: &mut Tx| {
            if let Some((r, t)) = client::locate_any(&s.data, &id) {
                open_rollout(s, r, t, tx);
            }
        })
        .help(label)
}

fn rollout_attempt(s: &App, p: Paint, run: usize, i: usize, t: &Trial, shared: bool) -> El {
    let on = s.traj.trial == Some((run, i));
    let (on_ink, _) = ornament::selected_inks(p);
    let base = row()
        .key(format!("rollout-{i}"))
        .min_w(if shared { ATTEMPT_W } else { 41.0 })
        .h(30.0)
        .pl(if shared { 3.0 } else { 6.0 })
        .pr(3.0)
        .gap(2.0)
        .center();
    let line = if on {
        ornament::selected(base, p, 0.0)
    } else {
        interact::hover_row(base, p, 0.0)
    };
    rollout_target(line, p, t)
        .children((!shared).then(|| {
            text(format!("a{}", t.rec.attempt))
                .font(ui::fig(p, 12.0))
                .color(if on { on_ink } else { p.muted() })
                .nowrap()
        }))
        .child(rollout_mark(s, p, t))
}

/// Steps through the rollouts by hand where the rail that lists them is away.
fn switcher(s: &App, p: Paint) -> El {
    let (at, n) = match s.traj.trial {
        Some((r, t)) => (Some(t), s.data.runs.get(r).map_or(0, |r| r.trials.len())),
        None => (None, 0),
    };
    let can_show = can_list(s);
    let count = match at {
        Some(at) if s.pane_w() < 1000.0 => format!("{}/{n}", at + 1),
        Some(at) => format!("rollout {}/{n}", at + 1),
        None => "rollouts".to_owned(),
    };
    let mut middle = row()
        .key("rollouts-show")
        .h(24.0)
        .px(4.0)
        .center_y()
        .child(text(count).font(ui::fig(p, 11.5)).color(p.muted()).nowrap());
    if can_show {
        middle = ui::tactile(p.corner(middle, p.m.radii.sm), p)
            .role("button")
            .label("Show the rollouts rail")
            .help("Show rollouts  B")
            .on_press(|s: &mut App, tx: &mut Tx| {
                s.traj.rail_hidden = false;
                s.traj.details = false;
                reveal_rollout(s, tx);
                tx.instant();
            });
    }
    row()
        .key("rollout-switcher")
        .role("group")
        .label("Pick a rollout")
        .h(28.0)
        .px(2.0)
        .center_y()
        .border(p.hair.max(0.5), p.spec.border_strong)
        .radius(p.m.radii.sm)
        .child(
            glyph_button(
                p,
                "rollout-prev",
                "\u{2190}",
                "Previous rollout",
                at.is_some_and(|at| at > 0),
            )
            .on_press(|s: &mut App, tx: &mut Tx| step_rollout(s, -1, tx)),
        )
        .child(middle)
        .child(
            glyph_button(
                p,
                "rollout-next",
                "\u{2192}",
                "Next rollout",
                at.is_some_and(|at| at + 1 < n),
            )
            .on_press(|s: &mut App, tx: &mut Tx| step_rollout(s, 1, tx)),
        )
}

/// Lights the query's words wherever `body` shows them.
fn lit(s: &App, p: Paint, body: El) -> El {
    let terms = Terms::parse(s.traj.query());
    if terms.is_empty() {
        return body;
    }
    body.highlight_texts(|shown| marks(p, &terms, shown))
}

fn marks(p: Paint, terms: &Terms, shown: &str) -> Vec<TextHighlight> {
    let mark = |at| TextHighlight::new(at, p.accent()).color(p.spec.bg_window);
    let ranges = terms.ranges(shown).into_iter();
    ranges.map(|at| mark(at).radius(1.0)).collect()
}

/// A page that scrolls: a thumb while something is out of sight, and copy that dissolves at the
/// edge rather than being sliced through its letters.
fn scrolled(p: Paint, viewport: El) -> El {
    ui::scroller(p, viewport.scroll_fade(surface::edge_fade(p)))
}

/// A status as its word, its ink, and whether it is happening now.
fn status_word(p: Paint, t: &Trial) -> (&'static str, Color, bool) {
    let v = verdict(p);
    match t.rec.status {
        TrialStatus::Passed => ("pass", v.pass, false),
        TrialStatus::Failed => ("fail", v.fail, false),
        TrialStatus::TimedOut => ("timed out", v.warn, false),
        TrialStatus::Errored => ("error", v.fail, false),
        TrialStatus::Cancelled => ("cancelled", p.muted(), false),
        TrialStatus::Preparing => ("preparing", v.live, true),
        TrialStatus::RunningAgent => ("running", v.live, true),
        TrialStatus::Grading => ("grading", v.live, true),
        TrialStatus::Queued => ("queued", p.muted(), false),
    }
}

fn head(s: &App, p: Paint, run: &Run, trial: &Trial) -> El {
    let rec = &trial.rec;
    let siblings: Vec<(usize, &Trial)> = run.trials_for(&rec.task_id).collect();
    let railed = rollouts_shown(s);
    let task = text(task_name(&rec.task_id).to_owned())
        .role("heading")
        .level(1)
        .font(ui::title(p, 16.0))
        .color(p.text())
        .truncate()
        .shrink()
        .min_w(0.0)
        .help(rec.task_id.clone());
    // Keep the run visible when the picker folds away, even for namesakes.
    let identity = if railed {
        task
    } else {
        let model = ui::short_model(&rec.model);
        let title = run_title(run);
        let context = if title.contains(model) {
            title
        } else {
            format!("{model} · {title}")
        };
        col().shrink().min_w(0.0).child(task).child(
            text(format!("{} · {context}", ui::short_id(&run.id)))
                .key("traj-run")
                .font(ui::fig(p, 11.0))
                .color(p.muted())
                .truncate()
                .help(format!("{} · {} · {}", run.id, rec.model, run.name)),
        )
    };
    let mut header = row()
        .key("traj-head")
        .w_full()
        .h(ui::BAR_H)
        .px(ui::PAD)
        .center_y()
        .gap(12.0)
        .child(identity);
    let room = trace_w(s) - if railed { 0.0 } else { 150.0 };
    if siblings.len() > 1 && room >= 590.0 + siblings.len() as f32 * 32.0 {
        header = header.child(attempts(s, p, &siblings));
    } else {
        header = header.child(ui::word(p, &format!("a{}", rec.attempt), p.muted()));
    }
    let (word, ink, live) = status_word(p, trial);
    let (word, ink) = if live && s.offline() {
        ("stale", p.muted())
    } else {
        (word, ink)
    };
    let mut state = row()
        .key("verdict")
        .gap(7.0)
        .center_y()
        .child(text(word).font(ui::fig_strong(p, 13.0)).color(ink).nowrap());
    if let Some(r) = &rec.reward {
        state = state.child(
            text(ui::rate(r.reward))
                .font(ui::fig(p, 13.0))
                .color(p.text())
                .nowrap(),
        );
    }
    let figure = |v: String| text(v).font(ui::fig(p, 12.5)).color(p.text()).nowrap();
    let sep = || ui::word(p, "·", p.faint());
    let tokens = rec.tokens_in + rec.tokens_out;
    header = header
        .child(el().grow(1.0))
        .child(state)
        .child(sep())
        .child(figure(ui::usd(rec.cost_usd)))
        .child(sep())
        .child(figure(ui::dur(trial.elapsed_ms(s.data.now_unix))).key("wall"));
    if tokens > 0 && room >= 640.0 {
        header = header
            .child(sep())
            .child(figure(format!("{} tok", compact(tokens))));
    }
    if !railed {
        header = header.child(switcher(s, p));
    }
    header.child(
        ui::tactile(
            row()
                .key("details-toggle")
                .role("button")
                .label("Details")
                .help("Toggle details  I")
                .h(30.0)
                .px(6.0)
                .center_y()
                .gap(6.0),
            p,
        )
        .on_press(toggle_details)
        .child(
            text("Details")
                .font(ui::sans(p, 13.0, 550.0))
                .color(if s.traj.details { p.accent() } else { p.text() })
                .nowrap(),
        ),
    )
}

/// Sibling attempts at the same task, each in its own verdict, the open one underlined.
fn attempts(s: &App, p: Paint, siblings: &[(usize, &Trial)]) -> El {
    let (run, open) = s.traj.trial.unwrap_or_default();
    let mut strip = row().key("attempts").gap(2.0).center_y().ml(4.0);
    for &(i, t) in siblings {
        let (word, ink, _) = status_word(p, t);
        let on = i == open;
        let id = t.rec.trial_id.clone();
        let mut cell = p
            .corner(row().key(format!("attempt-{i}")), p.m.radii.sm)
            .role("button")
            .label(format!("Attempt {}, {word}", t.rec.attempt))
            .h(24.0)
            .px(7.0)
            .center_y()
            .hover(p.k.c.hover)
            .press(p.k.c.pressed)
            .on_press(move |s: &mut App, tx: &mut Tx| {
                let at = s
                    .data
                    .runs
                    .get(run)
                    .and_then(|r| r.trials.iter().position(|t| t.rec.trial_id == id));
                if let Some(at) = at {
                    open_attempt(s, run, at, tx);
                }
            })
            .child(
                text(format!("a{}", t.rec.attempt))
                    .font(if on {
                        ui::fig_strong(p, 12.0)
                    } else {
                        ui::fig(p, 12.0)
                    })
                    .color(ink)
                    .nowrap(),
            );
        if on {
            cell = cell.child(
                el().absolute(5.0, 21.0)
                    .w(18.0)
                    .h(1.5)
                    .fill(p.accent())
                    .inert()
                    .a11y_hidden(),
            );
        }
        strip = strip.child(cell);
    }
    strip
}

fn toolbar(s: &App, p: Paint, trial: &Trial) -> El {
    let diff = match ui::diff_stat(&trial.diff) {
        (0, 0) => "Diff".to_owned(),
        (a, r) => format!("Diff +{a} \u{2212}{r}"),
    };
    let tabs = TabBar::new(
        "traj-tabs",
        vec![
            TabItem::new("timeline", "Timeline").count(trial.steps.len()),
            TabItem::new("verifier", "Verifier"),
            TabItem::new("diff", diff),
            TabItem::new("logs", "Logs"),
        ],
        s.traj.tab.id(),
    )
    .on_pick(|s: &mut App, id| set_tab(s, id))
    .build(p);
    let mut bar = row()
        .key("traj-toolbar")
        .w_full()
        .h(42.0)
        .pl(ui::PAD - rune_ui::tabs::STRIP_PAD)
        .pr(ui::PAD)
        .gap(14.0)
        .center_y()
        .child(tabs)
        .child(el().grow(1.0));
    if !s.traj.query().is_empty() {
        let m = &s.traj.matches;
        let copy = match m.iter().position(|&i| i == selected(s)) {
            _ if m.is_empty() => "no match".to_owned(),
            Some(at) => format!("{} of {} steps", at + 1, m.len()),
            None => format!("{} steps", m.len()),
        };
        let source = if find::is_local(s) { "local" } else { "fts5" };
        bar = bar.child(
            row()
                .key("match-count")
                .gap(8.0)
                .center_y()
                .child(ui::word(p, &copy, p.text()))
                .child(ui::word(p, source, p.muted())),
        );
    }
    bar.child(search_field(s, p))
}

fn search_field(s: &App, p: Paint) -> El {
    row()
        .key("traj-search-wrap")
        .center_y()
        .on_key_preview(field_key)
        .child(
            SearchBar::new(SEARCH, &s.traj.search, |s: &mut App| &mut s.traj.search)
                .placeholder("Search steps")
                .width(220.0)
                .on_change(|s: &mut App, _| research(s))
                .build(p),
        )
}

fn quiet_line(p: Paint, copy: &str, live: bool) -> El {
    let mut line = row().gap(8.0).center_y();
    if live {
        line = line.child(ui::live_dot(p.faint(), 6.0));
    }
    col().key("quiet").w_full().h_full().center().child(
        line.child(
            text(copy.to_owned())
                .font(ui::fig(p, 12.0))
                .color(p.muted())
                .nowrap(),
        ),
    )
}

fn failure_line(p: Paint, trial: &Trial, now: i64) -> El {
    let (_, ink, _) = status_word(p, trial);
    let mut reason = trial.signal(now);
    let detail = match trial.rec.status {
        TrialStatus::Failed => trial
            .gates()
            .into_iter()
            .find_map(|(_, g)| {
                if g.passed {
                    None
                } else {
                    g.message.as_deref().filter(|m| !m.trim().is_empty())
                }
            })
            .or(trial.rec.error.as_deref())
            .or_else(|| trial.verifier_log.lines().find(|l| l.starts_with("FAIL"))),
        TrialStatus::Errored => None,
        _ => trial.rec.error.as_deref(),
    };
    if let Some(message) = detail.filter(|e| !e.trim().is_empty()) {
        reason.push_str(" · ");
        reason.push_str(&ui::diagnostic(message));
    }
    let link = |key: &'static str, label: String| {
        ui::tactile(
            row()
                .key(key)
                .role("button")
                .label(label.clone())
                .px(6.0)
                .h(24.0)
                .center(),
            p,
        )
        .child(
            text(label)
                .font(ui::sans(p, 12.5, 550.0))
                .color(p.accent())
                .nowrap(),
        )
    };
    row()
        .key("failure-line")
        .w_full()
        .h(ACTIVITY_H)
        .px(ui::PAD)
        .gap(8.0)
        .center_y()
        .fill(ink.alpha(0.06))
        .child(
            text(reason.replace(['\n', '\r'], " "))
                .font(ui::fig_strong(p, 12.0))
                .color(ink)
                .truncate()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .help(reason),
        )
        .children(
            trial
                .steps
                .iter()
                .position(|step| step.kind() == StepKind::Error)
                .map(|i| {
                    link("first-error", format!("Error at step {}", i + 1)).on_press(
                        move |s: &mut App, tx: &mut Tx| {
                            s.traj.tab = Tab::Timeline;
                            controls::set_trace(s, Trace::All, tx);
                            select(s, i, tx);
                        },
                    )
                }),
        )
        .child(
            link("open-verifier", "Verifier →".into()).on_press(|s: &mut App, tx: &mut Tx| {
                s.traj.tab = Tab::Verifier;
                if let Some((_, t)) = current(s) {
                    tx.scroll_to_instant(scroll_key(t, Tab::Verifier), 0.0, 0.0);
                }
            }),
        )
}

fn timeline(s: &App, p: Paint, trial: &Trial) -> El {
    if trial.steps.is_empty() {
        return match trial.rec.status {
            TrialStatus::Queued => quiet_line(p, "queued, no steps yet", false),
            TrialStatus::Cancelled => quiet_line(p, "cancelled, no steps recorded", false),
            TrialStatus::Preparing => quiet_line(p, "preparing the sandbox", true),
            TrialStatus::Grading => quiet_line(p, "verifier is running", true),
            TrialStatus::RunningAgent => quiet_line(p, "waiting for the first step", true),
            _ if !trial.steps_loaded => quiet_line(p, "loading trajectory", true),
            _ => quiet_line(p, "no steps recorded", false),
        };
    }
    let selection = selected(s);
    let stack = col().key("steps").w_full().growth(GrowthSpec::default());
    let stack = if s.traj.trace == Trace::All {
        stack
            .virtual_rows(
                trial.steps.len(),
                48.0,
                |_: &App, i| row_key(i).into(),
                move |s: &App, i| step_row(s, p, i, selection),
            )
            .virtual_rows_append_only()
            .virtual_rows_version(&trial.rec.trial_id)
    } else {
        // A live upsert can change kind without changing the step count.
        let indices: std::rc::Rc<[usize]> = trial
            .steps
            .iter()
            .enumerate()
            .filter_map(|(i, step)| s.traj.trace.includes(step).then_some(i))
            .collect();
        if indices.is_empty() {
            return quiet_line(p, "no steps match this filter", false);
        }
        let keys = indices.clone();
        stack.virtual_rows(
            indices.len(),
            48.0,
            move |_: &App, i| row_key(keys[i]).into(),
            move |s: &App, i| step_row(s, p, indices[i], selection),
        )
    };
    let following = s.traj.follow && trial.live();
    let sel = row_key(selection);
    let viewport = col()
        .key(scroll_key(trial, Tab::Timeline))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: following,
        })
        .instant_changes()
        // Scrolling back by hand is a request to stop being carried along.
        .on_wheel(|s: &mut App, ev, _| {
            if ev.dy > 0.0 && s.traj.follow {
                s.traj.step = selected(s);
                s.traj.follow = false;
            }
            false
        })
        .child(stack.reveal_selected(true).virtual_selected_row(Some(&sel)));
    scrolled(p, viewport)
}

fn elapsed(first: &AtifStep, step: &AtifStep) -> Option<String> {
    let at = |s: &AtifStep| chrono::DateTime::parse_from_rfc3339(s.timestamp.as_deref()?).ok();
    let secs = (at(step)? - at(first)?).num_seconds().max(0);
    Some(match secs {
        0..=3599 => format!("+{}:{:02}", secs / 60, secs % 60),
        _ => format!("+{}:{:02}:{:02}", secs / 3600, secs % 3600 / 60, secs % 60),
    })
}

fn kind_ink(p: Paint, kind: StepKind) -> Color {
    match kind {
        StepKind::Error => verdict(p).fail,
        StepKind::ToolCall | StepKind::User | StepKind::Assistant => p.text(),
        StepKind::Thinking | StepKind::ToolResult | StepKind::System => p.muted(),
    }
}

/// The second ink, lifted a step on the selected row's wash so it still reads.
fn second_ink(p: Paint, on: bool) -> Color {
    if on {
        ornament::selected_inks(p).1
    } else {
        p.muted()
    }
}

fn step_row(s: &App, p: Paint, i: usize, selection: usize) -> El {
    let Some((step, first)) =
        current(s).and_then(|(_, t)| Some((t.steps.get(i)?, t.steps.first()?)))
    else {
        return el();
    };
    let on = i == selection;
    let base = row()
        .key(row_key(i))
        .w_full()
        .px(ui::PAD)
        .py(12.0)
        .items_start();
    // Rows are append-only within a trial, so the index is the step's identity.
    let mut line = if on {
        ornament::selected(base, p, 0.0)
    } else {
        interact::hover_row(base, p, 0.0)
    };
    line = line
        .press(p.k.c.pressed)
        .on_press(move |s: &mut App, tx: &mut Tx| press_step(s, i, tx));

    let hit = s.traj.matches.binary_search(&i).is_ok();
    // The selected step has its bar, and the counter says which match it is.
    if hit && !on {
        line = line.child(
            el().key("match")
                .absolute(9.0, 20.0)
                .size(3.0, 13.0)
                .fill(p.accent())
                .inert()
                .a11y_hidden(),
        );
    }

    let kind = step.kind();
    let blank = data::step_blank(step);
    // The newest step of a running attempt is the one the model is answering now.
    let awaited = blank
        && current(s).is_some_and(|(_, t)| {
            t.rec.status == TrialStatus::RunningAgent && i + 1 == t.steps.len()
        });
    let quiet = second_ink(p, on);
    let long = current(s)
        .and_then(|(_, t)| elapsed(first, t.steps.last()?))
        .is_some_and(|e| e.len() > 6);
    let num_w = if long || s.traj.wall_time {
        NUM_W_HOURS
    } else {
        NUM_W
    };
    let mut gutter = col().w(num_w).items_end().child(
        text((i + 1).to_string())
            .font(if on {
                ui::fig_strong(p, 12.0)
            } else {
                ui::fig(p, 12.0)
            })
            .color(if on { p.text() } else { p.muted() })
            .nowrap(),
    );
    let stamp = if s.traj.wall_time {
        step.timestamp
            .as_deref()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|at| at.format("%H:%M:%S").to_string())
    } else {
        elapsed(first, step)
    };
    if let Some(at) = stamp {
        gutter = gutter.child(text(at).font(ui::fig(p, 10.5)).color(quiet).nowrap());
    }

    // One word of several is not a match, so only a step that has them all lights up.
    let terms = Terms::parse(if hit { s.traj.query() } else { "" });
    let live = blank && current(s).is_some_and(|(_, t)| t.live());
    let mut body = if blank {
        waiting(p, awaited, live)
    } else {
        step_body(p, step, on, &s.traj, &terms)
    }
    .grow(1.0)
    .shrink()
    .min_w(0.0);
    if !terms.is_empty() {
        body = body.highlight_texts(|shown| marks(p, &terms, shown));
    }

    line.child(gutter)
        .child(
            row().w(KIND_W + 16.0).pl(16.0).child(
                text(if live {
                    "working"
                } else if blank {
                    "empty"
                } else {
                    data::kind_label(kind)
                })
                .font(ui::fig(p, 12.0))
                .color(if awaited {
                    verdict(p).live
                } else if blank || kind == StepKind::System {
                    quiet
                } else {
                    kind_ink(p, kind)
                })
                .nowrap(),
            ),
        )
        .child(body)
        .child(trail(p, step, on))
}

/// A step the harness has opened and the model has not filled in: never an empty row.
fn waiting(p: Paint, awaited: bool, live: bool) -> El {
    let v = verdict(p);
    let (copy, ink) = match (awaited, live) {
        (true, _) => ("thinking\u{2026}", v.live),
        (false, true) => ("waiting for model\u{2026}", p.muted()),
        (false, false) => ("no output recorded", p.muted()),
    };
    let mut line = row().key("waiting").gap(8.0).center_y().h(19.0);
    if awaited {
        line = line.child(ui::live_dot(ink, 6.0));
    }
    col().child(line.child(text(copy).font(ui::fig(p, 12.0)).color(ink).nowrap()))
}

/// What the newest step is, in a line: the call it made, or how its words begin.
fn doing(step: &AtifStep) -> String {
    if data::step_blank(step) {
        return "waiting for model".to_owned();
    }
    let first = |t: &str| {
        let line: String = t.split_whitespace().collect::<Vec<_>>().join(" ");
        line.chars().take(160).collect::<String>()
    };
    if let Some(call) = step.tool_calls.last() {
        let args = args_of(call);
        let what = args.block.unwrap_or(args.rest);
        let what = what.lines().next().unwrap_or_default();
        return match what.is_empty() {
            true => call.function_name.clone(),
            false => format!("{}: {what}", call.function_name),
        };
    }
    let message = message_text(step);
    if !message.trim().is_empty() {
        return first(&message);
    }
    match step.reasoning_content.as_deref() {
        Some(r) if !r.trim().is_empty() => format!("thinking: {}", first(r)),
        _ => first(&data::step_text(step)),
    }
}

/// Keep live activity visible while reading earlier steps or another tab.
fn activity(s: &App, p: Paint, trial: &Trial) -> El {
    let v = verdict(p);
    let rec = &trial.rec;
    let stale = s.offline();
    let detail = match rec.status {
        TrialStatus::Preparing => match rec.engine_kind.as_str() {
            "" => "starting the sandbox".to_owned(),
            engine => format!("starting the {engine} sandbox"),
        },
        TrialStatus::Grading => "running the verifier".to_owned(),
        _ => match trial.steps.last() {
            Some(step) => format!("step {} \u{b7} {}", trial.steps.len(), doing(step)),
            None => "sandbox is up, waiting for the first step".to_owned(),
        },
    };
    let detail = if stale {
        format!("offline · {detail}")
    } else {
        detail
    };
    let mut bar = row()
        .key("activity")
        .role("status")
        .label(detail.clone())
        .w_full()
        .h(ACTIVITY_H)
        .px(ui::PAD)
        .gap(10.0)
        .center_y()
        .fill(p.spec.bg_panel)
        .child(
            text(detail)
                .key("activity-now")
                .font(ui::fig(p, 12.0))
                .color(p.muted())
                .truncate()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        );
    {
        let on = s.traj.follow;
        let (word, ink) = if on {
            ("following", if stale { p.muted() } else { v.live })
        } else {
            ("paused", p.muted())
        };
        bar = bar.child(
            ui::tactile(row(), p)
                .key("follow")
                .role("button")
                .label("Follow the newest step")
                .h(24.0)
                .gap(7.0)
                .center_y()
                .on_press(|s: &mut App, tx: &mut Tx| {
                    let on = !s.traj.follow;
                    follow(s, on, tx);
                })
                .child(if on {
                    ui::run_dot(p, stale, 6.0)
                } else {
                    ui::dot(p.faint(), 6.0)
                })
                .child(ui::word(p, word, ink)),
        );
    }
    if !s.traj.follow && !stale {
        bar = bar.child(
            ui::tactile(p.corner(row().key("jump-live"), p.m.radii.sm), p)
                .role("button")
                .label("Jump to live")
                .h(24.0)
                .pl(9.0)
                .pr(5.0)
                .gap(7.0)
                .center_y()
                .on_press(|s: &mut App, tx: &mut Tx| follow(s, true, tx))
                .child(
                    text("Jump to live")
                        .font(ui::sans(p, 12.0, 550.0))
                        .color(v.live)
                        .nowrap(),
                ),
        );
    }
    bar
}

/// What the step took: its duration, then its cost, then (when selected) its tokens.
fn trail(p: Paint, step: &AtifStep, on: bool) -> El {
    let mut c = col().w(TRAIL_W + 16.0).items_end();
    let quiet = |v: String| {
        text(v)
            .font(ui::fig(p, 10.5))
            .color(second_ink(p, on))
            .nowrap()
    };
    if let Some(ms) = data::step_duration_ms(step).filter(|&ms| ms > 0) {
        c = c.child(
            text(ui::dur(ms))
                .font(ui::fig(p, 12.0))
                .color(second_ink(p, on))
                .nowrap(),
        );
    }
    let Some(m) = &step.metrics else {
        return c;
    };
    if let Some(usd) = m.cost_usd.filter(|&v| v > 0.0) {
        c = c.child(quiet(if usd < 0.001 {
            "<$0.001".into()
        } else {
            ui::usd(usd)
        }));
    }
    if on {
        for (n, unit) in [(m.prompt_tokens, "in"), (m.completion_tokens, "out")] {
            if let Some(n) = n.filter(|&n| n > 0) {
                c = c.child(quiet(format!("{} {unit}", compact(n))));
            }
        }
    }
    c
}

/// `812`, `6.4k`, `1.28M`.
fn compact(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1000..=999_999 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.2}M", n as f64 / 1e6),
    }
}

/// A step's message, with the text parts of a multimodal one joined.
fn message_text(step: &AtifStep) -> String {
    let Some(parts) = step.message.as_array() else {
        return data::value_text(&step.message);
    };
    let part = |v: &serde_json::Value| match v.get("text").and_then(|t| t.as_str()) {
        Some(t) => t.to_owned(),
        None => format!(
            "[{}]",
            v.get("type").and_then(|t| t.as_str()).unwrap_or("part")
        ),
    };
    parts.iter().map(part).collect::<Vec<_>>().join("\n")
}

/// Running copy, with `code` between backticks set in the mono face.
fn prose(p: Paint, src: &str, ink: Color, max_lines: Option<usize>) -> El {
    // Clamped copy runs on, so a blank line never spends one of its few lines.
    let mut src = match max_lines {
        Some(_) => src.split_whitespace().collect::<Vec<_>>().join(" "),
        None => src.trim().to_owned(),
    };
    // End a collapsed thought on a word, not a partially drawn glyph. Long
    // unbroken tokens still have a bounded layout until their step opens.
    if let Some(lines) = max_lines
        && let Some((at, _)) = src.char_indices().nth(lines * 68)
        && let Some(end) = src[..at].rfind(' ')
    {
        let more = src[end..].split_whitespace().count();
        src.truncate(end);
        src.push_str(&format!(
            " … {more} more word{}",
            if more == 1 { "" } else { "s" }
        ));
    }
    let mut shown = String::with_capacity(src.len());
    let mut spans = Vec::new();
    if src.contains("```") || src.matches('`').count() % 2 == 1 {
        shown.push_str(&src);
    } else {
        for (i, piece) in src.split('`').enumerate() {
            let at = shown.len();
            shown.push_str(piece);
            if i % 2 == 1 && !piece.is_empty() {
                spans.push(Span::new(at, shown.len()).mono().size(13.0));
            }
        }
    }
    let mut font = ui::sans(p, 14.5, 400.0);
    font.line_height = 22.0;
    let t = rich(shown, spans)
        .font(font)
        .color(ink)
        .wrap()
        .w_full()
        .max_w(760.0)
        .selectable(true);
    match max_lines {
        Some(n) => t.max_lines(n + 2),
        None => t,
    }
}

/// A call's arguments sorted by how they read: a patch, a block (a command, file content), and
/// the short named rest.
struct Args {
    patch: Option<String>,
    block: Option<String>,
    rest: String,
}

fn args_of(call: &ToolCall) -> Args {
    let Some(map) = call.arguments.as_object() else {
        let whole = data::call_args(&call.arguments);
        return Args {
            patch: None,
            block: (!whole.is_empty()).then_some(whole),
            rest: String::new(),
        };
    };
    let mut args = Args {
        patch: None,
        block: None,
        rest: String::new(),
    };
    let mut blocks: Vec<String> = Vec::new();
    let mut rest: Vec<String> = Vec::new();
    let first = |k: &str| !matches!(k, "path" | "file_path");
    let mut named: Vec<_> = map.iter().collect();
    named.sort_by_key(|(k, _)| first(k));
    for (k, v) in named {
        let val = data::value_text(v);
        match k.as_str() {
            "patch" | "diff" | "patchText" => args.patch = Some(val),
            "command" | "cmd" | "content" => blocks.push(val),
            "path" | "file_path" | "filePath" => rest.push(val),
            "pattern" | "query" => rest.insert(0, val),
            _ if val.contains('\n') => blocks.push(format!("{k}:\n{val}")),
            _ => rest.push(format!("{k} {val}")),
        }
    }
    args.block = (!blocks.is_empty()).then(|| blocks.join("\n"));
    // `serde_json` hands keys over sorted; what a call looks for or at reads first.
    args.rest = rest.join("  ");
    args
}

/// `src` from just above its first match, when that match would fall below a cut at `max` lines.
fn excerpt(src: &str, terms: &Terms, max: usize) -> Option<String> {
    if terms.is_empty() {
        return None;
    }
    let at = src.lines().position(|l| terms.any_in(l))?;
    if at < max {
        return None;
    }
    let skip = if max == 1 { at } else { at - 1 };
    let rest: Vec<&str> = src.lines().skip(skip).collect();
    Some(format!("… {skip} lines above\n{}", rest.join("\n")))
}

/// Every line whole, wrapped rather than cut.
fn full(p: Paint, key: &str, src: &str, ink: Color) -> El {
    let total = src.lines().count();
    let mut shown = src.trim_end_matches('\n').to_owned();
    if total > MAX_LINES {
        shown = src.lines().take(MAX_LINES).collect::<Vec<_>>().join("\n");
        shown.push_str(&format!("\n{}", ui::more_lines(total - MAX_LINES)));
    }
    output_edge(p, key).child(
        text(shown)
            .font(ui::fig(p, 13.0))
            .color(ink)
            .wrap()
            .w_full()
            .selectable(true),
    )
}

fn output_edge(p: Paint, key: &str) -> El {
    col()
        .key(key.to_owned())
        .w_full()
        .pl(13.0)
        .border_sides([0.0, 0.0, 0.0, 2.0], p.spec.border_strong)
}

fn output(p: Paint, key: &str, src: &str, on: bool, state: &State, terms: &Terms) -> El {
    let ink = rune_ui::color::mix_srgb(second_ink(p, on), p.text(), 0.18);
    let expanded = state.expand_all ^ (on && state.expanded);
    if state.wrap && expanded {
        return full(p, key, src, ink);
    }
    let preview = state.preview_lines.clamp(1, MAX_LINES);
    let max = if expanded { MAX_LINES } else { preview };
    let cut = excerpt(src, terms, max);
    let mut lines = cut.as_deref().unwrap_or(src).lines();
    let shown = lines
        .by_ref()
        .take(max + usize::from(cut.is_some()))
        .collect::<Vec<_>>()
        .join("\n");
    let body = text(shown)
        .font(ui::fig(p, 12.5))
        .color(ink)
        .selectable(true);
    let mut block = output_edge(p, key).child(if state.wrap {
        body.wrap().w_full()
    } else {
        col()
            .key("output-x")
            .w_full()
            .scroll_x()
            .child(body.nowrap())
    });
    let remaining = lines.count();
    if remaining > 0 {
        block = block.child(ui::word(p, &ui::more_lines(remaining), ink));
    }
    block
}

fn step_body(p: Paint, step: &AtifStep, on: bool, state: &State, terms: &Terms) -> El {
    let mut c = col().gap(9.0);
    let open = on || state.expand_all;
    let kind = step.kind();
    if let Some(r) = step
        .reasoning_content
        .as_deref()
        .filter(|r| !r.trim().is_empty())
    {
        if !step.tool_calls.is_empty() {
            c = c.child(ui::eyebrow(p, "Reasoning"));
        }
        c = c.child(prose(
            p,
            r,
            rune_ui::color::mix_srgb(p.text(), p.muted(), 0.24),
            (!open).then_some(3),
        ));
    }
    let message = message_text(step);
    if !message.trim().is_empty()
        && step.reasoning_content.as_deref().map(str::trim) != Some(message.trim())
    {
        let ink = match kind {
            StepKind::Error => verdict(p).fail,
            StepKind::System => second_ink(p, on),
            _ => p.text(),
        };
        let lines = if kind == StepKind::System { 1 } else { 3 };
        c = c.child(prose(p, &message, ink, (!open).then_some(lines)));
    }
    let results = step.observation.as_ref().map_or(&[][..], |o| &o.results);
    let mut drawn = vec![false; results.len()];
    for (n, call) in step.tool_calls.iter().enumerate() {
        c = c.child(call_block(p, n, call, open));
        for (r, res) in results.iter().enumerate() {
            if !drawn[r] && res.source_call_id.as_deref() == Some(&call.tool_call_id) {
                drawn[r] = true;
                let out = data::value_text(&res.content);
                if !out.trim().is_empty() {
                    c = c.child(output(p, &format!("out-{r}"), &out, on, state, terms));
                }
            }
        }
    }
    for (r, res) in results.iter().enumerate().filter(|(r, _)| !drawn[*r]) {
        let out = data::value_text(&res.content);
        if !out.trim().is_empty() {
            c = c.child(output(p, &format!("out-{r}"), &out, on, state, terms));
        }
    }
    c
}

fn call_block(p: Paint, n: usize, call: &ToolCall, on: bool) -> El {
    let v = verdict(p);
    let mut args = args_of(call);
    let mut head = row()
        .key(format!("call-{n}"))
        .w_full()
        .gap(10.0)
        .items_baseline()
        .child(
            text(call.function_name.clone())
                .font(ui::fig_strong(p, 13.0))
                .color(p.accent())
                .min_w((call.function_name.chars().count() as f32 * 8.0 + 1.0).min(210.0))
                .max_w(210.0)
                .truncate()
                .help(call.function_name.clone()),
        );
    // At rest a call is one line: the command itself, or what it was pointed at.
    let mut line = args.rest;
    if on && line.is_empty() && args.block.as_ref().is_some_and(|b| !b.contains('\n')) {
        line = args.block.take().unwrap_or_default();
    }
    if !on && let Some(b) = &args.block {
        let mut lines = b.lines();
        line = lines.next().unwrap_or_default().to_owned();
        let more = lines.count();
        if more > 0 {
            line.push_str(&format!("  {}", ui::more_lines(more)));
        }
    }
    if !line.is_empty() {
        let line = text(line)
            .font(ui::fig(p, 13.0))
            .color(p.text())
            .shrink()
            .min_w(0.0)
            .selectable(true);
        head = head.child(if on { line.wrap() } else { line.truncate() });
    }
    if let Some(patch) = &args.patch {
        let (a, r) = ui::diff_stat(patch);
        head = head
            .child(ui::word(p, &format!("+{a}"), v.pass))
            .child(ui::word(p, &format!("\u{2212}{r}"), v.fail));
    }
    if !on {
        return head;
    }
    let mut c = col().w_full().gap(6.0).child(head);
    if let Some(b) = &args.block {
        c = c.child(full(p, &format!("args-{n}"), b, p.text()));
    }
    if let Some(patch) = &args.patch {
        c = c.child(patch::block(p, &format!("patch-{n}"), patch, MAX_LINES));
    }
    c
}

// Evidence.

fn gate_word(p: Paint, g: &GateResult) -> El {
    let v = verdict(p);
    if g.passed {
        ui::word(p, "pass", v.pass)
    } else {
        text("fail")
            .font(ui::fig_strong(p, 11.5))
            .color(v.fail)
            .nowrap()
    }
}

fn no_gates(p: Paint, trial: &Trial) -> El {
    let copy = match trial.rec.status {
        TrialStatus::Grading => "verifier is running",
        TrialStatus::Queued => "nothing to verify yet",
        _ if trial.live() => "verifier runs when the agent stops",
        TrialStatus::TimedOut => "timed out, no gates recorded",
        TrialStatus::Cancelled => "cancelled, no gates recorded",
        _ if trial.rec.reward.is_some() => "no gates recorded",
        _ => "no verifier result",
    };
    text(copy)
        .font(ui::fig(p, 11.5))
        .color(p.muted())
        .wrap()
        .w_full()
}

fn gate_tally(p: Paint, gates: &[(&str, &GateResult)]) -> Option<El> {
    let passed = gates.iter().filter(|(_, g)| g.passed).count();
    (!gates.is_empty()).then(|| {
        text(format!("{passed}/{} passed", gates.len()))
            .font(ui::fig(p, 11.5))
            .color(p.muted())
            .nowrap()
    })
}

fn measurement(value: Option<f64>, unit: Option<&str>) -> String {
    match (value, unit) {
        (None, _) => "—".into(),
        (Some(n), None | Some("")) => ui::number(n),
        (Some(n), Some(u)) => format!("{} {u}", ui::number(n)),
    }
}

fn readings(g: &GateResult) -> (String, String) {
    let unit = g.unit.as_deref();
    (
        measurement(g.value, unit),
        measurement(g.threshold, unit.filter(|u| !u.starts_with("of "))),
    )
}

fn rail(p: Paint, run: &Run, trial: &Trial, now: i64) -> El {
    let rec = &trial.rec;
    let v = verdict(p);
    let gates = trial.gates();
    let mut list = col().w_full().gap(10.0);
    if gates.is_empty() {
        list = list.child(no_gates(p, trial));
    }
    for (name, g) in &gates {
        let mut item = col().key(format!("gate-{name}")).w_full().gap(1.0).child(
            row()
                .w_full()
                .gap(10.0)
                .items_baseline()
                .child(
                    text((*name).to_owned())
                        .font(ui::fig(p, 12.0))
                        .color(p.text())
                        .wrap()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                )
                .child(gate_word(p, g)),
        );
        if g.value.is_some() || g.threshold.is_some() {
            let (observed, threshold) = readings(g);
            let ink = if g.passed { p.muted() } else { v.fail };
            item = item.child(
                text(format!("{observed} · threshold {threshold}"))
                    .font(ui::fig(p, 11.5))
                    .color(ink)
                    .wrap()
                    .w_full(),
            );
        }
        if let Some(m) = g.message.as_ref().filter(|_| !g.passed) {
            item = item.child(
                text(m.clone())
                    .font(ui::sans(p, 12.0, 400.0))
                    .color(v.fail)
                    .wrap()
                    .w_full(),
            );
        }
        list = list.child(item);
    }

    let mut tokens = col().w_full();
    for (label, n) in [
        ("in", rec.tokens_in),
        ("cache read", rec.tokens_cache_read),
        ("out", rec.tokens_out),
        ("reasoning", rec.tokens_reasoning),
    ] {
        tokens = tokens.child(fact(p, None, label, &ui::thousands(n), p.text()));
    }

    let source = match rec.cost_source.as_str() {
        "" | "none" if rec.cost_usd > 0.0 => "not recorded".to_owned(),
        "" | "none" => "unpriced".to_owned(),
        other => format!("from {other}"),
    };
    let mut outcome = col()
        .w_full()
        .child(fact(p, None, "cost", &ui::usd(rec.cost_usd), p.text()))
        .child(fact(p, None, "cost source", &source, p.muted()));
    if let Some(code) = rec.exit_code {
        let ink = if code == 0 { p.text() } else { v.fail };
        outcome = outcome.child(fact(p, None, "exit code", &code.to_string(), ink));
    }
    if let Some(e) = &rec.error {
        outcome = outcome.child(
            text(e.clone())
                .font(ui::sans(p, 12.0, 400.0))
                .color(v.fail)
                .wrap()
                .w_full()
                .pt(4.0),
        );
    }

    let viewport = col()
        .key(format!("rail-{}", rec.trial_id))
        .w(RAIL_W)
        .h_full()
        .scroll(ScrollSpec::default())
        .child(
            col()
                .w_full()
                .px(16.0)
                .py(12.0)
                .gap(18.0)
                .child(
                    text(
                        [
                            &run_title(run),
                            &rec.task_id,
                            &rec.model,
                            &rec.harness,
                            &rec.engine_kind,
                        ]
                        .into_iter()
                        .map(String::as_str)
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" · "),
                    )
                    .font(ui::fig(p, 12.0))
                    .wrap()
                    .w_full()
                    .color(p.muted())
                    .selectable(true),
                )
                .child(ui::section(
                    p,
                    "rail-gates",
                    "Verifier",
                    gate_tally(p, &gates),
                    list,
                ))
                .child(ui::section(
                    p,
                    "rail-time",
                    "Wall time",
                    Some(
                        text(ui::dur(trial.elapsed_ms(now)))
                            .font(ui::fig(p, 11.5))
                            .color(p.muted())
                            .nowrap(),
                    ),
                    phases(p, trial),
                ))
                .child(ui::section(p, "rail-tokens", "Tokens", None, tokens))
                .child(ui::section(p, "rail-outcome", "Outcome", None, outcome)),
        );
    scrolled(p, viewport)
}

/// One label and its figure, right-aligned, with an optional swatch keyed to a chart above.
fn fact(p: Paint, swatch: Option<Color>, label: &str, value: &str, ink: Color) -> El {
    let mut r = row().w_full().h(21.0).gap(8.0).center_y();
    if let Some(c) = swatch {
        r = r.child(el().size(8.0, 8.0).fill(c).a11y_hidden());
    }
    r.child(
        text(label.to_owned())
            .font(ui::sans(p, 12.0, 400.0))
            .color(p.muted())
            .nowrap()
            .grow(1.0),
    )
    .child(
        text(value.to_owned())
            .font(ui::fig(p, 12.0))
            .color(ink)
            .nowrap(),
    )
}

const PHASE_MIN: f32 = 3.0;
const PHASE_GAP: f32 = 1.0;

/// Widths to scale within `w`, less the gaps between them, with a sliver kept for every phase
/// that happened.
fn phase_widths(ms: [u64; 3], w: f32) -> [f32; 3] {
    let n = ms.iter().filter(|&&ms| ms > 0).count() as f32;
    let total = ms.iter().sum::<u64>().max(1) as f32;
    let spare = w - (n - 1.0).max(0.0) * PHASE_GAP - n * PHASE_MIN;
    ms.map(|ms| match ms {
        0 => 0.0,
        ms => PHASE_MIN + ms as f32 / total * spare,
    })
}

/// Setup, agent and verify as one thin bar to scale, then the same three as figures. The agent's
/// own time is the point, so it takes the strongest ink.
fn phases(p: Paint, trial: &Trial) -> El {
    let rec = &trial.rec;
    let parts = [
        ("setup", rec.setup_ms, p.spec.border_strong),
        ("agent", rec.agent_ms, p.text()),
        ("verify", rec.verify_ms, p.muted()),
    ];
    let (w, h) = (RAIL_W - 32.0, 6.0);
    let mut shape = Shape::new();
    if trial.wall_ms() == 0 {
        shape = shape.rect([0.0, 0.0, w, h], p.spec.border);
    }
    let mut x = 0.0;
    for ((_, _, ink), part) in parts
        .iter()
        .zip(phase_widths(parts.map(|(_, ms, _)| ms), w))
    {
        if part > 0.0 {
            shape = shape.rect([x, 0.0, part, h], *ink);
            x += part + PHASE_GAP;
        }
    }
    let mut c = col().w_full().child(
        canvas(shape.view_box(w, h))
            .size(w, h)
            .mb(5.0)
            .a11y_hidden(),
    );
    for (label, ms, ink) in parts {
        let value = if ms == 0 {
            "\u{2013}".to_owned()
        } else {
            ui::dur(ms)
        };
        c = c.child(fact(p, Some(ink), label, &value, p.text()));
    }
    c
}

/// A tab's own scrolling page.
fn page(p: Paint, trial: &Trial, tab: Tab, body: El) -> El {
    let viewport = col()
        .key(scroll_key(trial, tab))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .child(body.w_full().px(ui::PAD).py(14.0).gap(20.0));
    scrolled(p, viewport)
}

fn verifier(p: Paint, trial: &Trial) -> El {
    let v = verdict(p);
    let gates = trial.gates();
    let mut table = col().w_full();
    if gates.is_empty() {
        table = table.child(no_gates(p, trial));
    }
    // Gates that only pass or fail leave no column for a reading.
    let measured = gates
        .iter()
        .any(|(_, g)| g.value.is_some() || g.threshold.is_some());
    let column = |value: String, ink| {
        text(value)
            .font(ui::fig(p, 12.0))
            .color(ink)
            .wrap()
            .w(106.0)
    };
    if measured {
        table = table.child(
            row()
                .w_full()
                .gap(12.0)
                .pb(6.0)
                .child(row().grow(1.0).child(ui::word(p, "Gate", p.muted())))
                .child(column("Observed".into(), p.muted()))
                .child(column("Threshold".into(), p.muted())),
        );
    }
    for (i, (name, g)) in gates.iter().enumerate() {
        if i > 0 {
            table = table.child(ui::hrule(p));
        }
        let ink = if g.passed { p.text() } else { v.fail };
        let (observed, threshold) = readings(g);
        table = table.child(
            row()
                .key(format!("vgate-{name}"))
                .w_full()
                .min_h(ui::ROW_H + 2.0)
                .gap(12.0)
                .center_y()
                .child(row().w(34.0).child(gate_word(p, g)))
                .child(
                    text((*name).to_owned())
                        .font(ui::fig(p, 12.0))
                        .color(p.text())
                        .wrap()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .selectable(true),
                )
                .children(measured.then(|| column(observed, ink)))
                .children(measured.then(|| column(threshold, p.muted()))),
        );
        if let Some(message) = g.message.as_ref().filter(|m| !m.trim().is_empty()) {
            table = table.child(
                row().w_full().pl(46.0).pb(8.0).child(
                    text(message.clone())
                        .font(ui::sans(p, 12.5, 400.0))
                        .color(if g.passed { p.muted() } else { v.fail })
                        .wrap()
                        .selectable(true)
                        .w_full(),
                ),
            );
        }
    }
    let mut body = col().child(ui::section(
        p,
        "v-gates",
        "Gates",
        gate_tally(p, &gates),
        table,
    ));
    if let Some(error) = trial.rec.error.as_deref().filter(|e| !e.trim().is_empty()) {
        body = body.child(ui::section(
            p,
            "v-error",
            "Trial error",
            None,
            full(p, "trial-error", error, v.fail),
        ));
    }
    if !trial.verifier_log.trim().is_empty() {
        body = body.child(ui::section(
            p,
            "v-log",
            "Verifier log",
            None,
            full(p, "v-log-well", &trial.verifier_log, p.text()),
        ));
    }
    page(p, trial, Tab::Verifier, body)
}

/// Index once per frame rather than walking from byte zero for each visible log row.
fn log_offsets(src: &str) -> Vec<usize> {
    let mut offset = 0;
    src.split_inclusive('\n')
        .map(|line| {
            let at = offset;
            offset += line.len();
            at
        })
        .collect()
}

fn logs(s: &App, p: Paint, trial: &Trial) -> El {
    let verifier = log_offsets(&trial.verifier_log);
    let raw = log_offsets(&trial.agent_log);
    let section = |n: usize| n + usize::from(n > 0);
    let n = section(verifier.len()) + section(raw.len()) + section(trial.steps.len());
    if n == 0 {
        return quiet_line(
            p,
            if trial.live() {
                "waiting for log output"
            } else {
                "no logs recorded"
            },
            trial.live(),
        );
    }
    let lines = col().key("log-lines").w_full();
    // Short logs fit a single layout pass. Avoid replacing the timeline's
    // virtual stack with a second virtual stack during the same paint.
    let lines = if n <= 128 {
        lines.children(
            (0..n)
                .map(|i| log_row(s, p, i, &verifier, &raw))
                .collect::<Vec<_>>(),
        )
    } else {
        lines.growth(GrowthSpec::default()).virtual_rows(
            n,
            LOG_ROW,
            |_: &App, i| format!("log-{i}").into(),
            move |s: &App, i| log_row(s, p, i, &verifier, &raw),
        )
    };
    let viewport = col()
        .key(scroll_key(trial, Tab::Logs))
        .instant_changes()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: s.traj.follow && trial.live(),
        })
        .child(lines);
    scrolled(p, viewport)
}

fn log_row(s: &App, p: Paint, mut i: usize, verifier: &[usize], raw: &[usize]) -> El {
    let Some((_, trial)) = current(s) else {
        return el();
    };
    let v = verdict(p);
    let f = ui::fig(p, 12.0);
    let head = |title: &str| {
        row()
            .w_full()
            .h(40.0)
            .px(ui::PAD)
            .pt(10.0)
            .gap(10.0)
            .center_y()
            .child(ui::eyebrow(p, title))
            .child(row().grow(1.0).min_w(0.0).child(ui::hrule(p)))
    };
    let line = || row().w_full().h(LOG_ROW).px(ui::PAD).gap(14.0).center_y();
    // Keep the step index ahead of verbose NDJSON and live follow on the stream.
    let sections = [
        (
            "Verifier log",
            verifier.len(),
            Some((verifier, trial.verifier_log.as_str())),
        ),
        ("Step index", trial.steps.len(), None),
        (
            "Agent output",
            raw.len(),
            Some((raw, trial.agent_log.as_str())),
        ),
    ];
    for (title, count, log) in sections {
        if count == 0 {
            continue;
        }
        if i > count {
            i -= count + 1;
            continue;
        }
        if i == 0 {
            return head(title);
        }
        i -= 1;
        let Some((offsets, src)) = log else {
            break;
        };
        let Some(l) = src.get(offsets[i]..).and_then(|s| s.lines().next()) else {
            return el();
        };
        let ink = match l
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_matches(['[', ']', ':'])
        {
            "ERROR" | "FAIL" | "FAILED" | "error" => v.fail,
            "WARN" | "WARNING" | "warning" => v.warn,
            "PASS" => v.pass,
            _ => p.text(),
        };
        return line()
            .child(text((i + 1).to_string()).font(f).color(p.muted()).w(44.0))
            .child(
                text(l.to_owned())
                    .font(f)
                    .color(ink)
                    .truncate()
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .help(l.to_owned())
                    .selectable(true),
            );
    }
    let Some(step) = trial.steps.get(i) else {
        return el();
    };
    let clock = step
        .timestamp
        .as_deref()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .map_or_else(
            || "--:--:--".to_owned(),
            |t| t.format("%H:%M:%S").to_string(),
        );
    let kind = step.kind();
    let blank = data::step_blank(step);
    let finished_blank = blank && !trial.live();
    let expanded = s.traj.log_step == Some(i);
    let mut entry = ui::tactile(line(), p)
        .key(format!("log-step-{i}"))
        .role("button")
        .label(format!("Toggle step {}", i + 1))
        .on_press(move |s: &mut App, tx: &mut Tx| {
            s.traj.log_step = (!expanded).then_some(i);
            tx.instant();
        })
        .child(text((i + 1).to_string()).font(f).color(p.muted()).w(44.0))
        .child(text(clock).font(f).color(p.muted()).nowrap().w(62.0))
        .child(
            text(if finished_blank {
                "empty"
            } else if blank {
                "working"
            } else {
                data::kind_label(kind)
            })
            .font(f)
            .color(if blank { p.muted() } else { kind_ink(p, kind) })
            .nowrap()
            .w(54.0),
        )
        .child(
            text(if finished_blank {
                "no output recorded".to_owned()
            } else {
                log_line(step)
            })
            .font(f)
            .color(if kind == StepKind::Error {
                v.fail
            } else {
                p.text()
            })
            .truncate()
            .grow(1.0)
            .shrink()
            .min_w(0.0),
        );
    entry = entry.child(ui::word(p, if expanded { "−" } else { "+" }, p.muted()));
    if !expanded {
        return entry;
    }
    let detail = data::step_text(step);
    col().w_full().child(entry).child(
        col()
            .w_full()
            .px(ui::PAD)
            .py(8.0)
            .child(full(p, "log-detail", &detail, p.text()))
            .child(
                ui::tactile(
                    row()
                        .key("open-log-step")
                        .role("button")
                        .label("Open in timeline")
                        .h(26.0)
                        .center_y(),
                    p,
                )
                .child(ui::word(p, "Timeline →", p.accent()))
                .on_press(move |s: &mut App, tx: &mut Tx| {
                    s.traj.tab = Tab::Timeline;
                    controls::set_trace(s, Trace::All, tx);
                    select(s, i, tx);
                }),
            ),
    )
}

fn log_line(step: &AtifStep) -> String {
    if data::step_blank(step) {
        return "waiting for model".to_owned();
    }
    if let Some(call) = step.tool_calls.first() {
        let args = args_of(call);
        let what = args.block.unwrap_or(args.rest);
        return format!(
            "{} {}",
            call.function_name,
            what.lines().next().unwrap_or_default()
        );
    }
    let all = data::step_text(step);
    let whole = if all.trim().is_empty() {
        message_text(step)
    } else {
        all
    };
    whole.trim().lines().next().unwrap_or_default().to_owned()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use rune::{Env, Runtime};

    use super::*;
    use crate::app::{self, View, WINDOW};

    fn open(app: App) -> Runtime<App> {
        let mut rt = Runtime::new(app, app::view, WINDOW, Env::new(true, 2.0));
        rt.state.view = View::Trajectory;
        rt
    }

    fn demo() -> Runtime<App> {
        let mut rt = open(App::demo());
        rt.frame(0.0);
        rt
    }

    fn key(key: Key) -> KeyEvent {
        KeyEvent {
            key,
            mods: rune::Mods::default(),
        }
    }

    fn press(rt: &mut Runtime<App>, press: Press) -> bool {
        let mut took = false;
        rt.update(|s, tx| took = on_key(s, press, tx));
        rt.frame(1.0 / 60.0);
        took
    }

    fn click(rt: &mut Runtime<App>, key: &str) {
        rt.click(key);
        rt.frame(1.0 / 60.0);
    }

    #[test]
    fn verdict_links_open_the_first_error_and_full_verifier_at_both_widths() {
        for size in [WINDOW, (960.0, 640.0)] {
            let mut rt = Runtime::new(App::demo(), app::view, size, Env::new(true, 2.0));
            rt.state.view = View::Trajectory;
            let (r, t) = rt.state.traj.trial.unwrap();
            let trial = &mut rt.state.data.runs[r].trials[t];
            trial.rec.status = TrialStatus::Errored;
            trial.rec.error = Some("runner crashed\nexit 42".into());
            trial.steps = vec![
                AtifStep::new(1, StepKind::Thinking, "start"),
                AtifStep::new(2, StepKind::Error, "stop"),
            ];
            rt.frame(0.0);
            assert!(says(&rt, "failure-line", "runner crashed"));
            assert!(!says(&rt, "failure-line", "exit 42"));
            click(&mut rt, "first-error");
            assert_eq!(selected(&rt.state), 1);
            click(&mut rt, "open-verifier");
            assert_eq!(rt.state.traj.tab, Tab::Verifier);
            assert!(says(&rt, "v-error", "exit 42"));
            rt.update(|s, _| {
                s.traj.tab = Tab::Timeline;
                let rec = &mut s.data.runs[r].trials[t].rec;
                rec.status = TrialStatus::Cancelled;
                rec.error = None;
            });
            rt.frame(0.0);
            assert!(says(&rt, "failure-line", "cancelled"));
        }
    }

    #[test]
    fn trace_controls_keep_original_step_numbers_and_search_scope() {
        let mut rt = demo();
        let (r, t) = rt.state.traj.trial.unwrap();
        rt.update(|s, _| {
            s.data.runs[r].trials[t].steps = vec![
                AtifStep::new(1, StepKind::Thinking, "needle"),
                AtifStep::new(2, StepKind::ToolCall, "needle"),
                AtifStep::new(3, StepKind::Error, "needle"),
                AtifStep::new(4, StepKind::ToolResult, "needle"),
            ];
        });
        rt.frame(0.0);
        click(&mut rt, "trace-calls");
        assert_eq!(selected(&rt.state), 1);
        assert!(drawn(&rt, "step-0").is_none());
        press(&mut rt, Press::Down);
        assert_eq!(selected(&rt.state), 3);
        press(&mut rt, Press::Up);
        assert_eq!(selected(&rt.state), 1);
        rt.update(|s, _| scene_search(s, "needle"));
        rt.frame(0.0);
        assert_eq!(rt.state.traj.matches, [1, 3]);
        for (key, i) in [("trace-errors", 2), ("trace-think", 0)] {
            click(&mut rt, key);
            assert_eq!(rt.state.traj.matches, [i]);
            assert_eq!(selected(&rt.state), i);
        }
        click(&mut rt, "trace-all");
        assert_eq!(rt.state.traj.matches, [0, 1, 2, 3]);
    }

    #[test]
    fn output_controls_change_the_rendered_preview_and_survive_attempt_changes() {
        let mut rt = demo();
        let (r, t) = rt.state.traj.trial.unwrap();
        rt.update(|s, _| {
            s.traj.preview_lines = 1;
            s.traj.wrap = true;
            s.traj.wall_time = false;
            let mut first = AtifStep::new(1, StepKind::ToolResult, "one\ntwo\nthree\nfour");
            first.timestamp = Some("2026-12-08T11:42:17+02:00".into());
            s.data.runs[r].trials[t].steps = vec![first.clone(), first];
        });
        rt.frame(0.0);
        assert!(says(&rt, "step-1", "3 more lines"));
        click(&mut rt, "trace-preview");
        assert!(says(&rt, "step-1", "1 more line"));
        assert_eq!(rt.state.settings.defaults.preview_lines, 3);
        click(&mut rt, "trace-time");
        assert!(says(&rt, "step-0", "11:42:17"));
        click(&mut rt, "trace-wrap");
        assert!(drawn(&rt, "output-x").is_some());
        assert!(press(&mut rt, Press::Char('e')));
        assert!(says(&rt, "step-1", "four"));
        press(&mut rt, Press::Enter);
        assert!(!says(&rt, "step-0", "four"));
        assert!(says(&rt, "step-1", "four"));
        click(&mut rt, "trace-expand");
        assert!(says(&rt, "step-1", "1 more line"));
        press(&mut rt, Press::Char('='));
        let state = &rt.state.traj;
        assert_eq!(state.trial, Some((r, t + 1)));
        assert_eq!(state.preview_lines, 3);
        assert!(!state.wrap && state.wall_time);
    }

    #[test]
    fn rollout_names_and_states_survive_mixed_models() {
        let mut rt = demo();
        let (r, _) = rt.state.traj.trial.unwrap();
        rt.update(|s, _| {
            s.traj.open(r, 0, false);
            let trials = &mut s.data.runs[r].trials;
            trials.truncate(3);
            for (trial, (model, status)) in trials.iter_mut().zip([
                ("vendor/alpha-latest", TrialStatus::Cancelled),
                ("vendor/beta", TrialStatus::Queued),
                ("vendor/gamma", TrialStatus::TimedOut),
            ]) {
                trial.rec.task_id = "suite/example".into();
                trial.rec.model = model.into();
                trial.rec.status = status;
            }
        });
        rt.frame(0.0);
        for (i, (name, status)) in [
            ("alpha", "cancelled"),
            ("beta", "queued"),
            ("gamma", "timed out"),
        ]
        .into_iter()
        .enumerate()
        {
            let key = group_key(i);
            assert!(says(&rt, &key, "example") && !says(&rt, &key, "suite/"));
            assert!(says(&rt, &key, name) && !says(&rt, &key, "vendor/"));
            assert!(says(&rt, &key, status));
        }
        assert!(!says(&rt, "run-picker", "queued"));
    }

    #[test]
    fn rollout_filters_apply_to_attempts_and_bracket_keys() {
        let mut rt = demo();
        let (r, _) = rt.state.traj.trial.unwrap();
        rt.update(|s, _| {
            s.traj.open(r, 0, false);
            let trials = &mut s.data.runs[r].trials;
            trials.truncate(4);
            for (i, status) in [
                TrialStatus::Passed,
                TrialStatus::RunningAgent,
                TrialStatus::Errored,
                TrialStatus::TimedOut,
            ]
            .into_iter()
            .enumerate()
            {
                trials[i].rec.task_id = if i == 3 { "other" } else { "sample" }.into();
                trials[i].rec.status = status;
            }
        });
        rt.frame(0.0);
        for (filter, index) in [
            ("rollouts-live", 1),
            ("rollouts-passed", 0),
            ("rollouts-failed", 2),
        ] {
            click(&mut rt, filter);
            for i in 0..3 {
                assert_eq!(drawn(&rt, &format!("rollout-{i}")).is_some(), i == index);
            }
        }
        rt.update(|s, _| s.traj.rollout_search.edit = TextEdit::new("SAMple"));
        rt.frame(0.0);
        assert!(drawn(&rt, "rollout-3").is_none());
        for _ in 0..2 {
            press(&mut rt, Press::Char(']'));
            assert_eq!(rt.state.traj.trial, Some((r, 2)));
        }
        press(&mut rt, Press::Esc);
        press(&mut rt, Press::Char(']'));
        assert_eq!(rt.state.traj.trial, Some((r, 3)));
    }

    #[test]
    fn only_explicit_follow_changes_the_live_default() {
        let (mut rt, r, t) = live();
        press(&mut rt, Press::Up);
        assert!(rt.state.settings.defaults.follow && !rt.state.traj.follow);
        rt.update(|s, tx| s.open_trial(r, t, tx));
        rt.frame(0.0);
        assert!(rt.state.traj.follow);
        press(&mut rt, Press::Char('f'));
        assert!(!rt.state.settings.defaults.follow);
        rt.update(|s, tx| s.open_trial(r, t, tx));
        rt.frame(0.0);
        assert!(!rt.state.traj.follow);
        click(&mut rt, "follow");
        assert!(rt.state.settings.defaults.follow);
    }

    #[test]
    fn ten_thousand_steps_draw_only_what_shows() {
        let mut app = App::demo();
        let (r, t) = app.traj.trial.unwrap();
        let steps = &mut app.data.runs[r].trials[t].steps;
        let seed = steps.clone();
        *steps = (0..10_000)
            .map(|i| AtifStep {
                step_id: i as u64 + 1,
                ..seed[i % seed.len()].clone()
            })
            .collect();
        let mut rt = open(app);
        let clock = Instant::now();
        rt.frame(0.0);
        assert!(
            clock.elapsed() < Duration::from_secs(3),
            "{:?}",
            clock.elapsed()
        );
        let clock = Instant::now();
        for _ in 0..20 {
            assert!(press(&mut rt, Press::Down));
        }
        assert!(press(&mut rt, Press::End));
        assert_eq!(selected(&rt.state), 9_999);
        assert!(
            clock.elapsed() < Duration::from_secs(5),
            "{:?}",
            clock.elapsed()
        );
        // The window is a handful of rows, whatever the trial's length.
        assert!(rt.elements().len() < 3_000, "{}", rt.elements().len());
    }

    #[test]
    fn every_tab_draws_for_every_kind_of_trial() {
        let mut rt = demo();
        let trials: Vec<(usize, usize)> = (rt.state.data.runs.iter().enumerate())
            .flat_map(|(r, run)| (0..run.trials.len()).map(move |t| (r, t)))
            .step_by(7)
            .collect();
        for (r, t) in trials {
            rt.update(|s, _| s.traj.open(r, t, false));
            for _ in Tab::IDS {
                assert!(press(&mut rt, Press::Tab));
            }
            assert_eq!(rt.state.traj.tab, Tab::Timeline);
        }
    }

    #[test]
    fn missing_trials_never_panic() {
        for trial in [None, Some((99, 0)), Some((0, 999))] {
            let mut rt = demo();
            rt.state.traj.trial = trial;
            rt.update(|_, _| {});
            rt.frame(0.0);
            assert!(!press(&mut rt, Press::Down));
            assert!(!press(&mut rt, Press::Esc));
        }
        let mut rt = demo();
        let (r, t) = rt.state.traj.trial.unwrap();
        rt.state.data.runs[r].trials[t].steps.clear();
        rt.state.data.runs[r].trials[t].steps_loaded = false;
        rt.update(|_, _| {});
        rt.frame(0.0);
        press(&mut rt, Press::Down);
        press(&mut rt, Press::End);
        press(&mut rt, Press::Enter);
    }

    #[test]
    fn search_walks_its_matches_and_escape_clears() {
        let mut rt = demo();
        rt.update(|s, _| scene_search(s, "FSYNC"));
        rt.frame(0.0);
        let m = rt.state.traj.matches.clone();
        assert!(m.len() > 1);
        assert_eq!(selected(&rt.state), m[0]);
        press(&mut rt, Press::Char('m'));
        assert_eq!(selected(&rt.state), m[1]);
        press(&mut rt, Press::Char('M'));
        press(&mut rt, Press::Char('M'));
        assert_eq!(selected(&rt.state), m[m.len() - 1]);
        assert!(press(&mut rt, Press::Esc));
        assert!(rt.state.traj.query().is_empty() && rt.state.traj.matches.is_empty());
        assert!(!press(&mut rt, Press::Esc));
    }

    #[test]
    fn slash_opens_search_with_or_without_a_trial() {
        for trial in [None, App::demo().traj.trial] {
            let mut rt = demo();
            rt.state.traj.trial = trial;
            assert!(press(&mut rt, Press::Char('/')));
            rt.frame(1.0 / 60.0);
            assert!(rt.state.traj.search.open);
            rt.update(|_, tx| assert!(tx.text_focused()));
            assert!(press(&mut rt, Press::Esc));
            rt.frame(1.0 / 60.0);
            assert!(!rt.state.traj.search.open);
            rt.update(|_, tx| assert!(!tx.text_focused()));
        }
    }

    #[test]
    fn typing_in_the_field_searches_and_enter_moves_on() {
        let mut rt = demo();
        rt.update(|s, _| scene_search(s, "fsync"));
        rt.update(|s, tx| {
            clear_search(s, tx);
            s.traj.step = 0;
        });
        rt.frame(0.0);
        press(&mut rt, Press::Char('/'));
        rt.frame(1.0 / 60.0);
        for c in "fsync".chars() {
            rt.key(key(Key::Text(c.to_string())));
            rt.frame(1.0 / 60.0);
        }
        assert_eq!(rt.state.traj.query(), "fsync");
        let m = rt.state.traj.matches.clone();
        assert_eq!(selected(&rt.state), m[0]);
        rt.key(key(Key::Enter));
        rt.frame(1.0 / 60.0);
        assert_eq!(selected(&rt.state), m[1]);
        rt.key(key(Key::Escape));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.traj.query().is_empty());
    }

    #[test]
    fn following_moves_with_the_stream_and_reading_does_not() {
        let mut rt = demo();
        rt.update(|s, _| scene_live(s));
        rt.frame(0.0);
        let (r, t) = rt.state.traj.trial.unwrap();
        let grow = |rt: &mut Runtime<App>| {
            rt.update(|s, tx| {
                let steps = &mut s.data.runs[r].trials[t].steps;
                steps.push(steps[2].clone());
                on_stream(s, tx);
            });
            rt.frame(1.0 / 60.0);
        };
        assert_eq!(selected(&rt.state) + 1, step_count(&rt.state));
        grow(&mut rt);
        assert_eq!(rt.state.traj.step + 1, step_count(&rt.state));
        press(&mut rt, Press::Up);
        assert!(!rt.state.traj.follow);
        let at = selected(&rt.state);
        grow(&mut rt);
        assert_eq!(selected(&rt.state), at);
        press(&mut rt, Press::Char('f'));
        assert_eq!(selected(&rt.state) + 1, step_count(&rt.state));
    }

    /// The live fixture attempt, open and following, and where it is.
    fn live() -> (Runtime<App>, usize, usize) {
        let mut rt = demo();
        rt.update(|s, _| scene_live(s));
        rt.frame(0.0);
        let (r, t) = rt.state.traj.trial.unwrap();
        (rt, r, t)
    }

    /// Sends one step through the daemon's own event path.
    fn stream(rt: &mut Runtime<App>, r: usize, t: usize, step: AtifStep) {
        rt.update(|s, tx| {
            let rec = &s.data.runs[r].trials[t].rec;
            let ev = tb_core::DaemonEvent::TrialStep {
                run_id: rec.run_id.clone(),
                trial_id: rec.trial_id.clone(),
                step: Box::new(step),
            };
            client::apply(s, client::Msg::Event(Box::new(ev)), tx);
        });
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
    }

    fn opened(id: u64) -> AtifStep {
        AtifStep {
            step_id: id,
            source: tb_core::StepSource::Agent,
            message: serde_json::Value::String(String::new()),
            ..Default::default()
        }
    }

    fn drawn(rt: &Runtime<App>, key: &str) -> Option<rune::ElementInfo> {
        let end = format!("/{key}");
        let all = rt.elements().into_iter();
        all.filter(|e| !e.exiting).find(|e| e.path.ends_with(&end))
    }

    fn says(rt: &Runtime<App>, within: &str, copy: &str) -> bool {
        let within = format!("/{within}/");
        rt.elements().iter().any(|e| {
            !e.exiting
                && e.path.contains(&within)
                && e.text.as_deref().is_some_and(|t| t.contains(copy))
        })
    }

    #[test]
    fn an_opened_step_reads_as_working_never_as_an_empty_say() {
        let (mut rt, r, t) = live();
        let n = step_count(&rt.state);
        let id = rt.state.data.runs[r].trials[t].steps[n - 1].step_id + 1;
        stream(&mut rt, r, t, opened(id));
        let row = row_key(n);
        assert_eq!(step_count(&rt.state), n + 1);
        assert!(says(&rt, &row, "working") && says(&rt, &row, "thinking"));
        assert!(!says(&rt, &row, "say"));
        assert!(says(&rt, "activity", "waiting for model"));

        // A finished attempt that left a step empty says so, and still never an empty `say`.
        rt.update(|s, _| s.data.runs[r].trials[t].rec.status = TrialStatus::Failed);
        rt.frame(1.0 / 60.0);
        assert!(says(&rt, &row, "no output recorded") && !says(&rt, &row, "say"));
        assert!(drawn(&rt, "activity").is_none());
    }

    #[test]
    fn following_holds_through_a_step_filled_in_under_its_own_id() {
        let (mut rt, r, t) = live();
        let n = step_count(&rt.state);
        let id = rt.state.data.runs[r].trials[t].steps[n - 1].step_id + 1;
        let page = scroll_key(current(&rt.state).unwrap().1, Tab::Timeline);
        let in_view = |rt: &Runtime<App>| {
            let (row, view) = (
                drawn(rt, &row_key(n)).expect("the newest step is drawn"),
                drawn(rt, &page).unwrap(),
            );
            let (bottom, floor) = (row.rect[1] + row.rect[3], view.rect[1] + view.rect[3]);
            assert!(bottom <= floor + 1.0, "row ends {bottom}, page {floor}");
            assert!(row.visible[3] > 8.0);
        };

        stream(&mut rt, r, t, opened(id));
        assert!(rt.state.traj.follow);
        in_view(&rt);

        // The same id again, now with reasoning, a call and a long output: one step, far taller.
        let mut full = opened(id);
        full.reasoning_content = Some("Check the suite before claiming anything.".into());
        full.tool_calls = vec![tb_core::ToolCall {
            tool_call_id: "c".into(),
            function_name: "shell".into(),
            arguments: serde_json::json!({ "command": "pytest -q" }),
            ..Default::default()
        }];
        stream(&mut rt, r, t, full.clone());
        full.observation = Some(tb_core::Observation {
            results: vec![tb_core::ObservationResult {
                source_call_id: Some("c".into()),
                content: "collected 40 items\n".repeat(30).into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        stream(&mut rt, r, t, full);
        assert_eq!(step_count(&rt.state), n + 1, "filled in, not appended");
        assert!(rt.state.traj.follow, "an upsert is not a reason to stop");
        assert_eq!(selected(&rt.state), n);
        assert!(says(&rt, &row_key(n), "pytest -q"));
        assert!(says(&rt, "activity", "shell: pytest -q"));
        in_view(&rt);

        // Reading an earlier step pauses, offers the way back, and upserts leave it alone.
        assert!(drawn(&rt, "jump-live").is_none());
        press(&mut rt, Press::Up);
        assert!(!rt.state.traj.follow);
        assert!(drawn(&rt, "jump-live").is_some());
        let at = selected(&rt.state);
        stream(&mut rt, r, t, opened(id + 1));
        assert_eq!(selected(&rt.state), at);
        press(&mut rt, Press::Char('f'));
        assert!(rt.state.traj.follow && drawn(&rt, "jump-live").is_none());
        assert_eq!(selected(&rt.state) + 1, step_count(&rt.state));
    }

    #[test]
    fn the_rail_keys_step_rollouts_and_runs_and_put_it_away() {
        let mut rt = demo();
        let (r, t) = rt.state.traj.trial.unwrap();
        assert!(drawn(&rt, "rollouts").is_some());
        assert!(press(&mut rt, Press::Char(']')));
        assert_eq!(rt.state.traj.trial, Some((r, t + 1)));
        assert!(press(&mut rt, Press::Char('[')));
        assert_eq!(rt.state.traj.trial, Some((r, t)));

        // Another run opens on its own most telling rollout, and the runs view agrees.
        assert!(press(&mut rt, Press::Char('<')));
        let (to, at) = rt.state.traj.trial.unwrap();
        assert_eq!((to, rt.state.runs.run), (r - 1, r - 1));
        assert_eq!(Some(at), first_rollout(&rt.state.data.runs[to]));
        assert!(press(&mut rt, Press::Char('>')));
        assert_eq!(rt.state.traj.trial.map(|t| t.0), Some(r));

        // `b` gives the trace the rail's room and leaves a switcher in the header.
        assert!(press(&mut rt, Press::Char('b')));
        assert!(drawn(&rt, "rollouts").is_none() && drawn(&rt, "rollout-switcher").is_some());
        assert!(
            press(&mut rt, Press::Char(']')),
            "the keys outlive the rail"
        );
        assert!(rt.state.traj.rail_hidden, "opening a rollout keeps it away");
        assert!(press(&mut rt, Press::Char('b')));
        assert!(drawn(&rt, "rollouts").is_some() && drawn(&rt, "rollout-switcher").is_none());
    }

    #[test]
    fn long_attempt_series_repeats_the_task_and_reveals_the_whole_active_row() {
        let mut app = App::demo();
        let run = app.traj.trial.unwrap().0;
        let trials = &mut app.data.runs[run].trials;
        for (i, trial) in trials.iter_mut().enumerate() {
            trial.rec.task_id = "long-series".into();
            trial.rec.attempt = (i + 1) as _;
        }
        let last = trials.len() - 1;
        app.traj.open(run, last, false);
        let mut rt = open(app);
        rt.frame(0.0);
        rt.frame(0.5);
        let group = group_key(last / 3);
        assert!(says(&rt, &group, "long-series"));
        let row = drawn(&rt, &group).unwrap();
        assert!(row.visible[3] >= ROLLOUT_ROW - 1.0);
        assert!(drawn(&rt, &format!("rollout-{last}")).is_some());
    }

    #[test]
    fn details_tracks_rollouts_and_restores_the_previous_rail_preference() {
        let mut rt = demo();
        let (run, trial) = rt.state.traj.trial.unwrap();
        for hidden in [false, true] {
            if hidden {
                assert!(press(&mut rt, Press::Char('b')));
            }
            assert!(press(&mut rt, Press::Char('i')));
            assert!(press(&mut rt, Press::Char(']')));
            assert_eq!(rt.state.traj.trial, Some((run, trial + 1)));
            assert!(drawn(&rt, "rail-tokens").is_some());
            assert!(drawn(&rt, "rollouts").is_none());
            assert!(press(&mut rt, Press::Esc));
            assert!(drawn(&rt, "rail-tokens").is_none());
            assert_eq!(drawn(&rt, "rollouts").is_none(), hidden);
            assert!(press(&mut rt, Press::Char('[')));
        }
    }

    #[test]
    fn a_run_with_no_rollouts_yet_opens_when_they_arrive() {
        let mut rt = demo();
        let (r, _) = rt.state.traj.trial.unwrap();
        let held = std::mem::take(&mut rt.state.data.runs[r + 1].trials);
        let id = rt.state.data.runs[r + 1].id.clone();
        assert!(press(&mut rt, Press::Char('>')));
        assert_eq!(rt.state.traj.trial, None);
        assert_eq!(rt.state.traj.run.as_deref(), Some(id.as_str()));
        assert!(says(&rt, "rollouts", "loading rollouts"));
        // Nothing else opens meanwhile.
        rt.update(|s, _| s.settle());
        assert_eq!(rt.state.traj.trial, None);

        rt.update(|s, tx| {
            s.data.runs[r + 1].trials = held;
            on_run(s, tx);
        });
        rt.frame(1.0 / 60.0);
        let (to, at) = rt.state.traj.trial.unwrap();
        assert_eq!(to, r + 1);
        assert_eq!(Some(at), first_rollout(&rt.state.data.runs[to]));
        assert_eq!(rt.state.view, View::Trajectory);
    }

    #[test]
    fn a_narrow_window_folds_the_rail_into_the_header() {
        let mut rt = Runtime::new(App::demo(), app::view, (960.0, 640.0), Env::new(true, 2.0));
        rt.state.view = View::Trajectory;
        rt.frame(0.0);
        assert!(drawn(&rt, "rollouts").is_none());
        assert!(drawn(&rt, "rollout-switcher").is_some());
        let (r, t) = rt.state.traj.trial.unwrap();
        assert!(press(&mut rt, Press::Char(']')));
        assert_eq!(rt.state.traj.trial, Some((r, t + 1)));
        let assert_run = |rt: &Runtime<App>| {
            let (run, _) = current(&rt.state).unwrap();
            let mark = drawn(rt, "traj-run").unwrap();
            assert!(mark.visible[2] > 0.0 && mark.visible[3] > 0.0);
            let label = mark.text.unwrap();
            assert!(label.contains(ui::short_id(&run.id)) && label.contains(&run.name));
        };
        assert_run(&rt);
        rt.update(|s, _| scene_live(s));
        rt.frame(0.0);
        assert_run(&rt);
    }

    #[test]
    fn mixed_attempts_report_the_ratio_and_patch_preserves_the_failure_reason() {
        let mut rt = demo();
        let (r, t) = rt.state.traj.trial.unwrap();
        rt.update(|s, _| {
            let run = &mut s.data.runs[r];
            run.name = "all".into();
            let mut failed = run.trials[t].clone();
            failed.rec.status = TrialStatus::Failed;
            let reward = failed.rec.reward.as_mut().unwrap();
            reward.gates.clear();
            reward.gates.insert(
                "latency".into(),
                GateResult {
                    passed: false,
                    value: Some(99.0),
                    threshold: Some(50.0),
                    unit: Some("ms".into()),
                    message: Some("request budget exceeded".into()),
                },
            );
            let mut pass = failed.clone();
            pass.rec.status = TrialStatus::Passed;
            run.trials = vec![pass.clone(), pass, failed];
            s.traj.open(r, 2, false);
            s.traj.tab = Tab::Diff;
        });
        rt.frame(0.0);
        assert!(says(&rt, &group_key(0), "2/3 passed"));
        assert!(says(&rt, "failure-line", "latency"));
        assert!(says(&rt, "failure-line", "request budget exceeded"));
        click(&mut rt, "open-verifier");
        assert!(says(&rt, "vgate-latency", "99 ms"));
        assert!(says(&rt, "vgate-latency", "50 ms"));
    }

    #[test]
    fn generated_patches_are_folded_after_source_and_can_be_revealed() {
        let mut rt = demo();
        let (r, t) = rt.state.traj.trial.unwrap();
        rt.update(|s,_| {
            s.data.runs[r].trials[t].diff = "diff --git a/x.pyc b/x.pyc\nGIT binary patch\nliteral 42\nencoded\ndiff --git a/x.py b/x.py\n@@ -1 +1 @@\n-before\n+after".into();
            s.traj.tab = Tab::Diff;
        });
        rt.frame(0.0);
        assert!(says(&rt, "workspace-diff", "+after"));
        assert!(!says(&rt, "workspace-diff", "encoded"));
        click(&mut rt, "binary-files");
        assert!(says(&rt, "workspace-diff", "encoded"));
        click(&mut rt, "binary-files");
        assert!(!says(&rt, "workspace-diff", "encoded"));
    }

    #[test]
    fn log_steps_expand_in_place_and_can_open_the_matching_step() {
        let mut rt = demo();
        let (r, t) = rt.state.traj.trial.unwrap();
        rt.update(|s, _| {
            let trial = &mut s.data.runs[r].trials[t];
            trial.steps[1] = AtifStep::new(2, StepKind::Error, "short\nfull diagnostics");
            trial.agent_log.clear();
            s.traj.tab = Tab::Logs;
        });
        rt.frame(0.0);
        click(&mut rt, "log-step-1");
        assert!(says(&rt, "log-lines", "full diagnostics"));
        click(&mut rt, "open-log-step");
        assert_eq!(rt.state.traj.tab, Tab::Timeline);
        assert_eq!(selected(&rt.state), 1);
    }

    #[test]
    fn the_logs_tab_shows_what_the_agent_printed() {
        let (mut rt, r, t) = live();
        rt.update(|s, tx| {
            let rec = &s.data.runs[r].trials[t].rec;
            let ev = tb_core::DaemonEvent::TrialLog {
                run_id: rec.run_id.clone(),
                trial_id: rec.trial_id.clone(),
                stream: tb_core::LogStream::Agent,
                line: "opencode: tool shell exited 0".into(),
            };
            client::apply(s, client::Msg::Event(Box::new(ev)), tx);
            s.traj.tab = Tab::Logs;
        });
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        assert!(says(&rt, "log-lines", "AGENT OUTPUT"));
        assert!(says(&rt, "log-lines", "tool shell exited 0"));
    }

    #[test]
    fn a_step_taller_than_the_page_opens_at_its_top() {
        let mut rt = demo();
        let (r, t) = rt.state.traj.trial.unwrap();
        rt.update(|s, _| {
            let long = "a line of output\n".repeat(400);
            for i in 0..2 {
                let res = &mut s.data.runs[r].trials[t].steps[4 + i].observation;
                *res = Some(tb_core::Observation {
                    results: vec![tb_core::ObservationResult {
                        content: long.clone().into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                });
            }
        });
        rt.frame(0.0);
        for _ in 0..4 {
            press(&mut rt, Press::Down);
        }
        press(&mut rt, Press::Enter);
        rt.frame(1.0 / 60.0);
        let top = |rt: &Runtime<App>, key: &str| {
            let all = rt.elements();
            let hit = all.iter().find(|e| e.key.as_deref() == Some(key));
            hit.map(|e| e.rect[1])
        };
        let page = scroll_key(current(&rt.state).unwrap().1, Tab::Timeline);
        let (row, view) = (top(&rt, "step-4").unwrap(), top(&rt, &page).unwrap());
        assert!(row >= view - 1.0, "expanding: row {row}, page {view}");
        press(&mut rt, Press::Down);
        press(&mut rt, Press::Enter);
        rt.frame(1.0 / 60.0);
        let row = top(&rt, "step-5").unwrap();
        assert!(row >= view - 1.0, "moving on: row {row}, page {view}");
    }

    #[test]
    fn attempts_flip_in_place() {
        let mut rt = demo();
        let (r, t) = rt.state.traj.trial.unwrap();
        press(&mut rt, Press::Tab);
        assert!(press(&mut rt, Press::Char('=')));
        assert_eq!(rt.state.traj.trial, Some((r, t + 1)));
        assert_eq!(rt.state.traj.tab, Tab::Verifier);
        assert!(!press(&mut rt, Press::Char(',')));
        assert!(press(&mut rt, Press::Char('-')));
        assert_eq!(rt.state.traj.trial, Some((r, t)));
    }

    #[test]
    fn every_phase_that_happened_can_be_seen() {
        let w = phase_widths([207, 387_000, 4_000], 268.0);
        assert!(w.iter().all(|&w| w >= PHASE_MIN), "{w:?}");
        assert!(w[1] > 250.0 && w[2] > w[0]);
        let drawn = w.iter().sum::<f32>() + 2.0 * PHASE_GAP;
        assert!((drawn - 268.0).abs() < 0.01, "{w:?}");
        assert_eq!(phase_widths([0, 5, 0], 100.0), [0.0, 100.0, 0.0]);
        assert_eq!(phase_widths([0, 0, 0], 100.0), [0.0; 3]);
    }
}
