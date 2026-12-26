//! Tasks & Mine Studio: the catalogue with proof that each task measures what it says, and the
//! sessions in `opencode.db` worth turning into the next one.

use std::collections::HashMap;
use std::rc::Rc;

use rune::tok::Family;
use rune::{Align, Color, El, GrowthSpec, ScrollSpec, Tx, col, el, row, text};
use rune_ui::{
    Button, ButtonSize, EmptyState, Paint, SearchBar, SearchBarState, TabBar, TabItem, Toast,
    icons, interact, ornament, tabs,
};

use super::Hint;
use crate::app::{App, Conn, Press, View};
use crate::client::Req;
use crate::data::{Cell, MineLoad, MineSession, Run, TaskInfo};
use crate::picker::shell;
use crate::ui::{self, PAD, ROW_H};

mod options;
mod preview;
pub(super) use options::picker_keys;

/// Panes narrower than this put the detail under the list instead of beside it.
const SPLIT_W: f32 = 860.0;
const SUITE_H: f32 = 42.0;
const TASK_H: f32 = 38.0;
const SESSION_H: f32 = 56.0;
const HEAD_H: f32 = 44.0;
const COL_CHECK: f32 = 58.0;
const COL_NOOP: f32 = 48.0;
const COL_MUTANTS: f32 = 68.0;
const COL_LATEST: f32 = 74.0;
const COL_PASS: f32 = 48.0;
const COL_SCORE: f32 = 60.0;
const COL_DOMAIN: f32 = 94.0;

const TASK_ROWS: &str = "task-rows";
const SESSION_ROWS: &str = "session-rows";
const SEARCH: &str = "task-search";
const SEARCH_INPUT: &str = "task-search-input";
const MINE_SEARCH: &str = "mine-search";
const MINE_SEARCH_INPUT: &str = "mine-search-input";

#[derive(Default)]
pub struct State {
    options: options::Options,
    pub(crate) scan_id: u64,
    pub(crate) scanning: bool,
    pub(crate) drafted: std::collections::HashMap<String, String>,
    /// The OpenCode DB Miner tab; otherwise Suites & Tasks.
    pub miner: bool,
    /// Selected by id, so a refresh or a filter never moves the selection to a neighbour.
    task: Option<String>,
    session: Option<String>,
    expanded_prompt: Option<String>,
    expanded_files: Option<String>,
    search: SearchBarState,
    mine_search: SearchBarState,
    /// Heights as last laid out: the detail pane, and what stands in it over the results.
    detail_h: f32,
    above_h: f32,
    /// An absent entry has not been inspected yet.
    pub(crate) details: HashMap<String, MineLoad>,
}

impl State {
    pub fn tick(&mut self, tx: &mut Tx) -> bool {
        self.miner && self.options.open && self.options.tick(tx)
    }

    pub fn show_miner(&mut self) {
        self.miner = true;
    }
}

/// One line of the task list.
#[derive(Clone, Debug, PartialEq)]
enum Item {
    Suite(String),
    Task(String),
}

impl Item {
    fn key(&self) -> String {
        match self {
            Self::Suite(name) => format!("suite-{name}"),
            Self::Task(id) => format!("task-{id}"),
        }
    }
}

fn matches(t: &TaskInfo, query: &str) -> bool {
    let q = query.to_lowercase();
    q.split_whitespace().all(|w| {
        t.id.to_lowercase().contains(w)
            || t.suite.to_lowercase().contains(w)
            || t.tags.iter().any(|tag| tag.to_lowercase().contains(w))
    })
}

fn matches_session(m: &MineSession, query: &str) -> bool {
    let sum = &m.summary;
    let q = query.to_lowercase();
    q.split_whitespace().all(|w| {
        sum.title.to_lowercase().contains(w)
            || sum.directory.to_string_lossy().to_lowercase().contains(w)
            || m.domain.to_lowercase().contains(w)
            || sum.tags.iter().any(|tag| tag.to_lowercase().contains(w))
    })
}

/// The tasks the filter lets through, under their suites.
fn items(s: &App) -> Vec<Item> {
    let q = s.tasks.search.query();
    let mut out = Vec::new();
    for suite in s.data.suites() {
        let mut tasks = s
            .data
            .tasks
            .iter()
            .filter(|t| t.suite == suite && s.tasks.options.includes(t) && matches(t, q))
            .peekable();
        if tasks.peek().is_some() {
            out.push(Item::Suite(suite.to_owned()));
            out.extend(tasks.map(|t| Item::Task(t.id.clone())));
        }
    }
    out
}

fn visible_ids(s: &App) -> Vec<String> {
    items(s)
        .into_iter()
        .filter_map(|i| match i {
            Item::Task(id) => Some(id),
            Item::Suite(_) => None,
        })
        .collect()
}

/// The selected task, or the first one showing when the selection is filtered out.
fn selected_task(s: &App) -> Option<&TaskInfo> {
    let q = s.tasks.search.query();
    s.tasks
        .task
        .as_deref()
        .and_then(|id| s.data.task(id))
        .filter(|t| s.tasks.options.includes(t) && matches(t, q))
        .or_else(|| visible_ids(s).first().and_then(|id| s.data.task(id)))
}

/// The sessions the filter lets through, by score, best first.
fn ranked(s: &App) -> Vec<&MineSession> {
    let q = s.tasks.mine_search.query();
    let mut out: Vec<&MineSession> = s
        .data
        .sessions
        .iter()
        .filter(|m| s.tasks.options.includes_session(m) && matches_session(m, q))
        .collect();
    out.sort_by(|a, b| b.summary.score.total_cmp(&a.summary.score));
    out.truncate(s.tasks.options.limit());
    out
}

fn session<'a>(s: &'a App, id: &str) -> Option<&'a MineSession> {
    s.data.sessions.iter().find(|m| m.summary.session_id == id)
}

fn selected_session(s: &App) -> Option<&MineSession> {
    let rows = ranked(s);
    rows.iter()
        .copied()
        .find(|m| s.tasks.session.as_ref() == Some(&m.summary.session_id))
        .or_else(|| rows.first().copied())
}

/// Runs that attempted `task`, newest first, with their index in the dataset.
fn runs_of<'a>(s: &'a App, task: &str) -> Vec<(usize, &'a Run)> {
    let mut out: Vec<(usize, &Run)> = s
        .data
        .runs
        .iter()
        .enumerate()
        .filter(|(_, r)| r.trials_for(task).next().is_some())
        .collect();
    out.sort_by_key(|(_, r)| std::cmp::Reverse(r.started_unix));
    out
}

// Use the same selector as the run sheet. A discovered task need not live under benchmarks/.
fn task_command(s: &App, t: &TaskInfo, action: &str) -> String {
    let flag = s
        .tasks
        .options
        .engine()
        .map_or(String::new(), |e| format!(" --engine {e}"));
    format!("tb task {action} {}{flag}", shell(&t.id))
}

fn slug(title: &str) -> String {
    let mut out = String::new();
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-');
    if out.is_empty() {
        "untitled".to_owned()
    } else {
        out.to_owned()
    }
}

// ---- actions ----

/// The task a new run opens on from here: the one selected in the catalogue.
pub fn run_target(s: &App) -> Option<String> {
    if s.view != View::Tasks || s.tasks.miner {
        return None;
    }
    selected_task(s).map(|t| t.id.clone())
}

fn copy_shell(s: &mut App, tx: &mut Tx) {
    if let Some(command) = selected_task(s).map(|t| task_command(s, t, "shell")) {
        s.copy(command, tx);
    }
}

/// `o`: audit the selected task. tbd reports mutants together with the oracle.
fn check_selected(s: &mut App, tx: &mut Tx) {
    let Some(id) = selected_task(s)
        .filter(|_| !s.data.tasks.iter().any(|t| t.checking))
        .map(|t| t.id.clone())
    else {
        return;
    };
    let demo = s.is_demo();
    if !demo && !matches!(s.conn, Conn::Online { .. }) {
        s.say_offline(tx);
        return;
    }
    let now = s.data.now_unix;
    let Some(t) = s.data.tasks.iter_mut().find(|t| t.id == id) else {
        return;
    };
    let (oracle, noop) = s.tasks.options.cases();
    if demo {
        let mut results = vec![];
        if oracle {
            t.oracle = Some(1.0);
            t.mutants.0 = t.mutants.1;
            results.push(format!(
                "oracle 1.0 · mutants {}/{}",
                t.mutants.0, t.mutants.1
            ));
        }
        if noop {
            t.noop = Some(0.0);
            results.push("noop 0.0".to_owned());
        }
        t.checked_unix = Some(now);
        t.checking = false;
        let line = results.join(" · ");
        s.toast(Toast::new(line).description(id), tx);
    } else {
        t.checking = true;
        s.send(Req::CheckTasks {
            tasks: vec![id],
            oracle,
            noop,
            engine: s.tasks.options.engine(),
        });
    }
}

/// `Enter`: the newest failing attempt at the selected task.
fn open_failure(s: &mut App, tx: &mut Tx) {
    let Some(id) = selected_task(s).map(|t| t.id.clone()) else {
        return;
    };
    let runs = runs_of(s, &id);
    let attempted = !runs.is_empty();
    let found = runs.iter().find_map(|(i, r)| {
        r.trials_for(&id)
            .find(|(_, t)| t.scored() && !t.passed())
            .map(|(trial, _)| (*i, trial))
    });
    match found {
        Some((run, trial)) => s.open_trial(run, trial, tx),
        None if attempted => s.toast(Toast::new(format!("{id} has no failing attempts")), tx),
        None => s.toast(Toast::new(format!("{id} has no attempts")), tx),
    }
}

fn draft_selected(s: &mut App, tx: &mut Tx) {
    let Some((id, title, drafted)) = selected_session(s).map(|m| {
        (
            m.summary.session_id.clone(),
            m.summary.title.clone(),
            m.drafted.clone(),
        )
    }) else {
        return;
    };
    if let Some(path) = drafted {
        s.toast(Toast::new("Already drafted").description(path), tx);
        return;
    }
    let request = match s.tasks.options.draft(&id) {
        Ok(request) => request,
        Err(message) => {
            s.toast(Toast::danger(message), tx);
            return;
        }
    };
    if s.is_demo() {
        let path = request
            .output_dir
            .join(request.name.unwrap_or_else(|| slug(&title)))
            .display()
            .to_string();
        if let Some(m) = s
            .data
            .sessions
            .iter_mut()
            .find(|m| m.summary.session_id == id)
        {
            m.drafted = Some(path.clone());
        }
        s.toast(
            Toast::new(format!("Drafted {path}"))
                .description(format!("Next: tb task check {}", shell(&path))),
            tx,
        );
    } else if matches!(s.conn, Conn::Online { .. }) {
        s.send(Req::Draft(request));
        s.toast(Toast::new("Drafting").description(title), tx);
    } else {
        s.say_offline(tx);
    }
}

fn copy_draft_path(s: &mut App, tx: &mut Tx) {
    if let Some(path) = selected_session(s).and_then(|m| m.drafted.clone()) {
        s.copy(path, tx);
    }
}

/// Asks once for a mined session's errors, diffs and distilled prompt when they are missing.
fn load_session(s: &mut App, id: &str) {
    if !matches!(s.conn, Conn::Online { .. }) || s.tasks.details.contains_key(id) {
        return;
    }
    if session(s, id).is_some_and(|m| m.draft.trim().is_empty()) {
        s.tasks.details.insert(id.to_owned(), MineLoad::Loading);
        s.send(Req::LoadSession(id.to_owned()));
    }
}

fn step(at: usize, len: usize, press: Press) -> usize {
    match press {
        Press::Up => at.saturating_sub(1),
        Press::Down => (at + 1).min(len.saturating_sub(1)),
        Press::Home => 0,
        _ => len.saturating_sub(1),
    }
}

fn move_selection(s: &mut App, press: Press, tx: &mut Tx) {
    tx.instant();
    if s.tasks.miner {
        let ids: Vec<String> = ranked(s)
            .iter()
            .map(|m| m.summary.session_id.clone())
            .collect();
        let at = selected_session(s)
            .and_then(|m| ids.iter().position(|id| *id == m.summary.session_id))
            .unwrap_or(0);
        if let Some(id) = ids.get(step(at, ids.len(), press)) {
            tx.scroll_into_view_in(SESSION_ROWS, format!("session-{id}"));
            s.tasks.session = Some(id.clone());
        }
        return;
    }
    let ids = visible_ids(s);
    let at = selected_task(s)
        .and_then(|t| ids.iter().position(|id| *id == t.id))
        .unwrap_or(0);
    let next = step(at, ids.len(), press);
    if let Some(id) = ids.get(next) {
        // The first task brings its suite's header back with it.
        let reveal = match items(s).first() {
            Some(first) if next == 0 => first.key(),
            _ => format!("task-{id}"),
        };
        tx.scroll_into_view_in(TASK_ROWS, reveal);
        s.tasks.task = Some(id.clone());
    }
}

pub fn on_key(s: &mut App, press: Press, tx: &mut Tx) -> bool {
    if press == Press::Char('i') || (s.tasks.miner && press == Press::Char('o')) {
        options::toggle_open(s, tx);
        return true;
    }
    if s.tasks.options.open && press == Press::Esc && !tx.text_focused() {
        options::toggle_open(s, tx);
        return true;
    }
    if press == Press::Enter && (tx.focus_within("page") || tx.focus_within("studio-settings")) {
        return false;
    }
    match press {
        Press::Up | Press::Down | Press::Home | Press::End => move_selection(s, press, tx),
        Press::Right => tx.focus_next_in("page", true),
        Press::Left if s.tasks.miner => s.tasks.miner = false,
        Press::Tab => {
            s.tasks.miner = !s.tasks.miner;
            s.tasks.options.open = false;
            tx.instant();
        }
        Press::Esc if !s.tasks.miner && s.tasks.search.is_active() => {
            s.tasks.search.clear_and_close(tx);
        }
        Press::Esc if s.tasks.miner && s.tasks.mine_search.is_active() => {
            s.tasks.mine_search.clear_and_close(tx);
        }
        Press::Esc if s.tasks.options.filtered(s.tasks.miner) => {
            s.tasks.options.clear(s.tasks.miner)
        }
        Press::Esc if s.tasks.options.open => tx.blur(),
        Press::Char('/') if s.tasks.miner => {
            s.tasks.mine_search.open_and_focus(MINE_SEARCH_INPUT, tx);
        }
        Press::Char('/') => {
            s.tasks.search.open_and_focus(SEARCH_INPUT, tx);
        }
        Press::Enter | Press::Char('c') if s.tasks.miner => draft_selected(s, tx),
        Press::Char('s') if s.tasks.miner => copy_draft_path(s, tx),
        Press::Enter => open_failure(s, tx),
        Press::Char('o') if !s.tasks.miner => check_selected(s, tx),
        Press::Char('s') => copy_shell(s, tx),
        _ => return false,
    }
    true
}

pub fn hints(s: &App) -> Vec<Hint> {
    if s.tasks.options.open {
        return vec![
            (&["Tab"], "next control"),
            (&["↵"], "choose"),
            (&["Esc"], "close"),
        ];
    }
    let mut out: Vec<Hint> = vec![
        (&["Tab"], if s.tasks.miner { "tasks" } else { "miner" }),
        (&["i"], "options"),
        (&["l"], "actions"),
    ];
    if s.tasks.miner {
        if selected_session(s).is_some_and(|m| m.drafted.is_some()) {
            out.push((&["s"], "copy path"));
        } else if !s.offline() {
            out.push((&["↵"], "draft task"));
        }
    } else if selected_task(s).is_some() {
        if !s.offline() {
            out.push((&["o"], "check"));
        }
        out.push((&["s"], "copy shell"));
    }
    out
}

// ---- view ----

pub fn view(s: &App, p: Paint) -> El {
    let mut layer = vec![];
    let controls = options::controls(s, p, &mut layer);
    let body = match (
        s.tasks.miner,
        s.data.tasks.is_empty(),
        s.data.sessions.is_empty(),
    ) {
        (false, true, _) | (true, _, true) if !fetched(s) => not_fetched(s, p),
        (false, true, _) => no_tasks(p),
        (true, _, true) => no_sessions(p),
        (false, ..) => split(s, p, task_list(s, p), task_detail(s, p)),
        (true, ..) => split(s, p, session_list(s, p), session_detail(s, p)),
    };
    col()
        .key("tasks-pane")
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .instant_changes()
        .child(toolbar(s, p))
        .children(controls)
        .child(ui::hrule(p))
        .child(
            el().key(if s.tasks.miner {
                "mine-body"
            } else {
                "tasks-body"
            })
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(body),
        )
        .children(layer)
}

fn toolbar(s: &App, p: Paint) -> El {
    let active = if s.tasks.miner { "mine" } else { "tasks" };
    let bar = TabBar::new(
        "studio-tabs",
        vec![
            TabItem::new("tasks", "Tasks"),
            TabItem::new("mine", "OpenCode miner"),
        ],
        active,
    )
    .on_pick(|s: &mut App, id: &str| {
        s.tasks.miner = id == "mine";
        s.tasks.options.open = false;
    })
    .build(p);
    let mut r = row()
        .key("studio-toolbar")
        .grow(1.0)
        .center_y()
        .pl(8.0 - tabs::STRIP_PAD - tabs::lead_inset(p))
        .child(bar.grow(1.0));
    if !s.tasks.miner && !s.data.tasks.is_empty() {
        r = r.child(
            SearchBar::new(SEARCH, &s.tasks.search, |s: &mut App| &mut s.tasks.search)
                .placeholder("Filter by id, suite or tag")
                .width(240.0)
                .build(p),
        );
    }
    if s.tasks.miner {
        r = r.child(
            SearchBar::new(MINE_SEARCH, &s.tasks.mine_search, |s: &mut App| {
                &mut s.tasks.mine_search
            })
            .placeholder("Title, directory or tag")
            .width(240.0)
            .build(p),
        );
    }
    ui::header_with(
        p,
        "tasks-header",
        "Tasks & Mine",
        r,
        vec![options::toggle(s, p)],
    )
}

/// List and detail side by side, or one over the other when the pane is narrow.
fn split(s: &App, p: Paint, list: El, detail: El) -> El {
    let list_w = (s.pane_w() * 0.48).clamp(468.0, 640.0);
    if s.pane_w() < SPLIT_W {
        return col()
            .w_full()
            .h_full()
            .min_h(0.0)
            .child(
                el().w_full()
                    .flex_basis(0.0)
                    .grow(1.0)
                    .min_h(0.0)
                    .child(list),
            )
            .child(
                el().w_full()
                    .h(1.0)
                    .fill(p.spec.border_strong)
                    .a11y_hidden(),
            )
            .child(
                el().w_full()
                    .flex_basis(0.0)
                    .grow(1.1)
                    .min_h(0.0)
                    .child(detail),
            );
    }
    row()
        .w_full()
        .h_full()
        .min_h(0.0)
        .items_stretch()
        .child(el().w(list_w).h_full().min_h(0.0).child(list))
        .child(ui::vrule(p))
        .child(
            el().grow(1.0)
                .flex_basis(0.0)
                .min_w(0.0)
                .h_full()
                .min_h(0.0)
                .child(detail),
        )
}

/// Whether the dataset has been heard from: an empty list before that says nothing.
fn fetched(s: &App) -> bool {
    matches!(s.conn, Conn::Demo | Conn::Online { .. })
}

fn not_fetched(s: &App, p: Paint) -> El {
    let page = col().w_full().h_full().center();
    if matches!(s.conn, Conn::Connecting { .. }) {
        return page;
    }
    page.child(
        EmptyState::new("not-fetched", &icons::POWER, "Nothing fetched yet")
            .description("Tasks and sessions come from tbd, which is not answering.")
            .action(ui::code(p, "start-tbd", "systemctl --user start tbd", None, p.text()).w(300.0))
            .build(p),
    )
}

fn no_tasks(p: Paint) -> El {
    col().w_full().h_full().center().child(
        EmptyState::new("no-tasks", &icons::FOLDER, "No tasks yet")
            .description("A task is a prompt, a container and the gates that score it.")
            .action(
                ui::code(
                    p,
                    "new-task-cmd",
                    "tb task new ./benchmarks/<suite>/<name>",
                    None,
                    p.text(),
                )
                .w(330.0),
            )
            .build(p),
    )
}

fn no_sessions(p: Paint) -> El {
    col().w_full().h_full().center().child(
        EmptyState::new("no-sessions", &icons::SEARCH, "No candidate sessions")
            .description(
                "Clear the search or lower the minimum score, then choose Scan in Options.",
            )
            .build(p),
    )
}

/// `child` against the right edge of a fixed column.
fn right(w: f32, child: El) -> El {
    row().w(w).child(child.w_full().align(Align::End))
}

fn figure(p: Paint, copy: impl Into<String>, ink: Color) -> El {
    text(copy.into()).font(ui::fig(p, 12.0)).color(ink).nowrap()
}

/// The flexible column of a row.
fn flex(child: El) -> El {
    row()
        .flex_basis(0.)
        .grow(1.0)
        .min_w(0.0)
        .pr(10.0)
        .child(child)
}

/// What a filter that lets nothing through leaves in the list's place.
fn no_match(p: Paint, what: &str, query: &str) -> El {
    col()
        .w_full()
        .px(PAD)
        .py(18.0)
        .gap(4.0)
        .child(
            text(if query.is_empty() {
                format!("No {what} matches these filters")
            } else {
                format!("No {what} matches \u{201c}{query}\u{201d}")
            })
            .font(p.row_title())
            .color(p.muted())
            .truncate(),
        )
        .child(
            row()
                .gap(7.0)
                .center_y()
                .child(ui::keys(p, "clear-filter", &["Esc"]))
                .child(
                    text("clears the filter")
                        .font(ui::sans(p, 12.0, 400.0))
                        .color(p.muted()),
                ),
        )
}

/// What every list row shares: its height, its insets and how it is lit.
fn list_row(p: Paint, key: String, on: bool, height: f32) -> El {
    let r = row()
        .key(key)
        .role("row")
        .w_full()
        .h(height)
        .px(PAD)
        .center_y()
        .press(p.k.c.pressed);
    if on {
        ornament::selected(r, p, 0.0)
    } else {
        interact::hover_row(r, p, 0.0)
    }
}

/// `(primary, secondary, faint)` inks of a row.
fn row_inks(p: Paint, on: bool) -> (Color, Color, Color) {
    if on {
        let (ink, muted) = ornament::selected_inks(p);
        (ink, muted, muted)
    } else {
        (p.text(), p.muted(), p.faint())
    }
}

// ---- tab A: suites and tasks ----

#[derive(Default)]
struct Outcome {
    cell: Cell,
    queued: bool,
}

impl Outcome {
    fn add(&mut self, trial: &crate::data::Trial) {
        self.cell.total += 1;
        self.cell.cost_usd += trial.rec.cost_usd;
        self.cell.passes += u32::from(trial.passed());
        self.cell.scored += u32::from(trial.scored());
        if trial.live() {
            self.cell.live_steps = Some(self.cell.live_steps.unwrap_or(0).max(trial.steps.len()));
        }
        self.queued |= trial.rec.status == tb_core::TrialStatus::Queued;
    }

    fn status(&self) -> &'static str {
        if self.cell.live_steps.is_some() {
            "running"
        } else if self.queued {
            "queued"
        } else if self.cell.total > self.cell.scored {
            "cancelled"
        } else if self.cell.passes == self.cell.scored {
            "passed"
        } else if self.cell.passes == 0 {
            "failed"
        } else {
            "mixed"
        }
    }

    fn render(&self, p: Paint, offline: bool) -> El {
        let mut line = row().gap(5.).center_y();
        if self.cell.live_steps.is_some() {
            line = line.child(ui::run_dot(p, offline, 6.));
        }
        if self.cell.scored == 0 {
            let status = match self.cell.live_steps {
                Some(n @ 1..=999) => format!("step {n}"),
                _ => self.status().into(),
            };
            return line.child(figure(p, status, p.muted()));
        }
        let label = format!("{}/{}", self.cell.passes, self.cell.scored);
        line.child(figure(
            p,
            label,
            if self.cell.passes == 0 {
                p.danger()
            } else {
                p.text()
            },
        ))
    }
}

struct Latest {
    status: &'static str,
    score: Option<(u32, u32)>,
}

/// The latest status and latest measured rate can belong to different runs.
fn latest(runs: &[Run]) -> HashMap<String, Latest> {
    let mut runs: Vec<_> = runs
        .iter()
        .filter(|r| !matches!(r.harness.as_str(), "oracle" | "noop"))
        .collect();
    runs.sort_by_key(|r| std::cmp::Reverse(r.started_unix));
    let mut index = HashMap::new();
    let mut cells: HashMap<_, Outcome> = HashMap::new();
    for run in runs {
        for trial in &run.trials {
            cells.entry(&trial.rec.task_id).or_default().add(trial);
        }
        for (id, result) in cells.drain() {
            let row = index.entry(id).or_insert_with(|| Latest {
                status: result.status(),
                score: None,
            });
            if row.score.is_none() && result.cell.scored > 0 {
                row.score = Some((result.cell.passes, result.cell.scored));
            }
        }
    }
    index
        .into_iter()
        .map(|(id, row)| (id.clone(), row))
        .collect()
}

fn narrow_catalogue(s: &App) -> bool {
    (SPLIT_W..1130.).contains(&s.pane_w())
}

fn task_list(s: &App, p: Paint) -> El {
    let list: Rc<Vec<Item>> = Rc::new(items(s));
    // In short panes keep enough space under suite headings for the first task.
    let (suite_h, task_h) = if s.pane_h() < 650. {
        (31., 30.)
    } else {
        (SUITE_H, TASK_H)
    };
    let mut head = row()
        .key("task-head")
        .w_full()
        .h(HEAD_H)
        .px(PAD)
        .center_y()
        .child(flex(ui::eyebrow(p, "task").w_full()))
        .child(right(
            COL_PASS,
            ui::eyebrow(p, "pass").help("Attempts passed / scored in the latest run with results"),
        ));
    for (label, w) in [
        ("latest", COL_LATEST),
        ("oracle", COL_CHECK),
        ("noop", COL_NOOP),
    ] {
        head = head.child(right(w, ui::eyebrow(p, label)));
    }
    if !narrow_catalogue(s) {
        head = head.child(right(COL_MUTANTS, ui::eyebrow(p, "mutants")));
    }
    let body = if list.is_empty() {
        no_match(p, "task", s.tasks.search.query())
    } else {
        let outcomes = latest(&s.data.runs);
        let selected = selected_task(s).map(|t| t.id.clone());
        let (keys, rows, heights) = (Rc::clone(&list), Rc::clone(&list), Rc::clone(&list));
        let viewport = col()
            .key(TASK_ROWS)
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec::default())
            .child(
                col()
                    .key("rows")
                    .w_full()
                    .instant_changes()
                    .growth(GrowthSpec::default())
                    .virtual_rows(
                        list.len(),
                        task_h,
                        move |_: &App, i| keys.get(i).map(Item::key).unwrap_or_default().into(),
                        move |s: &App, i| match rows.get(i) {
                            Some(Item::Suite(name)) => suite_row(p, name, suite_h),
                            Some(Item::Task(id)) => match s.data.task(id) {
                                Some(t) => task_row(
                                    s,
                                    p,
                                    t,
                                    task_h,
                                    selected.as_ref() == Some(id),
                                    outcomes.get(id),
                                ),
                                None => el(),
                            },
                            None => el(),
                        },
                    )
                    .virtual_row_heights(move |_: &App, i| {
                        Some(match heights.get(i) {
                            Some(Item::Suite(_)) => suite_h,
                            _ => task_h,
                        })
                    }),
            );
        ui::scroller(p, viewport.scroll_edge_fade(task_h * 0.5))
    };
    col()
        .key("task-list")
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(head)
        .child(ui::hrule(p))
        .child(body)
}

fn suite_row(p: Paint, name: &str, height: f32) -> El {
    row()
        .key(format!("suite-{name}"))
        .w_full()
        .h(height)
        .px(PAD)
        .pb(5.0)
        .gap(10.0)
        .items_end()
        .child(ui::eyebrow(p, name).color(p.muted()))
        .child(row().grow(1.0).min_w(0.0).pb(6.5).child(ui::hrule(p)))
}

fn task_row(s: &App, p: Paint, t: &TaskInfo, height: f32, on: bool, result: Option<&Latest>) -> El {
    let (ink, muted, faint) = row_inks(p, on);
    let id = t.id.clone();
    let r = list_row(p, format!("task-{}", t.id), on, height)
        .label(t.id.clone())
        .on_press(move |s: &mut App| s.tasks.task = Some(id.clone()))
        .child(flex(
            text(t.id.clone())
                .w_full()
                .font(if on {
                    ui::fig_strong(p, 12.5)
                } else {
                    ui::fig(p, 12.5)
                })
                .color(ink)
                .truncate(),
        ));
    let score = result.and_then(|r| r.score);
    let status = result.map_or("–", |r| r.status);
    let status_ink = if status == "running" && !s.offline() {
        p.accent()
    } else if status == "failed" {
        p.danger()
    } else {
        muted
    };
    r.child(right(
        COL_PASS,
        figure(
            p,
            score.map_or_else(
                || "—".into(),
                |(passed, scored)| format!("{passed}/{scored}"),
            ),
            if score.is_some() { ink } else { faint },
        ),
    ))
    .child(right(COL_LATEST, figure(p, status, status_ink)))
    .children(soundness(p, t, muted, faint, narrow_catalogue(s)))
}

/// Keep all three tracks even while a check is running.
fn soundness(p: Paint, t: &TaskInfo, ink: Color, faint: Color, narrow: bool) -> Vec<El> {
    if t.checking {
        let mut checks = vec![
            right(COL_CHECK, figure(p, "checking", p.accent())),
            right(COL_NOOP, text("")),
        ];
        if !narrow {
            checks.push(right(COL_MUTANTS, text("")));
        }
        return checks;
    }
    let reward = |got: Option<f64>, want: f64| match got {
        None => figure(p, "—", faint),
        Some(r) if r == want => figure(p, ui::rate(r), ink),
        Some(r) => figure(p, ui::rate(r), p.danger()),
    };
    let (killed, total) = t.mutants;
    let mut checks = vec![
        right(COL_CHECK, reward(t.oracle, 1.0)),
        right(COL_NOOP, reward(t.noop, 0.0)),
    ];
    if !narrow {
        checks.push(right(
            COL_MUTANTS,
            figure(
                p,
                if t.oracle.is_none() {
                    "—".to_owned()
                } else {
                    format!("{killed}/{total}")
                },
                if t.oracle.is_none() {
                    faint
                } else if killed == total {
                    ink
                } else {
                    p.danger()
                },
            ),
        ));
    }
    checks
}

/// A scrolling detail page, its position kept per item.
fn page(key: String) -> El {
    col()
        .key(key.clone())
        .on_key_preview(move |_: &mut App, ev, tx| {
            match ev.key {
                rune::Key::PageDown => tx.scroll_page(key.clone(), 1),
                rune::Key::PageUp => tx.scroll_page(key.clone(), -1),
                _ => return false,
            }
            true
        })
        .w_full()
        .h_full()
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .scroll_edge_fade(24.0)
}

const PAGE_TOP: f32 = 24.0;
const PAGE_GAP: f32 = 18.0;
/// A section's ruled head and the air under it.
const SECTION_HEAD_H: f32 = 34.0;
const RESULT_H: f32 = ROW_H;

fn page_body() -> El {
    col()
        .key("page")
        .on_key_preview(|_: &mut App, ev, tx| {
            match crate::app::press_of(ev) {
                Some(Press::Down | Press::Tab | Press::Right) => tx.focus_next_in("page", true),
                Some(Press::Up) => tx.focus_previous_in("page", true),
                Some(Press::Left | Press::Esc) => tx.blur(),
                _ => return false,
            }
            true
        })
        .w_full()
        .px(PAD)
        .pt(PAGE_TOP)
        .pb(24.0)
        .gap(PAGE_GAP)
}

/// A limit set in whole minutes reads as one: `30m`, not `30m 00s`.
fn minutes(secs: u64) -> String {
    let full = ui::dur(secs * 1000);
    full.strip_suffix(" 00s")
        .map_or(full.clone(), str::to_owned)
}

fn fact(p: Paint, label: &str, value: String) -> El {
    col()
        .gap(3.0)
        .child(ui::eyebrow(p, label))
        .child(text(value).font(ui::fig(p, 12.5)).color(p.text()).nowrap())
}

/// Paragraphs at a reading measure, `code` spans in the mono face.
fn prose(p: Paint, key: &str, copy: &str) -> El {
    let mut block = col().key(key.to_owned()).w_full().max_w(620.0).gap(10.0);
    for (i, para) in copy
        .split("\n\n")
        .filter(|s| !s.trim().is_empty())
        .enumerate()
    {
        let (plain, spans) = code_spans(para.trim());
        let mut t = text(plain)
            .key(format!("p{i}"))
            .font(p.reading())
            .color(p.text())
            .wrap()
            .w_full()
            .selectable(true);
        for span in spans {
            t = t.span_family(span, Family::Mono);
        }
        block = block.child(t);
    }
    block
}

/// Strips paired backticks and says which bytes were between them.
fn code_spans(src: &str) -> (String, Vec<std::ops::Range<usize>>) {
    let parts: Vec<&str> = src.split('`').collect();
    // An unpaired backtick is somebody's text, not markup.
    if parts.len().is_multiple_of(2) {
        return (src.to_owned(), Vec::new());
    }
    let mut out = String::with_capacity(src.len());
    let mut spans = Vec::new();
    for (i, part) in parts.into_iter().enumerate() {
        let from = out.len();
        out.push_str(part);
        if i % 2 == 1 && !part.is_empty() {
            spans.push(from..out.len());
        }
    }
    (out, spans)
}

fn task_detail(s: &App, p: Paint) -> El {
    let Some(t) = selected_task(s) else {
        return el().w_full().h_full();
    };
    let engines = if t.engines.is_empty() {
        "unknown".to_owned()
    } else {
        t.engines.join(" ")
    };
    let head = row().key("title-row").w_full().gap(12.0).center_y().child(
        text(t.id.clone())
            .role("heading")
            .level(2)
            .font(ui::title(p, 18.0))
            .color(p.text())
            .wrap()
            .selectable(true)
            .grow(1.0)
            .shrink()
            .min_w(0.0),
    );
    let check_label = match s.tasks.options.cases() {
        _ if t.checking => "Checking…",
        (false, _) => "Noop check",
        _ => "Oracle check",
    };
    let actions = row()
        .key("task-actions")
        .w_full()
        .flex_wrap()
        .gap(8.)
        .child(
            Button::new("Run (n)")
                .key("task-run")
                .size(ButtonSize::Small)
                .disabled(s.offline())
                .on_press_tx(|s: &mut App, tx: &mut Tx| s.open_new_run(tx))
                .build(p),
        )
        .child(
            Button::new(check_label)
                .key("task-check")
                .size(ButtonSize::Small)
                .disabled(s.offline() || s.data.tasks.iter().any(|t| t.checking))
                .on_press_tx(check_selected)
                .build(p),
        )
        .child(
            Button::new("Copy shell")
                .key("task-shell")
                .size(ButtonSize::Small)
                .on_press_tx(copy_shell)
                .build(p),
        );
    let mut facts = row()
        .key("facts")
        .w_full()
        .flex_wrap()
        .gap(12.0)
        .child(fact(
            p,
            "level",
            if t.difficulty.is_empty() {
                "–".into()
            } else {
                t.difficulty.clone()
            },
        ))
        .child(fact(
            p,
            "timeout",
            if t.timeout_secs == 0 {
                "default".into()
            } else {
                minutes(t.timeout_secs)
            },
        ))
        .child(fact(p, "engines", engines))
        .child(fact(
            p,
            "checked",
            t.checked_unix.map_or_else(
                || "never".to_owned(),
                |at| format!("{} ago", ui::age(s.data.now_unix, at)),
            ),
        ));
    if narrow_catalogue(s) && t.oracle.is_some() {
        facts = facts.child(fact(
            p,
            "mutants",
            format!("{}/{}", t.mutants.0, t.mutants.1),
        ));
    }
    let mut body = col()
        .key("above")
        .w_full()
        .gap(12.)
        .child(head)
        .child(actions)
        .child(facts);
    if let Some((line, ink)) = trouble(t, p.danger(), p.muted()) {
        body = body.child(
            text(line)
                .key("trouble")
                .font(ui::sans(p, 12.5, 500.0))
                .color(ink)
                .wrap()
                .w_full(),
        );
    }
    body = body.child(ui::section(
        p,
        "instruction",
        "instruction",
        None,
        prose(
            p,
            "instruction-copy",
            if !t.instruction.trim().is_empty() {
                &t.instruction
            } else if !t.description.trim().is_empty() {
                &t.description
            } else {
                "No instruction available."
            },
        ),
    ));
    if !t.gates.is_empty() {
        let gates: Vec<String> = t.gates.iter().map(|g| gate_rule(s, t, g)).collect();
        body = body.child(ui::section(
            p,
            "gates",
            "verifier gates",
            None,
            ui::dotted(p, &gates, p.text()),
        ));
    }
    // Where each result and each command ends, so the pane can be cut between two of them.
    let above = PAGE_TOP + s.tasks.above_h;
    let mut at = above + PAGE_GAP + SECTION_HEAD_H;
    let mut feet = Vec::new();
    for _ in 0..runs_of(s, &t.id).len().max(1) {
        at += RESULT_H;
        feet.push(at);
    }
    for _ in 0..2 {
        at += PAGE_GAP + SECTION_HEAD_H + 18.0 + 17.0;
        feet.push(at + 2.0);
    }
    let mut body = page_body()
        .child(ui::measured(body, |s| &mut s.tasks.above_h))
        .child(ui::section(
            p,
            "results",
            "across runs",
            None,
            results(s, p, t),
        ))
        .child(ui::section(
            p,
            "run-cmd",
            "sandbox shell",
            Some(ui::keys(p, "run-cap", &["s"])),
            ui::code(p, "run-code", &task_command(s, t, "shell"), None, p.text()),
        ))
        .child(ui::section(
            p,
            "check-cmd",
            "full check",
            None,
            ui::code(
                p,
                "check-code",
                &task_command(s, t, "check"),
                None,
                p.text(),
            ),
        ));
    if !t.tags.is_empty() {
        body = body.child(ui::tags(p, &t.tags));
    }
    let room = s.tasks.detail_h;
    let mut page = page(format!("task-detail-{}", t.id)).child(body);
    if room > 0.0 {
        page = page.h(ui::whole_rows(&feet, 0.0..above, room));
        if room > above && feet.last().is_some_and(|end| room <= *end) {
            page = page.scroll_edge_fade(0.0);
        }
    }
    ui::measured(
        col()
            .key("task-detail")
            .w_full()
            .h_full()
            .min_h(0.0)
            .child(ui::scroller(p, page)),
        |s| &mut s.tasks.detail_h,
    )
}

/// A gate and the bar it is held to, where an attempt has been measured against one:
/// `speedup ≥ 25 x`.
fn gate_rule(s: &App, t: &TaskInfo, gate: &str) -> String {
    s.data
        .runs
        .iter()
        .flat_map(|r| r.trials_for(&t.id))
        .flat_map(|(_, trial)| trial.gates())
        .filter(|(name, _)| *name == gate)
        .find_map(|(_, g)| {
            let reading = ui::gate_reading(g);
            let at = reading.find(['\u{2264}', '\u{2265}'])?;
            Some(format!("{gate} {}", &reading[at..]))
        })
        .unwrap_or_else(|| gate.to_owned())
}

/// Why a task cannot be trusted yet, if it cannot.
fn trouble(t: &TaskInfo, fail: Color, quiet: Color) -> Option<(String, Color)> {
    let (killed, total) = t.mutants;
    if t.checking || t.sound() {
        return None;
    }
    if t.oracle.is_none() && t.noop.is_none() {
        return Some((
            "Unchecked. Run an oracle check to verify the gates.".to_owned(),
            quiet,
        ));
    }
    if let Some(r) = t.oracle.filter(|r| *r != 1.0) {
        return Some((
            format!(
                "The oracle scores {}: the gates reject the reference solution.",
                ui::rate(r)
            ),
            fail,
        ));
    }
    if let Some(r) = t.noop.filter(|r| *r != 0.0) {
        return Some((
            format!(
                "Doing nothing scores {}: the gates pass an untouched workspace.",
                ui::rate(r)
            ),
            fail,
        ));
    }
    if t.oracle.is_none() || t.noop.is_none() {
        return Some((
            "Partial check. Run the full audit to verify all cases.".into(),
            quiet,
        ));
    }
    (killed < total).then(|| {
        let n = total - killed;
        let verb = if n == 1 { "survives" } else { "survive" };
        (
            format!("{n} of {total} mutants {verb}: the gates pass a known wrong answer."),
            fail,
        )
    })
}

/// One line per run that attempted the task, newest first. Pressing one opens its attempt.
fn results(s: &App, p: Paint, t: &TaskInfo) -> El {
    let runs = runs_of(s, &t.id);
    if runs.is_empty() {
        return row().h(RESULT_H).center_y().child(
            text("No run has attempted this task.")
                .font(ui::sans(p, 12.5, 400.0))
                .color(p.muted()),
        );
    }
    let mut list = col().key("result-rows").w_full();
    for (_, r) in runs {
        let cell = r.cell(&t.id);
        let outcome = Outcome {
            cell,
            queued: cell.scored == 0
                && r.trials_for(&t.id)
                    .any(|(_, t)| t.rec.status == tb_core::TrialStatus::Queued),
        };
        let score = outcome.render(p, s.offline());
        let title = super::runs::summary::title(r);
        let model = ui::short_model(&r.model);
        let title = if model.is_empty() || title.contains(model) {
            title
        } else {
            format!("{title} · {model}")
        };
        let (run_id, task_id) = (r.id.clone(), t.id.clone());
        list = list.child(
            interact::focus_ring(
                interact::hover_row(row().key(format!("result-{}", r.id)), p, 0.0),
                p,
                0.,
            )
            .focusable(true)
            .keyboard_focus_only()
            .role("button")
            .label(format!("Open {} on {}", t.id, title))
            .w_full()
            .h(RESULT_H)
            .center_y()
            .press(p.k.c.pressed)
            .on_press(move |s: &mut App, tx: &mut Tx| {
                let at = s.data.run_index(&run_id).and_then(|run| {
                    let trial = s.data.runs.get(run)?.representative(&task_id)?;
                    Some((run, trial))
                });
                if let Some((run, trial)) = at {
                    s.open_trial(run, trial, tx);
                }
            })
            .child(
                flex(
                    text(title)
                        .font(ui::sans(p, 12.5, 400.0))
                        .color(p.text())
                        .truncate()
                        .shrink()
                        .min_w(0.0),
                )
                .gap(7.0)
                .items_baseline()
                .children(super::runs::id_mark(s, p, r)),
            )
            .child(row().w(COL_LATEST).justify_end().child(score))
            .child(right(
                44.0,
                figure(p, ui::age(s.data.now_unix, r.started_unix), p.muted()),
            )),
        );
    }
    list
}

// ---- tab B: the miner ----

fn session_list(s: &App, p: Paint) -> El {
    let ids: Rc<Vec<String>> = Rc::new(
        ranked(s)
            .iter()
            .map(|m| m.summary.session_id.clone())
            .collect(),
    );
    let head = row()
        .key("session-head")
        .w_full()
        .h(HEAD_H)
        .px(PAD)
        .center_y()
        .child(row().w(COL_SCORE).child(ui::eyebrow(p, "score").w_full()))
        .child(flex(ui::eyebrow(p, "session").w_full()))
        .child(right(COL_DOMAIN, ui::eyebrow(p, "domain")));
    if ids.is_empty() {
        return col()
            .key("session-list")
            .w_full()
            .h_full()
            .child(head)
            .child(ui::hrule(p))
            .child(no_match(p, "session", s.tasks.mine_search.query()));
    }
    let (keys, rows) = (Rc::clone(&ids), Rc::clone(&ids));
    let selected = s
        .tasks
        .session
        .as_ref()
        .and_then(|id| ids.iter().position(|i| i == id))
        .unwrap_or(0);
    col()
        .key("session-list")
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(head)
        .child(ui::hrule(p))
        .child(ui::scroller(
            p,
            col()
                .key(SESSION_ROWS)
                .scroll_edge_fade(SESSION_H)
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(
                    col()
                        .key("rows")
                        .w_full()
                        .instant_changes()
                        .growth(GrowthSpec::default())
                        .virtual_rows(
                            ids.len(),
                            SESSION_H,
                            move |_: &App, i| {
                                keys.get(i)
                                    .map(|id| format!("session-{id}"))
                                    .unwrap_or_default()
                                    .into()
                            },
                            move |s: &App, i| match rows.get(i).and_then(|id| session(s, id)) {
                                Some(m) => session_row(p, m, selected == i),
                                None => el(),
                            },
                        ),
                ),
        ))
}

fn session_row(p: Paint, m: &MineSession, on: bool) -> El {
    let sum = &m.summary;
    let (ink, muted, _) = row_inks(p, on);
    let id = sum.session_id.clone();
    let mut title = flex(
        text(sum.title.clone())
            .font(if on { p.strong() } else { p.row_title() })
            .color(ink)
            .wrap()
            .max_lines(2)
            .grow(1.)
            .shrink()
            .min_w(0.0),
    )
    .center_y();
    if m.drafted.is_some() {
        title = title.gap(10.).child(ui::word(p, "drafted", muted));
    }
    let r = list_row(p, format!("session-{id}"), on, SESSION_H)
        .label(sum.title.clone())
        .on_press(move |s: &mut App| s.tasks.session = Some(id.clone()))
        .child(
            row()
                .w(COL_SCORE)
                .child(figure(p, format!("{:.2}", sum.score), muted).w_full()),
        )
        .child(title);
    r.child(right(
        COL_DOMAIN,
        text(m.domain.clone())
            .font(ui::sans(p, 12.5, 400.0))
            .color(muted)
            .truncate(),
    ))
}

fn session_detail(s: &App, p: Paint) -> El {
    let Some(m) = selected_session(s) else {
        return el().w_full().h_full();
    };
    let sum = &m.summary;
    let id = sum.session_id.clone();
    let mut head = row().key("head").w_full().gap(12.0).center_y().child(
        text(sum.title.clone())
            .role("heading")
            .level(2)
            .font(ui::title(p, 18.0))
            .color(p.text())
            .wrap()
            .grow(1.0)
            .shrink()
            .min_w(0.0)
            .selectable(true),
    );
    if m.drafted.is_none() {
        head = head.child(draft_action(s, p, m));
    }
    let preview = preview::Preview::parse(&m.draft);
    let load = s.tasks.details.get(&id);
    let retries = match load {
        Some(MineLoad::Loaded { retries, .. }) => Some(*retries),
        _ if s.is_demo() => Some(sum.retries),
        _ => None,
    };
    let delegated = if m.subagents > 0 {
        m.subagents.to_string()
    } else if sum.tags.iter().any(|tag| tag == "subagents") {
        "yes".into()
    } else {
        "0".into()
    };
    let mut facts = row().key("facts").w_full().flex_wrap().gap(16.);
    if let Some(count) = preview.messages {
        facts = facts.child(fact(p, "user msgs", ui::thousands(count)));
    }
    facts = facts
        .child(fact(
            p,
            "retries",
            retries.map_or_else(|| "—".into(), ui::thousands),
        ))
        .child(fact(p, "subagents", delegated))
        .child(fact(
            p,
            "tool calls",
            match load {
                Some(MineLoad::Loaded { tools, .. }) => ui::thousands(*tools),
                _ if s.is_demo() => ui::thousands(sum.tool_calls),
                _ if sum.tool_calls == 0 => "–".into(),
                _ => format!("~{}", ui::thousands(sum.tool_calls)),
            },
        ));
    if let Some(failed) = preview.failed {
        facts = facts.child(fact(p, "failed", ui::thousands(failed)));
    }
    let mut signals = col().w_full().gap(9.).child(facts);
    if !sum.tags.is_empty() {
        signals = signals.child(ui::tags(p, &sum.tags));
    }
    let mut body = page_body().child(head);
    if m.drafted.is_some() {
        body = body.child(draft_action(s, p, m));
    }
    body = body.child(ui::section(
        p,
        "signals",
        "score signals",
        Some(figure(
            p,
            format!("{:.2}  ·  {}", sum.score, ui::dur_coarse(sum.duration_ms)),
            p.muted(),
        )),
        signals,
    ));
    if m.draft.trim().is_empty() {
        let online = matches!(s.conn, Conn::Online { .. });
        let line = match load {
            Some(MineLoad::Failed(error)) => format!("Could not load session: {error}"),
            Some(MineLoad::Loaded { .. }) => "No prompt available.".into(),
            _ if online => "Loading the prompt and touched files…".into(),
            _ => "No prompt available.".into(),
        };
        let retry = (online && matches!(load, Some(MineLoad::Failed(_)))).then(|| {
            let id = id.clone();
            Button::new("Retry")
                .key("retry-session")
                .size(ButtonSize::Small)
                .on_press(move |s: &mut App| {
                    s.tasks.details.remove(&id);
                    load_session(s, &id);
                })
                .build(p)
        });
        body = body.child(ui::section(
            p,
            "distilled",
            "distilled prompt",
            retry,
            text(line)
                .font(ui::sans(p, 12.5, 400.0))
                .color(p.muted())
                .w_full()
                .wrap(),
        ));
    } else {
        let expanded = s.tasks.expanded_prompt.as_ref() == Some(&id);
        let toggle = (preview.goal != preview.details).then(|| {
            let id = id.clone();
            Button::new(if expanded { "Show less" } else { "Full prompt" })
                .key("toggle-prompt")
                .size(ButtonSize::Small)
                .on_press(move |s: &mut App| {
                    s.tasks.expanded_prompt = (!expanded).then(|| id.clone());
                })
                .build(p)
        });
        body = body.child(ui::section(
            p,
            "distilled",
            "distilled prompt",
            toggle,
            prose(
                p,
                "distilled-copy",
                if expanded {
                    preview.details
                } else {
                    &preview.goal
                },
            ),
        ));
    }
    if !s.is_demo() {
        let command = format!("opencode api session.diff --param sessionID={}", shell(&id));
        let copy = command.clone();
        body = body.child(ui::section(
            p,
            "source-diff",
            "source diff",
            Some(
                Button::new("Copy command")
                    .key("copy-source-diff")
                    .size(ButtonSize::Small)
                    .on_press_tx(move |s: &mut App, tx: &mut Tx| s.copy(copy.clone(), tx))
                    .build(p),
            ),
            text(command)
                .w_full()
                .wrap()
                .selectable(true)
                .font(ui::fig(p, 12.))
                .color(p.text()),
        ));
    }
    if !m.diffs.is_empty() {
        const FILE_LIMIT: usize = 6;
        let expanded = s.tasks.expanded_files.as_ref() == Some(&id);
        let mut files = col().w_full().gap(5.);
        for d in m
            .diffs
            .iter()
            .take(if expanded { m.diffs.len() } else { FILE_LIMIT })
        {
            files = files.child(changed_file(p, d));
        }
        if m.diffs.len() > FILE_LIMIT {
            let id = id.clone();
            let label = if expanded {
                "Show fewer".to_owned()
            } else {
                format!("+{} more", m.diffs.len() - FILE_LIMIT)
            };
            files = files.child(
                row().child(
                    Button::new(label)
                        .key("toggle-files")
                        .size(ButtonSize::Small)
                        .on_press(move |s: &mut App| {
                            s.tasks.expanded_files = (!expanded).then(|| id.clone());
                        })
                        .build(p),
                ),
            );
        }
        body = body.child(ui::section(
            p,
            "files",
            "touched files",
            Some(figure(p, m.diffs.len().to_string(), p.muted())),
            files,
        ));
    }
    if !m.errors.is_empty() {
        body = body.child(ui::section(
            p,
            "errors",
            "error signatures",
            None,
            signatures(p, &m.errors),
        ));
    }
    body = body.child(
        text(format!("{} · {}", sum.directory.display(), id))
            .font(ui::fig(p, 12.0))
            .color(p.muted())
            .wrap()
            .w_full()
            .selectable(true),
    );
    // Mount a fresh request even if a rescan keeps the same first row and pane geometry.
    let detail = page(format!("session-detail-{id}"));
    if load.is_none() && m.draft.trim().is_empty() && matches!(s.conn, Conn::Online { .. }) {
        body = col()
            .key(format!("pending-{}", s.tasks.scan_id))
            .w_full()
            .child(body)
            .on_layout(move |s: &mut App, _: [f32; 4]| load_session(s, &id));
    }
    ui::scroller(p, detail.child(body))
}

/// Error lines in a well, wrapped: the end of a message is often the part that names the cause.
fn signatures(p: Paint, errors: &[String]) -> El {
    const MAX: usize = 12;
    let f = ui::fig(p, 12.0);
    let mut block = col().key("error-lines").w_full().px(12.0).py(9.0).gap(4.0);
    for e in errors.iter().take(MAX) {
        block = block.child(
            text(e.clone())
                .font(f)
                .color(p.text())
                .wrap()
                .w_full()
                .selectable(true),
        );
    }
    if errors.len() > MAX {
        block = block.child(figure(
            p,
            format!("… {} more", errors.len() - MAX),
            p.faint(),
        ));
    }
    ui::well(p, block)
}

/// A path with its line counts, when it carries them, against the right edge.
fn changed_file(p: Paint, line: &str) -> El {
    let (path, counts) = line
        .rsplit_once("  ")
        .filter(|(_, counts)| {
            counts
                .split_whitespace()
                .all(|n| n.starts_with(['+', '-']) && n[1..].parse::<u64>().is_ok())
        })
        .unwrap_or((line, ""));
    let mut r = row().w_full().gap(12.0).child(
        text(path.to_owned())
            .font(ui::fig(p, 12.0))
            .color(p.text())
            .wrap()
            .selectable(true)
            .grow(1.0)
            .shrink()
            .min_w(0.0),
    );
    for n in counts.split_whitespace() {
        r = r.child(figure(p, n.replace('-', "\u{2212}"), p.muted()));
    }
    r
}

/// The one thing to do with a session, or where it went once done.
fn draft_action(s: &App, p: Paint, m: &MineSession) -> El {
    let Some(path) = &m.drafted else {
        return Button::new("Draft task")
            .key("draft-task")
            .size(ButtonSize::Small)
            .disabled(s.offline())
            .on_press_tx(draft_selected)
            .build(p);
    };
    col()
        .key("drafted")
        .w_full()
        .gap(4.0)
        .child(
            ui::eyebrow(
                p,
                if s.is_demo() {
                    "demo draft"
                } else {
                    "drafted on tbd"
                },
            )
            .color(p.muted()),
        )
        .child(
            text(path.clone())
                .font(ui::fig(p, 12.5))
                .color(p.text())
                .wrap()
                .w_full()
                .selectable(true),
        )
        .child(
            row()
                .pt(4.0)
                .gap(8.)
                .child(
                    Button::new("Copy path")
                        .key("copy-draft")
                        .size(ButtonSize::Small)
                        .on_press_tx(|s: &mut App, tx: &mut Tx| copy_draft_path(s, tx))
                        .build(p),
                )
                .child(
                    Button::new("Copy check command")
                        .key("copy-draft-check")
                        .size(ButtonSize::Small)
                        .on_press_tx(|s: &mut App, tx: &mut Tx| {
                            if let Some(path) = selected_session(s).and_then(|m| m.drafted.as_ref())
                            {
                                s.copy(format!("tb task check {}", shell(path)), tx);
                            }
                        })
                        .build(p),
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_rows_hold_the_header_tracks_even_when_drafted_or_checking() {
        for size in [crate::app::WINDOW, (1152., 760.), (960., 640.)] {
            for miner in [false, true] {
                let mut app = App::demo();
                app.view = View::Tasks;
                app.tasks.miner = miner;
                app.data.tasks[0].checking = true;
                app.data.sessions[0].drafted = Some("draft".into());
                let mut rt =
                    rune::Runtime::new(app, crate::app::view, size, rune::Env::new(true, 1.));
                rt.frame(0.);
                rt.frame(0.1);
                let all = rt.elements();
                let tracks = |parent: &rune::ElementInfo| {
                    all.iter()
                        .filter(|e| {
                            e.path
                                .rsplit_once('/')
                                .is_some_and(|(p, _)| p == parent.path)
                                && e.rect[2] > 10.
                                && e.rect[2] < parent.rect[2]
                                && !e.exiting
                        })
                        .map(|e| (e.rect[0], e.rect[2]))
                        .collect::<Vec<_>>()
                };
                let head = if miner { "session-head" } else { "task-head" };
                let expected = tracks(all.iter().find(|e| e.key.as_deref() == Some(head)).unwrap());
                assert!(expected.len() >= 3);
                let mut checked = 0;
                for row in all.iter().filter(|e| {
                    e.role == "row"
                        && e.path.contains(if miner {
                            "/session-rows/"
                        } else {
                            "/task-rows/"
                        })
                }) {
                    assert_eq!(tracks(row), expected, "{size:?}: {}", row.path);
                    checked += 1;
                }
                assert!(checked > 0);
            }
        }
    }

    #[test]
    fn retry_is_only_offered_after_a_failed_inspection() {
        use crate::client::{Bridge, Msg, apply};
        let mut app = App::demo();
        app.view = View::Tasks;
        app.tasks.show_miner();
        app.conn = Conn::Online {
            version: "test".into(),
        };
        let (bridge, mut requests) = Bridge::tap();
        app.bridge = Some(bridge);
        app.data.sessions.clear();
        let summary = tb_core::MineSessionSummary {
            session_id: "s1".into(),
            title: "Inspect this".into(),
            tags: vec!["subagents".into()],
            ..Default::default()
        };
        apply(
            &mut app,
            Msg::Sessions(0, vec![summary.clone()]),
            &mut Tx::default(),
        );
        let mut rt = rune::Runtime::new(
            app,
            crate::app::view,
            (960., 640.),
            rune::Env::new(true, 2.),
        );
        let shown = |rt: &rune::Runtime<App>, text: &str| {
            rt.elements()
                .iter()
                .any(|e| !e.exiting && e.text.as_deref() == Some(text))
        };
        rt.frame(0.);
        rt.frame(0.1);
        assert!(matches!(requests.try_recv(), Ok(Req::LoadSession(id)) if id == "s1"));
        assert!(shown(&rt, "—") && !shown(&rt, "0") && !shown(&rt, "Retry"));
        rt.update(|s, tx| {
            apply(
                s,
                Msg::SessionFailed("s1".into(), "request timed out".into()),
                tx,
            )
        });
        rt.frame(0.2);
        assert!(shown(&rt, "Could not load session: request timed out") && shown(&rt, "Retry"));
        rt.click("retry-session");
        rt.frame(0.3);
        assert!(matches!(requests.try_recv(), Ok(Req::LoadSession(id)) if id == "s1"));
        assert!(shown(&rt, "Loading the prompt and touched files…") && !shown(&rt, "Retry"));
        let detail = tb_core::MineSessionDetail {
            session: tb_core::MineSessionSummary {
                tool_calls: 42,
                ..summary
            },
            ..Default::default()
        };
        rt.update(|s, tx| apply(s, Msg::Session(Box::new(detail)), tx));
        rt.frame(0.4);
        assert!(shown(&rt, "No prompt available.") && !shown(&rt, "Retry"));
        assert!(shown(&rt, "0") && shown(&rt, "42"));
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn first_mined_session_requests_detail_without_a_click() {
        let mut app = App::demo();
        app.view = View::Tasks;
        app.tasks.show_miner();
        app.conn = Conn::Online {
            version: "test".into(),
        };
        let summaries = std::mem::take(&mut app.data.sessions)
            .into_iter()
            .map(|m| m.summary)
            .collect();
        let (bridge, mut requests) = crate::client::Bridge::tap();
        app.bridge = Some(bridge);
        let mut rt = rune::Runtime::new(
            app,
            crate::app::view,
            (960., 640.),
            rune::Env::new(true, 2.),
        );
        rt.frame(0.);
        rt.update(|s, tx| crate::client::apply(s, crate::client::Msg::Sessions(0, summaries), tx));
        let id = selected_session(&rt.state)
            .unwrap()
            .summary
            .session_id
            .clone();
        rt.frame(0.1);
        rt.frame(0.2);
        let mut loads = vec![];
        while let Ok(request) = requests.try_recv() {
            if let Req::LoadSession(session_id) = request {
                loads.push(session_id);
            }
        }
        assert_eq!(loads, std::slice::from_ref(&id));
        let detail = tb_core::MineSessionDetail {
            session: selected_session(&rt.state).unwrap().summary.clone(),
            draft_preview: Some("Fix the regression.".into()),
            diffs: (0..167).map(|i| format!("file-{i}.rs")).collect(),
            ..Default::default()
        };
        rt.update(|s, tx| {
            crate::client::apply(s, crate::client::Msg::Session(Box::new(detail)), tx)
        });
        rt.frame(0.3);
        let shown = |s: &str| {
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref().is_some_and(|t| t.contains(s)))
        };
        assert!(shown("Fix the regression."));
        assert!(shown(&format!("sessionID={id}")));
        assert!(shown("+161 more") && !shown("file-6.rs"));
    }

    #[test]
    fn studio_actions_are_visible_at_960() {
        for miner in [false, true] {
            let mut app = App::demo();
            app.view = View::Tasks;
            app.tasks.miner = miner;
            let mut rt = rune::Runtime::new(
                app,
                crate::app::view,
                (960., 640.),
                rune::Env::new(true, 2.),
            );
            rt.frame(0.);
            rt.frame(0.5);
            let keys: &[&str] = if miner {
                &["draft-task", "distilled-copy"]
            } else {
                &["task-run", "task-check", "task-shell", "instruction-copy"]
            };
            for &key in keys {
                let element = rt
                    .elements()
                    .into_iter()
                    .find(|e| e.key.as_deref() == Some(key))
                    .unwrap_or_else(|| panic!("missing {key}"));
                assert!(
                    element.visible[2] >= element.rect[2] - 0.5
                        && element.visible[3] >= element.rect[3].min(26.) - 0.5,
                    "{key}: {element:?}"
                );
            }
        }
    }

    #[test]
    fn latest_is_per_task_and_excludes_audits_and_unscored_attempts() {
        use tb_core::TrialStatus::*;
        let run = |started_unix, harness: &str, attempts: &[(&str, tb_core::TrialStatus)]| Run {
            started_unix,
            harness: harness.into(),
            trials: attempts
                .iter()
                .map(|&(id, status)| {
                    let mut t = crate::data::Trial::default();
                    t.rec.task_id = id.into();
                    t.rec.status = status;
                    t
                })
                .collect(),
            ..Default::default()
        };
        let rows = latest(&[
            run(5, "codex", &[("a", Cancelled), ("c", Cancelled)]),
            run(
                2,
                "codex",
                &[
                    ("a", Passed),
                    ("a", Cancelled),
                    ("a", Failed),
                    ("a", Grading),
                ],
            ),
            run(1, "opencode", &[("b", Queued), ("a", Passed)]),
            run(3, "oracle", &[("a", Passed), ("b", Passed)]),
            run(4, "noop", &[("b", Failed)]),
            run(6, "opencode", &[("b", Cancelled)]),
        ]);
        assert_eq!(
            (rows["a"].score, rows["a"].status),
            (Some((1, 2)), "cancelled")
        );
        assert_eq!((rows["b"].score, rows["b"].status), (None, "cancelled"));
        assert_eq!(rows["c"].score, None);
    }

    #[test]
    fn shell_uses_the_discovered_id_without_guessing_a_path() {
        let task = TaskInfo {
            id: "mine's task".into(),
            ..Default::default()
        };
        assert_eq!(
            task_command(&App::demo(), &task, "shell"),
            "tb task shell 'mine'\\''s task'"
        );
    }

    #[test]
    fn slugs_are_path_safe() {
        assert_eq!(
            slug("SSE reconnect storm after tbd restart"),
            "sse-reconnect-storm-after-tbd-restart"
        );
        assert_eq!(slug("  ../a  b!! "), "a-b");
        assert_eq!(slug("…"), "untitled");
    }

    #[test]
    fn backticks_become_spans_only_in_pairs() {
        let (plain, spans) = code_spans("run `tbd` now");
        assert_eq!((plain.as_str(), spans.len()), ("run tbd now", 1));
        assert_eq!(spans.first(), Some(&(4..7)));
        assert_eq!(code_spans("a ` b"), ("a ` b".to_owned(), vec![]));
    }

    #[test]
    fn the_filter_keeps_only_matching_suites_and_the_selection_follows() {
        let mut s = App::demo();
        let all = visible_ids(&s);
        assert_eq!(all.len(), s.data.tasks.len());
        s.tasks.task = all.first().cloned();
        s.tasks.search.edit = rune::TextEdit::new("agent-craft");
        assert_eq!(
            items(&s)
                .iter()
                .filter(|i| matches!(i, Item::Suite(_)))
                .count(),
            1
        );
        assert_eq!(
            selected_task(&s).map(|t| t.suite.as_str()),
            Some("agent-craft")
        );
        s.tasks.search.edit = rune::TextEdit::new("no such task");
        assert!(selected_task(&s).is_none());
    }

    #[test]
    fn the_miner_filters_as_the_tasks_do() {
        let mut s = App::demo();
        let mut tx = Tx::default();
        s.tasks.show_miner();
        assert!(on_key(&mut s, Press::Char('/'), &mut tx));
        assert!(s.tasks.miner && s.tasks.mine_search.open);
        let all = ranked(&s).len();
        s.tasks.mine_search.edit = rune::TextEdit::new("tigris");
        let found = ranked(&s).len();
        assert!(found > 0 && found < all, "{found} of {all}");
        assert!(selected_session(&s).is_some_and(|m| m.summary.title.contains("Tigris")));
        s.tasks.mine_search.edit = rune::TextEdit::new("no such session");
        assert!(selected_session(&s).is_none());
        assert!(on_key(&mut s, Press::Esc, &mut tx));
        assert_eq!(ranked(&s).len(), all);
    }

    #[test]
    fn checking_and_drafting_settle_in_the_demo() {
        let mut s = App::demo();
        let mut tx = Tx::default();
        s.tasks.task = Some("eval-self-check-anti-cheat".to_owned());
        assert!(on_key(&mut s, Press::Char('o'), &mut tx));
        assert!(selected_task(&s).is_some_and(TaskInfo::sound));
        s.tasks.show_miner();
        assert!(on_key(&mut s, Press::Enter, &mut tx));
        assert_eq!(
            selected_session(&s).and_then(|m| m.drafted.as_deref()),
            Some("benchmarks/mined/sse-reconnect-storm-after-tbd-restart")
        );
    }

    #[test]
    fn every_key_is_safe_on_an_empty_dataset() {
        let mut s = App::demo();
        s.data = crate::data::Dataset::default();
        let mut tx = Tx::default();
        for miner in [false, true] {
            for press in [
                Press::Up,
                Press::Down,
                Press::Home,
                Press::End,
                Press::Enter,
                Press::Char('o'),
                Press::Char('s'),
                Press::Char('c'),
            ] {
                s.tasks.miner = miner;
                on_key(&mut s, press, &mut tx);
            }
        }
    }
}
