//! The cockpit's state, its keys, and the window every workspace is drawn in.

use std::cell::Cell;
use std::sync::OnceLock;
use std::time::Duration;

use rune::{El, Key, KeyEvent, Tx, Waker, col, el, icon, row, text};
use rune_ui::{
    Button, ButtonSize, ChordState, ConfirmState, DirectionTheme, EmptyState, Paint, SidebarState,
    Tickable, Toast, WorkspaceState, icons, interact, nav_group,
};
use tb_core::{RunStatus, TrialStatus};

use crate::client::{self, Bridge, Req};
use crate::data::Dataset;
use crate::picker::NewRun;
use crate::theme::verdict;
use crate::views::{self, Hint, diff, engines, pareto, runs, tasks, trajectory};
use crate::{demo, overlays, preferences, settings, ui};

pub const WINDOW: (f32, f32) = (1440.0, 900.0);
pub const MIN: (f32, f32) = (720.0, 480.0);
pub const DEFAULT_DAEMON: &str = "http://127.0.0.1:4740";
const SIDEBAR_W: f32 = 212.0;
/// Under this window width the sidebar draws in to a rail of icons.
const RAIL_AT: f32 = 1100.0;
const RAIL_W: f32 = 52.0;
/// The air rune-ui's desktop shell keeps over a full-bleed pane.
pub(crate) const SHELL_TOP: f32 = 8.0;
const BANNER_H: f32 = 34.0;
const HINTS_H: f32 = 28.0;
const START_TBD: &str = "systemctl --user start tbd";
const FIRST_RUN: &str = "tb run @systems-hard --oracle";
/// How often a running demo trial opens a step or fills one in.
const DEMO_STEP_SECS: f64 = 0.7;
/// A connection attempt shows nothing for this long, so a fast daemon never flashes a ghost.
pub const GHOST_DELAY: f64 = 0.2;

/// What the command line asked for, read once in `main` before the window exists.
#[derive(Clone, Debug, Default)]
pub struct Launch {
    pub workspace: Option<View>,
    pub demo: bool,
    pub messy: bool,
    pub dark: Option<bool>,
    pub daemon: Option<String>,
    pub direction: Option<DirectionTheme>,
}

pub static LAUNCH: OnceLock<Launch> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum View {
    Runs,
    Trajectory,
    Pareto,
    Diff,
    Tasks,
    Engines,
}

impl View {
    pub const ALL: [View; 6] = [
        Self::Runs,
        Self::Trajectory,
        Self::Pareto,
        Self::Diff,
        Self::Tasks,
        Self::Engines,
    ];

    pub const fn title(self) -> &'static str {
        match self {
            Self::Runs => "Runs",
            Self::Trajectory => "Trajectory",
            Self::Pareto => "Pareto",
            Self::Diff => "Diff Lab",
            Self::Tasks => "Tasks & Mine",
            Self::Engines => "Engines",
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::Runs => "runs",
            Self::Trajectory => "trajectory",
            Self::Pareto => "pareto",
            Self::Diff => "diff",
            Self::Tasks => "tasks",
            Self::Engines => "engines",
        }
    }

    pub const fn digit(self) -> char {
        match self {
            Self::Runs => '1',
            Self::Trajectory => '2',
            Self::Pareto => '3',
            Self::Diff => '4',
            Self::Tasks => '5',
            Self::Engines => '6',
        }
    }

    /// The second key of `g`.
    pub const fn chord(self) -> char {
        match self {
            Self::Runs => 'r',
            Self::Trajectory => 't',
            Self::Pareto => 'p',
            Self::Diff => 'd',
            Self::Tasks => 'm',
            Self::Engines => 'e',
        }
    }

    pub fn from_key(key: &str) -> Option<View> {
        Self::ALL.into_iter().find(|v| v.key() == key)
    }

    pub fn icon(self) -> &'static rune::Icon {
        match self {
            Self::Runs => &icons::LAYERS,
            Self::Trajectory => &icons::TERMINAL,
            Self::Pareto => &icons::CHART,
            Self::Diff => &icons::LAYOUT_RIGHT,
            Self::Tasks => &icons::FOLDER,
            Self::Engines => &icons::MONITOR,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Dialog {
    Shortcuts,
    Settings,
    NewRun,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Conn {
    /// The built-in fixture; no daemon involved.
    Demo,
    Connecting {
        since: f64,
    },
    Online {
        version: String,
    },
    Offline {
        attempt: u32,
        error: String,
        retry_secs: f64,
    },
}

/// Where the workspaces are listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavForm {
    /// A strip along the top, under 800 points.
    Top,
    /// Icons alone, down the side.
    Rail,
    Sidebar,
    /// Put away with Ctrl+B.
    Hidden,
}

/// A key with no command modifier held, with the vi keys folded onto the arrows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Press {
    Up,
    Down,
    Left,
    Right,
    Enter,
    Esc,
    Home,
    End,
    Tab,
    Char(char),
}

pub fn press_of(ev: &KeyEvent) -> Option<Press> {
    if ev.mods.cmd || ev.mods.ctrl || ev.mods.alt {
        return None;
    }
    Some(match &ev.key {
        Key::Up => Press::Up,
        Key::Down => Press::Down,
        Key::Left => Press::Left,
        Key::Right => Press::Right,
        Key::Enter => Press::Enter,
        Key::Escape => Press::Esc,
        Key::Home => Press::Home,
        Key::End => Press::End,
        Key::Tab => Press::Tab,
        Key::Text(t) => {
            let mut chars = t.chars();
            let c = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            match c {
                'j' => Press::Down,
                'k' => Press::Up,
                'h' => Press::Left,
                'l' => Press::Right,
                'G' => Press::End,
                c => Press::Char(c),
            }
        }
        _ => return None,
    })
}

pub const HARNESSES: [&str; 6] = ["opencode", "claude-code", "codex", "pi", "oracle", "custom"];
pub const ENGINES: [&str; 6] = ["docker", "local-ns", "modal", "ssh", "plugin", "harbor"];
pub const ATTEMPTS: [u32; 4] = [1, 3, 5, 10];

pub struct App {
    pub ws: WorkspaceState,
    pub settings: settings::State,
    prior_defaults: Option<settings::Defaults>,
    preferences: preferences::Store,
    waker: Option<Waker>,
    pub view: View,
    /// Where `Esc` returns to.
    pub back: Vec<View>,
    pub dialog: Option<Dialog>,
    pub keys_page: usize,
    pub chord: ChordState,
    pub cancel: ConfirmState,
    pub resume: ConfirmState,
    /// Wait for the first batch of details, unless the user chooses a run sooner.
    initial_selection: bool,
    pub new_run: NewRun,

    pub data: Dataset,
    /// Started on the fixture (`--demo` or a scene): no daemon is ever contacted.
    pub fixture: bool,
    pub conn: Conn,
    pub daemon: String,
    pub bridge: Option<Bridge>,
    /// The window clock at the last key or poll, in seconds.
    pub now: f64,
    /// The window's size in points as of the last build, for responsive layout.
    pub win: Cell<(f32, f32)>,
    next_demo_step: f64,
    /// Runs whose trials have been asked for, so each is asked for once.
    requested: std::collections::BTreeSet<String>,

    pub runs: runs::State,
    pub traj: trajectory::State,
    pub pareto: pareto::State,
    pub diff: diff::State,
    pub tasks: tasks::State,
    pub engines: engines::State,
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

impl App {
    pub fn new() -> Self {
        let launch = LAUNCH.get().cloned().unwrap_or_default();
        Self::with(launch)
    }

    #[cfg(test)]
    pub fn demo() -> Self {
        Self::with(Launch {
            demo: true,
            ..Launch::default()
        })
    }

    pub fn with(launch: Launch) -> Self {
        let preferences = preferences::Store::load(!launch.demo && !cfg!(test));
        let saved = &preferences.current;
        let mut ws = WorkspaceState::new(
            launch.direction.unwrap_or_else(|| saved.direction()),
            launch.dark.unwrap_or(saved.dark),
        );
        ws.sidebar = SidebarState::new(SIDEBAR_W);
        ws.density = saved.density();
        let daemon = launch
            .daemon
            .or_else(|| std::env::var("TB_DAEMON").ok().filter(|v| !v.is_empty()))
            .unwrap_or_else(|| saved.endpoint.clone());
        let mut app = Self {
            ws,
            settings: settings::State::new(saved.defaults.clone(), daemon.clone()),
            prior_defaults: None,
            preferences,
            waker: None,
            view: launch.workspace.unwrap_or(View::Runs),
            back: Vec::new(),
            dialog: None,
            keys_page: 0,
            chord: ChordState::new("g"),
            cancel: ConfirmState::default(),
            resume: ConfirmState::default(),
            initial_selection: true,
            new_run: NewRun::default(),
            data: Dataset::default(),
            fixture: launch.demo || launch.messy,
            conn: Conn::Connecting { since: 0.0 },
            daemon: daemon.trim_end_matches('/').to_owned(),
            bridge: None,
            now: 0.0,
            win: Cell::new(WINDOW),
            next_demo_step: DEMO_STEP_SECS,
            requested: std::collections::BTreeSet::new(),
            runs: runs::State::default(),
            traj: trajectory::State::default(),
            pareto: pareto::State::default(),
            diff: diff::State::default(),
            tasks: tasks::State::default(),
            engines: engines::State::default(),
        };
        if launch.messy {
            app.load_fixture(demo::messy());
        } else if launch.demo {
            app.load_demo();
        }
        app.apply_display();
        app.new_run.apply_defaults(&app.settings.defaults);
        app
    }

    fn apply_display(&mut self) {
        let saved = &self.preferences.current;
        self.runs.metric = saved.metric;
        self.traj.wrap = saved.wrap;
        self.traj.wall_time = saved.wall_time;
        self.traj.preview_lines = self.settings.defaults.preview_lines;
        self.pareto.x_axis = self.settings.defaults.x_axis;
        self.pareto.log = self.settings.defaults.log;
        self.engines
            .set_interval(Duration::from_secs(self.settings.defaults.poll_secs.into()));
    }

    /// Swaps in the built-in fixture and points every workspace at something worth seeing.
    pub fn load_demo(&mut self) {
        self.load_fixture(demo::dataset());
    }

    pub fn load_fixture(&mut self, data: Dataset) {
        self.data = data;
        self.conn = Conn::Demo;
        self.bridge = None;
        self.cancel.disarm();
        self.resume.disarm();
        self.runs = runs::State::default();
        self.traj = trajectory::State::default();
        self.diff = diff::State::default();
        self.initial_selection = true;
        self.finish_initial_selection();
        self.settle();
        self.apply_display();
    }

    pub fn finish_initial_selection(&mut self) {
        if !self.initial_selection || self.data.runs.is_empty() {
            return;
        }
        let runs = &self.data.runs;
        let index = runs
            .iter()
            .position(|r| r.live())
            .or_else(|| {
                runs.iter().position(|r| {
                    r.trials.iter().any(|t| t.passed())
                        || (r.trials.is_empty() && r.archived_passes > 0)
                })
            })
            .unwrap_or(0);
        self.select_run(index);
        runs::reconcile(self);
        // Parallel detail fetches may have exposed a smoke test before the sweep.
        if self.traj.run.is_none() {
            self.traj.trial = self.initial_trial();
        }
    }

    fn initial_trial(&self) -> Option<(usize, usize)> {
        self.data
            .runs
            .iter()
            .enumerate()
            .flat_map(|(i, r)| {
                r.trials.iter().enumerate().map(move |(j, t)| {
                    let rank = match t.rec.status {
                        TrialStatus::Failed if !r.live() => 0,
                        TrialStatus::Errored | TrialStatus::TimedOut => 1,
                        _ if t.live() => 2,
                        _ if t.scored() => 3,
                        _ => 4,
                    };
                    (rank, i, j)
                })
            })
            .min()
            .map(|(_, i, j)| (i, j))
    }

    /// Keeps every selection inside the data after it changes under them.
    pub fn settle(&mut self) {
        let n = self.data.runs.len();
        self.runs.run = self.runs.run.min(n.saturating_sub(1));
        if !self.initial_selection {
            runs::reconcile(self);
        }
        // A run picked in the trajectory rail is waiting on its rollouts; nothing else opens.
        if n > 0 && self.traj.trial.is_none() && self.traj.run.is_none() {
            self.traj.trial = self.initial_trial();
        }
        diff::settle(self);
    }

    pub fn setup(&mut self, waker: Waker) {
        if !self.fixture {
            self.waker = Some(waker.clone());
            self.bridge = Some(Bridge::start_with_interval(
                self.daemon.clone(),
                waker,
                Duration::from_secs(self.settings.defaults.poll_secs.into()),
            ));
        }
    }

    pub fn reconnect(&mut self, endpoint: String, tx: &mut Tx) {
        let Some(waker) = self.waker.clone() else {
            self.toast(Toast::new("Demo fixture: no daemon connection"), tx);
            return;
        };
        let Some(endpoint) = preferences::endpoint(&endpoint) else {
            self.toast(
                Toast::new("Enter an HTTP(S) endpoint without credentials or query parameters"),
                tx,
            );
            return;
        };
        self.daemon.clone_from(&endpoint);
        self.preferences.set_endpoint(endpoint);
        self.bridge = None;
        self.requested.clear();
        self.initial_selection = true;
        self.data = Dataset::default();
        self.runs = runs::State::default();
        self.traj = trajectory::State::default();
        self.tasks = tasks::State::default();
        self.diff = diff::State::default();
        self.pareto = pareto::State::default();
        self.engines = engines::State::default();
        self.new_run = NewRun::default();
        self.new_run.apply_defaults(&self.settings.defaults);
        self.cancel.disarm();
        self.resume.disarm();
        self.apply_display();
        self.conn = Conn::Connecting { since: self.now };
        self.setup(waker);
        self.toast(Toast::new("Reconnecting to tbd"), tx);
    }

    pub fn nav_form(&self) -> NavForm {
        let (w, _) = self.win.get();
        if w < rune_ui::ShellLayout::COMPACT_NAV_WIDTH {
            NavForm::Top
        } else if !self.ws.sidebar.open {
            NavForm::Hidden
        } else if w < RAIL_AT {
            NavForm::Rail
        } else {
            NavForm::Sidebar
        }
    }

    /// Width in points of the pane a workspace draws in: the window less the navigation.
    pub fn pane_w(&self) -> f32 {
        let (w, _) = self.win.get();
        let nav = match self.nav_form() {
            NavForm::Top | NavForm::Hidden => 0.0,
            NavForm::Rail => RAIL_W,
            NavForm::Sidebar => self.ws.sidebar.width,
        };
        (w - nav).max(0.0)
    }

    /// Height in points of that pane: the window less the hint bar, the shell's own air or top
    /// bar, and the offline banner.
    pub fn pane_h(&self) -> f32 {
        let top = match self.nav_form() {
            NavForm::Top => 2.0 * SHELL_TOP + self.ws.density.metrics().row_h_compact + 1.0,
            _ => SHELL_TOP,
        };
        let banner = if self.offline() { BANNER_H + 1.0 } else { 0.0 };
        (self.win.get().1 - HINTS_H - top - banner).max(0.0)
    }

    /// The daemon went away: what is on screen is its last snapshot, and nothing can be changed.
    pub fn offline(&self) -> bool {
        matches!(self.conn, Conn::Offline { .. })
    }

    pub fn say_offline(&mut self, tx: &mut Tx) {
        self.toast(
            Toast::new("tbd is offline").description("Start it with systemctl --user start tbd"),
            tx,
        );
    }

    /// Puts `what` on the clipboard and says so.
    pub fn copy(&mut self, what: String, tx: &mut Tx) {
        tx.copy(what.clone());
        self.toast(Toast::new("Copied").description(what), tx);
    }

    /// Whether the workspace is standing empty for want of a run.
    pub fn vacant(&self) -> bool {
        self.data.runs.is_empty()
            && matches!(
                self.view,
                View::Runs | View::Trajectory | View::Pareto | View::Diff
            )
    }

    /// The command an empty workspace suggests.
    pub fn suggested(&self) -> Option<&'static str> {
        if !self.vacant() {
            return None;
        }
        match self.conn {
            Conn::Connecting { .. } => None,
            Conn::Offline { .. } => Some(START_TBD),
            Conn::Demo | Conn::Online { .. } => Some(FIRST_RUN),
        }
    }

    pub fn is_demo(&self) -> bool {
        self.conn == Conn::Demo
    }

    pub fn go(&mut self, view: View) {
        if self.view != view {
            self.back.push(self.view);
            if self.back.len() > 16 {
                self.back.remove(0);
            }
            self.view = view;
            self.cancel.disarm();
            self.resume.disarm();
        }
    }

    pub fn toast(&mut self, toast: Toast, tx: &mut Tx) {
        self.ws.toasts.push(toast, tx);
    }

    pub fn send(&self, req: Req) {
        if let Some(b) = &self.bridge {
            b.send(req);
        }
    }

    pub fn set_dark(&mut self, dark: bool, tx: &mut Tx) {
        if dark != self.ws.is_dark() {
            self.ws.toggle_dark(tx);
        }
    }

    /// Selects a run. A cancel waiting for its second press was about the run before it.
    pub fn select_run(&mut self, run: usize) {
        self.initial_selection = false;
        if self.runs.run != run {
            self.runs.run = run;
            self.cancel.disarm();
            self.resume.disarm();
        }
    }

    /// Direct navigation (palette, sidebar, launch) must not land behind an old filter.
    pub fn reveal_run(&mut self, run: usize) {
        self.select_run(run);
        let metric = self.runs.metric;
        self.runs = runs::State::default();
        self.runs.metric = metric;
        self.runs.run = run;
        runs::reveal(self);
        self.go(View::Runs);
    }

    pub fn step_theme(&mut self, by: isize) {
        crate::theme::step(&mut self.ws, by);
    }

    /// Opens one attempt in the Trajectory Inspector.
    pub fn open_trial(&mut self, run: usize, trial: usize, tx: &mut Tx) {
        let Some(t) = self.data.runs.get(run).and_then(|r| r.trials.get(trial)) else {
            return;
        };
        if !t.steps_loaded {
            self.send(Req::LoadTrial(t.rec.trial_id.clone()));
        }
        let live = t.live();
        self.traj
            .open(run, trial, live && self.settings.defaults.follow);
        self.go(View::Trajectory);
        tx.instant();
    }

    /// `d`: keep the selected run as candidate and maximize shared evidence.
    pub fn compare_previous(&mut self, tx: &mut Tx) {
        let b = self.runs.run;
        match diff::best_peer(&self.data, b) {
            Some(a) => {
                self.diff.set(a, b);
                self.go(View::Diff);
            }
            None => self.toast(Toast::new("No other scored run shares these tasks"), tx),
        }
    }

    pub fn refresh(&mut self, tx: &mut Tx) {
        match &self.conn {
            Conn::Demo => self.toast(Toast::new("Demo fixture is current"), tx),
            Conn::Offline { .. } | Conn::Connecting { .. } => {
                self.send(Req::Refresh);
                self.toast(Toast::new("Reconnecting to tbd"), tx);
            }
            Conn::Online { .. } => {
                self.send(Req::Refresh);
                self.toast(Toast::new("Refreshing from tbd"), tx);
            }
        }
    }

    /// `n`: the sheet, on the task selected in Tasks & Mine, else on what it last held.
    pub fn open_new_run(&mut self, tx: &mut Tx) {
        match tasks::run_target(self) {
            Some(id) => self.open_new_run_for(&id, tx),
            None => {
                self.show_new_run(tx);
            }
        }
    }

    /// The sheet with exactly one task chosen.
    pub fn open_new_run_for(&mut self, task: &str, tx: &mut Tx) {
        if self.show_new_run(tx) {
            self.new_run.only_task(task);
            tx.scroll_into_view_in(overlays::PICK_ROWS, overlays::pick_key(task));
        }
    }

    pub fn open_dialog(&mut self, dialog: Dialog) -> bool {
        if self.dialog.is_some()
            || !self.ws.open_modal(
                "dialog",
                "nav-commands",
                rune_ui::layers::ModalScope::Window,
            )
        {
            return false;
        }
        self.chord.cancel();
        self.cancel.disarm();
        self.resume.disarm();
        if dialog == Dialog::Settings {
            self.settings.prepare();
            self.prior_defaults = Some(self.settings.defaults.clone());
        } else if dialog == Dialog::Shortcuts {
            self.keys_page = match self.view {
                View::Runs => 0,
                View::Trajectory => 1,
                _ => 2,
            };
        }
        self.dialog = Some(dialog);
        true
    }

    pub fn close_dialog(&mut self, tx: &mut Tx) {
        self.ws
            .close_modal::<App>("dialog", tx, |_| "nav-commands".into());
        if self.dialog.take() == Some(Dialog::Settings) {
            if let Some(old) = self.prior_defaults.take() {
                let d = &self.settings.defaults;
                if (old.k, old.concurrency, old.timeout, old.notify)
                    != (d.k, d.concurrency, d.timeout, d.notify)
                    || old.engine != d.engine
                    || old.harness != d.harness
                    || old.model != d.model
                {
                    self.new_run.apply_defaults(d);
                }
            }
            self.engines
                .set_interval(Duration::from_secs(self.settings.defaults.poll_secs.into()));
        }
        tx.blur();
    }

    fn show_new_run(&mut self, tx: &mut Tx) -> bool {
        if self.offline() {
            self.say_offline(tx);
            return false;
        }
        if !self.open_dialog(Dialog::NewRun) {
            return false;
        }
        self.new_run.seed(&self.data);
        tx.focus_when_shown(overlays::FILTER_INPUT, false);
        true
    }

    /// Launches what the new-run sheet describes.
    pub fn launch(&mut self, tx: &mut Tx) {
        if !self.new_run.check() {
            // The keyboard goes to the field that has to change.
            tx.focus_when_shown(self.new_run.error_input(), false);
            return;
        }
        if self.offline() {
            self.say_offline(tx);
            return;
        }
        // What was typed as a selector is part of the selection the sheet reopens on.
        self.new_run.keep_typed(&self.data);
        let cmd = self.new_run.command();
        self.close_dialog(tx);
        if self.is_demo() {
            self.toast(
                Toast::new("Demo fixture: nothing launched").description(cmd),
                tx,
            );
            return;
        }
        let spec = self.new_run.spec();
        self.send(Req::Launch(Box::new(spec)));
        self.toast(Toast::new("Launching run").description(cmd), tx);
    }

    pub fn can_resume(&self) -> bool {
        self.data.runs.get(self.runs.run).is_some_and(|run| {
            matches!(run.status, RunStatus::Cancelled | RunStatus::Failed)
                && (run.trials.is_empty() || run.trials.iter().any(|t| !t.passed()))
        })
    }

    pub fn resume_selected(&mut self, tx: &mut Tx) {
        if !self.can_resume() || self.offline() {
            self.resume.disarm();
            if self.offline() {
                self.say_offline(tx);
            }
            return;
        }
        self.cancel.disarm();
        self.initial_selection = false;
        if !self.resume.press(tx.clock(), tx) {
            return;
        }
        let id = self.data.runs[self.runs.run].id.clone();
        if self.is_demo() {
            self.toast(Toast::new("Demo fixture: no trials restarted"), tx);
        } else {
            self.send(Req::ResumeRun(id.clone()));
            self.toast(Toast::new("Resume requested").description(id), tx);
        }
    }

    /// `x`: the first press asks, the second cancels.
    pub fn press_cancel(&mut self, tx: &mut Tx) {
        let Some(run) = self.data.runs.get(self.runs.run) else {
            return;
        };
        if !run.live() {
            let line = format!("{} is not running", run.id);
            self.cancel.disarm();
            self.toast(Toast::new(line), tx);
            return;
        }
        if self.offline() {
            self.cancel.disarm();
            self.say_offline(tx);
            return;
        }
        self.initial_selection = false;
        self.resume.disarm();
        let now = tx.clock();
        if self.cancel.press(now, tx) {
            self.cancel_selected(tx);
        }
    }

    pub fn cancel_selected(&mut self, tx: &mut Tx) {
        let demo = self.is_demo();
        let Some(run) = self.data.runs.get_mut(self.runs.run) else {
            return;
        };
        let id = run.id.clone();
        if !demo {
            self.send(Req::Cancel(id.clone()));
            self.toast(Toast::new("Cancellation requested").description(id), tx);
            return;
        }
        let mut stopped = 0;
        for t in &mut run.trials {
            if !t.rec.status.is_terminal() {
                t.rec.status = TrialStatus::Cancelled;
                stopped += 1;
            }
        }
        run.status = RunStatus::Cancelled;
        demo::sync_workers(&mut self.data);
        self.toast(
            Toast::new(format!("Cancelled {id}"))
                .description(format!("{stopped} demo trials stopped.")),
            tx,
        );
    }

    /// Frame hook: daemon messages, the demo's live stream, and timers.
    pub fn poll(&mut self, now: f64, tx: &mut Tx) -> bool {
        self.now = now;
        let mut changed = self.ws.tick(now, tx, &mut []) | self.ws.layers.tick(now, tx);
        changed |= match self.dialog {
            Some(Dialog::Settings) => self.settings.tick(tx),
            Some(Dialog::NewRun) => self.new_run.tick(tx),
            None if self.view == View::Tasks => self.tasks.tick(tx),
            None if self.view == View::Diff => self.diff.tick(tx),
            _ => false,
        };
        self.settings.defaults.x_axis = self.pareto.x_axis;
        self.settings.defaults.log = self.pareto.log;
        self.preferences.update(
            &self.ws,
            &self.settings.defaults,
            &self.traj,
            self.runs.metric,
            now,
            tx,
        );
        changed |= self.cancel.tick(now);
        changed |= self.resume.tick(now);
        while let Some(msg) = self.bridge.as_ref().and_then(Bridge::try_recv) {
            client::apply(self, msg, tx);
            changed = true;
        }
        changed |= trajectory::find::tick(self, now, tx);
        if !self.fixture {
            changed |= self.keep_current(tx);
        }
        if let Conn::Connecting { since } = self.conn
            && now - since < GHOST_DELAY + 0.05
        {
            tx.wake_after(Duration::from_millis(250));
        }
        if self.is_demo() && self.data.runs.iter().any(|r| r.live()) {
            if now >= self.next_demo_step {
                self.next_demo_step = now + DEMO_STEP_SECS;
                changed |= self.demo_tick(tx);
                demo::sync_workers(&mut self.data);
            }
            tx.wake_at(self.next_demo_step);
        }
        changed
    }

    /// Against a daemon: ages advance with the wall clock, and a run whose trials were never
    /// fetched is fetched the first time it is looked at.
    fn keep_current(&mut self, tx: &mut Tx) -> bool {
        if !matches!(self.conn, Conn::Online { .. }) {
            return false;
        }
        let mut changed = false;
        let now = chrono::Utc::now().timestamp();
        // A live attempt's clock is read to the second; ages only to the half minute.
        let live = self.data.runs.iter().any(|r| r.live());
        let beat = if live { 1 } else { 30 };
        if now / beat != self.data.now_unix / beat {
            self.data.now_unix = now;
            changed = true;
        }
        tx.wake_after(Duration::from_secs(beat as u64));
        if self.view == View::Engines {
            if self.engines.ask(self.now) {
                self.send(Req::LoadEngines);
            }
            tx.wake_at(self.engines.due());
        }
        let wanted = [Some(self.runs.run), Some(self.diff.a), Some(self.diff.b)];
        for i in wanted.into_iter().flatten() {
            if let Some(run) = self.data.runs.get(i)
                && run.trials.is_empty()
                && self.requested.insert(run.id.clone())
            {
                self.send(Req::LoadRun(run.id.clone()));
            }
        }
        changed
    }

    /// One beat of the fixture's running run: each live attempt takes a step, and finishes
    /// when its script runs out.
    fn demo_tick(&mut self, tx: &mut Tx) -> bool {
        let mut changed = false;
        for ri in 0..self.data.runs.len() {
            if !self.data.runs[ri].live() {
                continue;
            }
            for ti in 0..self.data.runs[ri].trials.len() {
                if !self.data.runs[ri].trials[ti].live() {
                    continue;
                }
                // As a harness does: a step opens empty, then is filled in under the same id.
                let trial = &mut self.data.runs[ri].trials[ti];
                let opened = trial.steps.last().is_some_and(crate::data::step_blank);
                if opened {
                    trial.steps.pop();
                }
                let run = &self.data.runs[ri];
                match demo::next_live_step(run, &run.trials[ti]) {
                    Some(step) if opened => {
                        let t = &mut self.data.runs[ri].trials[ti];
                        t.rec.agent_ms += (2.0 * DEMO_STEP_SECS * 1000.0) as u64;
                        t.rec.cost_usd *= 1.0 + 1.0 / (t.steps.len().max(1) as f64);
                        t.steps.push(step);
                    }
                    Some(step) => self.data.runs[ri].trials[ti].steps.push(tb_core::AtifStep {
                        step_id: step.step_id,
                        timestamp: step.timestamp,
                        source: step.source,
                        message: serde_json::Value::String(String::new()),
                        ..Default::default()
                    }),
                    None => demo::finish_live(&mut self.data.runs[ri].trials[ti]),
                }
                changed = true;
                if self.traj.trial == Some((ri, ti)) {
                    trajectory::on_stream(self, tx);
                }
            }
        }
        changed
    }
}

pub fn poll(s: &mut App, now: f64, tx: &mut Tx) -> bool {
    s.poll(now, tx)
}

pub fn setup(s: &mut App, waker: Waker) {
    s.setup(waker);
}

fn is_ctrl(ev: &KeyEvent, c: char) -> bool {
    ev.is_command(c)
        || ((ev.mods.ctrl || ev.mods.cmd)
            && matches!(&ev.key, Key::Text(t) if t.len() == 1 && t.eq_ignore_ascii_case(&c.to_string())))
}

pub fn on_key(s: &mut App, ev: &KeyEvent, tx: &mut Tx) -> bool {
    s.now = tx.clock();
    let bare = !ev.mods.shift && !ev.mods.alt;

    if ev.key == Key::Escape && s.dialog.is_some() {
        s.close_dialog(tx);
        return true;
    }
    if s.dialog == Some(Dialog::Shortcuts) {
        match press_of(ev) {
            Some(Press::Right | Press::Left) => {
                let n = overlays::SHORTCUTS.len();
                let by = if press_of(ev) == Some(Press::Left) {
                    n - 1
                } else {
                    1
                };
                s.keys_page = (s.keys_page + by) % n;
                tx.scroll_to_instant("modal-body", 0., 0.);
            }
            Some(Press::Down) => tx.scroll_page("modal-body", 1),
            Some(Press::Up) => tx.scroll_page("modal-body", -1),
            Some(Press::Home) => tx.scroll_to_instant("modal-body", 0., 0.),
            Some(Press::End) => tx.scroll_to_bottom_instant("modal-body"),
            Some(Press::Char('?')) => s.close_dialog(tx),
            _ => return false,
        }
        return true;
    }
    if s.ws.palette.is_open() && ev.key == Key::Escape {
        if !s.ws.palette.pop_step() {
            s.ws.palette.close();
            tx.blur();
        }
        return true;
    }
    if is_ctrl(ev, 'k') && bare {
        s.chord.cancel();
        if s.dialog.is_none() {
            s.ws.palette.toggle();
            if !s.ws.palette.is_open() {
                tx.blur();
            }
            tx.instant();
        }
        return true;
    }
    // A sheet or the palette owns its keys; both close on Esc and hand focus back themselves.
    if s.dialog == Some(Dialog::NewRun) && ev.key == Key::Enter && (ev.mods.ctrl || ev.mods.cmd) {
        s.launch(tx);
        return true;
    }
    // The task list answers the arrows and Space whenever no field is being typed in; the
    // filter field hands them over itself.
    if s.dialog == Some(Dialog::NewRun) && !s.ws.palette.is_open() {
        let typing = tx.focused() == Some(overlays::FILTER_INPUT);
        return (typing || tx.focused().is_none()) && overlays::on_list_key(s, ev, tx, typing);
    }
    if s.ws.palette.is_open() || s.dialog.is_some() {
        return false;
    }
    if (is_ctrl(ev, 'b') || is_ctrl(ev, '\\')) && bare {
        s.ws.sidebar.toggle();
        return true;
    }
    // Typing: only Esc is ours, and it always gives the keyboard back to the workspace.
    if tx.text_focused() {
        if ev.key == Key::Escape {
            tx.blur();
            views::on_key(s, Press::Esc, tx);
            return true;
        }
        return false;
    }

    if s.chord.active {
        if ev.key == Key::Escape {
            s.chord.cancel();
            return true;
        }
        if let Some(c) = s.chord.consume(ev) {
            if let Some(v) = View::ALL
                .into_iter()
                .find(|v| v.chord() == c.to_ascii_lowercase())
            {
                s.go(v);
            }
            return true;
        }
    }

    if s.view == View::Trajectory && views::trajectory::on_raw_key(s, ev, tx) {
        return true;
    }
    let Some(press) = press_of(ev) else {
        return false;
    };
    if press == Press::Esc {
        tx.blur();
        if s.cancel.disarm() | s.resume.disarm() {
            return true;
        }
    }
    // Never change the theme when a trace or comparison has no adjacent rollout.
    if matches!(s.view, View::Trajectory | View::Diff) && matches!(press, Press::Char('[' | ']')) {
        views::on_key(s, press, tx);
        return true;
    }
    match press {
        Press::Char(c @ '1'..='6') => {
            if let Some(v) = View::ALL.into_iter().find(|v| v.digit() == c) {
                tx.blur();
                s.go(v);
            }
        }
        Press::Char('g') => s.chord.arm(),
        Press::Char('t') => toggle_dark(s, tx),
        Press::Char('[') => s.step_theme(-1),
        Press::Char(']') => s.step_theme(1),
        Press::Char('?') => {
            s.open_dialog(Dialog::Shortcuts);
        }
        Press::Char(',') => {
            s.open_dialog(Dialog::Settings);
        }
        Press::Char('d') => s.compare_previous(tx),
        Press::Char('r') => s.refresh(tx),
        Press::Char('n') => s.open_new_run(tx),
        Press::Char('R') if s.view == View::Runs => s.resume_selected(tx),
        Press::Char('x') => s.press_cancel(tx),
        Press::Char('c') if s.suggested().is_some() => copy_suggested(s, tx),
        other => {
            if views::on_key(s, other, tx) {
                return true;
            }
            return match other {
                Press::Esc => match s.back.pop() {
                    Some(v) => {
                        s.view = v;
                        true
                    }
                    None => false,
                },
                // Search lives with the trace: `/` from anywhere else goes there.
                Press::Char('/') => {
                    s.go(View::Trajectory);
                    views::on_key(s, Press::Char('/'), tx)
                }
                _ => false,
            };
        }
    }
    true
}

fn copy_suggested(s: &mut App, tx: &mut Tx) {
    if let Some(cmd) = s.suggested() {
        s.copy(cmd.to_owned(), tx);
    }
}

pub use crate::frame::view;

/// The open workspace, or what stands in for it while there is nothing to show.
pub(crate) fn workspace(s: &App, p: Paint) -> El {
    if s.vacant() {
        return vacant(s, p);
    }
    match s.view {
        View::Runs => runs::view(s, p),
        View::Trajectory => trajectory::view(s, p),
        View::Pareto => pareto::view(s, p),
        View::Diff => diff::view(s, p),
        View::Tasks => tasks::view(s, p),
        View::Engines => engines::view(s, p),
    }
}

/// No runs: say why, and give the one command or button that fixes it.
fn vacant(s: &App, p: Paint) -> El {
    let center = |inner: El| col().key("vacant").w_full().h_full().center().child(inner);
    match &s.conn {
        // Nothing at all until the delay has passed, then one quiet line.
        Conn::Connecting { since } => center(if s.now - since >= GHOST_DELAY {
            row()
                .gap(8.0)
                .center_y()
                .child(ui::live_dot(p.faint(), 6.0))
                .child(
                    text(format!("connecting to tbd at {}", strip_scheme(&s.daemon)))
                        .font(ui::fig(p, 12.0))
                        .color(p.muted())
                        .nowrap(),
                )
        } else {
            el()
        }),
        Conn::Offline { .. } => center(
            EmptyState::new("offline-empty", &icons::POWER, "Can’t reach tbd")
                .description(
                    "Check the address in Settings or start the local daemon. We’ll retry automatically.",
                )
                .action(
                    col()
                        .gap(12.0)
                        .center_y()
                        .child(suggestion(p, START_TBD))
                        .child(demo_button(p)),
                )
                .build(p),
        ),
        _ => center(
            EmptyState::new("no-runs", &icons::LAYERS, "No runs yet")
                .description(
                    "Check the bench against its own answers first: the oracle should score 1.0 on every task.",
                )
                .action(
                    col()
                        .gap(12.0)
                        .center_y()
                        .child(suggestion(p, FIRST_RUN))
                        .child(
                            row()
                                .gap(8.0)
                                .child(ui::primary(
                                    p,
                                    Button::new("New run")
                                        .key("empty-new-run")
                                        .size(ButtonSize::Small)
                                        .on_press_tx(|s: &mut App, tx: &mut Tx| s.open_new_run(tx)),
                                ))
                                .child(demo_button(p)),
                        ),
                )
                .build(p),
        ),
    }
}

/// A command worth running, and the button that copies it.
fn suggestion(p: Paint, cmd: &'static str) -> El {
    ui::well(
        p,
        row()
            .key("suggestion")
            .w(340.0)
            .h(38.0)
            .pl(12.0)
            .pr(5.0)
            .gap(8.0)
            .center_y()
            .child(
                text(cmd)
                    .font(ui::fig(p, 12.0))
                    .color(p.text())
                    .truncate()
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .selectable(true),
            )
            .child(ui::keys(p, "copy-cap", &["C"]))
            .child(
                Button::new("Copy")
                    .key("copy-suggestion")
                    .size(ButtonSize::Small)
                    .on_press_tx(copy_suggested)
                    .build(p),
            ),
    )
}

fn demo_button(p: Paint) -> El {
    Button::new("Load demo fixture")
        .key("load-demo")
        .size(ButtonSize::Small)
        .on_press_tx(|s: &mut App, tx: &mut Tx| {
            s.load_demo();
            s.toast(Toast::new("Demo fixture loaded"), tx);
        })
        .build(p)
}

fn strip_scheme(url: &str) -> &str {
    url.trim_start_matches("http://")
        .trim_start_matches("https://")
}

/// The daemon is unreachable: one slim line that says so, what is on screen, and when it
/// tries again.
pub(crate) fn banner(s: &App, p: Paint) -> Option<El> {
    let Conn::Offline {
        attempt,
        error,
        retry_secs,
    } = &s.conn
    else {
        return None;
    };
    let v = verdict(p);
    let stale = if s.data.runs.is_empty() {
        String::new()
    } else {
        chrono::DateTime::from_timestamp(s.data.now_unix, 0)
            .map(|t| format!("Snapshot {} UTC · ", t.format("%b %d %H:%M:%S")))
            .unwrap_or_default()
    };
    Some(
        row()
            .key("offline-banner")
            .role("status")
            .w_full()
            .h(BANNER_H)
            .px(ui::PAD)
            .gap(10.0)
            .center_y()
            .fill(rune_ui::color::mix_srgb(p.spec.bg_panel, v.warn, 0.1))
            .child(ui::dot(v.warn, 7.0))
            .child(
                text(format!("tbd offline at {}", strip_scheme(&s.daemon)))
                    .font(ui::sans(p, 12.5, 550.0))
                    .color(p.text())
                    .nowrap(),
            )
            .child(
                text(format!(
                    "{stale}{error} · retry in {retry_secs:.0} s (attempt {attempt})"
                ))
                .font(ui::fig(p, 11.5))
                .color(p.muted())
                .truncate()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
            )
            .child(
                Button::new("Retry now")
                    .key("retry-now")
                    .size(ButtonSize::Small)
                    .on_press_tx(|s: &mut App, tx: &mut Tx| s.refresh(tx))
                    .build(p),
            ),
    )
}

fn mark(p: Paint) -> El {
    el().key("mark")
        .size(20.0, 20.0)
        .border(1.5, p.muted())
        .radius(p.round(3.0))
        .center()
        .child(el().size(8.0, 8.0).fill(p.text()).a11y_hidden())
        .a11y_hidden()
}

/// What the window is reading, as a dot and a word. Teal is a daemon that is answering.
fn conn_mark(s: &App, p: Paint) -> (El, String) {
    let v = verdict(p);
    match &s.conn {
        Conn::Demo => (ui::dot(p.muted(), 5.0), "demo fixture".to_owned()),
        Conn::Connecting { .. } => (ui::live_dot(p.muted(), 5.0), "connecting".to_owned()),
        Conn::Online { version } => (ui::dot(v.live, 5.0), format!("tbd {version}")),
        Conn::Offline { .. } => (ui::dot(v.warn, 5.0), "tbd offline".to_owned()),
    }
}

/// The wordmark, and under it the one fact that is always true: what this window is reading.
pub(crate) fn brand(s: &App, p: Paint) -> El {
    let (dot, line) = conn_mark(s, p);
    row()
        .key("brand")
        .w_full()
        .h(44.0)
        .px(p.m.sidebar_px)
        .mb(10.0)
        .gap(10.0)
        .center_y()
        .child(mark(p))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .child(
                    text("tetrabench")
                        .font(ui::title(p, 14.0))
                        .color(p.text())
                        .truncate(),
                )
                .child(
                    row().key("conn").gap(6.0).center_y().child(dot).child(
                        text(line)
                            .font(ui::fig(p, 10.5))
                            .color(p.muted())
                            .truncate(),
                    ),
                ),
        )
}

/// The sidebar drawn in to its icons: the same keys, the same presses, names on hover.
pub(crate) fn rail(s: &App, p: Paint) -> El {
    let item = |key: String, glyph: &'static rune::Icon, name: String, on: bool| {
        let base = row().key(key).size(36.0, 32.0).center();
        let base = interact::hover_row(base, p, 0.0).press(p.k.c.pressed);
        base.role("button").label(name.clone()).help(name).child(
            icon(glyph, 16.0)
                .color(if on { p.accent() } else { p.muted() })
                .a11y_hidden(),
        )
    };
    let (dot, line) = conn_mark(s, p);
    let mut list = col()
        .key("rail-nav")
        .role("navigation")
        // Up into the air the shell keeps over a pane, as the sidebar it stands in for would be.
        .mt(-SHELL_TOP)
        .h(s.win.get().1)
        .w(RAIL_W)
        .pt(18.0)
        .pb(16.0)
        .gap(4.0)
        .items_center()
        .fill(p.spec.bg_sidebar)
        .child(
            col()
                .key("brand")
                .label(format!("tetrabench, {line}"))
                .help(line)
                .h(46.0)
                .gap(7.0)
                .items_center()
                .child(mark(p))
                .child(dot),
        );
    for v in View::ALL {
        list = list.child(
            item(
                format!("nav-{}", v.key()),
                v.icon(),
                format!("{}  {}", v.title(), v.digit()),
                s.view == v,
            )
            .on_press(move |s: &mut App| s.go(v)),
        );
    }
    for (i, r) in s.data.runs.iter().enumerate().filter(|(_, r)| r.live()) {
        let st = r.stats();
        let said = format!("{}  {}/{}", runs::summary::title(r), st.scored, st.trials);
        list = list.child(
            ui::tactile(row(), p)
                .key(format!("live-{}", r.id))
                .role("button")
                .label(format!("Open {}", r.name))
                .help(said)
                .size(36.0, 24.0)
                .center()
                .on_press(move |s: &mut App| {
                    s.reveal_run(i);
                })
                .child(ui::run_dot(p, s.offline(), 6.0)),
        );
    }
    list.child(el().grow(1.0)).child(
        item(
            "theme-toggle".to_owned(),
            theme_icon(s),
            format!("{}  T", theme_action(s)),
            false,
        )
        .on_press(toggle_dark),
    )
}

fn theme_icon(s: &App) -> &'static rune::Icon {
    if s.ws.is_dark() {
        &icons::MOON
    } else {
        &icons::SUN
    }
}

fn theme_action(s: &App) -> &'static str {
    if s.ws.is_dark() {
        "Switch to light"
    } else {
        "Switch to dark"
    }
}

fn toggle_dark(s: &mut App, tx: &mut Tx) {
    let next = !s.ws.is_dark();
    s.set_dark(next, tx);
}

pub(crate) fn nav(s: &App, p: Paint) -> Vec<El> {
    // The active workspace stays marked even while the keyboard is in a different pane.
    // Reserve the selection wash and leading bar for that pane's cursor.
    let mut items: Vec<El> = View::ALL
        .into_iter()
        .map(|v| {
            let active = s.view == v;
            let base = row()
                .key(format!("nav-{}", v.key()))
                .w_full()
                .h(32.)
                .px(p.m.sidebar_px + 4.)
                .gap(9.)
                .center_y()
                .role("button")
                .label(v.title())
                .focusable(true)
                .focus_selected(active);
            interact::focus_ring(ui::tactile(base, p), p, 0.)
                .child(
                    icon(v.icon(), 13.)
                        .color(if active { p.accent() } else { p.muted() })
                        .a11y_hidden(),
                )
                .child(
                    text(v.title())
                        .grow(1.)
                        .min_w(0.)
                        .truncate()
                        .font(if active { p.strong() } else { p.row_title() })
                        .color(if active { p.text() } else { p.muted() }),
                )
                .child(
                    text(v.digit().to_string())
                        .font(ui::fig(p, 11.0))
                        .color(p.faint())
                        .nowrap(),
                )
                .on_press(move |s: &mut App, tx: &mut Tx| {
                    tx.blur();
                    s.go(v);
                })
        })
        .collect();
    let live: Vec<(usize, &crate::data::Run)> = s
        .data
        .runs
        .iter()
        .enumerate()
        .filter(|(_, r)| r.live())
        .collect();
    if !live.is_empty() {
        let stale = s.offline();
        if stale {
            items.push(nav_group(p, "group-live", "Was running"));
        } else if s.nav_form() != NavForm::Top {
            items.push(nav_group(p, "group-live", "Running"));
        }
        for (i, r) in live {
            let st = r.stats();
            items.push(
                ui::tactile(row(), p)
                    .key(format!("live-{}", r.id))
                    .role("button")
                    .label(format!("Open {}", r.name))
                    .w_full()
                    .h(28.0)
                    .px(p.m.sidebar_px + 4.0)
                    .gap(9.0)
                    .center_y()
                    .on_press(move |s: &mut App| {
                        s.reveal_run(i);
                    })
                    .child(ui::run_dot(p, stale, 6.0))
                    .child(
                        text(
                            if r.model.is_empty() {
                                &r.name
                            } else {
                                ui::short_model(&r.model)
                            }
                            .to_owned(),
                        )
                        .font(p.row_title())
                        .color(p.muted())
                        .truncate()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                    )
                    .child(
                        text(format!("{}/{}", st.scored, st.trials))
                            .font(ui::fig(p, 11.0))
                            .color(p.muted())
                            .nowrap(),
                    ),
            );
        }
    }
    items
}

pub(crate) fn foot(s: &App, p: Paint) -> El {
    let settings = interact::hover_row(row().key("nav-settings"), p, 0.0)
        .press(p.k.c.pressed)
        .role("button")
        .label("Settings")
        .on_press(|s: &mut App| {
            s.open_dialog(Dialog::Settings);
        })
        .w_full()
        .h(28.0)
        .px(p.m.sidebar_px + 4.0)
        .gap(8.0)
        .center_y()
        .child(icon(&icons::SLIDERS, 12.0).color(p.muted()).a11y_hidden())
        .child(
            text("Settings")
                .font(p.row_title())
                .color(p.muted())
                .grow(1.0),
        )
        .child(text(",").font(ui::fig(p, 11.0)).color(p.muted()));
    let mode = interact::hover_row(row().key("theme-toggle"), p, 0.0)
        .press(p.k.c.pressed)
        .role("button")
        .label(theme_action(s))
        .help(s.ws.theme.label())
        .on_press(toggle_dark)
        .w_full()
        .h(28.0)
        .px(p.m.sidebar_px + 4.0)
        .gap(8.0)
        .center_y()
        .child(icon(theme_icon(s), 12.0).color(p.muted()).a11y_hidden())
        .child(
            text(theme_action(s))
                .font(p.row_title())
                .color(p.muted())
                .grow(1.0),
        )
        .child(text("t").font(ui::fig(p, 11.0)).color(p.muted()));
    col()
        .key("appearance-footer")
        .w_full()
        .child(settings)
        .child(mode)
}

/// The keys that matter where you are, along the bottom edge.
pub(crate) fn hints(s: &App, p: Paint) -> El {
    let hint = |key: &str, what: &str| {
        row()
            .gap(5.0)
            .center_y()
            .child(
                text(key.to_owned())
                    .font(ui::fig_strong(p, 11.5))
                    .color(p.muted())
                    .nowrap(),
            )
            .child(
                text(what.to_owned())
                    .font(p.meta())
                    .color(p.muted())
                    .nowrap(),
            )
    };
    let action = |id: &'static str, key: &str, what: &'static str| {
        ui::tactile(hint(key, what), p)
            .key(id)
            .role("button")
            .label(what)
            .h_full()
            .px(4.0)
    };
    row()
        .key("hints")
        .w_full()
        .h(HINTS_H)
        .px(ui::PAD)
        .gap(16.0)
        .center_y()
        .border_sides([p.hair.max(0.5), 0.0, 0.0, 0.0], p.spec.border)
        .children(
            hint_list(s)
                .into_iter()
                .enumerate()
                .map(|(i, (caps, what))| {
                    let keys = match caps {
                        ["⇧", key] => format!("⇧{key}"),
                        ["Tab" | "Esc"] => caps[0].to_owned(),
                        _ => caps.join("/").to_ascii_lowercase(),
                    };
                    hint(&keys, what).key(format!("l-{i}"))
                }),
        )
        .child(el().grow(1.0))
        .child(
            action("nav-commands", "Ctrl+K", "commands").on_press(|s: &mut App, tx: &mut Tx| {
                s.ws.palette.open();
                tx.instant();
            }),
        )
        .child(action("nav-keys", "?", "keys").on_press(|s: &mut App| {
            s.open_dialog(Dialog::Shortcuts);
        }))
}

/// The workspace's keys, or an empty one's.
pub fn hint_list(s: &App) -> Vec<Hint> {
    if !s.vacant() {
        let mut hints = views::hints(s);
        hints.truncate(3);
        return hints;
    }
    let mut out: Vec<Hint> = Vec::new();
    if s.suggested().is_some() {
        out.push((&["c"], "copy command"));
        if !s.offline() {
            out.push((&["n"], "new run"));
        }
    }
    out
}
