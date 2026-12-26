mod new_run;
mod prefs;
use crate::{
    TuiOptions, charts,
    client::{self, Command, Data, Trace, Update},
    views::{analytics, diff, matrix, tasks, trajectory},
};
use new_run::NewRun;
use opentui::{
    native::{ImageFit, KittyImageTransport},
    prelude::*,
};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};
use tb_core::{DaemonEvent, RunDiff, TrialRecord};
use tokio::sync::mpsc;

pub(crate) type Line = Vec<(String, Color)>;

#[derive(Clone, Copy)]
pub(crate) struct Palette {
    pub bg: Color,
    pub panel: Color,
    pub ink: Color,
    pub muted: Color,
    pub accent: Color,
    pub pass: Color,
    pub fail: Color,
    pub warn: Color,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Screen {
    #[default]
    Matrix,
    Trace,
    Charts,
    Diff,
    Tasks,
}
use Screen::{Charts, Diff, Matrix, Tasks};
const VIEWS: [(Screen, &str); 5] = [
    (Matrix, "Matrix"),
    (Screen::Trace, "Trace"),
    (Charts, "Pareto"),
    (Diff, "Diff"),
    (Tasks, "Tasks"),
];

#[derive(Default)]
pub(crate) struct State {
    pub grid: matrix::Options,
    pub timeline: trajectory::Options,
    pub plot: analytics::Options,
    pub comparison: diff::Options,
    pub catalog: tasks::Options,
    pub data: Data,
    pub trace: Trace,
    pub live_steps: HashMap<String, u64>,
    pub last_step: Option<std::time::Instant>,
    pub detail_scroll: Cell<Option<usize>>,
    pub diff: RunDiff,
    pub run: usize,
    pub base: usize,
    pub row: usize,
    pub col: usize,
    pub attempt: usize,
    pub query: String,
    pub follow: bool,
    pub picker: bool,
    pub unchanged: bool,
    pub patch: bool,
    pub pulse: bool,
    pub kitty: bool,
    screen: Screen,
    task_row: usize,
    matrix_query: String,
    trace_task: Option<String>,
    inspected: Option<String>,
    back: Option<(Screen, usize)>,
    light: bool,
    help: bool,
    help_row: usize,
    prefs: prefs::Preferences,
    settings: Option<prefs::Settings>,
    prefs_error: Option<String>,
    auto_graphics: bool,
    defaults: tb_core::RunDefaults,
    new_run: Option<NewRun>,
    pending_id: Option<String>,
    searching: bool,
    pub(crate) demo: bool,
    pub(crate) offline: bool,
    connected: bool,
    loading: bool,
    graphics: bool,
    generation: usize,
    viewport: (usize, usize),
    pub(crate) tx: Option<mpsc::UnboundedSender<Command>>,
}

impl State {
    fn modal(&self) -> bool {
        match self.screen {
            Tasks => tasks::modal(self),
            Diff => diff::modal(self),
            _ => false,
        }
    }
    pub fn palette(&self) -> Palette {
        let [bg, panel, ink, muted, accent, pass, fail, warn] = if self.light {
            [
                0xecefeb, 0xf4f6f3, 0x161d1f, 0x526066, 0x0f766e, 0x15803d, 0xb91c1c, 0xb45309,
            ]
        } else {
            [
                0x101315, 0x171c20, 0xe6ecef, 0x8c9aa3, 0x2dd4bf, 0x34d399, 0xf87171, 0xfbbf24,
            ]
        }
        .map(Color::hex);
        Palette {
            bg,
            panel,
            ink,
            muted,
            accent,
            pass,
            fail,
            warn,
        }
    }
    pub fn records(&self, index: usize) -> &[TrialRecord] {
        self.data
            .runs
            .get(index)
            .and_then(|r| self.data.trials.get(&r.run_id))
            .map_or(&[], Vec::as_slice)
    }
    pub fn trials(&self) -> &[TrialRecord] {
        self.records(self.run)
    }
    pub fn trial(&self) -> Option<&TrialRecord> {
        let id = self.inspected.as_ref()?;
        self.trials().iter().find(|t| &t.trial_id == id)
    }
    pub fn rollouts(&self) -> Vec<&TrialRecord> {
        let mut trials: Vec<_> = self
            .trials()
            .iter()
            .filter(|t| trajectory::accepts(self, t))
            .collect();
        trials.sort_unstable_by_key(|t| {
            (
                &t.task_id,
                &t.model,
                &t.harness,
                &t.mod_name,
                &t.mod_digest,
                t.attempt,
                &t.trial_id,
            )
        });
        trials
    }
    pub(crate) fn shift_rollout(&mut self, delta: isize) {
        let trials = self.rollouts();
        if trials.is_empty() {
            return;
        }
        let next = trials
            .iter()
            .position(|t| Some(&t.trial_id) == self.inspected.as_ref())
            .map_or(0, |i| {
                (i as isize + delta).rem_euclid(trials.len() as isize) as usize
            });
        let trial = trials[next];
        if self.inspected.as_ref() == Some(&trial.trial_id) {
            return;
        }
        self.inspected = Some(trial.trial_id.clone());
        self.row = 0;
        self.patch = false;
        self.query.clear();
        self.detail_scroll.set(None);
        self.open_trace();
    }
    fn open_trace(&mut self) {
        self.last_step = None;
        self.follow = self.trial().is_some_and(|t| !t.status.is_terminal());
        self.trace = Trace::default();
        self.inspect();
    }
    pub(crate) fn send(&self, cmd: Command) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(cmd);
        }
    }
    pub(crate) fn inspect(&mut self) {
        let Some(t) = self.trial() else { return };
        if self.demo {
            self.trace = client::demo_trace(t);
        } else {
            self.send(Command::Inspect {
                run_id: t.run_id.clone(),
                trial_id: t.trial_id.clone(),
            });
        }
    }
    pub(crate) fn compare(&mut self) {
        if self.screen == Diff {
            self.diff = diff::compute(self);
            self.row = self.row.min(diff::len(self).saturating_sub(1));
        }
    }
    pub(crate) fn baseline(&mut self) {
        let runs = &self.data.runs;
        self.base = (0..runs.len())
            .cycle()
            .skip(self.run + 1)
            .take(runs.len().saturating_sub(1))
            .find(|&i| runs[i].tags == runs[self.run].tags)
            .unwrap_or_else(|| (self.run + 1) % runs.len().max(1));
        self.compare();
    }
    fn select_screen(&mut self, next: Screen) {
        if self.screen == next {
            return;
        }
        if self.screen == Matrix {
            self.task_row = self.row;
        }
        self.back = None;
        self.picker = false;
        self.follow = false;
        let source = self.screen;
        let source_row = self.row;
        if !matches!(source, Tasks | Diff) {
            self.row = self.task_row;
        }
        if next == Screen::Trace {
            if source == Tasks {
                self.trace_task = tasks::selected(self).map(str::to_owned);
            }
            self.inspected = match source {
                Diff if source_row >= diff::len(self) => None,
                Diff => self
                    .diff
                    .tasks
                    .get(source_row)
                    .and_then(|t| diff::example(self.trials(), &t.task_id, t.b.passed())),
                Tasks => self
                    .trace_task
                    .as_deref()
                    .and_then(|id| diff::example(self.trials(), id, false)),
                _ => matrix::selected(self),
            }
            .map(|t| t.trial_id.clone());
            if matches!(source, Diff | Tasks) {
                self.back = Some((source, source_row));
            }
            self.open_trace();
        } else if self.screen == Screen::Trace {
            self.inspected = None;
            self.trace_task = None;
            self.trace = Trace::default();
        }
        self.screen = next;
        if source == Matrix {
            self.matrix_query = std::mem::take(&mut self.query);
        }
        self.query = if next == Matrix {
            std::mem::take(&mut self.matrix_query)
        } else {
            String::new()
        };
        self.detail_scroll.set(None);
        self.patch = false;
        self.row = if next == Matrix { self.task_row } else { 0 };
        if next == Diff {
            self.baseline();
        }
    }
    pub(crate) fn shift_run(&mut self, delta: isize, baseline: bool) {
        let n = self.data.runs.len();
        if n < 2 {
            return;
        }
        let shift = |i: usize| (i as isize + delta).rem_euclid(n as isize) as usize;
        if self.screen != Tasks {
            self.row = 0;
        }
        if baseline {
            self.base = shift(self.base);
            if self.base == self.run {
                self.base = shift(self.base);
            }
            self.compare();
        } else {
            self.run = shift(self.run);
            self.task_row = 0;
            self.col = 0;
            self.attempt = 0;
            self.baseline();
        }
    }
    fn navigate(&mut self, vertical: bool, d: isize) {
        let step = |i: usize, n: usize| i.saturating_add_signed(d).min(n.saturating_sub(1));
        match self.screen {
            Matrix => {
                let (rows, cols, _) = matrix::shape(self);
                if vertical {
                    self.row = step(self.row, rows);
                } else {
                    self.col = step(self.col, cols);
                }
                self.attempt = 0;
            }
            Screen::Trace => {
                if self.picker {
                    self.shift_rollout(d);
                    return;
                }
                self.follow = false;
                if vertical || self.patch {
                    self.row = step(self.row, trajectory::len(self));
                    self.detail_scroll.set(None);
                } else {
                    let start = self.detail_scroll.get().unwrap_or_default();
                    self.detail_scroll
                        .set(Some(start.saturating_add_signed(d * 4)));
                }
            }
            _ if !vertical => self.shift_run(d, self.screen == Diff),
            _ => {
                let (w, h) = self.viewport;
                let max = match self.screen {
                    Diff => diff::len(self).saturating_sub(1),
                    Tasks => tasks::len(self).saturating_sub(1),
                    _ => analytics::max_row(self, w, h),
                };
                self.row = step(self.row, max + 1);
            }
        }
    }
    fn key(&mut self, key: &KeyEvent) {
        if self.settings.is_some() {
            self.settings_key(key);
            return;
        }
        if self.new_run.is_some() {
            self.launch_key(key);
            return;
        }
        let esc = key.matches("escape");
        if self.help {
            if esc || key.matches("?") {
                self.help = false;
            } else if key.matches("down") || key.matches("j") {
                self.help_row = (self.help_row + 1).min(HELP.len().saturating_sub(self.viewport.1));
            } else if key.matches("up") || key.matches("k") {
                self.help_row = self.help_row.saturating_sub(1);
            }
            return;
        }
        if !self.searching {
            let handled = match self.screen {
                Matrix => matrix::key(self, key),
                Screen::Trace => trajectory::key(self, key),
                Diff => diff::key(self, key),
                Tasks => tasks::key(self, key),
                Charts => analytics::key(self, key),
            };
            if handled || self.modal() {
                if self.screen == Charts {
                    self.generation = self.generation.wrapping_add(1);
                }
                return;
            }
        }
        if self.searching || esc || key.matches("/") || key.matches("d") || key.matches("shift+g") {
            self.detail_scroll.set(None);
        }
        if self.searching {
            if esc || key.matches("enter") {
                self.searching = false;
                if esc {
                    self.query.clear();
                }
            } else if key.matches("ctrl+u") {
                self.query.clear();
            } else if key.matches("backspace") {
                self.query.pop();
            } else if let KeyCode::Char(c) = key.code
                && !c.is_control()
            {
                self.query.push(c);
            }
            self.row = 0;
            if self.screen == Matrix {
                self.col = 0;
                self.attempt = 0;
            }
        } else if key.matches("?") {
            self.help = true;
            self.help_row = 0;
        } else if key.matches(",") {
            self.settings = Some(prefs::Settings::open(self));
        } else if esc {
            if self.picker {
                self.picker = false;
            } else if !self.query.is_empty() {
                self.query.clear();
                self.row = 0;
                if self.screen == Matrix {
                    self.col = 0;
                    self.attempt = 0;
                }
            } else if self.patch {
                self.patch = false;
                self.row = 0;
            } else if let Some((screen, row)) = self.back.take() {
                let base = self.base;
                self.select_screen(screen);
                self.row = row;
                self.base = base;
                self.compare();
            } else {
                self.select_screen(Matrix);
            }
        } else {
            self.shortcut(key);
        }
    }
    fn shortcut(&mut self, key: &KeyEvent) {
        if key.matches("n") {
            self.new_run = Some(NewRun::open(self));
        } else if let Some(i) = ["1", "2", "3", "4", "5"]
            .iter()
            .position(|k| key.matches(*k))
        {
            self.select_screen(VIEWS[i].0);
        } else if key.matches("tab") || key.matches("shift+tab") {
            let offset = if key.matches("tab") { 1 } else { 4 };
            self.select_screen(VIEWS[(self.screen as usize + offset) % 5].0);
        } else if key.matches("enter") && self.picker {
            self.picker = false;
        } else if key.matches("enter")
            && matches!(self.screen, Matrix | Diff | Tasks)
            && (self.screen != Matrix || matrix::selected(self).is_some())
            && (self.screen != Diff || diff::len(self) > 0)
            && (self.screen != Tasks || tasks::selected(self).is_some())
        {
            self.select_screen(Screen::Trace);
        } else if key.matches("t") {
            self.light = !self.light;
        } else if key.matches("r") {
            self.send(Command::Refresh);
            self.inspect();
        } else if key.matches("/") {
            if self.screen == Matrix {
                self.col = 0;
                self.attempt = 0;
            } else {
                self.select_screen(Screen::Trace);
            }
            self.picker = false;
            self.searching = true;
            self.follow = false;
            self.query.clear();
            self.row = 0;
        } else if key.matches("d") && self.screen == Screen::Trace {
            self.picker = false;
            self.patch = !self.patch;
            self.row = 0;
            self.follow = false;
            self.query.clear();
        } else if key.matches("d") {
            self.select_screen(Diff);
        } else if (key.matches("shift+g") || key.matches("f")) && self.screen == Screen::Trace {
            self.picker = false;
            if key.matches("f") {
                self.patch = false;
                self.query.clear();
            }
            self.follow = true;
            self.detail_scroll.set(None);
        } else if key.matches("[") || key.matches("]") {
            let delta = if key.matches("[") { -1 } else { 1 };
            if self.screen == Screen::Trace {
                self.shift_rollout(delta);
            } else {
                self.shift_run(delta, false);
            }
        } else if key.matches("a") && self.screen == Matrix {
            self.attempt = (self.attempt + 1) % matrix::shape(self).2.max(1);
        } else if key.matches("j") || key.matches("down") {
            self.navigate(true, 1);
        } else if key.matches("k") || key.matches("up") {
            self.navigate(true, -1);
        } else if key.matches("h") || key.matches("left") {
            self.navigate(false, -1);
        } else if key.matches("l") || key.matches("right") {
            self.navigate(false, 1);
        } else if key.matches("b") && self.screen == Charts {
            self.graphics = !self.graphics;
        }
    }
    fn update(&mut self, msg: Update) -> bool {
        match msg {
            Update::Action(text) => self.catalog.message = Some(text),
            Update::Sessions(result) => match result {
                Ok(sessions) => {
                    self.data.sessions = sessions;
                    if self.screen == Tasks {
                        self.row = self.row.min(tasks::len(self).saturating_sub(1));
                    }
                }
                Err(text) => self.catalog.message = Some(text),
            },
            Update::Launched(result) => match result {
                Ok(id) => {
                    self.new_run = None;
                    self.select_screen(Matrix);
                    self.query.clear();
                    self.pending_id = Some(id);
                    self.select_launch(false);
                }
                Err(error) => {
                    if let Some(dialog) = &mut self.new_run {
                        dialog.sending = false;
                        dialog.message = Some(format!("Launch failed: {error}"));
                    }
                }
            },
            Update::Data(mut data) => {
                data.group_tasks();
                let task = if self.screen == Tasks {
                    tasks::selected(self).map(str::to_owned)
                } else {
                    None
                };
                self.generation = self.generation.wrapping_add(1);
                let index = |i: usize| {
                    self.data
                        .runs
                        .get(i)
                        .and_then(|old| data.runs.iter().position(|r| r.run_id == old.run_id))
                };
                let base = index(self.base);
                self.run = index(self.run).unwrap_or_default();
                self.data = data;
                if self.screen == Tasks {
                    self.row = task
                        .and_then(|id| tasks::position(self, &id))
                        .unwrap_or_else(|| self.row.min(tasks::len(self).saturating_sub(1)));
                }
                self.select_launch(true);
                self.loading = false;
                if let Some(i) = base
                    && i != self.run
                {
                    self.base = i;
                    self.compare();
                } else {
                    self.baseline();
                }
                if self.screen == Screen::Trace && self.trial().is_none() && self.back.is_none() {
                    self.screen = Matrix;
                    self.row = self.task_row;
                    self.select_screen(Screen::Trace);
                }
            }
            Update::Trace(id, trace) => {
                if self.inspected.as_ref() != Some(&id) {
                    return false;
                }
                if let Some(step) = trace.steps.last()
                    && self.trial().is_some_and(|t| !t.status.is_terminal())
                {
                    self.live_steps.insert(id, step.step_id);
                }
                self.trace = trace;
            }
            Update::Error(e) => {
                self.loading = false;
                self.data.error = Some(e);
            }
            Update::Connected(c) => {
                self.connected = c;
                if c {
                    self.inspect();
                }
            }
            Update::Event(event) => match event {
                DaemonEvent::TrialStep {
                    run_id,
                    trial_id,
                    step,
                } => {
                    let selected = self
                        .data
                        .runs
                        .get(self.run)
                        .is_some_and(|run| run.run_id == run_id);
                    let inspected = self.inspected.as_ref() == Some(&trial_id);
                    if inspected && !selected {
                        return false;
                    }
                    let count = self.live_steps.entry(trial_id.clone()).or_default();
                    *count = (*count).max(step.step_id);
                    if !inspected {
                        return self.screen == Matrix && selected;
                    }
                    self.last_step = Some(std::time::Instant::now());
                    let steps = &mut self.trace.steps;
                    match steps.binary_search_by_key(&step.step_id, |s| s.step_id) {
                        Ok(i) => steps[i] = *step,
                        Err(i) => steps.insert(i, *step),
                    }
                }
                DaemonEvent::TrialLog { .. } => return false,
                DaemonEvent::PoolUpdated(pool) => {
                    if let Some(e) = self.data.engines.iter_mut().find(|e| e.kind == pool.engine) {
                        e.pool = Some(pool);
                    }
                }
                DaemonEvent::RunStarted(r)
                | DaemonEvent::RunUpdated(r)
                | DaemonEvent::RunFinished(r) => {
                    if let Some(old) = self.data.runs.iter_mut().find(|old| old.run_id == r.run_id)
                    {
                        *old = r;
                    } else {
                        self.data.runs.push(r);
                        self.send(Command::Refresh);
                    }
                    self.select_launch(false);
                }
                DaemonEvent::TrialStarted(t) | DaemonEvent::TrialFinished(t) => {
                    self.live_steps.remove(&t.trial_id);
                    let selected = self
                        .data
                        .runs
                        .get(self.run)
                        .is_some_and(|r| r.run_id == t.run_id);
                    let baseline = self
                        .data
                        .runs
                        .get(self.base)
                        .is_some_and(|r| r.run_id == t.run_id);
                    let inspect = selected && self.inspected.as_ref() == Some(&t.trial_id);
                    let rows = self.data.trials.entry(t.run_id.clone()).or_default();
                    if let Some(old) = rows.iter_mut().find(|old| old.trial_id == t.trial_id) {
                        *old = *t;
                    } else {
                        rows.push(*t);
                    }
                    if inspect {
                        self.inspect();
                    } else if selected && self.screen == Screen::Trace && self.inspected.is_none() {
                        self.inspected = match self.back {
                            Some((Tasks, _)) => self
                                .trace_task
                                .as_deref()
                                .and_then(|id| diff::example(self.trials(), id, false)),
                            Some(_) => None,
                            None => matrix::selected(self),
                        }
                        .map(|t| t.trial_id.clone());
                        self.open_trace();
                    }
                    if selected {
                        self.generation = self.generation.wrapping_add(1);
                    }
                    if selected || baseline {
                        self.compare();
                    }
                }
            },
        }
        true
    }
}

struct Ui {
    state: State,
    tabs: Text,
    status: Text,
    body: Text,
    footer: Text,
    image: ImageView,
    last_image: Option<(usize, usize, usize, bool, usize)>,
}

fn content(lines: impl IntoIterator<Item = Line>) -> Content {
    let mut spans = Vec::new();
    for (i, line) in lines.into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("\n"));
        }
        for (mut text, c) in line {
            // Artifact text is untrusted. A span occupies one logical line.
            text.retain(|ch| !ch.is_control());
            spans.push(text.fg(c));
        }
    }
    Content(spans)
}

const HELP: &[(&str, &str)] = &[
    (
        "Keys",
        "1–5 views   Tab next except Tasks   Shift+Tab previous",
    ),
    (
        "",
        "j/k move   [ ] run   Enter inspect   n new run   , settings",
    ),
    (
        "",
        "d compare   r refresh except Diff   t theme except Trace/Tasks",
    ),
    ("", "Esc back   ? close help   q quit"),
    (
        "Matrix",
        "h/l model   a attempt   / filter tasks and models",
    ),
    ("", "m metric   s sort   o oracle"),
    (
        "Trace",
        "[ ] rollout   b picker   p filter picker   / search",
    ),
    ("", "h/l scroll output   d patch   G/f follow live steps"),
    ("", "v filter steps   e expand   t timestamps"),
    (
        "Pareto",
        "x/y axes   l log scale   c CI   s suite   b graphics",
    ),
    (
        "Diff",
        "a/b pick runs   h/l baseline   [ ] candidate   s swap",
    ),
    ("", "m metric   u unchanged   r samples   i confidence"),
    (
        "Tasks",
        "s suite   t tag   c check   n run selected   Tab mine",
    ),
    ("Mine", "s score   l limit   d draft   Tab tasks"),
    (
        "New run",
        "j/k field   h/l cycle   Space checklist   a/Tab advanced",
    ),
    ("", "/ filter list   Space toggle   i custom   Enter accept"),
    (
        "",
        "digits set value   +/- step   H/L jump five   Ctrl+U clear",
    ),
    ("", "y copy command   Enter on axes or Ctrl+Enter launch"),
    (
        "Settings",
        "h/l change   digits or i edit   Ctrl+U clear   Enter save",
    ),
    ("", "Backspace inherit project default   Esc cancel"),
];

fn help_lines(s: &State, h: usize) -> Vec<Line> {
    let p = s.palette();
    let mut gaps = h.saturating_sub(HELP.len());
    let mut lines = Vec::new();
    for &(key, hint) in HELP.iter().skip(s.help_row) {
        if !key.is_empty() && !lines.is_empty() && gaps > 0 {
            lines.push(vec![]);
            gaps -= 1;
        }
        lines.push(vec![
            (format!("{key:<10}"), p.accent),
            (hint.to_string(), p.ink),
        ]);
    }
    lines
}

impl Ui {
    fn draw(&mut self, app: &App) {
        let s = &mut self.state;
        let p = s.palette();
        let (cols, rows) = app.size();
        let inset = 2usize;
        let w = usize::from(cols).saturating_sub(2 * inset);
        let mut h = usize::from(rows).saturating_sub(3);
        let (mode, color) = if s.demo {
            ("demo", p.muted)
        } else if s.offline {
            ("disk", p.muted)
        } else if s.connected {
            ("live", p.pass)
        } else {
            ("reconnecting", p.warn)
        };
        let mut nav = Line::new();
        let mut used = 0;
        for (i, (view, label)) in VIEWS.iter().enumerate() {
            let active = s.screen == *view;
            if !active && w < 60 {
                continue;
            }
            let gap = if nav.is_empty() { "" } else { "  " };
            let tab = format!("{gap}{} {label}", i + 1);
            used += tab.len();
            nav.push((tab, if active { p.accent } else { p.muted }));
        }
        let gap = w.saturating_sub(used + mode.len() + 2);
        if gap > 0 {
            nav.push((format!("{}●", " ".repeat(gap)), color));
            nav.push((format!(" {mode}"), p.muted));
        }
        app.root().bg(p.bg).padding_x(inset);
        self.tabs.bg(p.panel).set_text(content([nav]));
        let (status, c) = if s.help || s.new_run.is_some() || s.settings.is_some() {
            (String::new(), p.muted)
        } else if s.searching || !s.query.is_empty() {
            (
                format!("/{}{}", s.query, if s.searching { "▏" } else { "" }),
                p.accent,
            )
        } else if let Some(id) = &s.pending_id {
            (
                format!("Submitted {id} · waiting for run snapshot"),
                p.accent,
            )
        } else if let Some(e) = &s.prefs_error {
            (format!(", settings   {e}"), p.warn)
        } else if let Some(e) = &s.data.error {
            (format!("r retry   {e}"), p.warn)
        } else if s.screen == Charts
            && let Some(run) = s.data.runs.get(s.run)
        {
            let name = if run.name.is_empty() {
                &run.run_id
            } else {
                &run.name
            };
            (charts::clip_text(name, w), p.muted)
        } else {
            (String::new(), p.muted)
        };
        self.status.set_text(content([vec![(status, c)]]));
        let shortcuts = if let Some(dialog) = &s.settings {
            dialog.hints()
        } else if let Some(dialog) = &s.new_run {
            dialog.hints()
        } else if s.help {
            "j/k scroll   Esc back   q quit"
        } else if s.searching {
            "Enter apply   Esc cancel"
        } else if s.picker {
            "j/k rollout   p filter   Enter select   Esc close"
        } else if s.modal() {
            "Esc cancel"
        } else {
            "n new run   , settings   ? keys   q quit"
        };
        self.footer.fg(p.muted).set_text(shortcuts);
        s.kitty = s.graphics
            && s.screen == Charts
            && !s.help
            && s.settings.is_none()
            && s.new_run.is_none()
            && !s.trials().is_empty()
            && h >= 16
            && w >= 52;
        if s.kitty {
            let ih = (h * 2 / 5).max(7);
            self.image.height(ih).visible(true);
            let (x, y) = charts::pixel_size(app, &self.image);
            let key = (x, y, s.run, s.light, s.generation);
            if self.last_image != Some(key) {
                if self.image.load(&charts::png(s, x, y)).is_ok() {
                    self.last_image = Some(key);
                } else {
                    s.kitty = false;
                    s.graphics = false;
                }
            }
            if s.kitty {
                h -= ih;
            }
        }
        self.image.visible(s.kitty);
        s.viewport = (w, h);
        let lines = if let Some(dialog) = &s.settings {
            dialog.render(s, w, h)
        } else if let Some(dialog) = &s.new_run {
            dialog.render(s, w, h)
        } else if s.help {
            s.help_row = s.help_row.min(HELP.len().saturating_sub(h));
            help_lines(s, h)
        } else if s.loading {
            vec![vec![("reading runs…".into(), p.muted)]]
        } else if s.data.runs.is_empty() && s.screen != Tasks {
            vec![vec![(
                "No runs yet. Try tb run @systems --oracle or tb tui --demo.".into(),
                p.ink,
            )]]
        } else {
            match s.screen {
                Matrix => matrix::render(s, w, h),
                Screen::Trace => {
                    if s.follow {
                        s.row = trajectory::len(s).saturating_sub(1);
                    }
                    trajectory::render(s, w, h)
                }
                Charts => analytics::render(s, w, h),
                Diff => diff::render(s, w, h),
                Tasks => tasks::render(s, w, h),
            }
        };
        self.body
            .height(h)
            .set_text(content(lines.into_iter().take(h)));
    }
}

fn mount(app: &App, state: State) -> Rc<RefCell<Ui>> {
    app.set_kitty_image_transport(KittyImageTransport::File);
    let text = || Text::new(app, "").wrap(WrapMode::None).height(1);
    let ui = Ui {
        state,
        tabs: text(),
        status: text(),
        body: text(),
        footer: text(),
        image: ImageView::new(app).fit(ImageFit::Fill).visible(false),
        last_image: None,
    };
    app.root()
        .column()
        .add(&ui.tabs)
        .add(&ui.status)
        .add(&ui.image)
        .add(&ui.body)
        .add(&ui.footer);
    let ui = Rc::new(RefCell::new(ui));
    let keys = ui.clone();
    app.on_key_capture(move |cx, key| {
        if key.kind == opentui::input::KeyEventKind::Release {
            return;
        }
        cx.stop_propagation();
        cx.prevent_default();
        let mut ui = keys.borrow_mut();
        if key.matches("ctrl+c")
            || (key.matches("q")
                && !ui.state.searching
                && ui.state.settings.is_none()
                && ui.state.new_run.is_none()
                && !ui.state.modal())
        {
            cx.quit();
            return;
        }
        if key.matches("escape") {
            cx.app().blur();
        }
        ui.state.key(key);
        if let Some(dialog) = &mut ui.state.new_run
            && let Some(text) = dialog.copy.take()
        {
            dialog.message = Some(
                if cx.app().copy_to_clipboard(&text) {
                    "Command copied"
                } else {
                    "Clipboard unavailable"
                }
                .into(),
            );
        }
        ui.draw(cx.app());
    });
    let messages = ui.clone();
    // One wakeup and one paint per burst, even during a large SSE replay.
    app.on_message(move |cx, msg: &Batch| {
        let batch = std::mem::take(&mut *msg.lock().unwrap());
        let mut ui = messages.borrow_mut();
        let mut changed = false;
        for m in batch {
            changed |= ui.state.update(m);
        }
        if changed {
            ui.draw(cx.app());
        }
    });
    let resized = ui.clone();
    app.on_resize(move |cx, _, _| resized.borrow_mut().draw(cx.app()));
    let layout = Rc::downgrade(&ui);
    ui.borrow().image.on_resize(move |cx, _| {
        let Some(layout) = layout.upgrade() else {
            return;
        };
        let mut ui = layout.borrow_mut();
        if ui.state.kitty {
            ui.draw(cx.app());
        }
    });
    let tick = ui.clone();
    app.set_interval(Duration::from_millis(540), move |cx| {
        let mut ui = tick.borrow_mut();
        let s = &mut ui.state;
        if matches!(s.screen, Matrix | Screen::Trace)
            && !s.help
            && s.data
                .runs
                .get(s.run)
                .is_some_and(|r| !r.status.is_terminal())
        {
            s.pulse = !s.pulse;
            ui.draw(cx.app());
        }
    });
    ui.borrow_mut().draw(app);
    ui
}

type Batch = Arc<Mutex<Vec<Update>>>;

pub(super) fn run(opts: TuiOptions) -> anyhow::Result<()> {
    let app = App::new(AppOptions::default()).map_err(|e| anyhow::anyhow!("OpenTUI: {e}"))?;
    app.set_title("tetrabench");
    let graphics = ["TERM", "TERM_PROGRAM"]
        .iter()
        .filter_map(std::env::var_os)
        .any(|v| {
            let name = v.to_string_lossy().to_ascii_lowercase();
            ["kitty", "ghostty", "wezterm"]
                .iter()
                .any(|t| name.contains(t))
        });
    let mut state = State {
        defaults: tb_core::TbConfig::load(Some(&std::env::current_dir()?))?.defaults,
        demo: opts.demo,
        offline: opts.offline,
        auto_graphics: graphics,
        ..Default::default()
    };
    state.load_prefs();
    let worker = if opts.demo {
        state.load_demo();
        None
    } else {
        let (tx, rx) = mpsc::unbounded_channel();
        state.tx = Some(tx);
        state.loading = true;
        let proxy = app.proxy();
        let batch = Batch::default();
        Some(tokio::spawn(client::worker(opts, rx, move |m| {
            if !matches!(m, Update::Event(DaemonEvent::TrialLog { .. })) {
                let mut pending = batch.lock().unwrap();
                pending.push(m);
                if pending.len() == 1 {
                    let _ = proxy.send(batch.clone());
                }
            }
        })))
    };
    mount(&app, state);
    let result = app.run();
    if let Some(task) = worker {
        task.abort();
    }
    result.map_err(|e| anyhow::anyhow!("OpenTUI: {e}"))
}

impl State {
    fn load_demo(&mut self) {
        self.data = client::demo();
        self.data.group_tasks();
        // Start on the most recent complete sweep, next to its baseline.
        self.run = self
            .data
            .runs
            .iter()
            .position(|r| r.status == tb_core::RunStatus::Completed)
            .unwrap_or_default();
    }
}

impl Data {
    fn group_tasks(&mut self) {
        self.tasks
            .sort_unstable_by(|a, b| (self.suites.get(a), a).cmp(&(self.suites.get(b), b)));
    }
}

#[cfg(test)]
mod tests;
