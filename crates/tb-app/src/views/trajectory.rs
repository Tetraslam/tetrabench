//! Trajectory Inspector: one attempt read top to bottom, as the agent lived it. The trace holds
//! the page; the verifier's gates, timings and cost stand beside it as evidence.

mod cards;
mod content;
mod controls;
use content::{is_open, step_body};
pub mod find;
mod patch;
mod prompt;
mod syntax;

use rune::{
    Color, El, GrowthSpec, Key, KeyEvent, ScrollSpec, TextEdit, TextHighlight, Tx, col, el, icon,
    row, text,
};
use rune_ui::{
    EmptyState, Paint, SearchBar, SearchBarState, TabBar, TabItem, cycle_tab, icons, interact,
    surface,
};
use tb_core::{AtifStep, GateResult, StepKind, ToolCall, TrialStatus};

use super::Hint;
use crate::app::{App, Press};
use crate::client::{self, Req};
use crate::data::{self, Run, Trial};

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
const ROLLOUT_ROW: f32 = 34.0;
const ATTEMPT_W: f32 = 22.0;
const ROLLOUTS_SCROLL: &str = "rollouts-scroll";
/// Height of the line that says what a live attempt is doing.
const ACTIVITY_H: f32 = 34.0;
const TRACE_PAD: f32 = 32.0;
/// The margin step numbers hang in, right-aligned against the spine.
const GUTTER: f32 = 44.0;
/// The lane the spine runs down, between the margin and the page.
const SPINE: f32 = 24.0;
/// Where the spine stands in its lane.
const SPINE_X: f32 = 5.0;
/// Half the air between two turns.
const TURN: f32 = 12.0;
/// What an unmeasured turn is taken to stand, for the virtual list. Low guesses mount a
/// screenful of tall turns only to drop most of them a frame later.
const STEP_EST: f32 = 320.0;
/// The page: cards fill it, prose stops short of it.
const MEASURE: f32 = 780.0;
/// Preview and log limit. Expanded tool arguments and observations are unbounded.
const MAX_LINES: usize = 4000;
const LOG_ROW: f32 = 18.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Timeline,
    Prompt,
    Verifier,
    Diff,
    Logs,
}

impl Tab {
    const IDS: [&'static str; 5] = ["timeline", "prompt", "verifier", "diff", "logs"];

    fn id(self) -> &'static str {
        match self {
            Self::Timeline => "timeline",
            Self::Prompt => "prompt",
            Self::Verifier => "verifier",
            Self::Diff => "diff",
            Self::Logs => "logs",
        }
    }

    fn from_id(id: &str) -> Self {
        match id {
            "prompt" => Self::Prompt,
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
    /// Manual toggle on the current selection (also set by snapshot scenes).
    pub expanded: bool,
    pub preview_lines: usize,
    pub wrap: bool,
    pub wall_time: bool,
    expand_all: Option<bool>,
    overrides: std::collections::HashMap<usize, bool>,
    diff_file: Option<usize>,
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
    /// The keyboard is on the rollouts rail: `j`/`k` walk its tasks, the arrows its attempts.
    pub rail_focus: bool,
    /// Details temporarily replaces the rollout list without changing its preference.
    pub details: bool,
    options: bool,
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
            preview_lines: 40,
            wrap: true,
            wall_time: false,
            expand_all: None,
            overrides: Default::default(),
            diff_file: None,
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
            rail_focus: false,
            details: false,
            options: false,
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
            rail_focus: self.rail_focus,
            preview_lines: self.preview_lines,
            wrap: self.wrap,
            wall_time: self.wall_time,
            rollouts: self.rollouts,
            rollout_search: std::mem::take(&mut self.rollout_search),
            ..Self::default()
        };
    }

    /// None uses the automatic threshold for large observations only.
    fn display(&self, i: usize) -> Option<bool> {
        self.overrides
            .get(&i)
            .copied()
            .or((self.expanded && self.step == i).then_some(true))
            .or(self.expand_all)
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

fn toggle_options(s: &mut App, tx: &mut Tx) {
    s.traj.options = !s.traj.options;
    tx.instant();
}

fn toggle_details(s: &mut App, tx: &mut Tx) {
    s.traj.details = !s.traj.details;
    s.traj.rail_focus = false;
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

/// Selects a step and opens the page on it: a turn starts at the top of the view, however
/// tall it is, so stepping through a rollout reads each one from its first line.
fn select(s: &mut App, to: usize, tx: &mut Tx) {
    if mark(s, to, tx) {
        tx.scroll_key_to(row_key(s.traj.step), 0.0);
    }
}

/// Selects a step where it stands, for a press on one already in view.
fn mark(s: &mut App, to: usize, tx: &mut Tx) -> bool {
    let Some(key) = current(s).map(|(_, t)| scroll_key(t, Tab::Timeline)) else {
        return false;
    };
    let to = to.min(step_count(s).saturating_sub(1));
    if to != selected(s) {
        s.traj.expanded = false;
    }
    if s.traj.follow {
        s.traj.follow = false;
        tx.release_stick_bottom(key);
    }
    s.traj.step = to;
    s.traj.find.let_go();
    tx.instant();
    true
}

/// A press selects a step; pressing the selected one opens or folds its output, as `Enter` does.
fn press_step(s: &mut App, i: usize, tx: &mut Tx) {
    s.traj.rail_focus = false;
    if i == selected(s) {
        toggle_output(s, tx);
    } else {
        mark(s, i, tx);
    }
}

fn toggle_output(s: &mut App, tx: &mut Tx) {
    let i = selected(s);
    let Some(step) = current(s).and_then(|(_, t)| t.steps.get(i)) else {
        return;
    };
    let open = !is_open(&s.traj, i, step);
    if open {
        tx.scroll_key_to(row_key(i), 0.0);
    }
    s.traj.overrides.insert(i, open);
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
        reveal_rollout(s, tx);
    }
}

fn open_attempt(s: &mut App, run: usize, trial: usize, tx: &mut Tx) {
    let trace = s.traj.trace;
    let expand_all = s.traj.expand_all;
    let tab = s.traj.tab;
    let details = s.traj.details;
    let options = s.traj.options;
    let search = std::mem::take(&mut s.traj.search);
    let found = std::mem::take(&mut s.traj.find);
    s.open_trial(run, trial, tx);
    s.traj.trace = trace;
    s.traj.expand_all = expand_all;
    s.traj.tab = tab;
    s.traj.details = details;
    s.traj.options = options;
    s.traj.search = search;
    s.traj.find = found;
    if !s.traj.query().is_empty() {
        find::sync(s);
        to_match(s);
    }
}

/// Whether the rail holds the keyboard. A rail that is put away holds nothing.
fn on_rail(s: &App) -> bool {
    s.traj.rail_focus && rollouts_shown(s)
}

/// Moves the keyboard onto the rollouts rail, bringing it back if it was put away, or off it.
fn focus_rail(s: &mut App, on: bool, tx: &mut Tx) -> bool {
    if on {
        if !can_list(s) || s.data.runs.is_empty() {
            return false;
        }
        s.traj.rail_hidden = false;
        s.traj.details = false;
        s.traj.rail_focus = true;
        reveal_rollout(s, tx);
    } else {
        if !on_rail(s) {
            return false;
        }
        s.traj.rail_focus = false;
    }
    tx.instant();
    true
}

/// The `n`th attempt, counted from one, at the open rollout's task.
fn pick_attempt(s: &mut App, n: usize, tx: &mut Tx) -> bool {
    let (Some((run, _)), Some((r, t))) = (s.traj.trial, current(s)) else {
        return false;
    };
    let to = r.trials_for(&t.rec.task_id).map(|(i, _)| i).nth(n - 1);
    match to {
        Some(to) => {
            open_attempt(s, run, to, tx);
            reveal_rollout(s, tx);
            true
        }
        None => false,
    }
}

/// The task above or below in the rail, on the attempt in the same column where it has one.
fn step_task(s: &mut App, by: isize, tx: &mut Tx) {
    let Some(run) = rail_run(s).or(Some(s.runs.run)) else {
        return;
    };
    let Some(r) = s.data.runs.get(run) else {
        return;
    };
    let groups: Vec<_> = visible_groups(s, r).collect();
    let open = s.traj.trial.filter(|t| t.0 == run).map(|t| t.1);
    let at = open.and_then(|i| groups.iter().position(|g| g.contains(&i)));
    let to = match (at, by) {
        (Some(at), _) => at
            .saturating_add_signed(by)
            .min(groups.len().saturating_sub(1)),
        (None, by) if by >= 0 => 0,
        (None, _) => groups.len().saturating_sub(1),
    };
    let Some(group) = groups.get(to).filter(|_| Some(to) != at) else {
        return;
    };
    let column = match (open, at) {
        (Some(i), Some(at)) => i - groups[at].start,
        _ => 0,
    };
    let shown = |i: &usize| s.traj.includes(&r.trials[*i]);
    let trial = Some(group.start + column)
        .filter(|i| group.contains(i) && shown(i))
        .or_else(|| group.clone().find(shown));
    if let Some(trial) = trial {
        open_rollout(s, run, trial, tx);
    }
}

/// Keys that `Press` cannot tell apart or that the window would take first: `h` and `l` move
/// between the rail and the trace, Shift with an arrow steps attempts from anywhere, and on the
/// rail a digit picks an attempt outright.
pub fn on_raw_key(s: &mut App, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.mods.cmd || ev.mods.ctrl || ev.mods.alt || s.traj.find.focus {
        return false;
    }
    match &ev.key {
        Key::Left if ev.mods.shift => switch_attempt(s, -1, tx),
        Key::Right if ev.mods.shift => switch_attempt(s, 1, tx),
        Key::Text(t) if t == "h" => return focus_rail(s, true, tx),
        Key::Text(t) if t == "l" => return focus_rail(s, false, tx),
        Key::Text(t) if on_rail(s) => {
            let mut chars = t.chars();
            return match (chars.next().and_then(|c| c.to_digit(10)), chars.next()) {
                (Some(n @ 1..=9), None) => pick_attempt(s, n as usize, tx),
                _ => false,
            };
        }
        _ => return false,
    }
    true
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
        tx.blur();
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
        } else if s.traj.options && s.traj.tab == Tab::Timeline {
            toggle_options(s, tx);
            return true;
        } else if s.traj.details {
            toggle_details(s, tx);
            return true;
        } else if on_rail(s) {
            return focus_rail(s, false, tx);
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
        Press::Char('u') if rollouts_shown(s) => {
            s.traj
                .rollout_search
                .open_and_focus("rollout-search-input", tx);
            return true;
        }
        Press::Char('F') if rollouts_shown(s) => {
            controls::cycle_rollouts(s, tx);
            return true;
        }
        Press::Char('b') => {
            s.traj.rail_hidden = rollouts_shown(s);
            s.traj.rail_focus = false;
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
    // On the rail the arrows belong to it: tasks down the list, attempts across a row.
    if on_rail(s) {
        match press {
            Press::Down => step_task(s, 1, tx),
            Press::Up => step_task(s, -1, tx),
            Press::Home => step_task(s, isize::MIN, tx),
            Press::End => step_task(s, isize::MAX, tx),
            Press::Left => switch_attempt(s, -1, tx),
            Press::Right => switch_attempt(s, 1, tx),
            Press::Enter => {
                focus_rail(s, false, tx);
            }
            _ => {}
        }
        if matches!(
            press,
            Press::Down
                | Press::Up
                | Press::Home
                | Press::End
                | Press::Left
                | Press::Right
                | Press::Enter
        ) {
            return true;
        }
    }
    let Some((_, trial)) = current(s) else {
        return false;
    };
    let live = trial.live();
    let page = scroll_key(trial, s.traj.tab);
    let on_trace = s.traj.tab == Tab::Timeline;
    let at = selected(s);
    match press {
        Press::Char('o' | 'O') if on_trace => toggle_options(s, tx),
        Press::Char('i') => toggle_details(s, tx),
        Press::Char('C') => prompt::copy(s, tx),
        Press::Char('J') => tx.scroll_page(page, 1),
        Press::Char('K') => tx.scroll_page(page, -1),
        Press::Char('V') => {
            tx.scroll_to_instant(scroll_key(trial, Tab::Verifier), 0.0, 0.0);
            set_tab(s, "verifier");
        }
        Press::Char('!') => {
            if let Some(i) = trial
                .steps
                .iter()
                .position(|step| step.kind() == StepKind::Error)
            {
                open_step(s, i, tx);
            }
        }
        Press::Char('v') if on_trace => controls::cycle_trace(s, tx),
        Press::Char('z') if on_trace => controls::preview(s, tx),
        Press::Char('w') if on_trace => controls::wrap(s, tx),
        Press::Char('y') if on_trace => controls::time(s, tx),
        Press::Enter if s.traj.tab == Tab::Diff => patch::toggle(s, tx),
        Press::Char('{' | '}') if s.traj.tab == Tab::Diff => {
            patch::jump(s, press == Press::Char('}'), tx)
        }
        Press::Char('{' | '}') if s.traj.details && s.traj.tab != Tab::Logs => tx.scroll_page(
            format!("rail-{}", trial.rec.trial_id),
            if press == Press::Char('}') { 1 } else { -1 },
        ),
        Press::Char('v') if s.traj.tab == Tab::Logs => {
            open_step(s, s.traj.log_step.unwrap_or(at), tx)
        }
        Press::Enter | Press::Char('{' | '}')
            if s.traj.tab == Tab::Logs && !trial.steps.is_empty() =>
        {
            let last = trial.steps.len() - 1;
            let i = match (press, s.traj.log_step) {
                (Press::Char('}'), Some(i)) => (i + 1).min(last),
                (Press::Char('{'), Some(i)) => i.saturating_sub(1),
                (Press::Char('{'), None) => last,
                (Press::Char('}'), None) => 0,
                _ => s.traj.log_step.unwrap_or(at).min(last),
            };
            let index = [&trial.verifier_log, &trial.agent_log]
                .into_iter()
                .map(|log| log.lines().count() + usize::from(!log.is_empty()))
                .sum::<usize>()
                + 1
                + i;
            let target = if index + last - i + 1 > 128 {
                format!("log-{index}")
            } else {
                format!("log-step-{i}")
            };
            s.traj.log_step = (press != Press::Enter || s.traj.log_step.is_none()).then_some(i);
            tx.instant();
            tx.scroll_into_view_in(page, target);
        }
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
        Press::Char('P' | 'p') => set_tab(s, "prompt"),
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

fn open_step(s: &mut App, i: usize, tx: &mut Tx) {
    s.traj.tab = Tab::Timeline;
    controls::set_trace(s, Trace::All, tx);
    select(s, i, tx);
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
    if on_rail(s) {
        return vec![
            (&["j", "k"], "task"),
            (&["\u{2190}", "\u{2192}"], "attempt"),
            (&["1\u{2013}9"], "pick attempt"),
            (&["l"], "to the trace"),
        ];
    }
    let Some((run, trial)) = current(s) else {
        return vec![(&["1"], "runs")];
    };
    let mut out: Vec<Hint> = Vec::new();
    if run.trials_for(&trial.rec.task_id).nth(1).is_some() {
        out.push((&["-", "="], "attempt"));
    }
    if s.traj.tab == Tab::Timeline {
        if can_list(s) {
            out.push((&["h"], "rollouts"));
        }
        out.push((
            &["↵"],
            if trial
                .steps
                .get(selected(s))
                .is_some_and(|step| is_open(&s.traj, selected(s), step))
            {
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
        .items_stretch()
        .child(paint_guard());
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
        Tab::Prompt => prompt::view(s, p, trial),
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
        .children((s.traj.tab == Tab::Timeline && s.traj.options).then(|| controls::trace(s, p)))
        .children(
            (s.traj.tab == Tab::Diff && trial.rec.status.is_terminal() && !trial.passed()).then(
                || {
                    row().w_full().px(ui::PAD).pt(14.0).child(failure_line(
                        p,
                        trial,
                        s.data.now_unix,
                    ))
                },
            ),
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

/// Keeps Rune's retained paint on its checked scan while this workspace is up.
///
/// At the pinned Rune rev, the bulk "clean span" scan misjudges nodes beside a virtual list
/// that mounts and drops hundreds of nodes in one commit, once an earlier workspace switch has
/// freed low node slots: debug builds assert (`clean span own mismatch`), release builds would
/// trust a stale paint record. A turn here is that heavy. Rune takes the checked scan whenever
/// the tree holds a screen-box node, and one with no scaled ancestor draws exactly as before,
/// so an empty one is the whole of the workaround.
fn paint_guard() -> El {
    el().key("paint-guard")
        .absolute(0.0, 0.0)
        .size(0.0, 0.0)
        .screen_box(true)
        .inert()
        .a11y_hidden()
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

    let live = run.trials.iter().filter(|t| t.live()).count();
    let mut tally = row().gap(8.0).center_y();
    if live > 0 {
        tally = tally.child(if s.offline() {
            ui::word(p, &format!("{live} stale"), p.muted())
        } else {
            ui::word(p, &format!("{live} live"), p.accent())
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
        .child(ui::eyebrow(p, "rollouts").color(if on_rail(s) { p.accent() } else { p.muted() }))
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
            let open = s
                .traj
                .trial
                .filter(|open| open.0 == at)
                .and_then(|open| run.trials.get(open.1))
                .map(|t| t.rec.attempt);
            row().children(
                run.trials[group.clone()]
                    .iter()
                    .map(|t| {
                        row().w(ATTEMPT_W).center().child(ui::word(
                            p,
                            &format!("a{}", t.rec.attempt),
                            match open == Some(t.rec.attempt) {
                                true if on_rail(s) => p.accent(),
                                true => p.text(),
                                false => p.muted(),
                            },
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
                            move |s: &App, i| rollout_row(s, p, at, i, groups[i].clone()),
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

fn task_name(id: &str) -> &str {
    id.rsplit('/').find(|part| !part.is_empty()).unwrap_or(id)
}

fn rollout_row(s: &App, p: Paint, run: usize, group: usize, indices: std::ops::Range<usize>) -> El {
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
    let mixed = s.data.runs[run]
        .trials
        .iter()
        .any(|t| t.rec.task_id == lead.rec.task_id && t.rec.model != lead.rec.model);
    let mut title = task_name(&lead.rec.task_id).to_owned();
    if mixed {
        title.push_str(&format!(" · {}", ui::short_model(&lead.rec.model)));
    }
    let mut line = row()
        .key(group_key(group))
        .w_full()
        .h(ROLLOUT_ROW)
        .pl(ui::PAD - 4.0)
        .pr(10.0)
        .center_y()
        .child(rollout_target(
            interact::hover_row(
                row()
                    .h(ROLLOUT_ROW)
                    .center_y()
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0),
                p,
                0.0,
            )
            .child(
                text(title)
                    .font(if on { p.strong() } else { p.row_title() })
                    .color(if on { p.accent() } else { p.text() })
                    .truncate()
                    .w_full(),
            ),
            p,
            lead,
        ));
    for (i, trial) in indices.zip(trials) {
        line = line.child(if s.traj.includes(trial) {
            rollout_attempt(s, p, run, i, trial)
        } else {
            el().w(ATTEMPT_W)
        });
    }
    // The keyboard's place on the rail: the instrument's leading bar, on the open task.
    if on && on_rail(s) {
        line = line.fill(p.k.c.hover).child(
            el().key("rail-cursor")
                .pin(Some(0.0), Some(5.0), None, Some(5.0))
                .w(2.0)
                .fill(p.accent())
                .inert()
                .a11y_hidden(),
        );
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

fn rollout_attempt(s: &App, p: Paint, run: usize, i: usize, t: &Trial) -> El {
    let on = s.traj.trial == Some((run, i));
    let (_, ink, live) = status_word(p, t);
    let ink = if (live && s.offline()) || t.passed() {
        p.muted()
    } else {
        ink
    };
    let tick = el()
        .size(if on { 4.0 } else { 3.0 }, if on { 18.0 } else { 13.0 })
        .fill(ink)
        .a11y_hidden();
    let base = row()
        .key(format!("rollout-{i}"))
        .w(ATTEMPT_W)
        .h(28.0)
        .center();
    let line = if on && on_rail(s) {
        base.fill(p.k.c.hover)
            .border(1.0, p.accent())
            .child(tick.key("selection"))
    } else if on {
        base.fill(p.k.c.hover).child(tick.key("selection"))
    } else {
        interact::hover_row(base, p, 0.0).child(tick)
    };
    rollout_target(line, p, t)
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
    let mark = |at| TextHighlight::new(at, p.text()).color(p.spec.bg_window);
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
    match t.rec.status {
        TrialStatus::Passed => ("pass", p.text(), false),
        TrialStatus::Failed => ("fail", p.danger(), false),
        TrialStatus::TimedOut => ("timed out", p.danger(), false),
        TrialStatus::Errored => ("error", p.danger(), false),
        TrialStatus::Cancelled => ("cancelled", p.muted(), false),
        TrialStatus::Preparing => ("preparing", p.accent(), true),
        TrialStatus::RunningAgent => ("running", p.accent(), true),
        TrialStatus::Grading => ("grading", p.accent(), true),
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
        .px(TRACE_PAD)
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
    let state = row()
        .key("verdict")
        .gap(7.0)
        .center_y()
        .child(text(word).font(ui::fig_strong(p, 13.0)).color(ink).nowrap());
    let figure = |v: String| text(v).font(ui::fig(p, 12.5)).color(p.text()).nowrap();
    let sep = || ui::word(p, "·", p.faint());

    header = header
        .child(el().grow(1.0))
        .child(state)
        .child(sep())
        .child(figure(ui::usd(rec.cost_usd)))
        .child(sep())
        .child(figure(ui::dur(trial.elapsed_ms(s.data.now_unix))).key("wall"));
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
            text("Details [i]")
                .font(ui::sans(p, 13.0, 550.0))
                .color(if s.traj.details { p.accent() } else { p.text() })
                .nowrap(),
        ),
    )
}

/// Sibling attempts at the same task.
fn attempts(s: &App, p: Paint, siblings: &[(usize, &Trial)]) -> El {
    let (run, open) = s.traj.trial.unwrap_or_default();
    let mut strip = row().key("attempts").gap(2.0).center_y().ml(4.0);
    for &(i, t) in siblings {
        let (word, ink, _) = status_word(p, t);
        let on = i == open;
        let id = t.rec.trial_id.clone();
        let cell = p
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
        strip = strip.child(if on { cell.fill(p.k.c.hover) } else { cell });
    }
    strip
}

fn toolbar(s: &App, p: Paint, trial: &Trial) -> El {
    let tabs = TabBar::new(
        "traj-tabs",
        vec![
            TabItem::new("timeline", "Timeline").count(trial.steps.len()),
            TabItem::new("prompt", "Prompt"),
            TabItem::new("verifier", "Verifier"),
            TabItem::new("diff", "Diff"),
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
        .pl(TRACE_PAD - rune_ui::tabs::STRIP_PAD)
        .pr(TRACE_PAD)
        .gap(14.0)
        .center_y()
        .child(tabs)
        .child(el().grow(1.0));
    if !s.traj.query().is_empty() && trace_w(s) >= 800.0 {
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
    bar = bar.child(search_field(s, p));
    if s.traj.tab == Tab::Timeline {
        let label = if s.traj.options {
            "Options [o]  ▴"
        } else {
            "Options [o]  ▾"
        };
        bar = bar.child(
            ui::tactile(
                row()
                    .key("trace-options")
                    .role("button")
                    .label("Trace options")
                    .h(28.0)
                    .center_y(),
                p,
            )
            .child(ui::word(
                p,
                label,
                if s.traj.options || s.traj.trace != Trace::All {
                    p.accent()
                } else {
                    p.muted()
                },
            ))
            .on_press(toggle_options),
        );
    }
    bar
}

fn search_field(s: &App, p: Paint) -> El {
    row()
        .key("traj-search-wrap")
        .center_y()
        .on_key_preview(field_key)
        .child(
            SearchBar::new(SEARCH, &s.traj.search, |s: &mut App| &mut s.traj.search)
                .placeholder("Search steps")
                .width(if trace_w(s) < 760.0 { 128.0 } else { 168.0 })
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

/// The verdict on an attempt that did not pass: one hairline callout, cinnabar on its leading
/// edge only, with the way to the evidence.
fn failure_line(p: Paint, trial: &Trial, now: i64) -> El {
    let (_, ink, _) = status_word(p, trial);
    // The status leads in the verdict's ink; the cause follows in the reading ink.
    let failing: Vec<&str> = trial
        .gates()
        .into_iter()
        .filter_map(|(name, g)| (!g.passed).then_some(name))
        .collect();
    let mut reason = match (trial.rec.status, failing.as_slice()) {
        (TrialStatus::Failed, []) => "Failed".to_owned(),
        (TrialStatus::Failed, [gate]) => format!("Failed \u{b7} gate {gate}"),
        (TrialStatus::Failed, gates) => format!("Failed \u{b7} gates {}", gates.join(", ")),
        _ => {
            let said = trial.signal(now);
            let mut chars = said.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => said,
            }
        }
    };
    let lead = reason.find([':', '\u{b7}']).unwrap_or(reason.len());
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
        reason.push_str(" \u{2014} ");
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
                .color(p.text())
                .nowrap(),
        )
    };
    let shown = reason.replace(['\n', '\r'], " ");
    let lead = lead.min(shown.len());
    let mut copy = ui::fig(p, 12.5);
    copy.line_height = 19.0;
    let radius = p.round(p.m.radii.md);
    row()
        .key("failure-line")
        .w_full()
        .min_h(36.0)
        .pl(14.0)
        .pr(6.0)
        .py(6.0)
        .gap(8.0)
        .center_y()
        .radius(radius)
        .fill(ink.alpha(0.06))
        .border(
            p.hair.max(0.5),
            rune_ui::color::mix_srgb(p.spec.border, ink, 0.45),
        )
        .child(
            el().pin(Some(0.0), Some(0.0), None, Some(0.0))
                .w(2.0)
                .fill(ink)
                .inert()
                .a11y_hidden(),
        )
        .child(
            rune::rich(
                shown,
                vec![rune::Span::new(0, lead).color(ink).weight(600.0)],
            )
            .font(copy)
            .color(p.text())
            .grow(1.0)
            .shrink()
            .min_w(0.0)
            .selectable(true)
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
                            open_step(s, i, tx);
                        },
                    )
                }),
        )
        .child(link("open-verifier", "Open Verifier [V]".into()).on_press(
            |s: &mut App, tx: &mut Tx| {
                s.traj.tab = Tab::Verifier;
                if let Some((_, t)) = current(s) {
                    tx.scroll_to_instant(scroll_key(t, Tab::Verifier), 0.0, 0.0);
                }
            },
        ))
}

fn timeline(s: &App, p: Paint, trial: &Trial) -> El {
    if trial.steps.is_empty() {
        let empty = match trial.rec.status {
            TrialStatus::Queued => quiet_line(p, "queued, no steps yet", false),
            TrialStatus::Cancelled => quiet_line(p, "cancelled, no steps recorded", false),
            TrialStatus::Preparing => quiet_line(p, "preparing the sandbox", true),
            TrialStatus::Grading => quiet_line(p, "verifier is running", true),
            TrialStatus::RunningAgent => quiet_line(p, "waiting for the first step", true),
            _ if !trial.steps_loaded => quiet_line(p, "loading trajectory", true),
            _ => quiet_line(p, "no steps recorded", false),
        };
        let task = prompt::fallback(s, p, trial);
        let failed = trial.rec.status.is_terminal() && !trial.passed();
        if !failed && task.is_none() {
            return empty;
        }
        let body = col()
            .pl(TRACE_PAD + GUTTER + SPINE - ui::PAD)
            .children(failed.then(|| failure_line(p, trial, s.data.now_unix).max_w(MEASURE)))
            .children(task.map(|t| t.max_w(MEASURE)))
            .child(empty.h(48.0));
        return page(p, trial, Tab::Timeline, body);
    }
    let selection = selected(s);
    let stack = col().key("steps").w_full().growth(GrowthSpec::default());
    let stack = if s.traj.trace == Trace::All {
        stack
            .virtual_rows(
                trial.steps.len(),
                STEP_EST,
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
            STEP_EST,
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
        StepKind::Error => p.danger(),
        StepKind::ToolCall | StepKind::User | StepKind::Assistant => p.text(),
        StepKind::Thinking | StepKind::ToolResult | StepKind::System => p.muted(),
    }
}

fn step_row(s: &App, p: Paint, i: usize, selection: usize) -> El {
    let Some((trial, step, first)) =
        current(s).and_then(|(_, t)| Some((t, t.steps.get(i)?, t.steps.first()?)))
    else {
        return el();
    };
    let on = i == selection;
    // One lit thing at a time: with the keyboard on the rail, the trace's cursor goes quiet.
    let lit = if on_rail(s) { p.text() } else { p.accent() };
    let kind = step.kind();
    let blank = data::step_blank(step) && !step.fields.contains_key("model_context");
    let awaited =
        blank && trial.rec.status == TrialStatus::RunningAgent && i + 1 == trial.steps.len();
    // The two halves of the brief meet with no air between them.
    let (above, below) = match content::part(s, trial, i) {
        Some(prompt::Part::Top) => (TURN, 0.0),
        Some(prompt::Part::Bottom) => (0.0, TURN),
        // The last turn leaves room under it, so the page does not end on its final line.
        _ if i + 1 == trial.steps.len() => (TURN, TURN + 44.0),
        _ => (TURN, TURN),
    };
    let mut number = ui::fig(p, 12.0);
    number.line_height = 19.0;
    if on {
        number.weight = 600.0;
    }
    let mut gutter = col().w(GUTTER).pt(above).pr(12.0).items_end().child(
        text(format!("{:02}", i + 1))
            .font(number)
            .color(if on { lit } else { p.muted() })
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
        gutter = gutter.child(
            text(at)
                .font(ui::fig(p, if s.traj.wall_time { 8.5 } else { 10.0 }))
                .color(p.faint())
                .nowrap(),
        );
    }
    if blank {
        gutter = gutter.child(ui::word(
            p,
            if trial.live() { "working" } else { "empty" },
            p.muted(),
        ));
    }
    let hit = s.traj.matches.binary_search(&i).is_ok();
    let terms = Terms::parse(if hit { s.traj.query() } else { "" });
    let mut body = if blank {
        waiting(p, awaited, trial.live())
    } else {
        step_body(s, p, trial, i, &terms)
    };
    if !terms.is_empty() {
        body = body.highlight_texts(|shown| marks(p, &terms, shown));
    }
    let first_row = i == 0 || s.traj.trace != Trace::All && visible_step(s, 0, true) == Some(i);
    // The spine: one hairline through every turn, lit where the selection is.
    let node_y = above + 7.0;
    let lane = el()
        .w(SPINE)
        .child(
            el().pin(
                Some(SPINE_X - if on { 0.5 } else { 0.0 }),
                Some(if first_row { node_y } else { 0.0 }),
                None,
                Some(0.0),
            )
            .w(if on { 2.0 } else { 1.0 })
            .fill(if on { lit } else { p.spec.border })
            .inert()
            .a11y_hidden(),
        )
        .child(
            el().absolute(SPINE_X - 2.0, node_y)
                .size(5.0, 5.0)
                .fill(if on {
                    lit
                } else if hit {
                    p.text()
                } else {
                    p.spec.border_strong
                })
                .inert()
                .a11y_hidden(),
        );
    let mut step_line = row()
        .w_full()
        .px(TRACE_PAD)
        .items_stretch()
        .child(if on { gutter.key("selection") } else { gutter })
        .child(lane)
        .child(
            body.pt(above)
                .pb(below)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .max_w(MEASURE),
        );
    let failed = first_row && trial.rec.status.is_terminal() && !trial.passed();
    let fallback = if i == 0 && kind != StepKind::System {
        prompt::fallback(s, p, trial)
    } else {
        None
    };
    if failed || fallback.is_some() {
        let mut before = col()
            .w_full()
            .pl(TRACE_PAD + GUTTER + SPINE)
            .pr(TRACE_PAD)
            .pt(18.0)
            .pb(if failed && fallback.is_none() {
                4.0
            } else {
                0.0
            })
            .gap(14.0);
        if failed {
            before = before.child(failure_line(p, trial, s.data.now_unix).max_w(MEASURE));
        }
        if let Some(task) = fallback {
            before = before.child(task.max_w(MEASURE));
        }
        step_line = col().w_full().child(before).child(step_line);
    }
    // A whisper of hover says the turn can be pressed; the selection is the spine's to show.
    let step_line = if on {
        step_line
    } else {
        step_line.hover(p.text().alpha(0.022))
    };
    step_line
        .press(p.text().alpha(0.04))
        .on_press(move |s: &mut App, tx: &mut Tx| press_step(s, i, tx))
        .key(row_key(i))
}

/// A step the harness has opened and the model has not filled in: never an empty row.
fn waiting(p: Paint, awaited: bool, live: bool) -> El {
    let (copy, ink) = match (awaited, live) {
        (true, _) => ("Thinking…", p.accent()),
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
        let what = call_summary(call);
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
            ("following", if stale { p.muted() } else { p.accent() })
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
                        .color(p.accent())
                        .nowrap(),
                ),
        );
    }
    bar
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

fn call_summary(call: &ToolCall) -> String {
    ["command", "cmd", "content", "path", "file_path", "filePath"]
        .iter()
        .find_map(|key| call.arguments.get(*key))
        .map(data::value_text)
        .unwrap_or_else(|| data::call_args(&call.arguments))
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
        .border_sides([0.0, 0.0, 0.0, 1.0], p.spec.border_strong)
}

// Evidence.

fn gate_word(p: Paint, g: &GateResult) -> El {
    if g.passed {
        ui::word(p, "pass", p.text())
    } else {
        text("fail")
            .font(ui::fig_strong(p, 11.5))
            .color(p.danger())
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
            let ink = if g.passed { p.muted() } else { p.danger() };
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
                    .color(p.danger())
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
        tokens = tokens.child(fact(p, label, &ui::thousands(n), p.text()));
    }

    let source = match rec.cost_source.as_str() {
        "" | "none" if rec.cost_usd > 0.0 => "not recorded".to_owned(),
        "" | "none" => "unpriced".to_owned(),
        other => format!("from {other}"),
    };
    let mut outcome = col()
        .w_full()
        .child(fact(p, "cost", &ui::usd(rec.cost_usd), p.text()))
        .child(fact(p, "cost source", &source, p.muted()));
    if let Some(code) = rec.exit_code {
        let ink = if code == 0 { p.text() } else { p.danger() };
        outcome = outcome.child(fact(p, "exit code", &code.to_string(), ink));
    }
    if let Some(e) = &rec.error {
        outcome = outcome.child(
            text(e.clone())
                .font(ui::sans(p, 12.0, 400.0))
                .color(p.danger())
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

/// One label and its figure, right-aligned.
fn fact(p: Paint, label: &str, value: &str, ink: Color) -> El {
    row()
        .w_full()
        .h(21.0)
        .gap(8.0)
        .center_y()
        .child(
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

fn phases(p: Paint, trial: &Trial) -> El {
    let rec = &trial.rec;
    let mut c = col().w_full();
    for (label, ms) in [
        ("setup", rec.setup_ms),
        ("agent", rec.agent_ms),
        ("verify", rec.verify_ms),
    ] {
        let value = if ms == 0 {
            "\u{2013}".to_owned()
        } else {
            ui::dur(ms)
        };
        c = c.child(fact(p, label, &value, p.text()));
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
        let ink = if g.passed { p.text() } else { p.danger() };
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
                        .color(if g.passed { p.muted() } else { p.danger() })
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
            full(p, "trial-error", error, p.danger()),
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
            "ERROR" | "FAIL" | "FAILED" | "error" => p.danger(),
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
    let blank = data::step_blank(step) && !step.fields.contains_key("model_context");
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
                p.danger()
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
                .child(ui::word(p, "Timeline →", p.text()))
                .on_press(move |s: &mut App, tx: &mut Tx| {
                    open_step(s, i, tx);
                }),
            ),
    )
}

fn log_line(step: &AtifStep) -> String {
    if data::step_blank(step) {
        return "waiting for model".to_owned();
    }
    if let Some(call) = step.tool_calls.first() {
        let what = call_summary(call);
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

    /// A step that calls `tool` with `args` and is answered with `out`.
    fn called(id: u64, tool: &str, args: serde_json::Value, out: &str) -> AtifStep {
        let mut step = AtifStep::new(id, StepKind::ToolCall, "");
        step.tool_calls = vec![ToolCall {
            tool_call_id: format!("c{id}"),
            function_name: tool.into(),
            arguments: args,
            ..Default::default()
        }];
        step.observation = Some(tb_core::Observation {
            results: vec![tb_core::ObservationResult {
                source_call_id: Some(format!("c{id}")),
                content: out.into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        step
    }

    #[test]
    fn each_tool_is_drawn_in_its_own_idiom_and_never_as_raw_arguments() {
        use serde_json::json;
        let mut rt = demo();
        let (r, t) = rt.state.traj.trial.unwrap();
        rt.update(|s, _| {
            let mut failed = called(
                1,
                "shell",
                json!({"command": "make test", "timeout": 120}),
                "boom",
            );
            failed.observation.as_mut().unwrap().results[0]
                .fields
                .insert("extra".into(), json!({"exit_code": 2, "duration_ms": 143}));
            s.data.runs[r].trials[t].steps = vec![
                failed,
                called(
                    2,
                    "read",
                    json!({"path": "/w/app.py"}),
                    "Read file /w/app.py, lines 4-5\n4: def f():\n5:     return 1",
                ),
                called(
                    3,
                    "edit",
                    json!({"path": "/w/app.py", "oldString": "a\nb", "newString": "a\nB\nc"}),
                    "Edited app.py (1 replacement)",
                ),
                called(
                    4,
                    "grep",
                    json!({"pattern": "needle", "path": "src"}),
                    "src/a.rs:3:let needle = 1;\nsrc/b.rs:9:needle()",
                ),
                called(
                    5,
                    "write",
                    json!({"path": "/w/new.py", "content": "x = 1\ny = 2\n"}),
                    "Wrote file",
                ),
                called(
                    6,
                    "todowrite",
                    json!({"todos": ["one"], "mode": "plan"}),
                    "saved",
                ),
            ];
        });
        rt.frame(0.0);
        let step = |i: usize, copy: &str| says(&rt, &format!("step-{i}"), copy);
        // A shell call is its command, its exit and its time; the output is terminal text.
        assert!(step(0, "$ make test") && step(0, "exit 2") && step(0, "143 ms"));
        assert!(step(0, "timeout 120") && says(&rt, "out-0", "boom"));
        // A read is numbered code under its path and range.
        assert!(step(1, "/w/app.py") && step(1, "lines 4\u{2013}5"));
        assert!(step(1, "def f():") && step(1, "4") && !step(1, "Read file") && !step(1, "4: "));
        // An edit is a diff with its counts, and its answer a receipt.
        assert!(step(2, "+2") && step(2, "\u{2212}1") && step(2, "B"));
        assert!(step(2, "Edited app.py (1 replacement)"));
        // A search is its pattern, a tally, and match rows.
        assert!(step(3, "needle  in src") && step(3, "2 matches"));
        assert!(step(3, "src/a.rs:3") && step(3, "let needle = 1;"));
        assert!(step(4, "/w/new.py") && step(4, "written") && step(4, "y = 2"));
        // A tool with no idiom still gets a card with its name and arguments.
        assert!(step(5, "todowrite") && step(5, "mode plan") && step(5, "saved"));
        for i in 0..6 {
            for raw in [
                "OBSERVATION",
                "Observation",
                "oldString",
                "newString",
                "{\"",
            ] {
                assert!(!step(i, raw), "step {i} shows {raw}");
            }
        }
    }

    #[test]
    fn stepping_opens_each_turn_at_its_top_and_the_spine_follows_the_selection() {
        let mut rt = demo();
        let (r, t) = rt.state.traj.trial.unwrap();
        rt.update(|s, _| {
            let tall = "line\n".repeat(30);
            s.data.runs[r].trials[t].steps = (1..=6)
                .map(|id| called(id, "shell", serde_json::json!({"command": "seq 30"}), &tall))
                .collect();
        });
        rt.frame(0.0);
        let top = |rt: &Runtime<App>, key: &str| drawn(rt, key).map(|e| e.rect[1]);
        let page = top(&rt, "step-0").unwrap();
        for i in 1..4 {
            press(&mut rt, Press::Down);
            rt.frame(1.0 / 60.0);
            assert_eq!(selected(&rt.state), i);
            let at = top(&rt, &row_key(i)).unwrap();
            assert!(
                (at - page).abs() < 1.0,
                "step {i} opens at {at}, not {page}"
            );
            assert!(drawn(&rt, &format!("{}/selection", row_key(i))).is_some());
        }
    }

    #[test]
    fn prompt_preserves_launch_text_mods_and_file_coverage() {
        let mut rt = demo();
        let src = "  keep `literal code`\n\n  and indentation\n";
        rt.update(|s, _| {
            s.traj.open(0, 0, false);
            let steps = &mut s.data.runs[0].trials[0].steps;
            steps[1].message = src.into();
            steps[0].fields.get_mut("model_context").unwrap()["workspace_files_total"] = 42.into();
        });
        assert!(press(&mut rt, Press::Char('P')));
        for (section, value) in [
            ("prompt-header", "Recorded at launch"),
            ("prompt-header", "claude-code 2.1.358"),
            ("prompt-task", "literal code"),
            ("prompt-task", "and indentation"),
            ("prompt-mods", "dotagents"),
            ("prompt-mods", "code-review"),
            ("prompt-mods", "context7"),
            ("prompt-mods", "debug"),
            ("prompt-mods", "reviewer"),
            ("prompt-mods", "# AGENTS.md\n\nRead"),
            ("prompt-files", "checkpoint.py"),
            ("prompt-files", "4 of 42 recorded"),
            ("prompt-argv", "--model"),
        ] {
            assert!(says(&rt, section, value), "{section}: {value}");
        }
        click(&mut rt, "copy-prompt");
        rt.update(|s, _| {
            s.data.runs[0].trials[0].steps[0]
                .fields
                .insert("inferred_from_task".into(), true.into());
        });
        rt.frame(0.0);
        assert!(says(&rt, "prompt-header", "From task definition"));
        assert!(says(&rt, "prompt-task", "literal code"));
        assert_eq!(message_text(&rt.state.data.runs[0].trials[0].steps[1]), src);
    }

    #[test]
    fn historical_task_precedes_markdown_reasoning_and_real_durations_only() {
        let mut rt = demo();
        let (r, t) = rt.state.traj.trial.unwrap();
        rt.update(|s, _| {
            let trial = &mut s.data.runs[r].trials[t];
            let mut thought = AtifStep::new(
                1,
                StepKind::Thinking,
                "## Plan\n\n- Read `store.py`\n- Check markers\n\n```sh\ncat store.py\n```",
            );
            thought.extra.as_mut().unwrap().duration_ms = Some(9100);
            trial.steps = vec![
                thought,
                AtifStep::new(2, StepKind::Assistant, "**Complete**\n\nLast paragraph."),
            ];
            s.data
                .tasks
                .iter_mut()
                .find(|task| task.id == trial.rec.task_id)
                .unwrap()
                .instruction = "Historical instruction".into();
        });
        rt.frame(0.0);
        let y = |label: &str| {
            rt.elements()
                .into_iter()
                .find(|e| !e.exiting && e.text.as_deref() == Some(label))
                .unwrap_or_else(|| panic!("missing {label}"))
                .rect[1]
        };
        assert!(y("Historical instruction") < y("Thought · 9.1s"));
        assert!(y("Plan") < y("Check markers"));
        assert!(says(&rt, "reasoning", "cat store.py"));
        assert!(says(&rt, "step-1", "Last paragraph."));
        assert!(!says(&rt, "step-0", "SYSTEM CONTEXT"));
        rt.update(|s, _| {
            s.data.runs[r].trials[t].steps[0]
                .extra
                .as_mut()
                .unwrap()
                .duration_ms = None
        });
        rt.frame(0.0);
        assert!(!says(&rt, "reasoning", "Thought ·"));
    }

    #[test]
    fn filters_log_navigation_and_verifier_are_reachable_by_key() {
        let mut rt = demo();
        for c in ['F', 'F', 'F', 'F', 'v', 'v', 'v', 'v', 'u'] {
            assert!(press(&mut rt, Press::Char(c)));
        }
        assert!(rt.state.traj.rollout_search.open);
        press(&mut rt, Press::Esc);
        assert!(press(&mut rt, Press::Char('V')));
        assert_eq!(rt.state.traj.tab, Tab::Verifier);
        press(&mut rt, Press::Tab);
        press(&mut rt, Press::Tab);
        for c in ['}', '}', '{', 'v'] {
            assert!(press(&mut rt, Press::Char(c)));
        }
        assert_eq!(rt.state.traj.tab, Tab::Timeline);
        assert_eq!(selected(&rt.state), 0);
    }

    #[test]
    fn historical_trials_fall_back_by_id_never_to_a_later_user_turn() {
        let mut rt = demo();
        let (r, t) = rt.state.traj.trial.unwrap();
        rt.update(|s, _| {
            let trial = &mut s.data.runs[r].trials[t];
            trial.steps = vec![
                AtifStep::new(1, StepKind::System, "legacy system"),
                AtifStep::new(2, StepKind::Assistant, "hello"),
                AtifStep::new(3, StepKind::User, "later user"),
            ];
            s.data
                .tasks
                .iter_mut()
                .find(|task| task.id == trial.rec.task_id)
                .unwrap()
                .instruction = "offline definition\n".into();
        });
        press(&mut rt, Press::Tab);
        assert!(says(&rt, "prompt-system", "legacy system"));
        assert!(says(&rt, "prompt-header", "From task definition"));
        assert!(says(&rt, "prompt-task", "offline definition"));
        rt.update(|s, _| s.data.tasks.clear());
        rt.frame(0.0);
        assert!(says(&rt, "prompt-header", "Prompt unavailable"));
    }

    #[test]
    fn preamble_and_commands_open_by_default_and_large_results_expand_without_limit() {
        let mut rt = demo();
        let (r, t) = rt.state.traj.trial.unwrap();
        let long = format!("{}last result", "line\n".repeat(MAX_LINES + 1));
        rt.update(|s, _| {
            let steps = &mut s.data.runs[r].trials[t].steps;
            steps[2].tool_calls[0].arguments = serde_json::json!({"command":"probe", "depth":18});
            steps[2].observation.as_mut().unwrap().results[0].content = long.clone().into();
        });
        rt.frame(0.0);
        // The launch context is one quiet line; the argv stays on the Prompt tab.
        assert!(says(&rt, "step-0", "TASK BRIEF"));
        assert!(says(&rt, "launch", "docker"));
        assert!(!says(&rt, "step-0", "argv"));
        press(&mut rt, Press::Down);
        let msg = message_text(&rt.state.data.runs[r].trials[t].steps[1]);
        assert!(says(&rt, "step-1", msg.split_whitespace().last().unwrap()));
        press(&mut rt, Press::Down);
        assert!(says(&rt, "step-2", "Show all 4002 lines"));
        assert!(!says(&rt, "out-0", "last result"));
        press(&mut rt, Press::Enter);
        assert!(says(&rt, "args-0", "depth"));
        assert!(says(&rt, "out-0", &long));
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
            assert!(says(&rt, "failure-line", "Cancelled"));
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
        click(&mut rt, "trace-options");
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
            s.traj.preview_lines = 40;
            s.traj.wrap = true;
            s.traj.wall_time = false;
            let mut first = AtifStep::new(
                1,
                StepKind::ToolResult,
                format!("{}last line", "one\n".repeat(40)),
            );
            first.timestamp = Some("2026-12-08T11:42:17+02:00".into());
            s.data.runs[r].trials[t].steps = vec![
                first,
                AtifStep::new(2, StepKind::ToolResult, "one\ntwo\nthree\nfour"),
            ];
        });
        rt.frame(0.0);
        assert!(says(&rt, "step-0", "Show all 41 lines"));
        // The way to the rest stands where the preview ends.
        rt.update(|_, tx| tx.scroll_key_to("show-all-0-0", 40.0));
        rt.frame(1.0 / 60.0);
        click(&mut rt, "show-all-0-0");
        assert!(says(&rt, "step-0", "last line"));
        rt.update(|s, _| s.traj.open(r, t, false));
        assert!(press(&mut rt, Press::Char('z')));
        assert!(says(&rt, "step-0", "last line"));
        assert_eq!(rt.state.settings.defaults.preview_lines, 80);
        assert!(drawn(&rt, "trace-preview").is_none());
        press(&mut rt, Press::Char('o'));
        assert!(drawn(&rt, "trace-preview").is_some());
        press(&mut rt, Press::Char('y'));
        assert!(says(&rt, "step-0", "11:42:17"));
        press(&mut rt, Press::Char('w'));
        assert!(drawn(&rt, "output-x").is_some());
        assert!(press(&mut rt, Press::Char('e')));
        assert!(!says(&rt, "step-1", "four"));
        press(&mut rt, Press::Enter);
        assert!(says(&rt, "step-0", "last line"));
        click(&mut rt, "trace-expand");
        press(&mut rt, Press::Down);
        assert!(says(&rt, "step-1", "four"));
        press(&mut rt, Press::Char('='));
        let state = &rt.state.traj;
        assert_eq!(state.trial, Some((r, t + 1)));
        assert_eq!(state.preview_lines, 80);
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
            assert!(!says(&rt, &key, status));
            assert!(drawn(&rt, &format!("rollout-{i}")).is_some());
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
        assert!(says(&rt, &row, "working") && says(&rt, &row, "Thinking…"));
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
        assert!(!says(&rt, &group_key(0), "passed"));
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
        // A diff row is its sign and its line, side by side.
        assert!(says(&rt, "workspace-diff", "after"));
        assert!(says(&rt, "workspace-diff", "before"));
        assert!(says(&rt, "workspace-diff", "+"));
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
        assert_eq!(rt.state.traj.tab, Tab::Prompt);
        assert!(!press(&mut rt, Press::Char(',')));
        assert!(press(&mut rt, Press::Char('-')));
        assert_eq!(rt.state.traj.trial, Some((r, t)));
    }
}
