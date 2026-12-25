//! The cockpit's state, its keys, and the window every workspace is drawn in.

use std::cell::Cell;
use std::sync::OnceLock;
use std::time::Duration;

use rune::{Cx, El, Key, KeyEvent, Tx, Waker, col, el, icon, row, text};
use rune_ui::{
    AppShell, Button, ButtonSize, ChordBar, ChordHint, ChordState, ConfirmState, Density,
    EmptyState, NavItem, Paint, PaletteState, SidebarState, Toast, ToastHost, ToastOverlay, icons,
    interact, nav_group, ornament,
};
use tb_core::{RunStatus, TrialStatus};

use crate::client::{self, Bridge, Req};
use crate::data::Dataset;
use crate::picker::NewRun;
use crate::theme::{self, BenchTheme, verdict};
use crate::views::{self, Hint, diff, engines, pareto, runs, tasks, trajectory};
use crate::{commands, demo, overlays, ui};

pub const WINDOW: (f32, f32) = (1440.0, 900.0);
pub const MIN: (f32, f32) = (720.0, 480.0);
pub const DEFAULT_DAEMON: &str = "http://127.0.0.1:4740";
const SIDEBAR_W: f32 = 212.0;
/// Under this window width the sidebar draws in to a rail of icons.
const RAIL_AT: f32 = 1100.0;
const RAIL_W: f32 = 52.0;
/// The air rune-ui's desktop shell keeps over a full-bleed pane.
const SHELL_TOP: f32 = 8.0;
const BANNER_H: f32 = 34.0;
const HINTS_H: f32 = 34.0;
const START_TBD: &str = "systemctl --user start tbd";
const FIRST_RUN: &str = "tb run @systems-hard --oracle";
/// How often a running demo trial opens a step or fills one in.
const DEMO_STEP_SECS: f64 = 0.7;
/// A connection attempt shows nothing for this long, so a fast daemon never flashes a ghost.
pub const GHOST_DELAY: f64 = 0.2;

/// What the command line asked for, read once in `main` before the window exists.
#[derive(Clone, Debug, Default)]
pub struct Launch {
    pub demo: bool,
    pub dark: Option<bool>,
    pub daemon: Option<String>,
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
            Self::Runs => "Runs & Matrix",
            Self::Trajectory => "Trajectory",
            Self::Pareto => "Pareto & Analytics",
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

pub const HARNESSES: [&str; 5] = ["opencode", "claude-code", "codex", "pi", "oracle"];
pub const ENGINES: [&str; 4] = ["local-ns", "docker", "modal", "ssh"];
pub const ATTEMPTS: [u32; 3] = [1, 3, 5];

pub struct App {
    pub theme: BenchTheme,
    pub dark: bool,
    pub density: Density,
    pub view: View,
    /// Where `Esc` returns to.
    pub back: Vec<View>,
    pub sidebar: SidebarState,
    pub palette: PaletteState,
    pub toasts: ToastHost,
    pub dialog: Option<Dialog>,
    pub chord: ChordState,
    pub cancel: ConfirmState,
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
        let daemon = launch
            .daemon
            .or_else(|| std::env::var("TB_DAEMON").ok().filter(|v| !v.is_empty()))
            .unwrap_or_else(|| DEFAULT_DAEMON.to_owned());
        let mut app = Self {
            theme: BenchTheme::Instrument,
            dark: launch.dark.unwrap_or(true),
            density: Density::Compact,
            view: View::Runs,
            back: Vec::new(),
            sidebar: SidebarState::new(SIDEBAR_W),
            palette: PaletteState::default(),
            toasts: ToastHost::new(),
            dialog: None,
            chord: ChordState::new("g"),
            cancel: ConfirmState::default(),
            new_run: NewRun::default(),
            data: Dataset::default(),
            fixture: launch.demo,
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
        if launch.demo {
            app.load_demo();
        }
        app
    }

    /// Swaps in the built-in fixture and points every workspace at something worth seeing.
    pub fn load_demo(&mut self) {
        self.data = demo::dataset();
        self.conn = Conn::Demo;
        self.bridge = None;
        self.runs = runs::State::default();
        self.traj = trajectory::State::default();
        self.diff = diff::State::default();
        self.settle();
    }

    /// Keeps every selection inside the data after it changes under them.
    pub fn settle(&mut self) {
        let n = self.data.runs.len();
        self.runs.run = self.runs.run.min(n.saturating_sub(1));
        // A run picked in the trajectory rail is waiting on its rollouts; nothing else opens.
        if n > 0 && self.traj.trial.is_none() && self.traj.run.is_none() {
            // Open on the most instructive trial: a failure in the newest finished run.
            let run = (0..n).find(|&i| !self.data.runs[i].live()).unwrap_or(0);
            let r = &self.data.runs[run];
            let trial = r
                .trials
                .iter()
                .position(|t| t.scored() && !t.passed() && t.rec.status == TrialStatus::Failed)
                .unwrap_or(0);
            if !r.trials.is_empty() {
                self.traj.trial = Some((run, trial));
            }
        }
        diff::settle(self);
    }

    pub fn setup(&mut self, waker: Waker) {
        if !self.fixture {
            self.bridge = Some(Bridge::spawn(self.daemon.clone(), waker));
        }
    }

    pub fn nav_form(&self) -> NavForm {
        let (w, _) = self.win.get();
        if w < rune_ui::ShellLayout::COMPACT_NAV_WIDTH {
            NavForm::Top
        } else if !self.sidebar.open {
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
            NavForm::Sidebar => self.sidebar.width,
        };
        (w - nav).max(0.0)
    }

    /// Height in points of that pane: the window less the hint bar, the shell's own air or top
    /// bar, and the offline banner.
    pub fn pane_h(&self) -> f32 {
        let top = match self.nav_form() {
            NavForm::Top => 2.0 * SHELL_TOP + self.density.metrics().row_h_compact + 1.0,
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
        }
    }

    pub fn toast(&mut self, toast: Toast, tx: &mut Tx) {
        self.toasts.push(toast, tx);
    }

    pub fn send(&self, req: Req) {
        if let Some(b) = &self.bridge {
            b.send(req);
        }
    }

    pub fn set_dark(&mut self, dark: bool, tx: &mut Tx) {
        self.dark = dark;
        tx.color_motion(rune::Spring::new(0.18, 0.0));
    }

    /// Selects a run. A cancel waiting for its second press was about the run before it.
    pub fn select_run(&mut self, run: usize) {
        if self.runs.run != run {
            self.runs.run = run;
            self.cancel.disarm();
        }
    }

    pub fn step_theme(&mut self, by: isize) {
        self.theme = self.theme.step(by);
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
        self.traj.open(run, trial, live);
        self.go(View::Trajectory);
        tx.instant();
    }

    /// `d`: the selected run against the one before it.
    pub fn compare_previous(&mut self, tx: &mut Tx) {
        let b = self.runs.run;
        match self.data.previous_of(b) {
            Some(a) => {
                self.diff.set(a, b);
                self.go(View::Diff);
            }
            None => self.toast(Toast::new("No earlier run to compare against"), tx),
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
                self.toast(Toast::new("Refreshed"), tx);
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

    fn show_new_run(&mut self, tx: &mut Tx) -> bool {
        if self.offline() {
            self.say_offline(tx);
            return false;
        }
        self.palette.close();
        self.new_run.seed(&self.data);
        self.dialog = Some(Dialog::NewRun);
        tx.focus_when_shown(overlays::FILTER_INPUT, false);
        true
    }

    /// Launches what the new-run sheet describes.
    pub fn launch(&mut self, tx: &mut Tx) {
        if !self.new_run.check() {
            // The keyboard goes to the field that has to change.
            let at_fault = match self.new_run.mod_error {
                Some(_) => overlays::MOD_INPUT,
                None => overlays::FILTER_INPUT,
            };
            tx.focus(at_fault, false);
            return;
        }
        if self.offline() {
            self.say_offline(tx);
            return;
        }
        // What was typed as a selector is part of the selection the sheet reopens on.
        self.new_run.keep_typed(&self.data);
        let cmd = self.new_run.command();
        self.dialog = None;
        tx.blur();
        if self.is_demo() {
            self.toast(
                Toast::new("Demo fixture: nothing launched").description(cmd),
                tx,
            );
            return;
        }
        let spec = self.new_run.spec();
        self.send(Req::Launch(Box::new(spec)));
        self.toast(Toast::new("Launching").description(cmd), tx);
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
        let now = tx.clock();
        if self.cancel.press(now, tx) {
            self.cancel_selected(tx);
        }
    }

    pub fn cancel_selected(&mut self, tx: &mut Tx) {
        let Some(run) = self.data.runs.get_mut(self.runs.run) else {
            return;
        };
        let id = run.id.clone();
        let mut stopped = 0;
        for t in &mut run.trials {
            if !t.rec.status.is_terminal() {
                t.rec.status = TrialStatus::Cancelled;
                stopped += 1;
            }
        }
        run.status = RunStatus::Cancelled;
        self.send(Req::Cancel(id.clone()));
        self.toast(
            Toast::new(format!("Cancelled {id}"))
                .description(format!("{stopped} trials stopped, sandboxes released.")),
            tx,
        );
    }

    /// Frame hook: daemon messages, the demo's live stream, and timers.
    pub fn poll(&mut self, now: f64, tx: &mut Tx) -> bool {
        self.now = now;
        let mut changed = self.toasts.tick(now, tx);
        changed |= self.cancel.tick(now);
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

    if is_ctrl(ev, 'k') && bare {
        s.chord.cancel();
        if s.dialog.is_none() {
            s.palette.toggle();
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
    if s.dialog == Some(Dialog::NewRun) && !s.palette.is_open() {
        let typing = tx.focused() == Some(overlays::FILTER_INPUT);
        return (typing || tx.focused().is_none()) && overlays::on_list_key(s, ev, tx, typing);
    }
    if s.palette.is_open() || s.dialog.is_some() {
        return false;
    }
    if (is_ctrl(ev, 'b') || is_ctrl(ev, '\\')) && bare {
        s.sidebar.toggle();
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

    let Some(press) = press_of(ev) else {
        return false;
    };
    if press == Press::Esc && s.cancel.disarm() {
        return true;
    }
    // In the trace the brackets step through rollouts; everywhere else they try a direction.
    if s.view == View::Trajectory
        && matches!(press, Press::Char('[' | ']'))
        && views::on_key(s, press, tx)
    {
        return true;
    }
    match press {
        Press::Char(c @ '1'..='6') => {
            if let Some(v) = View::ALL.into_iter().find(|v| v.digit() == c) {
                s.go(v);
            }
        }
        Press::Char('g') => s.chord.arm(),
        Press::Char('t') => toggle_dark(s, tx),
        Press::Char('[') => s.step_theme(-1),
        Press::Char(']') => s.step_theme(1),
        Press::Char('?') => s.dialog = Some(Dialog::Shortcuts),
        Press::Char('d') => s.compare_previous(tx),
        Press::Char('r') => s.refresh(tx),
        Press::Char('n' | 'R') => s.open_new_run(tx),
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

pub fn view(s: &App, cx: &mut Cx<App>) -> El {
    cx.keyboard_focus_only();
    cx.press_on_return();
    s.win.set(cx.window_size());
    let p = theme::paint_for(cx, s.theme, s.dark, s.density);
    let mut layer = Vec::new();

    let mut body = col().key("body").w_full().h_full().min_w(0.0).min_h(0.0);
    if let Some(banner) = banner(s, p) {
        body = body.child(banner).child(ui::hrule(p));
    }
    body = body
        .child(
            el().key(format!("view-{}", s.view.key()))
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(workspace(s, p)),
        )
        .child(hints(s, p));

    let railed = s.nav_form() == NavForm::Rail;
    if railed {
        body = row()
            .key("railed")
            .w_full()
            .h_full()
            .min_h(0.0)
            .items_stretch()
            .child(rail(s, p))
            .child(ui::vrule(p).h(s.win.get().1).mt(-SHELL_TOP))
            .child(body.grow(1.0).shrink().w(0.0));
    }
    let mut shell = AppShell::new(format!("{} \u{2013} tetrabench", s.view.title()), body)
        .fill_body(true)
        .style(s.theme.shell())
        .sidebar_toggle(false)
        .sidebar_top(12.0)
        .header_idiomatic();
    let mut sidebar = s.sidebar;
    if railed {
        // The rail stands in for the sidebar, which is left out whole.
        sidebar.open = false;
    } else {
        shell = shell.head(brand(s, p)).nav(nav(s, p)).foot(foot(s, p));
    }
    let window = shell
        .sidebar(&sidebar, |s: &mut App| &mut s.sidebar)
        .build(p);

    if s.chord.active {
        ChordBar::new(
            "g",
            View::ALL
                .into_iter()
                .map(|v| ChordHint::new(v.chord().to_ascii_uppercase().to_string(), v.title()))
                .collect(),
        )
        .mount(p, &mut layer);
    }
    overlays::mount(s, p, &mut layer);
    if s.palette.is_open() {
        commands::mount(s, p, &mut layer);
    }
    ToastOverlay::new(&s.toasts, |s: &mut App| &mut s.toasts).mount(p, cx, &mut layer);
    rune_kit::root(window, layer)
}

/// The open workspace, or what stands in for it while there is nothing to show.
fn workspace(s: &App, p: Paint) -> El {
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
            EmptyState::new("offline-empty", &icons::POWER, "tbd is not running")
                .description(
                    "Nothing has been fetched yet. Start the daemon, or look around the demo fixture.",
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
fn banner(s: &App, p: Paint) -> Option<El> {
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
        " Showing the last snapshot.".to_owned()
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
                    "{error}.{stale} Retrying in {retry_secs:.0} s (attempt {attempt})."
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
    let teal = p.accent();
    el().key("mark")
        .size(20.0, 20.0)
        .border(1.5, teal)
        .radius(p.round(3.0))
        .center()
        .child(el().size(8.0, 8.0).fill(teal).a11y_hidden())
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
fn brand(s: &App, p: Paint) -> El {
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
fn rail(s: &App, p: Paint) -> El {
    let item = |key: String, glyph: &'static rune::Icon, name: String, on: bool| {
        let base = row().key(key).size(36.0, 32.0).center();
        let base = if on {
            ornament::selected(base, p, 0.0)
        } else {
            interact::hover_row(base, p, 0.0).press(p.k.c.pressed)
        };
        base.role("button").label(name.clone()).help(name).child(
            icon(glyph, 16.0)
                .color(if on { p.text() } else { p.muted() })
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
        let said = format!("{}  {}/{}", r.name, st.scored, st.trials);
        list = list.child(
            ui::tactile(row(), p)
                .key(format!("live-{}", r.id))
                .role("button")
                .label(format!("Open {}", r.name))
                .help(said)
                .size(36.0, 24.0)
                .center()
                .on_press(move |s: &mut App| {
                    s.select_run(i);
                    s.go(View::Runs);
                })
                .child(ui::run_dot(p, s.offline(), 6.0)),
        );
    }
    list.child(el().grow(1.0))
        .child(
            item(
                "nav-commands".to_owned(),
                &icons::SEARCH,
                "Commands  Ctrl K".to_owned(),
                false,
            )
            .on_press(|s: &mut App, tx: &mut Tx| {
                s.palette.open();
                tx.instant();
            }),
        )
        .child(
            item(
                "nav-keys".to_owned(),
                &icons::KEYBOARD,
                "Keys  ?".to_owned(),
                false,
            )
            .on_press(|s: &mut App| s.dialog = Some(Dialog::Shortcuts)),
        )
        .child(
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
    if s.dark { &icons::MOON } else { &icons::SUN }
}

fn theme_action(s: &App) -> &'static str {
    if s.dark {
        "Switch to light"
    } else {
        "Switch to dark"
    }
}

fn toggle_dark(s: &mut App, tx: &mut Tx) {
    let next = !s.dark;
    s.set_dark(next, tx);
}

fn nav(s: &App, p: Paint) -> Vec<El> {
    let shell = s.theme.shell();
    let mut items: Vec<El> = View::ALL
        .into_iter()
        .map(|v| {
            NavItem::new(format!("nav-{}", v.key()), v.icon(), v.title())
                .selected(s.view == v)
                .shell(shell)
                .trailing(
                    text(v.digit().to_string())
                        .font(ui::fig(p, 11.0))
                        .color(p.faint())
                        .nowrap(),
                )
                .on_press(move |s: &mut App| s.go(v))
                .build(p)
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
        items.push(nav_group(
            p,
            "group-live",
            if stale { "Was running" } else { "Running" },
        ));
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
                        s.select_run(i);
                        s.go(View::Runs);
                    })
                    .child(ui::run_dot(p, stale, 6.0))
                    .child(
                        text(r.name.clone())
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

fn foot(s: &App, p: Paint) -> El {
    let shell = s.theme.shell();
    col()
        .key("sidebar-foot")
        .w_full()
        .child(
            NavItem::new("nav-commands", &icons::SEARCH, "Commands")
                .utility(true)
                .shell(shell)
                .trailing(ui::keys(p, "commands-keys", &["Ctrl", "K"]))
                .on_press_tx(|s: &mut App, tx: &mut Tx| {
                    s.palette.open();
                    tx.instant();
                })
                .build(p),
        )
        .child(
            NavItem::new("nav-keys", &icons::KEYBOARD, "Keys")
                .utility(true)
                .shell(shell)
                .trailing(ui::keys(p, "keys-keys", &["?"]))
                .on_press(|s: &mut App| s.dialog = Some(Dialog::Shortcuts))
                .build(p),
        )
        .child(
            interact::hover_row(row().key("theme-toggle"), p, 0.0)
                .press(p.k.c.pressed)
                .role("button")
                .label(theme_action(s))
                .help(format!("{}  T", theme_action(s)))
                .on_press(toggle_dark)
                .w_full()
                .h(26.0)
                .px(p.m.sidebar_px + 4.0)
                .gap(8.0)
                .center_y()
                .child(icon(theme_icon(s), 12.0).color(p.faint()).a11y_hidden())
                .child(
                    text(s.theme.label())
                        .font(ui::fig(p, 10.5))
                        .color(p.muted())
                        .truncate()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                ),
        )
}

/// The keys that matter where you are, along the bottom edge.
fn hints(s: &App, p: Paint) -> El {
    let hint = |side: &str, i: usize, (caps, what): Hint, on: bool| {
        let h = row()
            .key(format!("{side}-{i}"))
            .gap(5.0)
            .center_y()
            .child(ui::keys(p, "caps", caps))
            .child(text(what).font(p.meta()).color(p.muted()).nowrap());
        if on {
            h
        } else {
            h.disabled(true)
                .layer_opacity(rune_ui::button::DISABLED_ALPHA)
        }
    };
    let left = hint_list(s);
    let global: [Hint; 3] = [
        (&["g"], "go to"),
        (&["Ctrl", "K"], "commands"),
        (&["?"], "keys"),
    ];
    row()
        .key("hints")
        .w_full()
        .h(HINTS_H)
        .px(12.0)
        .gap(12.0)
        .center_y()
        .border_sides([p.hair.max(0.5), 0.0, 0.0, 0.0], p.spec.border)
        .children(
            left.into_iter()
                .enumerate()
                .map(|(i, h)| hint("l", i, h, hint_works(s, h))),
        )
        .child(el().grow(1.0))
        .children(
            global
                .into_iter()
                .enumerate()
                .map(|(i, h)| hint("r", i, h, true)),
        )
}

/// The workspace's keys, or an empty one's.
pub fn hint_list(s: &App) -> Vec<Hint> {
    if !s.vacant() {
        return views::hints(s);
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

/// Whether a hinted key would do anything: those that change something need the daemon.
pub fn hint_works(s: &App, (_, what): Hint) -> bool {
    !(s.offline()
        && matches!(
            what,
            "new run" | "run task" | "cancel" | "check" | "draft task"
        ))
}
