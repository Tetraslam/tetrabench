//! Tasks & Mine Studio: the catalogue with proof that each task measures what it says, and the
//! sessions in `opencode.db` worth turning into the next one.

use std::rc::Rc;

use rune::tok::Family;
use rune::{Color, El, GrowthSpec, ScrollSpec, Tx, col, el, row, text};
use rune_ui::{
    Button, ButtonSize, EmptyState, Paint, SearchBar, SearchBarState, TabBar, TabItem, Toast,
    icons, interact, ornament, tabs,
};

use super::Hint;
use crate::app::{App, Conn, Press, View};
use crate::client::Req;
use crate::data::{MineSession, Run, TaskInfo};
use crate::theme::verdict;
use crate::ui::{self, PAD, ROW_H};

/// Panes narrower than this put the detail under the list instead of beside it.
const TASKS_SPLIT_W: f32 = 1000.0;
const MINER_SPLIT_W: f32 = 1180.0;
const TASKS_LIST_W: f32 = 656.0;
const MINER_LIST_W: f32 = 796.0;
const SUITE_H: f32 = 34.0;
const HEAD_H: f32 = 28.0;

const COL_DIFFICULTY: f32 = 62.0;
const COL_ENGINE: f32 = 26.0;
const COL_CHECK: f32 = 54.0;
const COL_MUTANTS: f32 = 72.0;

const COL_SCORE: f32 = 80.0;
const COL_DOMAIN: f32 = 58.0;
const COL_COUNT: f32 = 54.0;
const COL_SUBAGENTS: f32 = 78.0;
const COL_DURATION: f32 = 58.0;
const COL_AGE: f32 = 38.0;

/// The engines a task can name, and the mark each has in the list.
const ENGINE_MARKS: [(&str, &str); 4] = [
    ("local-ns", "ns"),
    ("docker", "dk"),
    ("modal", "md"),
    ("ssh", "ssh"),
];

const TASK_ROWS: &str = "task-rows";
const SESSION_ROWS: &str = "session-rows";
const SEARCH: &str = "task-search";
const SEARCH_INPUT: &str = "task-search-input";
const MINE_SEARCH: &str = "mine-search";
const MINE_SEARCH_INPUT: &str = "mine-search-input";

#[derive(Default)]
pub struct State {
    /// The OpenCode DB Miner tab; otherwise Suites & Tasks.
    pub miner: bool,
    /// Selected by id, so a refresh or a filter never moves the selection to a neighbour.
    task: Option<String>,
    session: Option<String>,
    search: SearchBarState,
    mine_search: SearchBarState,
    /// Heights as last laid out: the detail pane, and what stands in it over the results.
    detail_h: f32,
    above_h: f32,
    /// The session whose detail was last asked of the daemon.
    asked: Option<String>,
}

impl State {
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
            .filter(|t| t.suite == suite && matches(t, q))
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
        .filter(|t| matches(t, q))
        .or_else(|| visible_ids(s).first().and_then(|id| s.data.task(id)))
}

/// The sessions the filter lets through, by score, best first.
fn ranked(s: &App) -> Vec<&MineSession> {
    let q = s.tasks.mine_search.query();
    let mut out: Vec<&MineSession> = s
        .data
        .sessions
        .iter()
        .filter(|m| matches_session(m, q))
        .collect();
    out.sort_by(|a, b| b.summary.score.total_cmp(&a.summary.score));
    out
}

fn session<'a>(s: &'a App, id: &str) -> Option<&'a MineSession> {
    s.data.sessions.iter().find(|m| m.summary.session_id == id)
}

fn selected_session(s: &App) -> Option<&MineSession> {
    s.tasks
        .session
        .as_deref()
        .and_then(|id| session(s, id))
        .filter(|m| matches_session(m, s.tasks.mine_search.query()))
        .or_else(|| ranked(s).first().copied())
}

fn task_path(t: &TaskInfo) -> String {
    format!("benchmarks/{}/{}", t.suite, t.id)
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

/// The run command in the pieces it is broken into when set on two lines.
fn run_parts(s: &App, t: &TaskInfo) -> (String, String) {
    let model = runs_of(s, &t.id)
        .into_iter()
        .map(|(_, r)| r)
        .find(|r| r.harness != "oracle" && !r.model.is_empty())
        .map_or_else(
            || s.new_run.model.text.trim().to_owned(),
            |r| r.model.clone(),
        );
    (
        format!("tb run {}", task_path(t)),
        format!("--harness opencode --model {model} -k 3"),
    )
}

fn check_parts(t: &TaskInfo) -> (String, String) {
    (format!("tb task check {}", task_path(t)), String::new())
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

fn started_unix(m: &MineSession) -> Option<i64> {
    let at = m.summary.started_at.as_deref()?;
    chrono::DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|t| t.timestamp())
}

// ---- actions ----

/// The task a new run opens on from here: the one selected in the catalogue.
pub fn run_target(s: &App) -> Option<String> {
    if s.view != View::Tasks || s.tasks.miner {
        return None;
    }
    selected_task(s).map(|t| t.id.clone())
}

fn copy_run_command(s: &mut App, tx: &mut Tx) {
    if let Some((a, b)) = selected_task(s).map(|t| run_parts(s, t)) {
        s.copy(format!("{a} {b}"), tx);
    }
}

/// `o`: the oracle, the no-op and every mutant against the selected task.
fn check_selected(s: &mut App, tx: &mut Tx) {
    let Some(id) = selected_task(s)
        .filter(|t| !t.checking)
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
    if demo {
        t.oracle = Some(1.0);
        t.noop = Some(0.0);
        t.mutants.0 = t.mutants.1;
        t.checked_unix = Some(now);
        t.checking = false;
        let line = format!(
            "oracle 1.0 · noop 0.0 · mutants {}/{}",
            t.mutants.0, t.mutants.1
        );
        s.toast(Toast::new(line).description(id), tx);
    } else {
        t.checking = true;
        s.send(Req::CheckTasks {
            tasks: vec![id],
            oracle: true,
            noop: true,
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
    if s.is_demo() {
        let path = format!("benchmarks/mined/{}", slug(&title));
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
                .description(format!("Next: tb task check {path}")),
            tx,
        );
    } else if matches!(s.conn, Conn::Online { .. }) {
        s.send(Req::Draft { session_id: id });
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
    if s.is_demo() || s.tasks.asked.as_deref() == Some(id) {
        return;
    }
    if session(s, id).is_some_and(|m| m.draft.is_empty()) {
        s.tasks.asked = Some(id.to_owned());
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
    match press {
        Press::Up | Press::Down | Press::Home | Press::End => move_selection(s, press, tx),
        Press::Tab => {
            s.tasks.miner = !s.tasks.miner;
            tx.instant();
        }
        Press::Esc if !s.tasks.miner && s.tasks.search.is_active() => {
            s.tasks.search.clear_and_close(tx);
        }
        Press::Esc if s.tasks.miner && s.tasks.mine_search.is_active() => {
            s.tasks.mine_search.clear_and_close(tx);
        }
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
        Press::Char('s') => copy_run_command(s, tx),
        _ => return false,
    }
    true
}

pub fn hints(s: &App) -> Vec<Hint> {
    if s.tasks.miner && s.data.sessions.is_empty() {
        return vec![(&["Tab"], "tasks")];
    }
    if !s.tasks.miner && s.data.tasks.is_empty() {
        return vec![(&["Tab"], "miner")];
    }
    if s.tasks.miner {
        let act: Hint = if selected_session(s).is_some_and(|m| m.drafted.is_some()) {
            (&["s"], "copy path")
        } else {
            (&["↵"], "draft task")
        };
        return vec![
            (&["j", "k"], "session"),
            act,
            (&["/"], "filter"),
            (&["Tab"], "tasks"),
        ];
    }
    let mut out: Vec<Hint> = vec![
        (&["j", "k"], "task"),
        (&["n"], "run task"),
        (&["o"], "check"),
        (&["s"], "copy command"),
        (&["↵"], "last failure"),
        (&["/"], "filter"),
        (&["Tab"], "miner"),
    ];
    // The narrowest window has no room for all seven beside the global three.
    if s.pane_w() < 800.0 {
        out.retain(|(_, what)| *what != "last failure");
    }
    out
}

// ---- view ----

pub fn view(s: &App, p: Paint) -> El {
    let context = if s.tasks.miner {
        "reads ~/.local/share/opencode/opencode.db, read-only".to_owned()
    } else if s.data.tasks.is_empty() {
        String::new()
    } else {
        let sound = s.data.tasks.iter().filter(|t| t.sound()).count();
        format!(
            "{} tasks in {} suites, {sound} sound",
            s.data.tasks.len(),
            s.data.suites().len()
        )
    };
    let body = match (
        s.tasks.miner,
        s.data.tasks.is_empty(),
        s.data.sessions.is_empty(),
    ) {
        (false, true, _) | (true, _, true) if !fetched(s) => not_fetched(s, p),
        (false, true, _) => no_tasks(p),
        (true, _, true) => no_sessions(p),
        (false, ..) => split(
            s,
            p,
            (TASKS_LIST_W, TASKS_SPLIT_W),
            task_list(s, p),
            task_detail(s, p),
        ),
        (true, ..) => split(
            s,
            p,
            (MINER_LIST_W, MINER_SPLIT_W),
            session_list(s, p),
            session_detail(s, p),
        ),
    };
    col()
        .key("tasks-pane")
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .instant_changes()
        .child(ui::header(
            p,
            "tasks-header",
            "Tasks & Mine",
            &context,
            vec![],
        ))
        .child(ui::hrule(p))
        .child(toolbar(s, p))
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
}

fn toolbar(s: &App, p: Paint) -> El {
    let active = if s.tasks.miner { "mine" } else { "tasks" };
    let bar = TabBar::new(
        "studio-tabs",
        vec![
            TabItem::new("tasks", "Suites & Tasks").count(s.data.tasks.len()),
            TabItem::new("mine", "OpenCode DB Miner").count(s.data.sessions.len()),
        ],
        active,
    )
    .on_pick(|s: &mut App, id: &str| s.tasks.miner = id == "mine")
    .build(p);
    let mut r = row()
        .key("studio-toolbar")
        .w_full()
        .h(40.0)
        .pl(PAD - tabs::STRIP_PAD - tabs::lead_inset(p))
        .pr(PAD)
        .gap(12.0)
        .center_y()
        .child(bar.grow(1.0));
    if !s.tasks.miner && !s.data.tasks.is_empty() {
        r = r.child(
            SearchBar::new(SEARCH, &s.tasks.search, |s: &mut App| &mut s.tasks.search)
                .placeholder("Filter by id, suite or tag")
                .width(240.0)
                .build(p),
        );
    }
    if s.tasks.miner && !s.data.sessions.is_empty() {
        r = r.child(
            SearchBar::new(MINE_SEARCH, &s.tasks.mine_search, |s: &mut App| {
                &mut s.tasks.mine_search
            })
            .placeholder("Filter by title, domain or tag")
            .width(240.0)
            .build(p),
        );
    }
    r
}

/// List and detail side by side, or one over the other when the pane is narrow.
fn split(s: &App, p: Paint, (list_w, split_w): (f32, f32), list: El, detail: El) -> El {
    if s.pane_w() < split_w {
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
            .description("Nothing in opencode.db scored high enough. Lower the bar and scan again.")
            .action(
                ui::code(
                    p,
                    "mine-cmd",
                    "tb mine scan --min-score 0.6",
                    None,
                    p.text(),
                )
                .w(260.0),
            )
            .build(p),
    )
}

/// `child` against the right edge of a fixed column.
fn right(w: f32, child: El) -> El {
    row().w(w).justify_end().child(child)
}

fn figure(p: Paint, copy: impl Into<String>, ink: Color) -> El {
    text(copy.into()).font(ui::fig(p, 12.0)).color(ink).nowrap()
}

/// The flexible column of a row.
fn flex(child: El) -> El {
    row().grow(1.0).shrink().min_w(0.0).pr(18.0).child(child)
}

/// What a filter that lets nothing through leaves in the list's place.
fn no_match(p: Paint, what: &str, query: &str) -> El {
    col()
        .w_full()
        .px(PAD)
        .py(18.0)
        .gap(4.0)
        .child(
            text(format!("No {what} matches \u{201c}{query}\u{201d}"))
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
fn list_row(p: Paint, key: String, on: bool) -> El {
    let r = row()
        .key(key)
        .role("row")
        .w_full()
        .h(ROW_H)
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

fn task_list(s: &App, p: Paint) -> El {
    let list: Rc<Vec<Item>> = Rc::new(items(s));
    let mut head = row()
        .key("task-head")
        .w_full()
        .h(HEAD_H)
        .px(PAD)
        .center_y()
        .child(flex(ui::eyebrow(p, "task")))
        .child(row().w(COL_DIFFICULTY).child(ui::eyebrow(p, "level")))
        .child(
            row()
                .w(COL_ENGINE * ENGINE_MARKS.len() as f32)
                .child(ui::eyebrow(p, "engines")),
        );
    for (label, w) in [
        ("oracle", COL_CHECK),
        ("noop", COL_CHECK),
        ("mutants", COL_MUTANTS),
    ] {
        head = head.child(right(w, ui::eyebrow(p, label)));
    }
    let body = if list.is_empty() {
        no_match(p, "task", s.tasks.search.query())
    } else {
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
                        ROW_H,
                        move |_: &App, i| keys.get(i).map(Item::key).unwrap_or_default().into(),
                        move |s: &App, i| match rows.get(i) {
                            Some(Item::Suite(name)) => suite_row(s, p, name),
                            Some(Item::Task(id)) => match s.data.task(id) {
                                Some(t) => task_row(s, p, t),
                                None => el(),
                            },
                            None => el(),
                        },
                    )
                    .virtual_row_heights(move |_: &App, i| {
                        Some(match heights.get(i) {
                            Some(Item::Suite(_)) => SUITE_H,
                            _ => ROW_H,
                        })
                    }),
            );
        ui::scroller(p, viewport.scroll_edge_fade(ROW_H))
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

fn suite_row(s: &App, p: Paint, name: &str) -> El {
    let of = || s.data.tasks.iter().filter(|t| t.suite == name);
    let (n, sound) = (of().count(), of().filter(|t| t.sound()).count());
    let ink = if sound == n { p.muted() } else { p.text() };
    row()
        .key(format!("suite-{name}"))
        .w_full()
        .h(SUITE_H)
        .px(PAD)
        .pb(5.0)
        .gap(10.0)
        .items_end()
        .child(ui::eyebrow(p, name).color(p.muted()))
        .child(row().grow(1.0).min_w(0.0).pb(6.5).child(ui::hrule(p)))
        .child(
            text(format!(
                "{n} {}, {sound} sound",
                if n == 1 { "task" } else { "tasks" }
            ))
            .font(ui::fig(p, 11.0))
            .color(ink)
            .nowrap(),
        )
}

fn task_row(s: &App, p: Paint, t: &TaskInfo) -> El {
    let on = selected_task(s).is_some_and(|x| x.id == t.id);
    let (ink, muted, faint) = row_inks(p, on);
    let id = t.id.clone();
    let mut r = list_row(p, format!("task-{}", t.id), on)
        .label(t.id.clone())
        .on_press(move |s: &mut App| s.tasks.task = Some(id.clone()))
        .child(flex(
            text(t.id.clone())
                .font(if on {
                    ui::fig_strong(p, 12.5)
                } else {
                    ui::fig(p, 12.5)
                })
                .color(ink)
                .truncate(),
        ))
        .child(
            row().w(COL_DIFFICULTY).child(
                text(t.difficulty.clone())
                    .font(ui::sans(p, 12.0, 400.0))
                    .color(muted)
                    .truncate(),
            ),
        );
    for (engine, mark) in ENGINE_MARKS {
        let has = t.engines.iter().any(|e| e == engine);
        r = r.child(row().w(COL_ENGINE).child(figure(
            p,
            if has { mark } else { "·" },
            if has { muted } else { faint },
        )));
    }
    r.children(soundness(p, t, muted, faint))
}

/// The check triple in its three columns, or the one word that stands for it.
fn soundness(p: Paint, t: &TaskInfo, ink: Color, faint: Color) -> Vec<El> {
    let v = verdict(p);
    let whole = |child: El| vec![right(COL_CHECK * 2.0 + COL_MUTANTS, child)];
    if t.checking {
        return whole(
            row()
                .gap(7.0)
                .center_y()
                .child(ui::live_dot(v.live, 6.0))
                .child(figure(p, "checking", v.live)),
        );
    }
    if t.oracle.is_none() && t.noop.is_none() {
        return whole(figure(p, "not run", ink));
    }
    let reward = |got: Option<f64>, want: f64| match got {
        None => figure(p, "–", faint),
        Some(r) if r == want => figure(p, ui::rate(r), ink),
        Some(r) => figure(p, ui::rate(r), v.fail),
    };
    let (killed, total) = t.mutants;
    vec![
        right(COL_CHECK, reward(t.oracle, 1.0)),
        right(COL_CHECK, reward(t.noop, 0.0)),
        right(
            COL_MUTANTS,
            figure(
                p,
                format!("{killed}/{total}"),
                if killed == total { ink } else { v.warn },
            ),
        ),
    ]
}

/// A scrolling detail page, its position kept per item.
fn page(key: String) -> El {
    col()
        .key(key)
        .w_full()
        .h_full()
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .scroll_edge_fade(24.0)
}

const PAGE_TOP: f32 = 14.0;
const PAGE_GAP: f32 = 12.0;
/// A section's ruled head and the air under it.
const SECTION_HEAD_H: f32 = 34.0;
const RESULT_H: f32 = 21.0;

fn page_body() -> El {
    col()
        .key("page")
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

/// A command broken over two lines the way a shell accepts it.
fn command(p: Paint, key: &str, (head, flags): (String, String)) -> El {
    let src = if flags.is_empty() {
        head
    } else {
        format!("{head} \\\n  {flags}")
    };
    ui::code(p, key, &src, None, p.text())
}

fn task_detail(s: &App, p: Paint) -> El {
    let Some(t) = selected_task(s) else {
        return el().w_full().h_full();
    };
    let v = verdict(p);
    let engines = if t.engines.is_empty() {
        "any".to_owned()
    } else {
        t.engines.join(" ")
    };
    let head = col()
        .key("head")
        .w_full()
        .gap(6.0)
        .child(
            row()
                .key("title-row")
                .w_full()
                .gap(12.0)
                .center_y()
                .child(
                    text(t.id.clone())
                        .role("heading")
                        .level(2)
                        .font(ui::title(p, 18.0))
                        .color(p.text())
                        .truncate()
                        .selectable(true)
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                )
                .child(ui::keys(p, "run-task-cap", &["n"]))
                .child(
                    Button::new("Run")
                        .key("task-run")
                        .size(ButtonSize::Small)
                        .disabled(s.offline())
                        .on_press_tx(|s: &mut App, tx: &mut Tx| s.open_new_run(tx))
                        .build(p),
                ),
        )
        .child(
            text(t.description.clone())
                .font(ui::sans(p, 13.0, 400.0))
                .color(p.muted())
                .wrap()
                .w_full(),
        )
        .child(ui::tags(p, &t.tags));
    let facts = row()
        .key("facts")
        .w_full()
        .flex_wrap()
        .gap(26.0)
        .child(fact(p, "suite", t.suite.clone()))
        .child(fact(p, "level", t.difficulty.clone()))
        .child(fact(p, "timeout", minutes(t.timeout_secs)))
        .child(fact(p, "engines", engines))
        .child(fact(
            p,
            "checked",
            t.checked_unix.map_or_else(
                || "never".to_owned(),
                |at| format!("{} ago", ui::age(s.data.now_unix, at)),
            ),
        ));
    let mut body = col()
        .key("above")
        .w_full()
        .gap(PAGE_GAP)
        .child(head)
        .child(facts);
    if let Some((line, ink)) = trouble(t, v.warn, v.fail, p.muted()) {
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
        prose(p, "instruction-copy", &t.instruction),
    ));
    if !t.gates.is_empty() {
        let gates: Vec<String> = t.gates.iter().map(|g| gate_rule(s, t, g)).collect();
        body = body.child(ui::section(
            p,
            "gates",
            "verifier gates",
            Some(figure(p, t.gates.len().to_string(), p.muted())),
            ui::dotted(p, &gates, p.text()),
        ));
    }
    let run = run_parts(s, t);
    let run_lines = if run.1.is_empty() { 1.0 } else { 2.0 };
    // Where each result and each command ends, so the pane can be cut between two of them.
    let above = PAGE_TOP + s.tasks.above_h;
    let mut at = above + PAGE_GAP + SECTION_HEAD_H;
    let mut feet = Vec::new();
    for _ in 0..runs_of(s, &t.id).len().max(1) {
        at += RESULT_H;
        feet.push(at);
    }
    for lines in [run_lines, 1.0] {
        at += PAGE_GAP + SECTION_HEAD_H + 18.0 + 17.0 * lines;
        feet.push(at + 2.0);
    }
    let body = page_body()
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
            "run",
            Some(ui::keys(p, "run-cap", &["s"])),
            command(p, "run-code", run),
        ))
        .child(ui::section(
            p,
            "check-cmd",
            "check",
            Some(ui::keys(p, "check-cap", &["o"])),
            command(p, "check-code", check_parts(t)),
        ));
    let room = s.tasks.detail_h;
    let mut page = page(format!("task-detail-{}", t.id)).child(body);
    if room > 0.0 {
        page = page.h(ui::whole_rows(&feet, 0.0..above, room));
        if room > above {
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
fn trouble(t: &TaskInfo, warn: Color, fail: Color, quiet: Color) -> Option<(String, Color)> {
    let (killed, total) = t.mutants;
    if t.checking || t.sound() {
        return None;
    }
    if t.oracle.is_none() && t.noop.is_none() {
        return Some((
            "Never checked: nothing shows yet that the gates accept a right answer and reject a wrong one."
                .to_owned(),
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
    (killed < total).then(|| {
        let n = total - killed;
        let verb = if n == 1 { "survives" } else { "survive" };
        (
            format!("{n} of {total} mutants {verb}: the gates pass a known wrong answer."),
            warn,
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
    let v = verdict(p);
    let mut list = col().key("result-rows").w_full();
    for (_, r) in runs {
        let cell = r.cell(&t.id);
        let score = match cell.live_steps {
            Some(n) if cell.scored == 0 => row()
                .gap(6.0)
                .center_y()
                .child(ui::run_dot(p, s.offline(), 6.0))
                .child(figure(
                    p,
                    format!("step {n}"),
                    if s.offline() { p.muted() } else { v.live },
                )),
            _ if cell.scored == 0 => figure(p, "queued", p.muted()),
            _ => figure(
                p,
                format!("{}/{}", cell.passes, cell.scored),
                ui::heat(p, cell.rate()).0,
            ),
        };
        let (run_id, task_id) = (r.id.clone(), t.id.clone());
        list = list.child(
            interact::hover_row(row().key(format!("result-{}", r.id)), p, 0.0)
                .role("button")
                .label(format!("Open {} on {}", t.id, r.name))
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
                        text(r.name.clone())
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
                .child(
                    row().w(132.0).child(
                        text(r.model.clone())
                            .font(ui::fig(p, 11.5))
                            .color(p.muted())
                            .truncate(),
                    ),
                )
                .child(right(64.0, score))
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
        .child(row().w(COL_SCORE).child(ui::eyebrow(p, "score")))
        .child(flex(ui::eyebrow(p, "session")))
        .child(row().w(COL_DOMAIN).child(ui::eyebrow(p, "domain")))
        .child(right(COL_COUNT, ui::eyebrow(p, "retries")))
        .child(right(COL_COUNT, ui::eyebrow(p, "tools")))
        .child(right(COL_SUBAGENTS, ui::eyebrow(p, "subagents")))
        .child(right(COL_DURATION, ui::eyebrow(p, "length")))
        .child(right(COL_AGE, ui::eyebrow(p, "age")));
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
                .scroll_edge_fade(ROW_H)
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
                            ROW_H,
                            move |_: &App, i| {
                                keys.get(i)
                                    .map(|id| format!("session-{id}"))
                                    .unwrap_or_default()
                                    .into()
                            },
                            move |s: &App, i| match rows.get(i).and_then(|id| session(s, id)) {
                                Some(m) => session_row(s, p, m),
                                None => el(),
                            },
                        ),
                ),
        ))
}

fn session_row(s: &App, p: Paint, m: &MineSession) -> El {
    let sum = &m.summary;
    let on = selected_session(s).is_some_and(|x| x.summary.session_id == sum.session_id);
    let (ink, muted, _) = row_inks(p, on);
    let id = sum.session_id.clone();
    let mut r = list_row(p, format!("session-{id}"), on)
        .label(sum.title.clone())
        .on_press(move |s: &mut App| s.tasks.session = Some(id.clone()))
        .child(
            row()
                .w(COL_SCORE)
                .gap(9.0)
                .center_y()
                .child(
                    text(format!("{:.2}", sum.score))
                        .font(ui::fig_strong(p, 12.0))
                        .color(ink)
                        .nowrap(),
                )
                .child(ui::meter(p, sum.score, 30.0, 3.0, muted)),
        )
        .child(flex(
            text(sum.title.clone())
                .font(if on { p.strong() } else { p.row_title() })
                .color(ink)
                .truncate()
                .shrink()
                .min_w(0.0),
        ));
    if m.drafted.is_some() {
        r = r.child(row().pr(18.0).child(ui::word(p, "drafted", muted)));
    }
    let age = started_unix(m).map_or_else(|| "–".to_owned(), |at| ui::age(s.data.now_unix, at));
    r.child(
        row().w(COL_DOMAIN).child(
            text(m.domain.clone())
                .font(ui::sans(p, 12.0, 400.0))
                .color(muted)
                .truncate(),
        ),
    )
    .child(right(
        COL_COUNT,
        figure(p, ui::thousands(sum.retries), muted),
    ))
    .child(right(
        COL_COUNT,
        figure(p, ui::thousands(sum.tool_calls), muted),
    ))
    .child(right(
        COL_SUBAGENTS,
        figure(p, m.subagents.to_string(), muted),
    ))
    .child(right(
        COL_DURATION,
        figure(p, ui::dur_coarse(sum.duration_ms), muted),
    ))
    .child(right(COL_AGE, figure(p, age, muted)))
}

fn session_detail(s: &App, p: Paint) -> El {
    let Some(m) = selected_session(s) else {
        return el().w_full().h_full();
    };
    let sum = &m.summary;
    let id = sum.session_id.clone();
    let head = col()
        .key("head")
        .w_full()
        .gap(6.0)
        .child(
            text(sum.title.clone())
                .role("heading")
                .level(2)
                .font(ui::title(p, 18.0))
                .color(p.text())
                .wrap()
                .w_full()
                .selectable(true),
        )
        .child(
            text(format!(
                "~/.local/share/opencode/opencode.db · {}\n{}",
                sum.session_id,
                sum.directory.display()
            ))
            .font(ui::fig(p, 11.5))
            .color(p.muted())
            .wrap()
            .w_full()
            .selectable(true),
        );
    let why = ui::stat_strip(
        p,
        "why-stats",
        vec![
            ui::stat(p, "score", "score", &format!("{:.2}", sum.score), "", ""),
            ui::stat(p, "retries", "retries", &ui::thousands(sum.retries), "", ""),
            ui::stat(
                p,
                "tools",
                "tool calls",
                &ui::thousands(sum.tool_calls),
                "",
                "",
            ),
            ui::stat(p, "subs", "subagents", &m.subagents.to_string(), "", ""),
        ],
    );
    let why = col()
        .w_full()
        .gap(8.0)
        .child(why)
        .child(ui::tags(p, &sum.tags));
    let mut body = page_body()
        .child(head)
        .child(draft_action(s, p, m))
        .child(ui::section(p, "why", "why it ranks", None, why));
    if m.draft.trim().is_empty() {
        let line = if matches!(s.conn, Conn::Online { .. }) {
            "Waiting for tbd to distil this session."
        } else {
            "No prompt has been distilled."
        };
        body = body.child(text(line).font(ui::sans(p, 12.5, 400.0)).color(p.muted()));
    } else {
        body = body.child(ui::section(
            p,
            "distilled",
            "distilled instruction",
            None,
            prose(p, "distilled-copy", &m.draft),
        ));
    }
    if !m.errors.is_empty() {
        body = body.child(ui::section(
            p,
            "errors",
            "error signatures",
            Some(figure(p, m.errors.len().to_string(), p.muted())),
            signatures(p, &m.errors),
        ));
    }
    if !m.diffs.is_empty() {
        let mut files = col().w_full().gap(3.0);
        for d in &m.diffs {
            files = files.child(changed_file(p, d));
        }
        body = body.child(ui::section(
            p,
            "files",
            "files changed",
            Some(figure(p, m.diffs.len().to_string(), p.muted())),
            files,
        ));
    }
    // Mounted afresh for each session, so its first layout is the moment to fetch the rest.
    ui::scroller(
        p,
        page(format!("session-detail-{id}"))
            .on_layout(move |s: &mut App, _: [f32; 4]| load_session(s, &id))
            .child(body),
    )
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
                .color(verdict(p).fail)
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
    let (path, counts) = line.split_once("  ").unwrap_or((line, ""));
    let mut r = row().w_full().gap(12.0).child(
        text(path.to_owned())
            .font(ui::fig(p, 12.0))
            .color(p.text())
            .truncate()
            .grow(1.0)
            .shrink()
            .min_w(0.0),
    );
    let v = verdict(p);
    for n in counts.split_whitespace() {
        let ink = match n.as_bytes().first() {
            Some(b'+') => v.pass,
            Some(b'-') => v.fail,
            _ => p.muted(),
        };
        r = r.child(right(32.0, figure(p, n.replace('-', "\u{2212}"), ink)));
    }
    r
}

/// The one thing to do with a session, or where it went once done.
fn draft_action(s: &App, p: Paint, m: &MineSession) -> El {
    let Some(path) = &m.drafted else {
        return row()
            .key("draft-action")
            .gap(10.0)
            .center_y()
            .child(ui::primary(
                p,
                Button::new("Draft task")
                    .key("draft-task")
                    .size(ButtonSize::Small)
                    .disabled(s.offline())
                    .on_press_tx(|s: &mut App, tx: &mut Tx| draft_selected(s, tx)),
            ))
            .child(ui::keys(p, "draft-cap", &["↵"]));
    };
    col()
        .key("drafted")
        .w_full()
        .gap(4.0)
        .child(ui::eyebrow(p, "drafted to"))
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
                .gap(10.0)
                .center_y()
                .child(
                    Button::new("Copy path")
                        .key("copy-draft")
                        .size(ButtonSize::Small)
                        .on_press_tx(|s: &mut App, tx: &mut Tx| copy_draft_path(s, tx))
                        .build(p),
                )
                .child(ui::keys(p, "copy-cap", &["s"])),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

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
