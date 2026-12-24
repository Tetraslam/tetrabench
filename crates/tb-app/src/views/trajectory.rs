//! Trajectory Inspector: one attempt read top to bottom, as the agent lived it. The trace holds
//! the page; the verifier's gates, timings and cost stand beside it as evidence.

pub mod find;

use rune::{
    Color, El, GrowthSpec, Key, KeyEvent, ScrollSpec, Shape, Span, TextEdit, TextHighlight, Tx,
    canvas, col, el, rich, row, text,
};
use rune_ui::{
    EmptyState, Paint, SearchBar, SearchBarState, TabBar, TabItem, cycle_tab, icons, interact,
    ornament, surface,
};
use tb_core::{AtifStep, GateResult, StepKind, ToolCall, TrialStatus};

use super::Hint;
use crate::app::{App, Press};
use crate::data::{self, Run, Trial};
use crate::theme::verdict;
use crate::ui;
use find::{Find, Terms};

const SEARCH: &str = "traj-search";
const SEARCH_INPUT: &str = "traj-search-input";
const RAIL_W: f32 = 300.0;
/// Below this pane width the evidence rail gives its room to the trace.
const RAIL_MIN_PANE: f32 = 1000.0;
const NUM_W: f32 = 38.0;
/// The number gutter once a trial runs past the hour.
const NUM_W_HOURS: f32 = 52.0;
const KIND_W: f32 = 54.0;
const TRAIL_W: f32 = 72.0;
/// Output lines shown by a step at rest, and by the selected step before `Enter` opens it.
const REST_LINES: usize = 3;
const OPEN_LINES: usize = 16;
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

#[derive(Default)]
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
    pub search: SearchBarState,
    /// Steps that contain the query, in order.
    matches: Vec<usize>,
    /// What the query finds outside the open trace.
    pub find: Find,
    /// Whether the open timeline has been laid out and brought its selection into view.
    shown: bool,
}

impl State {
    pub fn open(&mut self, run: usize, trial: usize, live: bool) {
        *self = Self {
            trial: Some((run, trial)),
            step: if live { usize::MAX } else { 0 },
            follow: live,
            ..Self::default()
        };
    }

    fn query(&self) -> &str {
        self.search.query()
    }
}

/// No room for the evidence rail beside the trace.
fn narrow(s: &App) -> bool {
    s.pane_w() < RAIL_MIN_PANE
}

fn current(s: &App) -> Option<(&Run, &Trial)> {
    let (r, t) = s.traj.trial?;
    let run = s.data.runs.get(r)?;
    Some((run, run.trials.get(t)?))
}

fn step_count(s: &App) -> usize {
    current(s).map_or(0, |(_, t)| t.steps.len())
}

fn selected(s: &App) -> usize {
    s.traj.step.min(step_count(s).saturating_sub(1))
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
    let tab = s.traj.tab;
    let search = std::mem::take(&mut s.traj.search);
    let found = std::mem::take(&mut s.traj.find);
    s.open_trial(run, trial, tx);
    s.traj.tab = tab;
    s.traj.search = search;
    s.traj.find = found;
    if !s.traj.query().is_empty() {
        find::sync(s);
        to_match(s);
    }
}

pub fn on_stream(s: &mut App, tx: &mut Tx) {
    let Some((_, trial)) = current(s) else {
        return;
    };
    let key = scroll_key(trial, Tab::Timeline);
    let terms = Terms::parse(s.traj.query());
    let last = trial.steps.len().checked_sub(1);
    if let Some(i) = last
        && s.traj.matches.last() != Some(&i)
        && terms.in_step(&trial.steps[i])
    {
        s.traj.matches.push(i);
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
        s.traj.open(r, t, true);
        s.traj.step = selected(s);
    }
}

pub fn on_key(s: &mut App, press: Press, tx: &mut Tx) -> bool {
    if press == Press::Esc {
        let open = s.traj.search.is_active();
        if open {
            clear_search(s, tx);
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
    let Some((_, trial)) = current(s) else {
        return false;
    };
    let live = trial.live();
    let page = scroll_key(trial, s.traj.tab);
    let on_trace = s.traj.tab == Tab::Timeline;
    let at = selected(s);
    match press {
        Press::Down if on_trace => select(s, at + 1, tx),
        Press::Up if on_trace => select(s, at.saturating_sub(1), tx),
        Press::Home if on_trace => select(s, 0, tx),
        Press::End if on_trace && live => follow(s, true, tx),
        Press::End if on_trace => select(s, usize::MAX, tx),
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
        Press::Char(',') => switch_attempt(s, -1, tx),
        Press::Char('.') => switch_attempt(s, 1, tx),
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
            (&["j", "k"], "result"),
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
        out.push((&["j", "k"], "step"));
        out.push((
            &["↵"],
            if s.traj.expanded {
                "fold output"
            } else {
                "full output"
            },
        ));
    } else {
        out.push((&["j", "k"], "page"));
    }
    if !narrow(s) || s.traj.query().is_empty() {
        out.push((&["Tab"], "tab"));
    }
    if s.traj.query().is_empty() {
        out.push((&["/"], "search"));
    } else {
        if !s.traj.matches.is_empty() {
            out.push((&["m"], "next match"));
            if !narrow(s) {
                out.push((&["⇧", "m"], "previous"));
            }
        }
        if results {
            out.push((&["o"], "elsewhere"));
        }
        out.push((&["a"], find::scope_hint(s)));
        out.push((&["Esc"], "clear"));
    }
    if trial.live() {
        out.push((&["f"], if s.traj.follow { "pause" } else { "follow" }));
    }
    // The search keys take its room.
    if s.traj.query().is_empty() {
        out.push((&[",", "."], "attempt"));
    }
    out
}

// Drawing.

pub fn view(s: &App, p: Paint) -> El {
    let pane = col()
        .key("traj-pane")
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .on_layout_tx(|s: &mut App, _, tx| {
            let first = !std::mem::replace(&mut s.traj.shown, true);
            // A trial opened on a step further down starts with that step in view.
            if first
                && s.traj.step > 0
                && !s.traj.follow
                && let Some((_, t)) = current(s)
            {
                tx.instant();
                tx.scroll_into_view_in(scroll_key(t, Tab::Timeline), row_key(selected(s)));
            }
        });
    let Some((run, trial)) = current(s) else {
        let bar = row()
            .key("traj-toolbar")
            .w_full()
            .h(ui::BAR_H)
            .px(ui::PAD)
            .center_y()
            .child(el().grow(1.0))
            .child(search_field(s, p));
        let empty = EmptyState::new("no-trial", &icons::TERMINAL, "No attempt open")
            .description("Press 1 for the matrix, then Enter on a cell to read its attempt.")
            .hint(&["1"])
            .build(p);
        return pane
            .child(bar)
            .child(ui::hrule(p))
            .children(find::strip(s, p))
            .child(col().w_full().grow(1.0).min_h(0.0).center().child(empty));
    };
    let body = match s.traj.tab {
        Tab::Timeline => timeline(s, p, trial),
        Tab::Verifier => lit(s, p, verifier(p, trial)),
        Tab::Diff => lit(s, p, diff_tab(p, trial)),
        Tab::Logs => logs(p, trial),
    };
    let mut split = row()
        .key("traj-split")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .items_stretch()
        .child(
            col()
                .key("traj-body")
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .min_h(0.0)
                .children(find::strip(s, p))
                .child(body),
        );
    if !narrow(s) {
        split = split.child(ui::vrule(p)).child(rail(p, trial));
    }
    pane.child(head(s, p, run, trial))
        .child(ui::hrule(p))
        .child(toolbar(s, p, trial))
        .child(ui::hrule(p))
        .child(split)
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
        TrialStatus::TimedOut => ("timed out", v.fail, false),
        TrialStatus::Errored => ("error", v.fail, false),
        TrialStatus::Cancelled => ("cancelled", p.muted(), false),
        TrialStatus::Preparing => ("preparing", v.live, true),
        TrialStatus::RunningAgent => ("running", v.live, true),
        TrialStatus::Grading => ("grading", v.live, true),
        _ => ("queued", p.faint(), false),
    }
}

fn head(s: &App, p: Paint, run: &Run, trial: &Trial) -> El {
    let rec = &trial.rec;
    let siblings: Vec<(usize, &Trial)> = run.trials_for(&rec.task_id).collect();
    let context = format!(
        "{} · {} · {} · a{}/{} · {}",
        run.id,
        rec.model,
        rec.harness,
        rec.attempt,
        siblings.len(),
        rec.engine_kind
    );
    let (word, ink, live) = status_word(p, trial);
    let mut state = row().key("verdict").gap(7.0).center_y();
    if live {
        state = state.child(ui::live_dot(ink, 6.0));
    }
    state = state.child(text(word).font(ui::fig_strong(p, 12.5)).color(ink).nowrap());
    let mut trailing = vec![state];
    let figure = |v: String| text(v).font(ui::fig(p, 12.0)).color(p.text()).nowrap();
    if let Some(r) = rec.reward.as_ref().filter(|_| !narrow(s)) {
        trailing.push(
            row()
                .gap(5.0)
                .items_baseline()
                .child(ui::word(p, "reward", p.faint()))
                .child(figure(ui::rate(r.reward))),
        );
    }
    trailing.push(figure(ui::usd(rec.cost_usd)));
    trailing.push(figure(ui::dur(trial.wall_ms())));
    if siblings.len() > 1 {
        trailing.push(attempts(s, p, &siblings));
    }
    ui::header(p, "traj-head", &rec.task_id, &context, trailing)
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
    if trial.live() {
        let v = verdict(p);
        let on = s.traj.follow;
        let (word, ink) = if on {
            ("following", v.live)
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
                    ui::live_dot(ink, 6.0)
                } else {
                    ui::dot(p.faint(), 6.0)
                })
                .child(ui::word(p, word, ink)),
        );
    }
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

fn timeline(s: &App, p: Paint, trial: &Trial) -> El {
    if trial.steps.is_empty() {
        return match trial.rec.status {
            TrialStatus::Queued => quiet_line(p, "queued, no steps yet", false),
            _ if trial.live() => quiet_line(p, "sandbox is up, waiting for the first step", true),
            _ if !trial.steps_loaded => quiet_line(p, "loading trajectory", true),
            _ => quiet_line(p, "no steps recorded", false),
        };
    }
    let following = s.traj.follow && trial.live();
    let sel = row_key(selected(s));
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
        .child(
            col()
                .key("steps")
                .w_full()
                .growth(GrowthSpec::default())
                .virtual_rows(
                    trial.steps.len(),
                    48.0,
                    |_: &App, i| row_key(i).into(),
                    move |s: &App, i| step_row(s, p, i),
                )
                .virtual_rows_append_only()
                .virtual_rows_version(&trial.rec.trial_id)
                .reveal_selected(true)
                .virtual_selected_row(Some(&sel)),
        );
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

fn step_row(s: &App, p: Paint, i: usize) -> El {
    let Some((step, first)) =
        current(s).and_then(|(_, t)| Some((t.steps.get(i)?, t.steps.first()?)))
    else {
        return el();
    };
    let on = i == selected(s);
    let base = row()
        .key(row_key(i))
        .w_full()
        .px(ui::PAD)
        .py(if on { 12.0 } else { 9.0 })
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
    line = line.border_sides([0.0, 0.0, p.hair.max(0.5), 0.0], p.spec.border.alpha(0.6));

    let hit = s.traj.matches.binary_search(&i).is_ok();
    // The selected step has its bar, and the counter says which match it is.
    if hit && !on {
        line = line.child(
            el().key("match")
                .absolute(9.0, 11.0)
                .size(3.0, 13.0)
                .fill(p.accent())
                .inert()
                .a11y_hidden(),
        );
    }

    let kind = step.kind();
    let quiet = second_ink(p, on);
    let long = current(s)
        .and_then(|(_, t)| elapsed(first, t.steps.last()?))
        .is_some_and(|e| e.len() > 6);
    let num_w = if long { NUM_W_HOURS } else { NUM_W };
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
    if let Some(at) = elapsed(first, step) {
        gutter = gutter.child(text(at).font(ui::fig(p, 10.5)).color(quiet).nowrap());
    }

    // One word of several is not a match, so only a step that has them all lights up.
    let terms = Terms::parse(if hit { s.traj.query() } else { "" });
    let mut body = step_body(p, step, on, on && s.traj.expanded, &terms)
        .grow(1.0)
        .shrink()
        .min_w(0.0);
    if !terms.is_empty() {
        body = body.highlight_texts(|shown| marks(p, &terms, shown));
    }

    line.child(gutter)
        .child(
            row().w(KIND_W + 16.0).pl(16.0).child(
                text(data::kind_label(kind))
                    .font(ui::fig(p, 12.0))
                    .color(if kind == StepKind::System {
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
        c = c.child(quiet(ui::usd(usd)));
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
    let src = match max_lines {
        Some(_) => src.split_whitespace().collect::<Vec<_>>().join(" "),
        None => src.trim().to_owned(),
    };
    let mut shown = String::with_capacity(src.len());
    let mut spans = Vec::new();
    if src.contains("```") || src.matches('`').count() % 2 == 1 {
        shown.push_str(&src);
    } else {
        for (i, piece) in src.split('`').enumerate() {
            let at = shown.len();
            shown.push_str(piece);
            if i % 2 == 1 && !piece.is_empty() {
                spans.push(Span::new(at, shown.len()).mono().size(12.0));
            }
        }
    }
    let mut font = ui::sans(p, 13.0, 400.0);
    font.line_height = 19.0;
    let t = rich(shown, spans)
        .font(font)
        .color(ink)
        .wrap()
        .w_full()
        .max_w(760.0)
        .selectable(true);
    match max_lines {
        Some(n) => t.max_lines(n),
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
            "patch" | "diff" => args.patch = Some(val),
            "command" | "content" => blocks.push(val),
            "path" | "file_path" => rest.push(val),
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
    let at = src.lines().position(|l| terms.any_in(l))?;
    if at < max {
        return None;
    }
    let skip = at - 1;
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
    ui::well(
        p,
        col().key(key.to_owned()).w_full().px(12.0).py(9.0).child(
            text(shown)
                .font(ui::fig(p, 12.0))
                .color(ink)
                .wrap()
                .w_full()
                .selectable(true),
        ),
    )
}

fn output(p: Paint, key: &str, src: &str, on: bool, expanded: bool, terms: &Terms) -> El {
    // One line needs no well.
    if src.trim_end().lines().count() == 1 {
        let line = text(src.trim().to_owned())
            .key(key.to_owned())
            .font(ui::fig(p, 12.0))
            .color(second_ink(p, on))
            .selectable(true);
        return if on {
            line.wrap().w_full()
        } else {
            line.truncate()
        };
    }
    if expanded {
        return full(p, key, src, p.muted());
    }
    let max = if on { OPEN_LINES } else { REST_LINES };
    match excerpt(src, terms, max) {
        Some(cut) => ui::code(p, key, &cut, Some(max + 1), p.muted()),
        None => ui::code(p, key, src, Some(max), p.muted()),
    }
}

fn step_body(p: Paint, step: &AtifStep, on: bool, expanded: bool, terms: &Terms) -> El {
    let mut c = col().gap(if on { 9.0 } else { 6.0 });
    let kind = step.kind();
    if let Some(r) = step
        .reasoning_content
        .as_deref()
        .filter(|r| !r.trim().is_empty())
    {
        c = c.child(prose(p, r, second_ink(p, on), (!on).then_some(2)));
    }
    let message = message_text(step);
    if !message.trim().is_empty() {
        let ink = match kind {
            StepKind::Error => verdict(p).fail,
            StepKind::System => second_ink(p, on),
            _ => p.text(),
        };
        let lines = if kind == StepKind::System { 1 } else { 3 };
        c = c.child(prose(p, &message, ink, (!on).then_some(lines)));
    }
    let results = step.observation.as_ref().map_or(&[][..], |o| &o.results);
    let mut drawn = vec![false; results.len()];
    for (n, call) in step.tool_calls.iter().enumerate() {
        c = c.child(call_block(p, n, call, on));
        for (r, res) in results.iter().enumerate() {
            if !drawn[r] && res.source_call_id.as_deref() == Some(&call.tool_call_id) {
                drawn[r] = true;
                let out = data::value_text(&res.content);
                if !out.trim().is_empty() {
                    c = c.child(output(p, &format!("out-{r}"), &out, on, expanded, terms));
                }
            }
        }
    }
    for (r, res) in results.iter().enumerate().filter(|(r, _)| !drawn[*r]) {
        let out = data::value_text(&res.content);
        if !out.trim().is_empty() {
            c = c.child(output(p, &format!("out-{r}"), &out, on, expanded, terms));
        }
    }
    c
}

fn call_block(p: Paint, n: usize, call: &ToolCall, on: bool) -> El {
    let v = verdict(p);
    let args = args_of(call);
    let mut head = row()
        .key(format!("call-{n}"))
        .w_full()
        .gap(10.0)
        .items_baseline()
        .child(
            text(call.function_name.clone())
                .font(ui::fig_strong(p, 12.0))
                .color(p.text())
                .nowrap(),
        );
    // At rest a call is one line: the command itself, or what it was pointed at.
    let mut line = args.rest.clone();
    if !on && let Some(b) = &args.block {
        let mut lines = b.lines();
        line = lines.next().unwrap_or_default().to_owned();
        let more = lines.count();
        if more > 0 {
            line.push_str(&format!("  {}", ui::more_lines(more)));
        }
    }
    if !line.is_empty() {
        head = head.child(
            text(line)
                .font(ui::fig(p, 12.0))
                .color(if on { second_ink(p, on) } else { p.text() })
                .truncate()
                .shrink()
                .min_w(0.0)
                .selectable(true),
        );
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
        c = c.child(ui::diff(p, &format!("patch-{n}"), patch, Some(MAX_LINES)));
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
        TrialStatus::TimedOut => "agent timed out, verifier did not run",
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
        text(format!("{passed}/{}", gates.len()))
            .font(ui::fig(p, 11.5))
            .color(p.muted())
            .nowrap()
    })
}

fn rail(p: Paint, trial: &Trial) -> El {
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
                        .truncate()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                )
                .child(gate_word(p, g)),
        );
        let reading = ui::gate_reading(g);
        if !reading.is_empty() {
            let ink = if g.passed { p.muted() } else { v.fail };
            item = item.child(ui::word(p, &reading, ink));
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
                        text(ui::dur(trial.wall_ms()))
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
    let measured = gates.iter().any(|(_, g)| !ui::gate_reading(g).is_empty());
    for (i, (name, g)) in gates.iter().enumerate() {
        if i > 0 {
            table = table.child(ui::hrule(p));
        }
        let ink = if g.passed { p.text() } else { v.fail };
        table = table.child(
            row()
                .key(format!("vgate-{name}"))
                .w_full()
                .min_h(ui::ROW_H + 2.0)
                .gap(14.0)
                .center_y()
                .child(row().w(34.0).child(gate_word(p, g)))
                .child(
                    text((*name).to_owned())
                        .font(ui::fig(p, 12.0))
                        .color(p.text())
                        .truncate()
                        .w(210.0),
                )
                .children(measured.then(|| {
                    text(ui::gate_reading(g))
                        .font(ui::fig(p, 12.0))
                        .color(ink)
                        .truncate()
                        .w(190.0)
                }))
                .child(
                    text(g.message.clone().unwrap_or_default())
                        .font(ui::sans(p, 12.5, 400.0))
                        .color(if g.passed { p.muted() } else { v.fail })
                        .wrap()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                ),
        );
    }
    let mut body = col().child(ui::section(
        p,
        "v-gates",
        "Gates",
        gate_tally(p, &gates),
        table,
    ));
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

fn diff_tab(p: Paint, trial: &Trial) -> El {
    if trial.diff.trim().is_empty() {
        return quiet_line(p, "no workspace changes", false);
    }
    page(
        p,
        trial,
        Tab::Diff,
        col().child(ui::diff(p, "workspace-diff", &trial.diff, Some(MAX_LINES))),
    )
}

/// The verifier's output, then the agent's log rebuilt from its steps, one line each.
fn logs(p: Paint, trial: &Trial) -> El {
    let verifier = trial.verifier_log.lines().count();
    // Two headings; a missing verifier log still gets a line saying so.
    let n = 2 + verifier.max(1) + trial.steps.len().max(1);
    let viewport = col()
        .key(scroll_key(trial, Tab::Logs))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .child(
            col()
                .key("log-lines")
                .w_full()
                .growth(GrowthSpec::default())
                .virtual_rows(
                    n,
                    LOG_ROW,
                    |_: &App, i| format!("log-{i}").into(),
                    move |s: &App, i| log_row(s, p, i),
                ),
        );
    scrolled(p, viewport)
}

fn log_row(s: &App, p: Paint, i: usize) -> El {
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
    let quiet = |copy: &str| line().child(text(copy.to_owned()).font(f).color(p.muted()).nowrap());
    let body = trial.verifier_log.lines().count().max(1);
    if i == 0 {
        return head("Verifier log");
    }
    if i <= body {
        let Some(l) = trial.verifier_log.lines().nth(i - 1) else {
            return quiet("no output");
        };
        let ink = if l.starts_with("FAIL") {
            v.fail
        } else {
            p.muted()
        };
        return line().child(
            text(l.to_owned())
                .font(f)
                .color(ink)
                .truncate()
                .selectable(true),
        );
    }
    if i == body + 1 {
        return head("Agent log");
    }
    let Some(step) = trial.steps.get(i - body - 2) else {
        return quiet("no steps");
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
    line()
        .child(text(clock).font(f).color(p.muted()).nowrap().w(62.0))
        .child(
            text(data::kind_label(kind))
                .font(f)
                .color(kind_ink(p, kind))
                .nowrap()
                .w(46.0),
        )
        .child(
            text(log_line(step))
                .font(f)
                .color(if kind == StepKind::Error {
                    v.fail
                } else {
                    p.muted()
                })
                .truncate()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .selectable(true),
        )
}

fn log_line(step: &AtifStep) -> String {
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
        press(&mut rt, Press::Char('.'));
        assert_eq!(rt.state.traj.trial, Some((r, t + 1)));
        assert_eq!(rt.state.traj.tab, Tab::Verifier);
        press(&mut rt, Press::Char(','));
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
