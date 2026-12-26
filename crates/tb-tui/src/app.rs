mod new_run;
mod prefs;
use crate::{
    TuiOptions, charts,
    client::{self, Command, Data, Trace, Update},
    labels,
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
use tb_core::{DaemonEvent, RunDiff, RunStatus, TrialRecord};
use tokio::sync::mpsc;

pub(crate) type Line = Vec<(String, Color)>;

#[derive(Clone, Copy)]
pub(crate) struct Palette {
    pub bg: Color,
    pub panel: Color,
    pub ink: Color,
    pub muted: Color,
    pub accent: Color,
    pub fail: Color,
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
    (Matrix, "Runs"),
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
    pub live_tools: HashMap<String, String>,
    pub show_incomplete: bool,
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
    catalog_query: String,
    trace_task: Option<String>,
    inspected: Option<String>,
    back: Option<(Screen, usize)>,
    trace_origin: Option<String>,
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
    resuming: Option<String>,
    resume_result: Option<Result<String, String>>,
    searching: bool,
    pub(crate) demo: bool,
    pub(crate) offline: bool,
    pub(crate) connected: bool,
    loading: bool,
    graphics: bool,
    generation: usize,
    viewport: (usize, usize),
    pub(crate) tx: Option<mpsc::UnboundedSender<Command>>,
}

impl State {
    fn newest_scored(&self) -> Option<usize> {
        (0..self.data.runs.len()).find(|&i| self.run_visible(i) && labels::scored(self, i) > 0)
    }
    fn initial_run(&self) -> usize {
        (0..self.data.runs.len())
            .find(|&i| self.data.runs[i].status == RunStatus::Running && self.run_visible(i))
            .or_else(|| self.newest_scored())
            .or_else(|| (0..self.data.runs.len()).find(|&i| self.run_visible(i)))
            .unwrap_or_default()
    }
    pub fn run_visible(&self, i: usize) -> bool {
        self.data
            .runs
            .get(i)
            .is_some_and(|_| self.show_incomplete || !self.incomplete(i))
    }
    pub fn incomplete(&self, i: usize) -> bool {
        self.data.runs.get(i).is_some_and(|r| {
            if !r.status.is_terminal() && !self.offline && !self.data.from_disk {
                return false;
            }
            // A one-off launch that never produced a grade is an empty smoke
            // test. Keep genuine zero-percent grades and failed sweeps visible.
            labels::scored(self, i) == 0
                || matches!(self.records(i), [t] if r.total <= 1 && t.reward.is_none()
                    && t.status != tb_core::TrialStatus::Passed)
        })
    }
    fn resume_target(&self) -> Result<(&str, u64), &'static str> {
        if self.demo || self.offline || self.data.from_disk {
            return Err("Resume requires a live daemon");
        }
        let run = self
            .data
            .runs
            .get(self.run)
            .filter(|_| self.run_visible(self.run))
            .ok_or("Select a run to resume")?;
        if !matches!(run.status, RunStatus::Cancelled | RunStatus::Failed) {
            return Err("Only cancelled or failed runs can resume");
        }
        // scheduler::unfinished retries every planned trial except a stored pass.
        let count = run.total.saturating_sub(run.passed);
        if count == 0 {
            return Err("No trials to resume");
        }
        Ok((&run.run_id, count))
    }
    fn resume_hint(&self, count: u64) -> String {
        let cancelled = self
            .trials()
            .iter()
            .filter(|t| t.status == tb_core::TrialStatus::Cancelled)
            .count() as u64;
        let noun = if count == 1 { "trial" } else { "trials" };
        if cancelled == count {
            format!("R Resume {count} cancelled {noun}")
        } else if (1..count).contains(&cancelled) {
            format!("R Resume {count} {noun} ({cancelled} cancelled)")
        } else {
            format!("R Resume {count} non-passing {noun}")
        }
    }
    fn live_step(&mut self, id: &str, step: &tb_core::AtifStep) {
        let count = self.live_steps.entry(id.to_owned()).or_default();
        if step.step_id < *count {
            return;
        }
        *count = step.step_id;
        if let Some(tool) = step.tool_calls.last() {
            self.live_tools.insert(id.to_owned(), labels::tool(tool));
        } else {
            self.live_tools.remove(id);
        }
    }
    fn modal(&self) -> bool {
        match self.screen {
            Matrix => self.grid.info.is_some(),
            Screen::Trace => self.timeline.info,
            Tasks => tasks::modal(self),
            Diff => diff::modal(self),
            _ => false,
        }
    }
    pub fn palette(&self) -> Palette {
        let [bg, panel, ink, muted, accent, fail] = if self.light {
            [0xecefeb, 0xf4f6f3, 0x161d1f, 0x526066, 0x0f766e, 0xb91c1c]
        } else {
            [0x101315, 0x171c20, 0xe6ecef, 0x8c9aa3, 0x2dd4bf, 0xf87171]
        }
        .map(Color::hex);
        Palette {
            bg,
            panel,
            ink,
            muted,
            accent,
            fail,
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
        self.timeline.new_trial();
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
            self.timeline.clear_filter();
            let origin = self.run;
            if source == Tasks {
                self.trace_task = tasks::selected(self).map(str::to_owned);
                if let Some(id) = &self.trace_task
                    && let Some(run) = tasks::latest_scored(self, id)
                {
                    self.run = run;
                }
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
            if source == Matrix && self.inspected.is_some() {
                self.run = matrix::selected_run(self);
            }
            if origin != self.run {
                self.trace_origin = self.data.runs.get(origin).map(|r| r.run_id.clone());
            }
            if matches!(source, Diff | Tasks) {
                self.back = Some((source, source_row));
            }
            self.open_trace();
        } else if self.screen == Screen::Trace {
            if let Some(id) = self.trace_origin.take()
                && matches!(next, Matrix | Tasks)
                && let Some(origin) = self.data.runs.iter().position(|r| r.run_id == id)
            {
                self.run = origin;
            }
            self.inspected = None;
            self.trace_task = None;
            self.trace = Trace::default();
        }
        self.screen = next;
        if source == Matrix {
            self.matrix_query = std::mem::take(&mut self.query);
        } else if source == Tasks && next == Screen::Trace {
            self.catalog_query = std::mem::take(&mut self.query);
        } else if next != Tasks {
            self.catalog_query.clear();
        }
        self.query = if next == Matrix {
            std::mem::take(&mut self.matrix_query)
        } else if next == Tasks && source == Screen::Trace {
            std::mem::take(&mut self.catalog_query)
        } else {
            String::new()
        };
        self.detail_scroll.set(None);
        self.patch = false;
        self.row = if next == Matrix { self.task_row } else { 0 };
        if next == Diff {
            diff::auto_select(self);
            self.compare();
        } else if next == Charts {
            self.select_scored();
        } else if next == Matrix && !self.run_visible(self.run) {
            self.shift_run(1, false);
        }
    }
    fn select_scored(&mut self) {
        if (!self.run_visible(self.run) || labels::scored(self, self.run) == 0)
            && let Some(run) = self.newest_scored()
        {
            self.run = run;
            self.row = 0;
            self.task_row = 0;
            self.col = 0;
            self.attempt = 0;
        }
    }
    pub(crate) fn shift_run(&mut self, delta: isize, baseline: bool) {
        let n = self.data.runs.len();
        if n < 2 {
            return;
        }
        let start = if baseline { self.base } else { self.run };
        let Some(next) = (1..n)
            .map(|step| (start as isize + delta * step as isize).rem_euclid(n as isize) as usize)
            .find(|&i| {
                (!baseline || i != self.run)
                    && self.run_visible(i)
                    && (self.screen != Charts || labels::scored(self, i) > 0)
            })
        else {
            return;
        };
        if self.screen != Tasks {
            self.row = 0;
        }
        if baseline {
            self.base = next;
            self.compare();
        } else {
            self.run = next;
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
                let (rows, cols, attempts) = matrix::shape(self);
                if vertical {
                    self.row = step(self.row, rows);
                } else if cols > 1 {
                    self.col = step(self.col, cols);
                } else if attempts > 1 {
                    self.attempt =
                        (self.attempt as isize + d).rem_euclid(attempts as isize) as usize;
                    return;
                } else {
                    self.shift_run(d, false);
                }
                self.attempt = 0;
            }
            Screen::Trace => {
                if self.picker {
                    self.shift_rollout(d);
                    return;
                }
                self.follow = false;
                if vertical || self.patch || !self.timeline.timeline() {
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
        self.resume_result = None;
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
            if !self.query.is_empty() {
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
                let run = self.run;
                self.select_screen(screen);
                self.row = row;
                self.base = base;
                if screen == Diff {
                    self.run = run;
                }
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
        } else if key.matches("enter") && self.screen == Charts {
            self.select_screen(Matrix);
        } else if key.matches("enter") && self.picker {
            self.picker = false;
        } else if key.matches("enter")
            && matches!(self.screen, Matrix | Diff | Tasks)
            && (self.screen != Matrix
                || self.run_visible(self.run) && matrix::selected(self).is_some())
            && (self.screen != Diff || diff::len(self) > 0)
            && (self.screen != Tasks || tasks::selected(self).is_some())
        {
            self.select_screen(Screen::Trace);
        } else if key.matches("t") {
            self.light = !self.light;
        } else if key.matches("shift+h") && self.screen == Matrix {
            self.show_incomplete = !self.show_incomplete;
            if !self.run_visible(self.run) {
                self.shift_run(1, false);
            }
        } else if key.matches("shift+r") && self.screen == Matrix {
            if self.resuming.is_none() {
                match self.resume_target() {
                    Ok((id, _)) => {
                        self.send(Command::Resume(id.to_owned()));
                        self.resuming = Some(id.to_owned());
                    }
                    Err(reason) => self.resume_result = Some(Err(reason.into())),
                }
            }
        } else if key.matches("r") {
            self.send(Command::Refresh);
            self.inspect();
        } else if key.matches("/") {
            if self.screen == Matrix {
                self.col = 0;
                self.attempt = 0;
            } else if self.screen != Tasks {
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
            Update::Resumed(result) => {
                self.resuming = None;
                self.resume_result = Some(
                    result
                        .map(|r| format!("Resume · {} · {}", r.status, r.run_id))
                        .map_err(|e| format!("Resume failed: {e}")),
                );
            }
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
                let selected = index(self.run);
                self.data = data;
                self.run = selected
                    .filter(|&i| !self.loading && (self.screen != Matrix || self.run_visible(i)))
                    .unwrap_or_else(|| self.initial_run());
                if self.screen == Charts {
                    self.select_scored();
                }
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
                    self.live_step(&id, step);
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
                    self.live_step(&trial_id, &step);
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
                    if self.screen == Matrix && !self.run_visible(self.run) {
                        self.shift_run(1, false);
                    }
                }
                DaemonEvent::TrialStarted(t) | DaemonEvent::TrialFinished(t) => {
                    self.live_steps.remove(&t.trial_id);
                    self.live_tools.remove(&t.trial_id);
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
                    // A comparison chart can include any run sharing the task set.
                    self.generation = self.generation.wrapping_add(1);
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
        "1–5 views   Tab next (Tasks: mine)   Shift+Tab previous   Esc back",
    ),
    (
        "",
        "j/k move   [ ] switch runs   Enter inspect   n new run   , settings",
    ),
    (
        "",
        "r refresh (except Diff)   t theme (except Trace/Tasks)   ? help   q quit",
    ),
    (
        "Runs",
        "h/l column or attempt   a attempt   i info   / filter   m metric   o toggle oracle",
    ),
    ("", "C compare runs   d open Diff   H show incomplete"),
    (
        "",
        "R resume cancelled/failed run (retries every trial except passes)",
    ),
    ("", "s sort: failures first → suite → hardest → name"),
    (
        "Trace",
        "[ ] rollout   b picker   p filter picker   / search",
    ),
    (
        "",
        "h/l scroll output   d patch   g toggle generated   G/f follow live steps",
    ),
    (
        "",
        "v timeline/filter   p prompt   Enter/e fold   i info   t timestamps",
    ),
    (
        "",
        "L logs   V verifier   PgUp/PgDn page prompt   r refresh   Esc back",
    ),
    (
        "Pareto",
        "j/k scroll   h/l runs   x/y axes   L log scale   c CI   s suite   b graphics",
    ),
    (
        "Diff",
        "a/b pick runs   h/l baseline   [ ] candidate   s swap",
    ),
    ("", "m metric   u unchanged   r samples   i confidence"),
    (
        "Tasks",
        "s suite   t tag   i expand   c check   n run selected   Tab mine",
    ),
    ("Mine", "s score   L limit   d draft   Tab tasks"),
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
            ("disk · last-known", p.muted)
        } else if s.data.from_disk {
            ("disk fallback · last-known", p.muted)
        } else if s.connected {
            ("live", p.muted)
        } else if !s.data.runs.is_empty() {
            ("reconnecting · last-known", p.muted)
        } else {
            ("reconnecting", p.muted)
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
        let gap = w.saturating_sub(used + mode.chars().count() + 2);
        if gap > 0 {
            nav.push((format!("{}●", " ".repeat(gap)), color));
            nav.push((format!(" {mode}"), p.muted));
        }
        app.root().bg(p.bg).padding_x(inset);
        self.tabs.bg(p.panel).set_text(content([nav]));
        let (status, c) = if s.help || s.new_run.is_some() || s.settings.is_some() {
            (String::new(), p.muted)
        } else if let Some(id) = &s.resuming {
            (format!("Resuming {id}…"), p.accent)
        } else if let Some(result) = &s.resume_result {
            match result {
                Ok(msg) => (msg.clone(), p.accent),
                Err(msg) => (msg.clone(), p.muted),
            }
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
            (format!(", settings   {e}"), p.muted)
        } else if let Some(e) = &s.data.error {
            let retry = if s.screen == Diff {
                "1 then r retry"
            } else {
                "r retry"
            };
            (format!("{retry}   {e}"), p.muted)
        } else if s.screen == Charts
            && let Some(run) = s.data.runs.get(s.run)
        {
            (
                format!("{} · {}", run.status, labels::title(s, s.run)),
                p.muted,
            )
        } else {
            (String::new(), p.muted)
        };
        let compact = matches!(s.screen, Matrix | Screen::Trace) && status.is_empty();
        h += usize::from(compact);
        self.status.visible(!compact);
        self.status
            .set_text(content([vec![(charts::clip_text(&status, w), c)]]));
        let resume;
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
        } else if s.screen == Tasks && tasks::reading(s) {
            "Esc back"
        } else if s.screen == Matrix && s.grid.info.is_some() {
            "j/k scroll   y copy command   i/Esc back"
        } else if s.modal() {
            "Esc back"
        } else if s.data.runs.is_empty() && s.screen != Tasks {
            "5 tasks   , settings   ? keys   q quit"
        } else if s.screen == Matrix && !s.run_visible(s.run) {
            "H show all   n new run   , settings   ? keys   q quit"
        } else if s.screen == Matrix {
            if s.resuming.is_none()
                && let Ok((_, count)) = s.resume_target()
            {
                resume = format!(
                    "{}   [ ] run   a attempt   Enter trace   i info   C compare   ? keys",
                    s.resume_hint(count)
                );
                &resume
            } else if w < 88 {
                "[ ] run   h/l move   Enter trace   i info   C compare   H   ? keys"
            } else if s.offline || s.demo {
                "[ ] run  h/l move  Enter trace  i info  C compare  H filter  n preview  , settings  ? keys"
            } else {
                "[ ] run  h/l move  Enter trace  i info  C compare  H filter  n new run  , settings  ? keys"
            }
        } else if s.screen == Screen::Trace {
            if s.timeline.prompt() {
                "[ ] rollout  b picker  / search  p prompt  v timeline  V verifier  d diff  L logs  ?"
            } else {
                "[ ] rollout  b picker  / search  p prompt  Enter fold  i info  h/l output  Esc back  ?"
            }
        } else if s.screen == Charts {
            "j/k scroll   h/l runs   Enter open   x/y axes   L scale   s suite   b graphics   Esc back   ?"
        } else if s.screen == Diff {
            "a/b pick runs   s swap   u unchanged   Enter trace   Esc back   ? keys   q quit"
        } else if s.offline || s.demo {
            "n preview   , settings   ? keys   q quit"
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
            let (heading, action) = if s.offline || s.data.from_disk {
                (
                    "No runs loaded from disk",
                    if s.screen == Diff {
                        "1 then r  Reload runs"
                    } else {
                        "r  Reload runs"
                    },
                )
            } else {
                ("No runs loaded", "n  Configure a new run")
            };
            vec![
                vec![],
                vec![(heading.into(), p.ink)],
                vec![],
                vec![(action.into(), p.accent)],
                vec![("5  Browse tasks".into(), p.accent)],
                vec![],
                vec![("Explore sample runs with tb tui --demo".into(), p.muted)],
            ]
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
        if ui.state.screen == Matrix && ui.state.grid.info.is_some() && key.matches("y") {
            if let Some(command) = matrix::command(&ui.state) {
                ui.state.grid.copied = Some(cx.app().copy_to_clipboard(&command));
            }
        } else {
            ui.state.key(key);
        }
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
            && (s.demo || (s.connected && !s.offline && !s.data.from_disk))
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
        self.run = self.initial_run();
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

#[cfg(test)]
mod run_controls {
    use super::*;
    use opentui::testing::TestApp;
    use tb_core::{AtifStep, RunSummary, StepKind};

    #[test]
    fn hide_skips_unscored_and_resume_only_targets_the_visible_failed_run_once() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut state = State {
            tx: Some(tx),
            ..Default::default()
        };
        let mut data = client::demo();
        data.runs.truncate(2);
        data.runs.insert(
            1,
            RunSummary {
                run_id: "smoke".into(),
                status: RunStatus::Cancelled,
                total: 1,
                ..Default::default()
            },
        );
        state.update(Update::Data(data));
        let app = TestApp::new(96, 28);
        let ui = mount(&app, state);
        app.press("shift+r");
        app.press("]");
        assert_eq!(ui.borrow().state.run, 2);
        app.press("shift+r");
        assert!(rx.try_recv().is_err());
        app.press("shift+h");
        app.press("[");
        assert!(
            app.render()
                .row(27)
                .contains("R Resume 1 non-passing trial")
        );
        app.press("shift+r");
        app.press("shift+r");
        assert!(matches!(rx.try_recv(), Ok(Command::Resume(id)) if id == "smoke"));
        assert!(rx.try_recv().is_err());
        ui.borrow_mut()
            .state
            .update(Update::Resumed(Err("conflict".into())));
        app.press("shift+h");
        assert_eq!(ui.borrow().state.run, 2);
    }

    #[test]
    fn resume_counts_missing_and_failed_trials_but_never_passes() {
        use tb_core::TrialStatus::{Cancelled, Failed, Passed};
        let mut state = State::default();
        state.data.runs.push(RunSummary {
            run_id: "mixed".into(),
            status: RunStatus::Cancelled,
            total: 3,
            passed: 1,
            ..Default::default()
        });
        let trial = |status| TrialRecord {
            status,
            ..Default::default()
        };
        state.data.trials.insert(
            "mixed".into(),
            vec![trial(Passed), trial(Cancelled), trial(Cancelled)],
        );
        let (_, count) = state.resume_target().unwrap();
        assert_eq!(state.resume_hint(count), "R Resume 2 cancelled trials");
        state.data.runs[0].total = 5;
        state
            .data
            .trials
            .get_mut("mixed")
            .unwrap()
            .push(trial(Failed));
        let (_, count) = state.resume_target().unwrap();
        assert_eq!(state.resume_hint(count), "R Resume 4 trials (2 cancelled)");
        state.data.runs[0].passed = 5;
        assert!(state.resume_target().is_err());
    }

    #[test]
    fn charts_open_on_newest_scored_and_skip_unscored_in_both_directions() {
        let mut state = State::default();
        let mut data = client::demo();
        data.runs.truncate(3);
        data.runs[0].status = RunStatus::Cancelled;
        data.trials.remove(&data.runs[0].run_id);
        state.update(Update::Data(data));
        assert_eq!(state.run, 1);
        state.show_incomplete = true;
        state.shift_run(-1, false);
        assert_eq!(state.run, 0);
        state.select_screen(Charts);
        assert_eq!(state.run, 1);
        state.shift_run(-1, false);
        assert_eq!(state.run, 2);
        state.shift_run(1, false);
        assert_eq!(state.run, 1);
    }

    #[test]
    fn latest_step_owns_the_tool_name() {
        let mut state = State::default();
        let mut step = AtifStep::new(4, StepKind::ToolCall, "");
        step.tool_calls.push(tb_core::ToolCall {
            function_name: "shell".into(),
            arguments: serde_json::json!({"command": "pytest -q"}),
            ..Default::default()
        });
        state.live_step("trial", &step);
        state.live_step("trial", &AtifStep::new(3, StepKind::Assistant, ""));
        assert_eq!(state.live_tools["trial"], "shell: pytest");
        state.live_step("trial", &AtifStep::new(5, StepKind::Assistant, ""));
        assert!(!state.live_tools.contains_key("trial"));
    }
}
