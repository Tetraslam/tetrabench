mod new_run;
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
    (Matrix, "runs"),
    (Screen::Trace, "trajectory"),
    (Charts, "charts"),
    (Diff, "diff"),
    (Tasks, "tasks"),
];

#[derive(Default)]
pub(crate) struct State {
    pub data: Data,
    pub trace: Trace,
    pub live_steps: HashMap<String, u64>,
    pub detail_scroll: Cell<Option<usize>>,
    pub diff: RunDiff,
    pub run: usize,
    pub base: usize,
    pub row: usize,
    pub col: usize,
    pub attempt: usize,
    pub query: String,
    pub follow: bool,
    pub patch: bool,
    pub pulse: bool,
    pub kitty: bool,
    screen: Screen,
    task_row: usize,
    inspected: Option<String>,
    back: Option<(Screen, usize)>,
    light: bool,
    help: bool,
    defaults: tb_core::RunDefaults,
    new_run: Option<NewRun>,
    pending_id: Option<String>,
    searching: bool,
    demo: bool,
    offline: bool,
    connected: bool,
    loading: bool,
    graphics: bool,
    generation: usize,
    viewport: (usize, usize),
    tx: Option<mpsc::UnboundedSender<Command>>,
}

impl State {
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
    fn send(&self, cmd: Command) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(cmd);
        }
    }
    fn inspect(&mut self) {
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
    fn compare(&mut self) {
        if self.screen == Diff {
            self.diff = RunDiff::compute(self.records(self.base), self.trials(), 2000, 4740);
            self.row = self.row.min(self.diff.tasks.len().saturating_sub(1));
        }
    }
    fn baseline(&mut self) {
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
        let source = self.screen;
        let source_row = self.row;
        self.row = self.task_row;
        if next == Screen::Trace {
            self.inspected = match source {
                Diff => self
                    .diff
                    .tasks
                    .get(source_row)
                    .and_then(|t| diff::example(self.trials(), &t.task_id, t.b.passed())),
                Tasks => self
                    .data
                    .tasks
                    .get(source_row)
                    .and_then(|id| diff::example(self.trials(), id, false)),
                _ => matrix::selected(self),
            }
            .map(|t| t.trial_id.clone());
            if matches!(source, Diff | Tasks) {
                self.back = Some((source, source_row));
            }
            self.trace = Trace::default();
            self.inspect();
        } else if self.screen == Screen::Trace {
            self.inspected = None;
            self.trace = Trace::default();
        }
        self.screen = next;
        self.query.clear();
        self.detail_scroll.set(None);
        self.follow = false;
        self.patch = false;
        if next != Matrix {
            self.row = 0;
        }
        if next == Diff {
            self.baseline();
        }
    }
    fn shift_run(&mut self, delta: isize, baseline: bool) {
        let n = self.data.runs.len();
        if n < 2 {
            return;
        }
        let shift = |i: usize| (i as isize + delta).rem_euclid(n as isize) as usize;
        self.row = 0;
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
            if self.screen == Screen::Trace {
                self.screen = Matrix;
                self.select_screen(Screen::Trace);
            }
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
                    Diff => self.diff.tasks.len().saturating_sub(1),
                    Tasks => self.data.tasks.len().saturating_sub(1),
                    _ => analytics::max_row(self, w, h),
                };
                self.row = step(self.row, max + 1);
            }
        }
    }
    fn key(&mut self, key: &KeyEvent) {
        if self.new_run.is_some() {
            self.launch_key(key);
            return;
        }
        let esc = key.matches("escape");
        if self.searching || esc || key.matches("/") || key.matches("d") || key.matches("shift+g") {
            self.detail_scroll.set(None);
        }
        if self.searching {
            if esc || key.matches("enter") {
                self.searching = false;
                if esc {
                    self.query.clear();
                }
            } else if key.matches("backspace") {
                self.query.pop();
            } else if let KeyCode::Char(c) = key.code
                && !c.is_control()
            {
                self.query.push(c);
            }
            self.row = 0;
        } else if key.matches("?") {
            self.help = !self.help;
        } else if esc {
            if self.help {
                self.help = false;
            } else if !self.query.is_empty() {
                self.query.clear();
                self.row = 0;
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
        } else if !self.help {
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
            } else if key.matches("enter") && matches!(self.screen, Matrix | Diff | Tasks) {
                self.select_screen(Screen::Trace);
            } else if key.matches("t") {
                self.light = !self.light;
            } else if key.matches("r") {
                self.send(Command::Refresh);
                self.inspect();
            } else if key.matches("/") {
                self.select_screen(Screen::Trace);
                self.searching = true;
                self.follow = false;
                self.query.clear();
                self.row = 0;
            } else if key.matches("d") && self.screen == Screen::Trace {
                self.patch = !self.patch;
                self.row = 0;
                self.follow = false;
                self.query.clear();
            } else if key.matches("d") {
                self.select_screen(Diff);
            } else if key.matches("shift+g") && self.screen == Screen::Trace {
                self.follow = !self.follow;
            } else if key.matches("[") || key.matches("]") {
                self.shift_run(if key.matches("[") { -1 } else { 1 }, false);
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
    }
    fn update(&mut self, msg: Update) -> bool {
        match msg {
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
                data.tasks.sort_unstable();
                if self.screen == Tasks {
                    self.row = self.row.min(data.tasks.len().saturating_sub(1));
                }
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
                if self.screen == Screen::Trace && self.trial().is_none() {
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
                    let count = self.live_steps.entry(trial_id.clone()).or_default();
                    *count = (*count).max(step.step_id);
                    if self.inspected.as_ref() != Some(&trial_id)
                        || self
                            .data
                            .runs
                            .get(self.run)
                            .is_none_or(|run| run.run_id != run_id)
                    {
                        return self.screen == Matrix
                            && self
                                .data
                                .runs
                                .get(self.run)
                                .is_some_and(|run| run.run_id == run_id);
                    }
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
                        self.inspected = matrix::selected(self).map(|t| t.trial_id.clone());
                        self.inspect();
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

const HELP: [&str; 13] = [
    " KEYBOARD   /   Esc to return",
    " 1–5       runs · trajectory · charts · diff · tasks & engines",
    " n         new run (starts with the selected task on view 5)",
    " Tab       next view     Shift+Tab   previous view",
    " j/k       tasks, steps or rows     h/l   models or runs",
    " [ / ]     previous / next run      a     next attempt",
    " Enter     inspect selected trial   Esc   back",
    " /         find in trace or patch   G     follow newest step",
    " d         compare runs (in trajectory: toggle patch)",
    " h/l       change baseline A in diff    [ / ]   change B",
    " b         toggle Braille / image charts",
    " t         toggle daylight              r       refresh",
    " ?         shortcuts                    q       quit",
];

impl Ui {
    fn draw(&mut self, app: &App) {
        let s = &mut self.state;
        let p = s.palette();
        let (cols, rows) = app.size();
        let w = usize::from(cols);
        let mut h = usize::from(rows).saturating_sub(3);
        let mode = if s.demo {
            "DEMO"
        } else if s.offline {
            "DISK"
        } else if s.connected {
            "LIVE"
        } else {
            "RECONNECTING"
        };
        let mut nav = vec![(
            format!(" tb  {mode}  "),
            if mode == "RECONNECTING" {
                p.warn
            } else {
                p.ink
            },
        )];
        for (i, (view, label)) in VIEWS.iter().enumerate() {
            let n = i + 1;
            if s.screen == *view {
                nav.push((format!("[{n} {label}]"), p.accent));
            } else if w >= 70 {
                nav.push((format!(" {n} {label} "), p.muted));
            }
        }
        app.root().bg(p.bg);
        self.tabs.bg(p.panel).set_text(content([nav]));
        let context = match s.screen {
            Matrix => "j/k task   h/l model   [ ] run   a attempt   Enter inspect",
            Screen::Trace => "j/k step   h/l output   / search   G follow   d patch   Esc back",
            Charts => "j/k scroll ↓ reliability · suites · latency   [ ] run   b graphics",
            Diff => "h/l baseline A   [ ] candidate B   j/k task   Enter inspect B",
            Tasks => "j/k task   [ ] run   Enter inspect trial",
        };
        let (status, c) = if s.new_run.is_some() {
            (
                " NEW RUN   ↑↓ field   ←→ change   Enter launch   Esc cancel".into(),
                p.accent,
            )
        } else if let Some(id) = &s.pending_id {
            (
                format!(" Submitted {id} · waiting for run snapshot"),
                p.accent,
            )
        } else if s.help {
            (" shortcuts".into(), p.accent)
        } else if s.searching || !s.query.is_empty() {
            (
                format!(" /{}{}", s.query, if s.searching { "▏" } else { "" }),
                p.accent,
            )
        } else if let Some(e) = &s.data.error {
            (format!(" r retry   {e}"), p.warn)
        } else {
            (format!(" {context}"), p.muted)
        };
        self.status.set_text(content([vec![(status, c)]]));
        let shortcuts = match w {
            106.. => {
                " 1–5 views   n new run   hjkl move   Enter/Esc   / search   d diff   t theme   r refresh   ? help   q quit"
            }
            73.. => " 1–5 views  n new run  hjkl  Enter/Esc  / find  d diff  ? help  q quit",
            _ => " n new run  1–5 views  ? help  q quit",
        };
        self.footer.bg(p.panel).fg(p.ink).set_text(shortcuts);
        s.kitty = s.graphics
            && s.screen == Charts
            && !s.help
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
        let lines = if let Some(dialog) = &s.new_run {
            dialog.render(s, w, h)
        } else if s.help {
            HELP.iter()
                .enumerate()
                .map(|(i, t)| vec![(t.to_string(), if i == 0 { p.accent } else { p.ink })])
                .collect()
        } else if s.loading {
            vec![vec![(" reading runs…".into(), p.muted)]]
        } else if s.data.runs.is_empty() && s.screen != Tasks {
            vec![vec![(
                " No runs yet. Try tb run @systems --oracle or tb tui --demo.".into(),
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
        if key.matches("ctrl+c") || (!ui.state.searching && key.matches("q")) {
            cx.quit();
            return;
        }
        if key.matches("escape") {
            cx.app().blur();
        }
        ui.state.key(key);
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
        graphics,
        ..Default::default()
    };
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
        self.data.tasks.sort_unstable();
        // Start on the most recent complete sweep, next to its baseline.
        self.run = self
            .data
            .runs
            .iter()
            .position(|r| r.status == tb_core::RunStatus::Completed)
            .unwrap_or_default();
    }
}

#[cfg(test)]
mod tests;
