//! Engines: every sandbox backend on one roster, and the one under the cursor in full beside
//! it. A healthy system is quiet. Teal is work in flight or a probe running; red is a
//! configured engine that is broken, and nothing else. An optional backend nobody set up is
//! not a fault, a reading the daemon does not send says so, and neither is drawn as a zero.

use rune::{Align, Color, El, LoopSpec, ScrollSpec, Tx, col, el, row, text};
use rune_ui::{
    Button, ButtonSize, ButtonTone, Paint, Picker, PickerOption, PickerState, Toast, interact,
    ornament,
};
use tb_core::EngineProbeResponse;

use super::Hint;
use crate::app::{App, Conn, Press};
use crate::client::Req;
use crate::data::{EngineRow, EngineState, Engines, Layer, Probe, Reading, Sandbox, Slot};
use crate::picker::shell;
use crate::ui;

/// Under this pane width the inspector goes beneath the roster.
const SPLIT_MIN: f32 = 1000.0;
const ENGINE_ROW_H: f32 = 36.0;
const FACT_H: f32 = 28.0;
/// Pool slots drawn before the rest are only counted.
const SLOTS_DRAWN: usize = 96;
/// Modal trials listed before the rest are only counted.
const TRIALS_DRAWN: usize = 5;
const DASH: &str = "\u{2013}";

const BOOTING: LoopSpec = LoopSpec::opacity(1.6, 0.0, 1.0, 0.35);

/// Rest between one answer and the next question. Asking makes the daemon check every engine,
/// which can start processes; the pool itself is pushed as it changes.
const POLL_SECS: f64 = 10.0;
/// How long the fixture takes to answer a probe.
const DEMO_PROBE_SECS: f64 = 0.45;

const ABSENT: &str = "not reported";

#[derive(Default)]
pub struct State {
    /// The engine row the cursor is on.
    pub(crate) row: usize,
    /// A poll is out and unanswered.
    asked: bool,
    due: f64,
    interval: Option<f64>,
    paused: bool,
    options: bool,
    suite: Option<String>,
    suite_picker: PickerState,
    /// Fixture probes in flight, and when each answers.
    demo_probes: Vec<(String, f64)>,
}

impl State {
    /// A settings edit made while the daemon was connecting wins over startup.
    pub(crate) fn initial_interval(&mut self, interval: std::time::Duration) {
        if self.interval.is_none() {
            self.set_interval(interval);
        }
    }

    pub fn set_interval(&mut self, interval: std::time::Duration) {
        let seconds = interval.as_secs_f64().max(1.);
        if self.due > 0. {
            self.due += seconds - self.interval.unwrap_or(POLL_SECS);
        }
        self.interval = Some(seconds);
    }

    /// Whether to poll now. True once per answer, so a slow daemon is never asked twice.
    pub fn ask(&mut self, now: f64) -> bool {
        let ask = !self.paused && !self.asked && now >= self.due;
        self.asked |= ask;
        ask
    }

    pub fn answered(&mut self, now: f64) {
        self.asked = false;
        self.due = now + self.interval.unwrap_or(POLL_SECS);
    }

    /// When to look again; never while an answer, which wakes the window itself, is on its way.
    pub fn due(&self) -> f64 {
        if self.asked || self.paused {
            f64::INFINITY
        } else {
            self.due
        }
    }

    /// When the fixture's next probe answers.
    pub fn demo_due(&self) -> Option<f64> {
        self.demo_probes.iter().map(|(_, at)| *at).reduce(f64::min)
    }
}

/// What every section draws from.
#[derive(Clone, Copy)]
struct Panel<'a> {
    p: Paint,
    e: &'a Engines,
    now_unix: i64,
    /// The daemon has reported at least once.
    seen: bool,
    /// The readings are current: anything in flight may be drawn as live.
    current: bool,
}

impl Panel<'_> {
    /// The ink of work in flight; a stale snapshot has none.
    fn live(&self) -> Color {
        if self.current {
            self.p.accent()
        } else {
            self.p.muted()
        }
    }

    /// The ink of a fault; a stale snapshot's is history.
    fn fault(&self) -> Color {
        if self.current {
            self.p.danger()
        } else {
            self.p.muted()
        }
    }

    /// The reading as printed, or the words for not having one. `pending` says why the daemon
    /// has nothing measured yet.
    fn said<T>(
        &self,
        r: &Reading<T>,
        show: impl FnOnce(&T) -> String,
        pending: &'static str,
    ) -> Said {
        match r {
            Reading::Taken(v) => Said::Figure(show(v)),
            _ if !self.e.polled => Said::Quiet(DASH),
            Reading::Pending => Said::Quiet(pending),
            Reading::Absent => Said::Quiet(ABSENT),
        }
    }

    fn pulse(&self, el: El) -> El {
        if self.current && !self.p.reduced_motion {
            el.looping(BOOTING)
        } else {
            el
        }
    }
}

/// What a cell prints: a figure in its own ink, or quiet words where there is none.
enum Said {
    Figure(String),
    Quiet(&'static str),
}

impl Said {
    fn new(seen: bool, show: impl FnOnce() -> String) -> Self {
        if seen {
            Self::Figure(show())
        } else {
            Self::Quiet(DASH)
        }
    }
}

fn ms(v: f32) -> String {
    if v < 10.0 {
        format!("{v:.1} ms")
    } else {
        ui::dur(v.round() as u64)
    }
}

/// An error without the errno tail that repeats it.
fn cause(note: &str) -> &str {
    let note = note.trim();
    let note = note.rfind(" (os error ").map_or(note, |at| &note[..at]);
    if note.is_empty() {
        "no cause given"
    } else {
        note
    }
}

/// `3d 04h`, `4h 17m`, `17m 05s`, `24s`.
fn uptime(secs: u64) -> String {
    let (d, h, m) = (secs / 86_400, secs % 86_400 / 3600, secs % 3600 / 60);
    match (d, h) {
        (0, 0) if m == 0 => format!("{secs}s"),
        (0, 0) => format!("{m}m {:02}s", secs % 60),
        (0, _) => format!("{h}h {m:02}m"),
        _ => format!("{d}d {h:02}h"),
    }
}

/// The first eight characters of an id, enough to tell the trials in flight apart.
fn short_id(id: &str) -> String {
    id.strip_prefix("sb-")
        .unwrap_or(id)
        .chars()
        .take(8)
        .collect()
}

/// `path` with this user's home as `~`.
fn home(path: &str) -> String {
    std::env::var("HOME")
        .ok()
        .filter(|h| h.len() > 1)
        .and_then(|h| path.strip_prefix(&h)?.strip_prefix('/').map(str::to_owned))
        .map_or_else(|| path.to_owned(), |rest| format!("~/{rest}"))
}

/// `1 engine`, `12 polls`.
fn counted(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// What an engine is for, in one sentence.
fn purpose(kind: &str) -> &'static str {
    match kind {
        "local-ns" => "Fastest local sandboxes via Linux namespaces + btrfs reflinks",
        "docker" => "Full container isolation with a warm pool",
        "modal" => "Detached cloud fan-out on Modal sandboxes",
        "harbor" => "Upstream Harbor Python task bridge",
        "ssh" => "Remote Linux host over multiplexed OpenSSH",
        "plugin" => "Custom JSON-RPC sandbox backend",
        _ => "Sandbox backend registered with tbd",
    }
}

/// How to switch an optional engine on: the setting, then what it buys.
fn setup_guide(kind: &str) -> (&'static str, &'static str) {
    match kind {
        "ssh" => (
            "TB_SSH_HOST=user@host",
            "Set it for tbd and restart. Trials then run on that host.",
        ),
        "plugin" => (
            "TB_ENGINE_PLUGIN=/path/to/plugin",
            "Set it for tbd and restart. The plugin answers sandbox calls over JSON-RPC.",
        ),
        _ => (
            "tb doctor",
            "Says what this engine needs before tbd can use it.",
        ),
    }
}

/// What a fault or a shortfall asks of the reader. Keeps the scope of a check honest: what
/// the daemon said, never more.
fn guidance(r: &EngineRow) -> &str {
    let why = cause(&r.note);
    match r.kind.as_str() {
        "local-ns" if why.contains("without isolation") => {
            "No isolation. Enable user namespaces or use another engine."
        }
        "docker" if why.contains("Permission denied") => "Give tbd access to the Docker socket.",
        "docker" if why.contains("docker.sock") => "Check Docker and its socket path.",
        "modal" if why.starts_with("cannot run uv:") => "Check that uv is on tbd\u{2019}s PATH.",
        _ if why == "engine health check timed out" => "Health check timed out. Refresh to retry.",
        _ => why,
    }
}

/// The engine's one line in the roster while nothing has been probed.
fn summary(k: Panel, r: &EngineRow) -> String {
    let e = k.e;
    match r.state() {
        EngineState::Unconfigured => {
            let (setting, _) = setup_guide(&r.kind);
            format!("set {}", setting.split('=').next().unwrap_or(setting))
        }
        EngineState::Down | EngineState::Degraded => guidance(r).to_owned(),
        EngineState::Ready => match r.kind.as_str() {
            "local-ns" => {
                let mut parts = vec![
                    match e.ns_isolated {
                        Reading::Taken(false) => "no isolation",
                        _ => "namespaces",
                    }
                    .to_owned(),
                ];
                if let Some(fs) = e.ns_filesystem.taken() {
                    parts.push(match e.ns_reflink {
                        Some(true) => format!("{fs} reflink"),
                        _ => fs.clone(),
                    });
                }
                parts.join(" \u{b7} ")
            }
            "docker" if !e.pool.is_empty() => {
                let (warm, busy) = (e.slots(Slot::Idle), e.busy());
                match (warm, busy) {
                    (0, 0) => "pool cold".to_owned(),
                    (w, 0) => format!("{w} warm"),
                    (w, b) => format!("{w} warm \u{b7} {b} busy"),
                }
            }
            "docker" => "daemon responding".to_owned(),
            "modal" => match r.active {
                0 => "launcher ready".to_owned(),
                n => format!("awaiting {}", counted(n as usize, "result")),
            },
            "harbor" => "bridge ready".to_owned(),
            _ => "health check passed".to_owned(),
        },
    }
}

/// Modal counts trials awaiting import, not observed running processes.
fn worker_counts(e: &Engines) -> (u64, u64) {
    let workers = e
        .rows
        .iter()
        .filter(|r| r.kind != "modal")
        .fold(0_u64, |n, r| n.saturating_add(r.active));
    (workers, e.row("modal").map_or(0, |r| r.active))
}

fn selected(s: &App) -> Option<&EngineRow> {
    let rows = &s.data.engines.rows;
    rows.get(s.engines.row.min(rows.len().checked_sub(1)?))
}

// ---- probing ----

/// What the fixture's engines answer a probe with.
fn demo_answer(kind: &str) -> EngineProbeResponse {
    let (latency_ms, detail) = match kind {
        "local-ns" => (38, "stage, exec true, teardown"),
        "docker" => (212, "container exec true, teardown"),
        "modal" => (1_840, "Modal worker deployment"),
        "harbor" => (96, "Harbor bridge health"),
        "ssh" => (140, "SSH remote true"),
        _ => (12, "plugin health"),
    };
    EngineProbeResponse {
        kind: kind.to_owned(),
        ok: true,
        latency_ms,
        detail: detail.to_owned(),
        error: None,
    }
}

/// Runs a real smoke test of one engine. Says why not when there is nothing to try.
pub fn probe(s: &mut App, kind: &str, tx: &mut Tx) {
    let Some(r) = s.data.engines.row(kind) else {
        return;
    };
    if r.state() == EngineState::Unconfigured {
        let (setting, _) = setup_guide(kind);
        s.toast(
            Toast::new(format!("{kind} is not configured")).description(format!("Set {setting}")),
            tx,
        );
        return;
    }
    if s.data.engines.probes.get(kind).is_some_and(Probe::running) {
        return;
    }
    if s.offline() {
        s.say_offline(tx);
        return;
    }
    let probes = &mut s.data.engines.probes;
    probes.insert(kind.to_owned(), Probe::Running);
    if s.is_demo() {
        // Each takes a beat longer than the last, as a row of real ones would.
        let wait = DEMO_PROBE_SECS * (1.0 + 0.4 * s.engines.demo_probes.len() as f64);
        s.engines.demo_probes.push((kind.to_owned(), s.now + wait));
        tx.wake_at(s.now + wait);
    } else {
        s.send(Req::Probe(kind.to_owned()));
    }
}

fn probe_selected(s: &mut App, tx: &mut Tx) {
    if let Some(kind) = selected(s).map(|r| r.kind.clone()) {
        probe(s, &kind, tx);
    }
}

/// Every engine that could run a trial, one after another.
fn probe_all(s: &mut App, tx: &mut Tx) {
    let kinds: Vec<String> = s
        .data
        .engines
        .rows
        .iter()
        .filter(|r| r.state() != EngineState::Unconfigured)
        .map(|r| r.kind.clone())
        .collect();
    for kind in kinds {
        probe(s, &kind, tx);
    }
}

/// The fixture answers the probes that are due. True when one did.
pub fn demo_tick(s: &mut App, tx: &mut Tx) -> bool {
    let now = s.now;
    let (due, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut s.engines.demo_probes)
        .into_iter()
        .partition(|(_, at)| *at <= now);
    s.engines.demo_probes = waiting;
    for (kind, _) in &due {
        let answer = Probe::Done(demo_answer(kind));
        s.data.engines.probes.insert(kind.clone(), answer);
    }
    if let Some(at) = s.engines.demo_due() {
        tx.wake_at(at);
    }
    !due.is_empty()
}

/// A probe's verdict in a few words, and whether it is a fault.
fn verdict(probe: &Probe) -> (String, bool) {
    match probe {
        Probe::Running => ("Probing\u{2026}".to_owned(), false),
        Probe::Done(r) if r.ok => (format!("Passed \u{b7} {}", ui::dur(r.latency_ms)), false),
        Probe::Done(r) => (
            format!(
                "Failed \u{b7} {}",
                cause(r.error.as_deref().unwrap_or_default())
            ),
            true,
        ),
        Probe::Unreached(why) => (format!("Not probed \u{b7} {why}"), true),
    }
}

// ---- the page ----

pub fn view(s: &App, p: Paint) -> El {
    let e = &s.data.engines;
    let k = Panel {
        p,
        e,
        now_unix: s.data.now_unix,
        seen: !e.version.is_empty(),
        current: matches!(s.conn, Conn::Demo | Conn::Online { .. })
            && e.fault.is_none()
            && !s.engines.paused,
    };
    // Offline has a banner of its own.
    let fault = e
        .fault
        .as_ref()
        .filter(|_| matches!(s.conn, Conn::Online { .. }))
        .map(|why| {
            text(format!("Check failed: {why}"))
                .font(ui::fig(p, 11.5))
                .color(p.danger())
                .truncate()
                .mx(ui::PAD)
                .pb(8.)
        });
    let mut layer = vec![];
    let options = s.engines.options.then(|| controls(s, p, &mut layer));
    let wide = s.pane_w() >= SPLIT_MIN;
    let left = col()
        .key("engines-left")
        .w_full()
        .px(ui::PAD)
        .pt(14.)
        .pb(18.)
        .gap(22.)
        .child(roster(s, k))
        .children((k.seen && e.polled && !e.rows.is_empty()).then(|| workers(s, k)));
    let scroll = |key: &str, body: El| {
        ui::scroller(
            p,
            col()
                .key(key.to_owned())
                .scroll(ScrollSpec::default())
                .scroll_edge_fade(22.)
                .min_h(0.0)
                .child(body),
        )
    };
    let body = if wide {
        row()
            .key("engines-body")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .items_stretch()
            .child(
                scroll("engines-scroll", left)
                    .grow(0.52)
                    .flex_basis(0.)
                    .min_w(0.),
            )
            .child(ui::vrule(p))
            .child(
                scroll("inspector-scroll", inspector(s, k, true))
                    .grow(0.48)
                    .flex_basis(0.)
                    .min_w(0.),
            )
    } else {
        scroll(
            "engines-scroll",
            col()
                .w_full()
                .child(left)
                .child(ui::hrule(p))
                .child(inspector(s, k, false)),
        )
        .w_full()
        .grow(1.0)
    };
    col()
        .key("engines-pane")
        .on_key_preview(|_: &mut App, ev, tx| {
            if tx.focus_within("engine-controls") || tx.focus_within("smoke-suite-listbox") {
                return false;
            }
            match ev.key {
                rune::Key::PageDown => tx.scroll_page("inspector-scroll", 1),
                rune::Key::PageUp => tx.scroll_page("inspector-scroll", -1),
                _ => return false,
            }
            true
        })
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(ui::header_with(
            p,
            "engines-head",
            "Engines",
            headline(s, k),
            actions(s, p),
        ))
        .children(fault)
        .children(options)
        .child(ui::hrule(p))
        .child(body)
        .children(layer)
}

/// `4 ready · 2 not configured · tbd 2.0.0`, and a fault first when there is one.
fn headline(s: &App, k: Panel) -> El {
    let (p, e) = (k.p, k.e);
    let mut said: Vec<(String, Color)> = Vec::new();
    let faults = e.in_state(EngineState::Down)
        + e.probes
            .iter()
            .filter(|(kind, probe)| {
                probe.failed() && e.row(kind).is_some_and(|r| r.state() != EngineState::Down)
            })
            .count();
    if faults > 0 {
        said.push((counted(faults, "fault"), k.fault()));
    }
    let ready = e.in_state(EngineState::Ready);
    if ready > 0 {
        said.push((format!("{ready} ready"), p.text()));
    }
    let degraded = e.in_state(EngineState::Degraded);
    if degraded > 0 {
        said.push((format!("{degraded} degraded"), p.muted()));
    }
    let unset = e.in_state(EngineState::Unconfigured);
    if unset > 0 {
        said.push((format!("{unset} not configured"), p.muted()));
    }
    if !e.version.is_empty() && s.pane_w() >= 640. {
        said.push((format!("tbd {}", e.version), p.muted()));
    }
    if !k.current && e.polled {
        said.push(("last check".to_owned(), p.muted()));
    }
    let mut line = row().key("engines-summary").grow(1.0).min_w(0.0).center_y();
    for (i, (what, ink)) in said.iter().enumerate() {
        if i > 0 {
            line = line.child(ui::word(p, " \u{b7} ", p.faint()));
        }
        line = line.child(ui::word(p, what, *ink));
    }
    line
}

fn actions(s: &App, p: Paint) -> Vec<El> {
    let e = &s.data.engines;
    let probing = e.probes.values().any(Probe::running);
    let can_probe = !s.offline()
        && e.rows
            .iter()
            .any(|r| r.state() != EngineState::Unconfigured);
    let roomy = s.pane_w() >= 760.;
    let small = |label: &str, key: &str, cap: &'static str| {
        let b = Button::new(label)
            .key(key)
            .tone(ButtonTone::Ghost)
            .size(ButtonSize::Small);
        if roomy { b.shortcut_caps(&[cap]) } else { b }
    };
    vec![
        small(
            if probing {
                "Probing\u{2026}"
            } else {
                "Probe all"
            },
            "engine-probe-all",
            "P",
        )
        .disabled(probing || !can_probe)
        .help("Run a real sandbox round trip on every configured engine")
        .on_press_tx(probe_all)
        .build(p),
        small(
            if s.engines.asked {
                "Refreshing\u{2026}"
            } else {
                "Refresh"
            },
            "engine-refresh",
            "R",
        )
        .disabled(s.engines.asked || !matches!(s.conn, Conn::Online { .. }))
        .on_press(|s: &mut App| {
            if !s.engines.asked {
                s.engines.asked = true;
                s.send(Req::LoadEngines);
            }
        })
        .build(p),
        small(
            if s.engines.paused {
                "Polling paused"
            } else {
                "Options"
            },
            "engine-options",
            "O",
        )
        .active(s.engines.options)
        .on_press_tx(toggle_options)
        .build(p),
    ]
}

fn toggle_options(s: &mut App, tx: &mut Tx) {
    s.engines.options ^= true;
    if s.engines.options {
        tx.focus_next_in("engine-controls", true);
    } else {
        tx.blur();
    }
}

/// The rare controls: how often to ask, and which suite a smoke test runs.
fn controls(s: &App, p: Paint, layer: &mut Vec<El>) -> El {
    let state = &s.engines;
    let suites: Vec<_> = s
        .data
        .suites()
        .into_iter()
        .map(|name| PickerOption::new(name, format!("@{name}")))
        .collect();
    let picker = Picker::new(
        "smoke-suite",
        &suites,
        Some(smoke_suite(s)),
        &state.suite_picker,
        |s: &mut App| &mut s.engines.suite_picker,
    )
    .placeholder("@systems-hard")
    .label("Smoke-test suite")
    .on_choose(|s, id, _| s.engines.suite = Some(id.to_owned()))
    .build(p, layer);
    if state.suite_picker.is_open() {
        super::tasks::picker_keys(layer, "smoke-suite", suites, |s| {
            &mut s.engines.suite_picker
        });
    }
    row()
        .key("engine-controls")
        .on_key_preview(|s: &mut App, ev, tx| {
            match crate::app::press_of(ev) {
                Some(Press::Down | Press::Tab | Press::Right) => {
                    tx.focus_next_in("engine-controls", true)
                }
                Some(Press::Up | Press::Left) => tx.focus_previous_in("engine-controls", true),
                Some(Press::Esc) => toggle_options(s, tx),
                _ => return false,
            }
            true
        })
        .w_full()
        .flex_wrap()
        .px(ui::PAD)
        .pb(8.)
        .gap(10.)
        .center_y()
        .child(ui::eyebrow(p, "status"))
        .child(
            Button::new(format!(
                "Poll every {}s",
                state.interval.unwrap_or(POLL_SECS)
            ))
            .key("engine-auto")
            .size(ButtonSize::Small)
            .active(!state.paused)
            .disabled(s.is_demo())
            .on_press(|s: &mut App| s.engines.paused ^= true)
            .build(p),
        )
        .child(ui::eyebrow(p, "smoke test").ml(8.))
        .child(picker)
}

fn smoke_suite(s: &App) -> &str {
    let preferred = s.engines.suite.as_deref().unwrap_or("systems-hard");
    if s.data.tasks.iter().any(|t| t.suite == preferred) {
        preferred
    } else {
        s.data.tasks.first().map_or("systems-hard", |t| &t.suite)
    }
}

// ---- the roster ----

/// A table column: a fixed width set left or right, or the one that takes what is left.
#[derive(Clone, Copy)]
enum Track {
    Left(f32),
    Right(f32),
    Flex,
}

fn place(cell: El, track: Track) -> El {
    match track {
        Track::Left(w) => row().w(w).min_w(0.).center_y().child(cell),
        Track::Right(w) => row().w(w).justify_end().center_y().child(cell),
        Track::Flex => row()
            .flex_basis(0.)
            .grow(1.0)
            .min_w(0.0)
            .center_y()
            .child(cell),
    }
}

fn line(r: El, tracks: &[Track], cells: Vec<El>) -> El {
    // Let the selection extend into the gutter, never into the first glyph.
    let mut r = r.mx(-10.).px(10.).gap(12.0).center_y();
    for (cell, &track) in cells.into_iter().zip(tracks) {
        r = r.child(place(cell, track));
    }
    r
}

fn head(p: Paint, tracks: &[Track], labels: &[&str]) -> El {
    let labels = labels.iter().map(|l| ui::eyebrow(p, l)).collect();
    line(row().key("head").h(22.0), tracks, labels)
}

fn mono(p: Paint, copy: impl Into<String>, ink: Color) -> El {
    text(copy.into())
        .font(ui::fig(p, 12.0))
        .color(ink)
        .truncate()
        .min_w(0.0)
}

const ROSTER: [Track; 5] = [
    Track::Left(72.0),
    Track::Left(116.0),
    Track::Flex,
    Track::Right(46.0),
    Track::Right(58.0),
];

/// Every engine on one aligned line: what can run trials, then what was never set up.
fn roster(s: &App, k: Panel) -> El {
    let (p, e) = (k.p, k.e);
    let mut table = col().key("engine-rows").w_full().instant_changes();
    if e.rows.is_empty() {
        return table.child(if e.polled {
            col()
                .pt(2.0)
                .gap(3.0)
                .child(mono(p, "no engines registered", p.muted()))
                .child(mono(p, "tb doctor", p.faint()))
        } else {
            row()
                .h(ui::ROW_H)
                .center_y()
                .child(mono(p, DASH, p.faint()))
        });
    }
    table = table
        .child(head(
            p,
            &ROSTER,
            &["engine", "state", "summary", "active", "setup"],
        ))
        .child(ui::hrule(p));
    let at = s.engines.row.min(e.rows.len() - 1);
    let mut divided = false;
    for (i, r) in e.rows.iter().enumerate() {
        if r.state() == EngineState::Unconfigured && !std::mem::replace(&mut divided, true) {
            table = table.child(
                row()
                    .key("optional-divider")
                    .w_full()
                    .h(34.)
                    .pt(10.)
                    .gap(10.)
                    .center_y()
                    .child(
                        text("OPTIONAL \u{b7} NOT CONFIGURED")
                            .font({
                                let mut f = p.meta();
                                f.size = 10.0;
                                f.weight = 550.0;
                                f.tracking = 0.7;
                                f.line_height = 14.0;
                                f
                            })
                            .color(p.faint())
                            .nowrap(),
                    )
                    .child(row().grow(1.0).min_w(0.0).child(ui::hrule(p))),
            );
        }
        table = table.child(engine_row(k, r, i == at));
    }
    table
}

/// The dot and word an engine's state is said with. Only a fault is red.
fn state_mark(k: Panel, r: &EngineRow, probing: bool, quiet: Color, strong: Color) -> El {
    let p = k.p;
    let state = r.state();
    let (mark, ink) = match state {
        _ if probing => (ui::live_dot(k.live(), 6.0), strong),
        EngineState::Ready => (ui::dot(quiet, 6.0), strong),
        EngineState::Degraded => (ui::stale_dot(p, 6.0), strong),
        EngineState::Down => (ui::dot(k.fault(), 6.0), k.fault()),
        EngineState::Unconfigured => (el().size(6., 6.), p.faint()),
    };
    row()
        .gap(7.0)
        .center_y()
        .min_w(0.)
        .child(mark)
        .child(mono(p, state.word(), ink))
}

fn engine_row(k: Panel, r: &EngineRow, selected: bool) -> El {
    let p = k.p;
    let kind = r.kind.clone();
    let state = r.state();
    let probe = k.e.probes.get(&r.kind);
    let line_copy = probe.map_or_else(|| (summary(k, r), false), verdict);
    let base = row()
        .key(format!("engine-{}", r.kind))
        .role("button")
        .label(format!("{}, {}, {}", r.kind, state.word(), line_copy.0))
        .h(ENGINE_ROW_H)
        .press(p.k.c.pressed)
        .on_press(move |s: &mut App| {
            if let Some(i) = s.data.engines.rows.iter().position(|r| r.kind == kind) {
                s.engines.row = i;
            }
        });
    let base = if selected {
        ornament::selected(base, p, p.m.radii.sm)
    } else {
        interact::hover_row(base, p, p.m.radii.sm)
    };
    let (strong, quiet) = if selected {
        ornament::selected_inks(p)
    } else {
        (p.text(), p.muted())
    };
    let unset = state == EngineState::Unconfigured;
    let summary_ink = match probe {
        Some(Probe::Running) => k.live(),
        Some(probe) if probe.failed() => k.fault(),
        Some(_) => strong,
        None if state == EngineState::Down => k.fault(),
        None if unset => p.faint(),
        None => quiet,
    };
    let active = match r.active {
        0 if unset || !r.available => mono(p, DASH, p.faint()),
        0 => mono(p, "idle", quiet),
        n => mono(p, ui::thousands(n), k.live()),
    };
    let setup = match r.p50_ms.taken() {
        Some(&v) => mono(p, ms(v), if unset { p.faint() } else { strong }),
        None => mono(p, DASH, p.faint()),
    };
    line(
        base,
        &ROSTER,
        vec![
            mono(p, r.kind.clone(), if unset { p.muted() } else { strong }),
            state_mark(k, r, probe.is_some_and(Probe::running), quiet, strong),
            text(line_copy.0)
                .key("summary")
                .font(ui::sans(p, 12.5, 400.))
                .color(summary_ink)
                .truncate()
                .min_w(0.),
            active,
            setup,
        ],
    )
}

/// What is running right now, and a way into the trial that has been at it longest. One quiet
/// line when nothing is.
fn workers(s: &App, k: Panel) -> El {
    let (p, e) = (k.p, k.e);
    let runs = s.data.runs.iter().filter(|r| r.live());
    let oldest = runs
        .clone()
        .flat_map(|r| {
            r.trials
                .iter()
                .filter(|t| t.live())
                .map(move |t| (r, t, t.elapsed_ms(k.now_unix)))
        })
        .max_by_key(|&(_, _, ms)| ms);
    let (busy, pending) = worker_counts(e);
    let section = |trailing: Option<El>, body: El| {
        ui::section(p, "workers", "Active workers", trailing, body)
    };
    if busy == 0 && pending == 0 && e.active_runs == 0 && oldest.is_none() {
        return section(
            None,
            mono(p, "All workers idle", p.muted()).key("workers-idle"),
        );
    }
    let mut said = Vec::new();
    if e.active_runs > 0 {
        said.push(format!("{} active", counted(e.active_runs as usize, "run")));
    }
    if busy > 0 {
        said.push(format!("{} busy", counted(busy as usize, "worker")));
    }
    if pending > 0 {
        said.push(format!(
            "awaiting {} from Modal",
            counted(pending as usize, "result")
        ));
    }
    if said.is_empty() {
        said.push("run in flight, no worker reported yet".to_owned());
    }
    let count = mono(p, said.join(" \u{b7} "), k.live());
    let Some((run, trial, elapsed)) = oldest else {
        return section(None, count);
    };
    let phase = match trial.rec.status {
        tb_core::TrialStatus::Preparing => "setup",
        tb_core::TrialStatus::Grading => "grading",
        _ => "agent",
    };
    let mut facts = vec![trial.rec.engine_kind.clone(), phase.to_owned()];
    if elapsed > 0 {
        facts.push(ui::dur(elapsed));
    }
    if let Some(step) = trial.steps.last() {
        facts.push(format!("step {}", step.step_id));
    }
    let id = run.id.clone();
    let tid = trial.rec.trial_id.clone();
    let detail = col()
        .grow(1.)
        .min_w(0.)
        .gap(2.)
        .child(mono(
            p,
            format!("{} \u{b7} {}", trial.rec.task_id, run.name),
            p.text(),
        ))
        .child(mono(
            p,
            format!("longest running \u{b7} {}", facts.join(" \u{b7} ")),
            p.muted(),
        ));
    section(
        Some(count),
        row().w_full().center_y().gap(10.).child(detail).child(
            Button::new("Inspect trial")
                .key("inspect-oldest")
                .size(ButtonSize::Small)
                .on_press_tx(move |s: &mut App, tx| {
                    if let Some(i) = s.data.run_index(&id)
                        && let Some(j) = s.data.runs[i]
                            .trials
                            .iter()
                            .position(|t| t.rec.trial_id == tid)
                    {
                        s.open_trial(i, j, tx);
                    }
                })
                .build(p),
        ),
    )
}

// ---- the inspector ----

/// A labelled fact: the label on the left rail, the figure on the right.
fn fact(p: Paint, label: &str, value: Said, ink: Color) -> El {
    let (value, ink, font) = match value {
        Said::Figure(v) => (v, ink, ui::fig(p, 12.0)),
        Said::Quiet(words) => (words.to_owned(), p.faint(), ui::fig(p, 11.5)),
    };
    row()
        .key(label.to_owned())
        .w_full()
        .h(FACT_H)
        .gap(16.0)
        .center_y()
        .child(
            text(label.to_owned())
                .font(ui::sans(p, 12.5, 400.0))
                .color(p.muted())
                .nowrap(),
        )
        .child(
            text(value)
                .font(font)
                .color(ink)
                .align(Align::End)
                .truncate_middle()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        )
}

/// A line of explanation under the facts it belongs to.
fn aside(p: Paint, copy: impl Into<String>) -> El {
    text(copy.into())
        .font(ui::sans(p, 12.5, 400.0))
        .color(p.muted())
        .w_full()
        .wrap()
}

/// The selected engine in full: what it is for, a live probe, the facts that matter for it,
/// and the daemon it belongs to.
fn inspector(s: &App, k: Panel, fill: bool) -> El {
    let p = k.p;
    let pane = col()
        .key("engine-inspector")
        .w_full()
        .px(ui::PAD)
        .pt(18.)
        .pb(18.)
        .gap(16.);
    let pane = if fill { pane.min_h_frac(1.0) } else { pane };
    let Some(r) = selected(s) else {
        return pane.child(aside(
            p,
            if k.e.polled {
                "No engine to inspect."
            } else {
                "Waiting for tbd to report its engines."
            },
        ));
    };
    let probe = k.e.probes.get(&r.kind);
    let probing = probe.is_some_and(Probe::running);
    let title = col()
        .key("inspector-title")
        .w_full()
        .gap(5.)
        .child(
            row()
                .w_full()
                .gap(14.)
                .items_baseline()
                .child(
                    text(r.kind.clone())
                        .key("inspector-name")
                        .role("heading")
                        .level(2)
                        .font(ui::title(p, 19.0))
                        .color(p.text())
                        .nowrap(),
                )
                .child(state_mark(k, r, probing, p.muted(), p.text())),
        )
        .child(aside(p, purpose(&r.kind)));
    let mut pane = pane
        .child(title)
        .child(probe_actions(s, k, r))
        .child(probe_card(k, r));
    pane = pane.child(match r.state() {
        EngineState::Unconfigured => setup_card(k, r),
        _ => key_facts(k, r),
    });
    if fill {
        pane = pane.child(el().grow(1.0).min_h(6.));
    }
    pane.child(daemon(s, k)).child(layers(k))
}

fn probe_actions(s: &App, k: Panel, r: &EngineRow) -> El {
    let p = k.p;
    let unset = r.state() == EngineState::Unconfigured;
    let probing = k.e.probes.get(&r.kind).is_some_and(Probe::running);
    row()
        .key("inspector-actions")
        .w_full()
        .gap(8.0)
        .center_y()
        .flex_wrap()
        .child(
            Button::new(if probing {
                "Probing\u{2026}"
            } else {
                "Run live probe"
            })
            .key("engine-probe")
            .size(ButtonSize::Small)
            .shortcut_caps(&["\u{21b5}"])
            .disabled(unset || probing || s.offline())
            .help(if unset {
                "Configure this engine first"
            } else {
                "A real sandbox round trip on this engine, measured"
            })
            .on_press_tx(probe_selected)
            .build(p),
        )
        .child(
            Button::new("Copy smoke command")
                .key("engine-copy")
                .size(ButtonSize::Small)
                .shortcut_caps(&["C"])
                .disabled(unset)
                .help(smoke_command(s, &r.kind))
                .on_press_tx(copy_smoke)
                .build(p),
        )
}

/// What the last probe measured, or a line saying none has run.
fn probe_card(k: Panel, r: &EngineRow) -> El {
    let p = k.p;
    let Some(probe) = k.e.probes.get(&r.kind) else {
        let copy = if r.state() == EngineState::Unconfigured {
            "Nothing to probe until it is configured."
        } else {
            match r.kind.as_str() {
                "modal" => "Not probed yet. \u{21b5} checks the deployed Modal worker for real.",
                "local-ns" | "docker" => {
                    "Not probed yet. \u{21b5} stages a sandbox, runs true in it and tears it down."
                }
                _ => "Not probed yet. \u{21b5} runs a real round trip and times it.",
            }
        };
        return text(copy)
            .key("probe-idle")
            .font(ui::sans(p, 12.5, 400.0))
            .color(p.faint())
            .w_full()
            .wrap();
    };
    let (headline, ink, detail) = match probe {
        Probe::Running => (
            "Probing\u{2026}".to_owned(),
            k.live(),
            "A real round trip is in flight.".to_owned(),
        ),
        Probe::Done(a) if a.ok => (
            format!("Probe passed \u{b7} {}", ui::dur(a.latency_ms)),
            p.text(),
            format!("{} ok", a.detail),
        ),
        Probe::Done(a) => (
            format!("Probe failed \u{b7} {}", ui::dur(a.latency_ms)),
            k.fault(),
            format!(
                "{}: {}",
                a.detail,
                cause(a.error.as_deref().unwrap_or_default())
            ),
        ),
        Probe::Unreached(why) => (
            "Probe not sent".to_owned(),
            k.fault(),
            format!("tbd did not take the request: {why}"),
        ),
    };
    let mark = match probe {
        Probe::Running => k.pulse(ui::dot(k.live(), 7.0)),
        _ if probe.failed() => ui::dot(k.fault(), 7.0),
        _ => ui::dot(p.text(), 7.0),
    };
    ui::well(
        p,
        col()
            .key("probe-card")
            .w_full()
            .px(14.)
            .py(11.)
            .gap(4.)
            .child(
                row().gap(9.).center_y().child(mark).child(
                    text(headline)
                        .key("probe-headline")
                        .font(ui::fig_strong(p, 13.0))
                        .color(ink)
                        .nowrap(),
                ),
            )
            .child(
                text(detail)
                    .key("probe-detail")
                    .font(ui::fig(p, 11.5))
                    .color(p.muted())
                    .w_full()
                    .wrap()
                    .max_lines(4)
                    .selectable(true),
            ),
    )
}

/// An optional engine nobody set up: the one setting it needs, calmly.
fn setup_card(k: Panel, r: &EngineRow) -> El {
    let p = k.p;
    let (setting, then) = setup_guide(&r.kind);
    ui::section(
        p,
        "setup",
        "Set up",
        None,
        col()
            .w_full()
            .gap(8.)
            .child(ui::well(
                p,
                row().w_full().px(12.).py(9.).child(
                    text(setting)
                        .key("setup-setting")
                        .font(ui::fig(p, 12.0))
                        .color(p.text())
                        .selectable(true)
                        .nowrap(),
                ),
            ))
            .child(aside(p, then)),
    )
}

/// The few facts that say how this engine is doing. Each engine has its own.
fn key_facts(k: Panel, r: &EngineRow) -> El {
    let (p, e) = (k.p, k.e);
    let mut body = col().key("facts").w_full();
    if !r.note.is_empty() {
        let down = r.state() == EngineState::Down;
        let said = guidance(r);
        let mut why = col().w_full().gap(3.).pb(8.).child(
            text(said.to_owned())
                .key("fault")
                .font(ui::sans(p, 12.5, 500.0))
                .color(if down { k.fault() } else { p.text() })
                .w_full()
                .wrap(),
        );
        if said != cause(&r.note) {
            why = why.child(
                text(cause(&r.note).to_owned())
                    .font(ui::fig(p, 11.5))
                    .color(p.muted())
                    .w_full()
                    .wrap()
                    .max_lines(4)
                    .selectable(true),
            );
        }
        body = body.child(why);
    }
    let setup = |label: &str| {
        fact(
            p,
            label,
            k.said(&r.p50_ms, |v| ms(*v), "no trial yet"),
            p.text(),
        )
    };
    // A daemon that only says up or down has no readings to list as missing one by one.
    if e.polled && !e.telemetry {
        let body = body
            .child(fact(
                p,
                "health check",
                Said::Figure(if r.available { "passed" } else { "failed" }.to_owned()),
                if r.available { p.text() } else { k.fault() },
            ))
            .child(
                aside(
                    p,
                    format!(
                        "tbd {} reports status only, no readings. A live probe still measures a real round trip.",
                        e.version
                    ),
                )
                .key("status-only")
                .pt(4.),
            );
        return ui::section(p, "key-facts", "Key facts", None, body);
    }
    body = match r.kind.as_str() {
        "docker" => docker_facts(k, body),
        "local-ns" => {
            let active = r.active;
            let leftover = e.ns_snapshots.taken().is_some_and(|&n| n > active);
            let mut body = body
                .child(fact(
                    p,
                    "isolation",
                    k.said(
                        &e.ns_isolated,
                        |on| if *on { "namespaces" } else { "none" }.to_owned(),
                        "unknown",
                    ),
                    p.text(),
                ))
                .child(fact(
                    p,
                    "filesystem",
                    k.said(
                        &e.ns_filesystem,
                        |fs| match e.ns_reflink {
                            Some(true) => format!("{fs} \u{b7} reflink"),
                            Some(false) => format!("{fs} \u{b7} full copies"),
                            None => fs.clone(),
                        },
                        "unreadable",
                    ),
                    p.text(),
                ))
                .child(fact(
                    p,
                    "cache directory",
                    k.said(&e.ns_base, |path| home(path), "none"),
                    p.text(),
                ))
                .child(fact(
                    p,
                    "free space",
                    k.said(&e.ns_free_bytes, |&n| ui::bytes(n), "unreadable"),
                    p.text(),
                ))
                .child(fact(
                    p,
                    "median spawn",
                    k.said(&e.ns_spawn_p50_ms, |v| ms(*v), "not measured yet"),
                    p.text(),
                ));
            if leftover && let Some(&n) = e.ns_snapshots.taken() {
                body = body.child(fact(
                    p,
                    "sandboxes on disk",
                    Said::Figure(format!(
                        "{} \u{b7} {} left over",
                        ui::thousands(n),
                        ui::thousands(n - active)
                    )),
                    p.text(),
                ));
            }
            body
        }
        "modal" => modal_facts(k, r, body),
        "harbor" => body
            .child(fact(
                p,
                "bridge",
                Said::new(e.polled, || {
                    if r.available {
                        "ready".to_owned()
                    } else {
                        "unavailable".to_owned()
                    }
                }),
                if r.available { p.text() } else { k.fault() },
            ))
            .child(setup("median setup")),
        _ => body
            .child(fact(
                p,
                "health check",
                Said::new(e.polled, || {
                    if r.available {
                        "passed".to_owned()
                    } else {
                        "failed".to_owned()
                    }
                }),
                if r.available { p.text() } else { k.fault() },
            ))
            .child(setup("median setup")),
    };
    if !matches!(r.kind.as_str(), "local-ns" | "docker")
        && let Some(&slow) = r.p99_ms.taken()
    {
        body = body.child(fact(p, "setup p99", Said::Figure(ms(slow)), p.text()));
    }
    ui::section(p, "key-facts", "Key facts", None, body)
}

/// Docker's warm pool as a row of slots, then how often it saved a cold start.
fn docker_facts(k: Panel, body: El) -> El {
    let (p, e) = (k.p, k.e);
    let (warm, busy, booting, empty) = (
        e.slots(Slot::Idle),
        e.busy(),
        e.slots(Slot::Booting),
        e.slots(Slot::Empty),
    );
    let pool = if e.pool.is_empty() {
        Said::Quiet(if e.polled { "none reported" } else { DASH })
    } else {
        let mut parts = Vec::new();
        for (n, what) in [
            (busy, "busy"),
            (warm, "warm"),
            (booting, "starting"),
            (empty, "empty"),
        ] {
            if n > 0 {
                parts.push(format!("{n} {what}"));
            }
        }
        Said::Figure(parts.join(" \u{b7} "))
    };
    let mut body = body.child(fact(p, "warm pool", pool, p.text()));
    if !e.pool.is_empty() {
        body = body.child(slots(k));
    }
    if !e.pool.is_empty() && warm + busy + booting == 0 {
        body =
            body.child(aside(p, "No warm containers. The next Docker trial starts cold.").pb(4.));
    }
    let checkouts = match e.pool_checkouts {
        Reading::Taken((_, 0)) => Reading::Pending,
        some => some,
    };
    let reuse = match (&e.pool_hit_rate, &checkouts) {
        (Reading::Taken(rate), Reading::Taken((hits, of))) => Said::Figure(format!(
            "{:.1}% \u{b7} {} of {}",
            rate * 100.0,
            ui::thousands(*hits),
            ui::thousands(*of)
        )),
        (Reading::Taken(rate), _) => Said::Figure(format!("{:.1}%", rate * 100.0)),
        (rate, _) => k.said(rate, |_| String::new(), "no requests yet"),
    };
    body.child(fact(p, "container reuse", reuse, p.text()))
        .child(fact(
            p,
            "median oracle trial",
            k.said(&e.oracle_p50_ms, |v| ms(*v), "no oracle passed yet"),
            p.text(),
        ))
}

/// The pool, one upright tick a slot: checked out, warm, starting, empty.
fn slots(k: Panel) -> El {
    let (p, e) = (k.p, k.e);
    let drawn = &e.pool[..e.pool.len().min(SLOTS_DRAWN)];
    let mut strip = row()
        .key("pool-slots")
        .role("img")
        .label(format!(
            "{} busy, {} warm, {} empty",
            e.busy(),
            e.slots(Slot::Idle),
            e.slots(Slot::Empty)
        ))
        .w_full()
        .flex_wrap()
        .gap(5.0)
        .pt(2.)
        .pb(10.);
    for (i, &slot) in drawn.iter().enumerate() {
        let tick = el().key(format!("slot-{i}")).size(4.0, 22.0);
        strip = strip.child(match slot {
            Slot::Busy => tick.fill(k.live()),
            Slot::Idle => tick.fill(p.muted()),
            Slot::Booting => k.pulse(tick.fill(k.live())),
            Slot::Empty => tick.fill(p.spec.border_strong),
        });
    }
    if drawn.len() < e.pool.len() {
        strip = strip.child(row().h(22.).center_y().child(ui::word(
            p,
            &format!("+{}", e.pool.len() - drawn.len()),
            p.muted(),
        )));
    }
    strip
}

fn modal_facts(k: Panel, r: &EngineRow, body: El) -> El {
    let (p, e) = (k.p, k.e);
    let probed = matches!(e.probes.get("modal"), Some(Probe::Done(a)) if a.ok);
    let worker = Said::new(e.polled, || {
        format!(
            "tetrabench-worker \u{b7} {}",
            match (r.available, probed) {
                (false, _) => "launcher unavailable",
                (true, true) => "deployed",
                (true, false) => "launcher ready",
            }
        )
    });
    let storage = match (e.tigris_configured, e.tigris_bucket.taken()) {
        (Some(true), Some(bucket)) => Said::Figure(format!("Tigris \u{b7} {bucket}")),
        (Some(true), None) => Said::Figure("Tigris".to_owned()),
        (Some(false), _) => Said::Figure("Modal Volume".to_owned()),
        (None, _) if !e.polled => Said::Quiet(DASH),
        (None, _) => Said::Quiet(ABSENT),
    };
    let list = e.sandboxes.as_deref().unwrap_or_default();
    let waiting = match (list.len() as u64).max(r.active) {
        0 if e.sandboxes.is_none() && e.polled => Said::Quiet(ABSENT),
        0 => Said::Figure("none".to_owned()),
        n => Said::Figure(ui::thousands(n)),
    };
    let mut body = body
        .child(fact(
            p,
            "worker",
            worker,
            if r.available { p.text() } else { k.fault() },
        ))
        .child(fact(p, "storage", storage, p.text()))
        .child(fact(
            p,
            "detached trials",
            waiting,
            if r.active > 0 { k.live() } else { p.text() },
        ));
    for b in list.iter().take(TRIALS_DRAWN) {
        body = body.child(sandbox_line(k, b));
    }
    if list.len() > TRIALS_DRAWN {
        body = body.child(mono(
            p,
            format!("{} more awaiting results", list.len() - TRIALS_DRAWN),
            p.muted(),
        ));
    }
    body
}

/// One trial out on Modal: its id, its task, how long it has been gone.
fn sandbox_line(k: Panel, b: &Sandbox) -> El {
    let p = k.p;
    let age = match b.age_secs {
        Some(0) => "< 1 s".to_owned(),
        Some(s) => ui::dur(s.saturating_mul(1000)),
        None => DASH.to_owned(),
    };
    row()
        .key(b.id.clone())
        .w_full()
        .h(24.)
        .pl(12.)
        .gap(12.)
        .center_y()
        .child(row().w(64.).child(mono(p, short_id(&b.id), p.muted())))
        .child(mono(p, b.task.clone(), p.text()).grow(1.).shrink())
        .child(mono(p, age, k.live()))
}

/// The daemon in one line, and its uploads in another when it has somewhere to send them.
fn daemon(s: &App, k: Panel) -> El {
    let (p, e) = (k.p, k.e);
    let mut ledger: Vec<String> = Vec::new();
    if k.seen {
        ledger.push(format!("tbd {}", e.version));
        ledger.push(format!("up {}", uptime(e.uptime_secs)));
        ledger.push(format!("{} runs", ui::thousands(e.db.runs)));
        ledger.push(format!("{} trials", ui::thousands(e.db.trials)));
        ledger.push(ui::bytes(e.db.bytes));
        if let Some(v) = e.search_p99_ms.taken() {
            ledger.push(format!("search p99 {v:.1} ms"));
        }
    } else {
        ledger.push(
            match &s.conn {
                Conn::Connecting { .. } => "connecting",
                Conn::Offline { .. } => "not seen since this window opened",
                _ => DASH,
            }
            .to_owned(),
        );
    }
    let mut body = col()
        .w_full()
        .gap(4.)
        .child(ui::dotted(p, &ledger, p.text()).key("daemon-ledger"));
    if matches!(s.conn, Conn::Offline { .. }) && k.seen {
        body = body.child(mono(
            p,
            "offline: every reading is the last snapshot",
            p.muted(),
        ));
    }
    let sync = match (e.tigris_healthy, e.tigris_configured) {
        (Some(false), _) => Some(("Tigris upload failed".to_owned(), k.fault())),
        (_, Some(true)) => {
            let mut parts = vec![match e.tigris_bucket.taken() {
                Some(bucket) => format!("Tigris {bucket}"),
                None => "Tigris".to_owned(),
            }];
            parts.push(match e.pending_uploads {
                0 => "queue empty".to_owned(),
                n => format!("{} pending", ui::thousands(n)),
            });
            if let Some(&n) = e.synced_bytes.taken().filter(|n| **n > 0) {
                parts.push(format!("{} synced", ui::bytes(n)));
            }
            Some((parts.join(" \u{b7} "), p.muted()))
        }
        _ => None,
    };
    if let Some((line, ink)) = sync {
        body = body.child(mono(p, line, ink).key("daemon-sync"));
    }
    let address = s
        .daemon
        .trim_start_matches("http://")
        .trim_start_matches("https://");
    let trailing = match &s.conn {
        Conn::Demo => "demo fixture".to_owned(),
        _ => address.to_owned(),
    };
    ui::section(
        p,
        "daemon",
        "Daemon",
        Some(ui::word(p, &trailing, p.faint())),
        body,
    )
}

const LAYERS: [Track; 4] = [
    Track::Left(92.0),
    Track::Flex,
    Track::Right(84.0),
    Track::Right(96.0),
];

/// The pre-baked harness layers: what is cached, how big, and how much use it gets.
fn layers(k: Panel) -> El {
    let (p, e) = (k.p, k.e);
    let list = e.layers.as_deref().unwrap_or_default();
    let body = if !list.is_empty() {
        let mut table = col().key("layer-rows").w_full();
        for l in list {
            table = table.child(layer_row(k, l));
        }
        table
    } else if !e.polled {
        col().child(mono(p, DASH, p.faint()))
    } else if e.layers.is_none() {
        col().child(mono(
            p,
            format!("{ABSENT} \u{b7} list them with tb harnesses"),
            p.faint(),
        ))
    } else {
        col().child(mono(p, "none baked \u{b7} tb harnesses bake", p.muted()))
    };
    ui::section(p, "layers", "Harness layers", None, body)
}

fn layer_row(k: Panel, l: &Layer) -> El {
    let p = k.p;
    let usage = if l.in_use {
        mono(p, "in use", k.live())
    } else if let Some(hits) = l.hits {
        mono(p, format!("{} hits", ui::thousands(hits)), p.muted())
    } else if let Some(at) = l.used_unix {
        mono(
            p,
            format!("used {} ago", ui::age(k.now_unix, at)),
            p.muted(),
        )
    } else if let Some(at) = l.built_unix {
        mono(
            p,
            format!("built {} ago", ui::age(k.now_unix, at)),
            p.muted(),
        )
    } else {
        mono(p, DASH, p.faint())
    };
    line(
        row()
            .key(format!("{}-{}-{}", l.harness, l.version, l.digest))
            .h(24.0),
        &LAYERS,
        vec![
            mono(p, l.harness.clone(), p.text()),
            mono(p, l.version.clone(), p.muted()),
            match l.bytes {
                Some(n) => mono(p, ui::bytes(n), p.text()),
                None => mono(p, DASH, p.faint()),
            },
            usage,
        ],
    )
}

// ---- keys ----

fn smoke_command(s: &App, kind: &str) -> String {
    format!(
        "tb run {} --oracle --engine {}",
        shell(&format!("@{}", smoke_suite(s))),
        shell(kind)
    )
}

fn copy_smoke(s: &mut App, tx: &mut Tx) {
    let Some(r) = selected(s) else {
        return;
    };
    let kind = r.kind.clone();
    if r.state() == EngineState::Unconfigured {
        let (setting, _) = setup_guide(&kind);
        s.toast(
            Toast::new(format!("{kind} is not configured")).description(format!("Set {setting}")),
            tx,
        );
        return;
    }
    let cmd = smoke_command(s, &kind);
    tx.copy(cmd.clone());
    s.toast(Toast::new("Copied smoke-test command").description(cmd), tx);
}

pub fn on_key(s: &mut App, press: Press, tx: &mut Tx) -> bool {
    if matches!(press, Press::Char('o' | 'i')) || (press == Press::Esc && s.engines.options) {
        toggle_options(s, tx);
        return true;
    }
    if matches!(press, Press::Tab | Press::Right) {
        tx.focus_next_in("engines-pane", true);
        return true;
    }
    if press == Press::Left {
        tx.blur();
        return true;
    }
    // A focused button answers Enter itself.
    if press == Press::Enter && tx.focus_within("engines-pane") {
        return false;
    }
    let rows = &s.data.engines.rows;
    let Some(last) = rows.len().checked_sub(1) else {
        return false;
    };
    let at = s.engines.row.min(last);
    let to = match press {
        Press::Up => at.saturating_sub(1),
        Press::Down => (at + 1).min(last),
        Press::Home => 0,
        Press::End => last,
        Press::Enter => {
            probe_selected(s, tx);
            return true;
        }
        Press::Char('p') => {
            probe_all(s, tx);
            return true;
        }
        Press::Char('c') => {
            copy_smoke(s, tx);
            return true;
        }
        _ => return false,
    };
    s.engines.row = to;
    if let Some(r) = s.data.engines.rows.get(to) {
        tx.scroll_into_view_in("engines-scroll", format!("engine-{}", r.kind));
    }
    tx.instant();
    true
}

pub fn hints(s: &App) -> Vec<Hint> {
    if s.engines.options {
        return vec![
            (&["Tab"], "next control"),
            (&["↵"], "choose"),
            (&["Esc"], "close"),
        ];
    }
    let mut hints: Vec<Hint> = Vec::new();
    if !s.data.engines.rows.is_empty() {
        hints.push((&["j", "k"], "engine"));
        hints.push((&["↵"], "live probe"));
        hints.push((&["c"], "copy smoke test"));
        hints.push((&["p"], "probe all"));
    }
    hints.push((&["o"], "options"));
    hints
}

#[cfg(test)]
mod tests;
