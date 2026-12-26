//! Engines & Workers: the daemon, its sandboxes, its caches and its uploads as one ruled panel
//! of readings. A healthy system is quiet: teal is work in flight, red a
//! fault. A reading the daemon does not send says so, one it has not taken yet says why, and
//! neither is ever drawn as a zero.

use rune::{Align, Color, El, LoopSpec, ScrollSpec, Shape, Tx, canvas_with, col, el, row, text};
use rune_ui::{
    Button, ButtonSize, ButtonTone, Paint, Picker, PickerOption, PickerState, Toast, interact,
    ornament,
};

use super::Hint;
use crate::app::{App, Conn, Press};
use crate::data::{EngineRow, EngineState, Engines, History, Layer, Reading, Sandbox, Slot};
use crate::picker::shell;
use crate::ui;

/// The narrowest a grid cell gets: a pane with no room for two stacks them.
const CELL_MIN: f32 = 530.0;
/// The ledger column every instrument shares, so its figures end on one rail.
const LEDGER_W: f32 = 252.0;
const LEDGER_H: f32 = 28.0;
/// Sets a ledger's first line level with the engraved label beside it.
const LEDGER_LIFT: f32 = -5.0;
const TREND_H: f32 = 64.0;
/// Slots drawn before the rest are only counted.
const SLOTS_DRAWN: usize = 96;
const DASH: &str = "\u{2013}";

const HIT_TARGET: f32 = 0.95;
const SPAWN_TARGET_MS: f32 = 35.0;

const BOOTING: LoopSpec = LoopSpec::opacity(1.6, 0.0, 1.0, 0.35);

/// Rest between one answer and the next question. Asking makes the daemon check every engine,
/// which can start processes; the pool itself is pushed as it changes.
const POLL_SECS: f64 = 10.0;

const ABSENT: &str = "not reported";

#[derive(Default)]
pub struct State {
    /// The engine row the cursor is on.
    row: usize,
    /// A poll is out and unanswered.
    asked: bool,
    due: f64,
    interval: Option<f64>,
    paused: bool,
    options: bool,
    compact: bool,
    suite: Option<String>,
    suite_picker: PickerState,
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

    /// A count out of `/api/health`.
    fn count(&self, n: u64) -> Said {
        Said::new(self.seen, || ui::thousands(n))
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

    /// Why an engine cannot be used, if the daemon says it cannot.
    fn down(&self, kind: &str) -> Option<&str> {
        let row = self.e.row(kind).filter(|r| !r.available)?;
        Some(cause(&row.note))
    }

    fn pulse(&self, el: El) -> El {
        if !self.p.reduced_motion {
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

    fn el(self, p: Paint, size: f32, ink: Color) -> El {
        match self {
            Self::Figure(v) => text(v).font(ui::fig_strong(p, size)).color(ink),
            Self::Quiet(DASH) => text(DASH).font(ui::fig(p, size)).color(p.faint()),
            Self::Quiet(words) => text(words).font(ui::fig(p, 11.5)).color(p.faint()),
        }
        .nowrap()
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

/// `3d 04h 17m`, `4h 17m`, `17m 05s`.
fn uptime(secs: u64) -> String {
    let (d, h, m) = (secs / 86_400, secs % 86_400 / 3600, secs % 3600 / 60);
    match (d, h) {
        (0, 0) => format!("{m}m {:02}s", secs % 60),
        (0, _) => format!("{h}h {m:02}m"),
        _ => format!("{d}d {h:02}h {m:02}m"),
    }
}

/// `sha256:4be1…90af`: the algorithm and both ends.
fn short_digest(digest: &str) -> String {
    let (algo, hash) = digest.split_once(':').unwrap_or(("", digest));
    let n = hash.chars().count();
    let hash = if n > 10 {
        let head: String = hash.chars().take(4).collect();
        let tail: String = hash.chars().skip(n - 4).collect();
        format!("{head}\u{2026}{tail}")
    } else {
        hash.to_owned()
    };
    if algo.is_empty() {
        hash
    } else {
        format!("{algo}:{hash}")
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
    // Colour is for now: a snapshot from before the daemon went away is history.
    let inked = |ink: Color| if k.current { ink } else { p.muted() };
    let unset = e.rows.iter().filter(|r| unconfigured(r)).count();
    let launcher = e.rows.iter().filter(|r| launcher_only(r)).count();
    let down = e.in_state(EngineState::Down) - unset;
    let degraded = e.in_state(EngineState::Degraded);
    let mut status = Vec::new();
    let ready = e.in_state(EngineState::Ready) - launcher;
    if ready > 0 && k.current && (degraded == 0 || s.pane_w() >= 860.) {
        status.push((format!("{ready} ready"), p.text()));
    }
    if down > 0 {
        status.push((
            format!("{} down", counted(down, "engine")),
            inked(p.danger()),
        ));
    }
    if degraded > 0 {
        let what = if down > 0 {
            format!("{degraded} degraded")
        } else {
            format!("{} degraded", counted(degraded, "engine"))
        };
        status.push((what, inked(p.muted())));
    }
    if launcher > 0 && s.pane_w() >= 860. {
        status.push((format!("{launcher} launcher only"), p.muted()));
    }
    if unset > 0 {
        status.push((format!("{unset} not configured"), p.muted()));
    }
    let mut context = row().grow(1.0).min_w(0.0).gap(12.0).children(
        status
            .iter()
            .map(|(what, ink)| ui::word(p, what, *ink))
            .collect::<Vec<_>>(),
    );
    if !k.current && e.polled {
        context = context.child(ui::word(p, "last check", p.muted()));
    } else if e.polled && !e.telemetry && s.pane_w() >= 860. {
        context = context.child(ui::word(p, "status only", p.muted()));
    }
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
    let paired = s.pane_w() >= 2.0 * CELL_MIN;
    let activity = (k.seen && e.polled && !e.rows.is_empty()).then(|| activity(s, k));
    let mut engines = engine_table(s, k);
    let mut docker = pool(k);
    if let Some(activity) = activity {
        if paired {
            docker = col().w_full().gap(18.).child(activity).child(docker);
        } else {
            engines = engines.child(activity);
        }
    }
    let mut grid = col()
        .key("engines-grid")
        .w_full()
        .min_h_frac(1.0)
        // Leave the last row above the scroller's 22 pt fade at the end.
        .pb(14.)
        // The header's rule stands in for the first band's.
        .mt(-p.hair.max(0.5))
        .child(band("band-pool", 1.0, paired, engines, docker, p));
    if !s.engines.compact {
        grid = grid
            .child(band(
                "band-daemon",
                0.0,
                s.pane_w() >= 860.0,
                daemon(s, k),
                store(k),
                p,
            ))
            .child(band("band-ns", 1.0, paired, local_ns(k), sandboxes(k), p))
            .child(band("band-sync", 1.0, paired, tigris(k), layers(k), p));
    }
    let mut layer = vec![];
    let options = s.engines.options.then(|| controls(s, p, &mut layer));
    let mut actions = vec![check_button(s, p)];
    actions.push(
        Button::new(if s.engines.paused {
            "Polling paused"
        } else {
            "Options"
        })
        .key("engine-options")
        .tone(ButtonTone::Ghost)
        .size(ButtonSize::Small)
        .active(s.engines.options)
        .on_press_tx(toggle_options)
        .build(p),
    );
    col()
        .key("engines-pane")
        .on_key_preview(|_: &mut App, ev, tx| {
            if tx.focus_within("engine-controls") || tx.focus_within("smoke-suite-listbox") {
                return false;
            }
            match ev.key {
                rune::Key::PageDown => {
                    tx.scroll_page("engines-scroll", 1);
                    return true;
                }
                rune::Key::PageUp => {
                    tx.scroll_page("engines-scroll", -1);
                    return true;
                }
                _ => {}
            }
            match crate::app::press_of(ev) {
                Some(Press::Down | Press::Tab | Press::Right) => {
                    tx.focus_next_in("engines-pane", true)
                }
                Some(Press::Up) => tx.focus_previous_in("engines-pane", true),
                Some(Press::Left | Press::Esc) => tx.blur(),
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
            "Engines & Workers",
            context,
            actions,
        ))
        .children(fault)
        .children(options)
        .child(ui::hrule(p))
        .child(ui::scroller(
            p,
            col()
                .key("engines-scroll")
                .scroll(ScrollSpec::default())
                .scroll_edge_fade(22.)
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(grid),
        ))
        .children(layer)
}

fn toggle_options(s: &mut App, tx: &mut Tx) {
    s.engines.options ^= true;
    if s.engines.options {
        tx.focus_next_in("engine-controls", true);
    } else {
        tx.blur();
    }
}

fn check_button(s: &App, p: Paint) -> El {
    Button::new(if s.engines.asked {
        "Checking…"
    } else {
        "Check now"
    })
    .key("engine-refresh")
    .size(ButtonSize::Small)
    .disabled(s.engines.asked || !matches!(s.conn, Conn::Online { .. }))
    .on_press(|s: &mut App| {
        if !s.engines.asked {
            s.engines.asked = true;
            s.send(crate::client::Req::LoadEngines);
        }
    })
    .build(p)
}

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
    let button = |label: &str, key: &str| Button::new(label).key(key).size(ButtonSize::Small);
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
        .gap(8.)
        .center_y()
        .child(
            button(
                &format!("Poll every {}s", state.interval.unwrap_or(POLL_SECS)),
                "engine-auto",
            )
            .active(!state.paused)
            .disabled(s.is_demo())
            .on_press(|s: &mut App| s.engines.paused ^= true)
            .build(p),
        )
        .child(
            button("Engines and pool only", "engine-compact")
                .active(state.compact)
                .on_press(|s: &mut App| s.engines.compact ^= true)
                .build(p),
        )
        .child(ui::eyebrow(p, "smoke test"))
        .child(picker)
        .child(
            button("Copy", "engine-copy")
                .disabled(s.data.engines.rows.is_empty())
                .on_press_tx(copy_smoke)
                .build(p),
        )
}

fn smoke_suite(s: &App) -> &str {
    let preferred = s.engines.suite.as_deref().unwrap_or("systems-hard");
    if s.data.tasks.iter().any(|t| t.suite == preferred) {
        preferred
    } else {
        s.data.tasks.first().map_or("systems-hard", |t| &t.suite)
    }
}

/// Two cells of the panel grid: side by side with a rule between when `paired`, else stacked.
/// Each rules its own top edge.
fn band(key: &str, grow: f32, paired: bool, left: El, right: El, p: Paint) -> El {
    let hair = p.hair.max(0.5);
    let cell = |side: &str, divide: f32, body: El| {
        let c = col()
            .key(side.to_owned())
            .min_w(0.0)
            .px(ui::PAD)
            .py(12.0)
            .border_sides([hair, 0.0, 0.0, divide], p.spec.border)
            .child(body);
        let c = interact::focus_ring(c.focusable(true).keyboard_focus_only(), p, 0.);
        if paired { c.grow(1.0) } else { c.w_full() }
    };
    let b = if paired { row().items_stretch() } else { col() };
    let b = b
        .key(key.to_owned())
        .w_full()
        .child(cell("left", 0.0, left))
        .child(cell("right", if paired { hair } else { 0.0 }, right));
    if paired && grow > 0.0 {
        b.grow(grow)
    } else {
        b
    }
}

/// Small print that carries a fact: a target, a span, a count.
fn note(p: Paint, copy: impl Into<String>) -> El {
    text(copy.into())
        .font(ui::fig(p, 11.0))
        .color(p.muted())
        .nowrap()
}

/// One reading of the top strip: engraved label, figure, and the target it is held to.
fn gauge(p: Paint, label: &str, value: El, under: Option<El>) -> El {
    col()
        .key(label.to_owned())
        .grow(1.0)
        .min_w(0.0)
        .gap(3.0)
        .child(ui::eyebrow(p, label))
        .child(row().h(21.0).gap(7.0).center_y().child(value))
        .child(row().h(15.0).gap(6.0).center_y().children(under))
}

fn strip(cells: Vec<El>) -> El {
    row().w_full().gap(10.0).items_start().children(cells)
}

fn daemon(s: &App, k: Panel) -> El {
    let (p, e) = (k.p, k.e);
    let (mark, word, ink) = match &s.conn {
        Conn::Demo => (ui::dot(p.muted(), 6.0), "demo fixture", p.text()),
        Conn::Connecting { .. } => (ui::live_dot(p.faint(), 6.0), "connecting", p.muted()),
        Conn::Online { .. } => (ui::dot(p.muted(), 6.0), "online", p.text()),
        Conn::Offline { .. } => (ui::dot(p.muted(), 6.0), "offline", p.muted()),
    };
    let rate = k.said(
        &e.events_per_sec,
        |&v| match v {
            0. => "quiet".into(),
            v if v < 0.1 => "< 0.1".into(),
            _ => format!("{v:.1}"),
        },
        "sampling",
    );
    let health = row().gap(7.0).center_y().child(mark).child(
        text(word)
            .font(ui::sans(p, 13.0, 550.0))
            .color(ink)
            .nowrap(),
    );
    let runs_ink = if k.seen && e.active_runs > 0 {
        k.live()
    } else {
        p.text()
    };
    let mut body = col().w_full().gap(8.0);
    if matches!(s.conn, Conn::Offline { .. }) {
        body = body.child(note(
            p,
            if k.seen {
                format!(
                    "last seen at {} uptime; every reading is that snapshot",
                    uptime(e.uptime_secs)
                )
            } else {
                "not seen since this window opened".to_owned()
            },
        ));
    }
    let plain = |label: &str, said: Said| gauge(p, label, said.el(p, 14.0, p.text()), None);
    body = body.child(strip(vec![
        gauge(p, "health", health, None),
        plain("uptime", Said::new(k.seen, || uptime(e.uptime_secs))),
        gauge(
            p,
            "active runs",
            Said::new(k.seen, || {
                if e.active_runs == 0 {
                    "none".into()
                } else {
                    ui::thousands(e.active_runs)
                }
            })
            .el(p, 14.0, runs_ink),
            None,
        ),
        plain("events/s", rate),
    ]));
    let address = s
        .daemon
        .trim_start_matches("http://")
        .trim_start_matches("https://");
    let label = format!("tbd {}", e.version);
    ui::section(p, "tbd", label.trim(), Some(note(p, address)), body)
}

fn store(k: Panel) -> El {
    let (p, e) = (k.p, k.e);
    let search = &e.search_p99_ms;
    let value = k
        .said(search, |v| format!("{v:.1} ms"), "no searches")
        .el(p, 14.0, p.text());
    let target = search.taken().map(|_| note(p, "target < 5 ms"));
    let plain = |label: &str, said: Said| gauge(p, label, said.el(p, 14.0, p.text()), None);
    let body = strip(vec![
        gauge(p, "search p99", value, target),
        plain("runs", k.count(e.db.runs)),
        plain("trials", k.count(e.db.trials)),
        plain("size", Said::new(k.seen, || ui::bytes(e.db.bytes))),
    ]);
    ui::section(p, "store", "Run store", None, body)
}

/// `s` in at most `room` characters, cut in the middle. A cut always hides three or more: for
/// fewer, the ellipsis would cost about what it saves.
fn elide(s: &str, room: usize) -> String {
    let n = s.chars().count();
    if n <= room {
        return s.to_owned();
    }
    // The ellipsis takes one of the characters kept.
    let keep = room.saturating_sub(1).min(n.saturating_sub(3));
    let tail = keep.div_ceil(2);
    let head: String = s.chars().take(keep - tail).collect();
    let tail: String = s.chars().skip(n - tail).collect();
    format!("{head}\u{2026}{tail}")
}

/// A labelled fact on the shared ledger rail.
fn fact(p: Paint, label: &str, value: Said, ink: Color) -> El {
    // What the label and the gap leave, in figures 7.2 points wide.
    let room = (LEDGER_W - 12.0 - 6.5 * label.chars().count() as f32) / 7.2;
    let (value, ink) = match value {
        Said::Figure(v) => (elide(&v, room as usize), ink),
        Said::Quiet(words) => (words.to_owned(), p.faint()),
    };
    row()
        .key(label.to_owned())
        .w(LEDGER_W)
        .h(LEDGER_H)
        .gap(12.0)
        .center_y()
        .child(
            text(label.to_owned())
                .font(ui::sans(p, 12.0, 400.0))
                .color(p.muted())
                .nowrap(),
        )
        .child(
            text(value)
                .font(ui::fig(p, 12.0))
                .color(ink)
                .align(Align::End)
                .truncate_middle()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        )
}

/// A line or three of explanation, as wide as the ledger.
fn aside(p: Paint, copy: impl Into<String>) -> El {
    text(copy.into())
        .font(ui::fig(p, 11.0))
        .color(p.muted())
        .max_lines(3)
        .w_full()
}

/// The figure an instrument is about, over its recent history.
struct Readout<'a> {
    label: &'a str,
    value: Said,
    unit: &'a str,
    ink: Color,
    target: &'a str,
    history: &'a History,
    datum: Option<f32>,
    /// What the samples are, for the axis: `12 probes`.
    span: String,
    /// Why there is no figure, when there is none.
    missing: String,
    show: fn(f32) -> String,
}

fn readout(p: Paint, r: Readout) -> El {
    let c = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(2.0)
        .child(ui::eyebrow(p, r.label));
    let value = match r.value {
        Said::Figure(v) => v,
        Said::Quiet(DASH) => {
            return c.child(text(DASH).font(ui::fig(p, 24.0)).color(p.faint()).nowrap());
        }
        Said::Quiet(words) => {
            let words = text(words).font(ui::fig(p, 13.0)).color(p.muted()).nowrap();
            return c
                .child(row().h(24.0).center_y().child(words))
                .child(aside(p, r.missing));
        }
    };
    let mut figure = row().grow(1.0).gap(5.0).items_baseline().child(
        text(value)
            .font(ui::fig_strong(p, 24.0))
            .color(r.ink)
            .nowrap(),
    );
    if !r.unit.is_empty() {
        figure = figure.child(
            text(r.unit.to_owned())
                .font(ui::fig(p, 12.0))
                .color(p.muted())
                .nowrap(),
        );
    }
    let c = c.child(
        row()
            .w_full()
            .items_baseline()
            .child(figure)
            .child(note(p, r.target)),
    );
    let samples = &r.history.samples;
    let (plot, range) = if r.history.measured() > 1 {
        let (lo, hi) = extent(samples);
        let (lo, hi) = ((r.show)(lo), (r.show)(hi));
        let range = if lo == hi {
            format!("steady at {lo}")
        } else {
            format!("{lo} to {hi}")
        };
        (trend(p, samples, r.datum), range)
    } else {
        // The plot's own height, so the second sample moves nothing.
        let base = col().w_full().h(TREND_H).justify_end().child(ui::hrule(p));
        (base, "collecting".to_owned())
    };
    c.child(plot).child(
        row()
            .w_full()
            .child(note(p, r.span))
            .child(el().grow(1.0))
            .child(note(p, range)),
    )
}

/// `1 engine`, `12 polls`.
fn counted(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

fn extent(values: &[f32]) -> (f32, f32) {
    values
        .iter()
        .filter(|v| v.is_finite())
        .fold((f32::MAX, f32::MIN), |(lo, hi), &v| (lo.min(v), hi.max(v)))
}

/// The runs of measured samples between gaps, each with where it starts.
fn stretches(values: &[f32]) -> impl Iterator<Item = (usize, &[f32])> {
    let mut at = 0;
    values.split(|v| !v.is_finite()).filter_map(move |s| {
        let start = at;
        at += s.len() + 1;
        (!s.is_empty()).then_some((start, s))
    })
}

/// A sparkline as wide as its cell, with a rule at `datum` and a point on the latest reading.
fn trend(p: Paint, values: &[f32], datum: Option<f32>) -> El {
    let values = values.to_vec();
    let (mut lo, mut hi) = extent(&values);
    if let Some(d) = datum {
        lo = lo.min(d);
        hi = hi.max(d);
    }
    let (rule, line, end) = (p.spec.border_strong, p.muted(), p.text());
    let hair = p.hair.max(0.5);
    canvas_with(move |[w, h], _| {
        let span = (hi - lo).max(f32::EPSILON);
        let y = |v: f32| 4.0 + (1.0 - (v - lo) / span) * (h - 8.0);
        let step = (w - 3.0).max(1.0) / (values.len().max(2) - 1) as f32;
        let mut shape = Shape::new();
        if let Some(d) = datum {
            shape = shape.rect([0.0, y(d).round(), w, hair], rule);
        }
        // One stroke per unbroken stretch; a lone sample between gaps is a point.
        let mut last = None;
        for (start, stretch) in stretches(&values) {
            let points: Vec<[f32; 2]> = stretch
                .iter()
                .enumerate()
                .map(|(i, &v)| [(start + i) as f32 * step, y(v)])
                .collect();
            last = points.last().copied();
            if let [[x, y]] = points[..] {
                shape = shape.rounded_rect([x - 1.0, y - 1.0, 2.0, 2.0], 1.0, line);
            } else {
                shape = shape.stroke(points, 1.25, line);
            }
        }
        if let Some([x, y]) = last {
            shape = shape.rounded_rect([x - 2.0, y - 2.0, 4.0, 4.0], 2.0, end);
        }
        shape
    })
    .w_full()
    .h(TREND_H)
    .a11y_hidden()
}

fn instrument(ledger: El, readout: El) -> El {
    row()
        .w_full()
        .gap(32.0)
        .items_start()
        .child(ledger.w(LEDGER_W))
        .child(readout)
}

fn pool(k: Panel) -> El {
    let (p, e) = (k.p, k.e);
    let empty = e.slots(Slot::Empty);
    let down = k.down("docker");
    let mut ledger = col().gap(8.0);
    ledger = match down {
        Some(why) => ledger.child(fault(p, "docker is down", why)),
        None if !e.pool.is_empty() => ledger.child(slots(k)),
        None if e.polled => ledger.child(aside(p, "no warm pool reported")),
        None => ledger.child(note(p, DASH)),
    };
    if down.is_none() && empty > 0 && empty == e.pool.len() {
        ledger = ledger.child(aside(
            p,
            "No warm containers. The next Docker trial starts cold.",
        ));
        if e.telemetry
            && e.pool_hit_rate == Reading::Pending
            && e.oracle_p50_ms == Reading::Pending
            && matches!(e.pool_checkouts, Reading::Taken((_, 0)))
        {
            return ui::section(
                p,
                "pool",
                "Docker warm pool",
                Some(note(p, "since daemon start · no requests")),
                ledger,
            );
        }
    }
    let oracle = &e.oracle_p50_ms;
    let mut trial = col().child(fact(
        p,
        if oracle.taken().is_some() {
            "oracle p50 · warm < 250 ms"
        } else {
            "median oracle trial"
        },
        k.said(oracle, |v| ms(*v), "no oracle passed yet"),
        p.text(),
    ));
    let checkouts = match e.pool_checkouts {
        Reading::Taken((_, 0)) => Reading::Pending,
        some => some,
    };
    trial = trial.child(fact(
        p,
        "container reuse",
        k.said(
            &checkouts,
            |&(hits, of)| format!("{} of {}", ui::thousands(hits), ui::thousands(of)),
            "none yet",
        ),
        p.text(),
    ));
    let rate = &e.pool_hit_rate;
    let hit = Readout {
        label: "reuse since daemon start",
        value: k.said(rate, |r| format!("{:.1}", r * 100.0), "no requests yet"),
        unit: "%",
        ink: p.text(),
        target: "target 95%",
        history: &e.pool_hits,
        datum: Some(HIT_TARGET),
        span: span(k, &e.pool_hits, "poll"),
        missing: match rate {
            Reading::Pending => "Measured when trials request containers.".to_owned(),
            _ => format!("tbd {} sends no pool hits or misses", e.version),
        },
        show: |v| format!("{:.1}%", v * 100.0),
    };
    ui::section(
        p,
        "pool",
        "Docker warm pool",
        (down.is_none() && e.busy() > 0).then(|| mono(p, format!("{} busy", e.busy()), k.live())),
        instrument(ledger.child(trial), readout(p, hit)),
    )
}

/// A fault and its cause, in place of the readings it took away.
fn fault(p: Paint, what: &str, why: &str) -> El {
    col()
        .w_full()
        .gap(2.0)
        .child(
            text(what.to_owned())
                .font(ui::fig(p, 12.0))
                .color(p.danger())
                .nowrap(),
        )
        .child(aside(p, why))
}

/// What a history covers. The daemon's own reach back an hour, or to when it started.
fn span(k: Panel, h: &History, sample: &str) -> String {
    match (h.from_daemon, k.e.uptime_secs) {
        (false, _) => counted(h.samples.len(), sample),
        (true, 3600..) => "last hour".to_owned(),
        (true, up) => format!("last {}", uptime(up)),
    }
}

/// Columns that set `n` cells in full rows, or as near to it as `n` allows.
fn columns_for(n: usize) -> usize {
    if n <= 8 {
        return n.max(1);
    }
    (8..=16)
        .min_by_key(|cols| (n.next_multiple_of(*cols) - n, *cols))
        .unwrap_or(8)
}

/// Checked-out containers do not occupy warm slots.
fn slots(k: Panel) -> El {
    let (p, e) = (k.p, k.e);
    let hair = p.hair.max(0.5);
    let dress = |cell: El, slot: Slot| match slot {
        Slot::Busy => cell.fill(p.muted()),
        Slot::Idle => cell
            .fill(p.spec.border_strong)
            .border(hair.max(1.0), p.spec.border_strong),
        Slot::Empty => cell.border(hair.max(1.0), p.spec.border),
        Slot::Booting => cell.border(1.5, p.muted()),
    };
    let entry = |slot: Slot, name: &str| {
        let swatch = p.corner(el().size(8.0, 8.0), p.m.radii.xs);
        row()
            .gap(5.0)
            .center_y()
            .child(dress(swatch, slot).a11y_hidden())
            .child(note(p, format!("{} {name}", e.slots(slot))))
    };
    let mut group = col().key("slots").w(LEDGER_W).gap(6.0);
    let warm: Vec<Slot> = e
        .pool
        .iter()
        .copied()
        .filter(|s| *s != Slot::Busy)
        .collect();
    if warm.is_empty() {
        return group;
    }
    let mut legend = row().w_full().gap(12.0);
    for (slot, name) in [
        (Slot::Idle, "warm"),
        (Slot::Booting, "starting"),
        (Slot::Empty, "empty"),
    ] {
        if e.slots(slot) > 0 {
            legend = legend.child(entry(slot, name));
        }
    }
    group = group.child(legend);
    let drawn = &warm[..warm.len().min(SLOTS_DRAWN)];
    let cols = columns_for(drawn.len());
    let width = ((LEDGER_W - 4.0 * (cols - 1) as f32) / cols as f32).min(28.0);
    let mut grid = col().key("warm").gap(4.0).role("img").label(format!(
        "{} of {} warm",
        e.slots(Slot::Idle),
        warm.len()
    ));
    for (r, chunk) in drawn.chunks(cols).enumerate() {
        let mut line = row().key(format!("r{r}")).gap(4.0);
        for (i, &slot) in chunk.iter().enumerate() {
            let cell = el().key(format!("c{i}")).size(width, width.min(18.0));
            let cell = dress(p.corner(cell, p.m.radii.sm), slot);
            line = line.child(if slot == Slot::Booting && k.current {
                k.pulse(cell)
            } else {
                cell
            });
        }
        grid = grid.child(line);
    }
    group = group.child(grid);
    if drawn.len() < warm.len() {
        let more = warm.len() - drawn.len();
        group = group.child(note(p, format!("{more} more not drawn")));
    }
    group
}

fn local_ns(k: Panel) -> El {
    let (p, e) = (k.p, k.e);
    let active = e.row("local-ns").map_or(0, |r| r.active);
    let on_disk = &e.ns_snapshots;
    let leftover = on_disk.taken().is_some_and(|&n| n > active);
    let mut ledger = col();
    if let Some(why) = k.down("local-ns") {
        ledger = ledger.gap(8.0).child(fault(p, "local-ns is down", why));
    }
    let facts = col()
        .mt(LEDGER_LIFT)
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
                    Some(true) => format!("{fs}, reflinks"),
                    Some(false) => format!("{fs}, full copies"),
                    None => fs.clone(),
                },
                "unreadable",
            ),
            p.text(),
        ))
        .child(fact(
            p,
            "path",
            k.said(&e.ns_base, |path| home(path), "none"),
            p.text(),
        ))
        .child(fact(
            p,
            "sandboxes on disk",
            k.said(
                on_disk,
                |&n| match n {
                    0 => "none".into(),
                    _ if leftover => {
                        format!("{} ({} extra)", ui::thousands(n), ui::thousands(n - active))
                    }
                    _ => ui::thousands(n),
                },
                "none yet",
            ),
            p.text(),
        ))
        .child(fact(
            p,
            "free space",
            k.said(&e.ns_free_bytes, |&n| ui::bytes(n), "unreadable"),
            p.text(),
        ));
    let p50 = &e.ns_spawn_p50_ms;
    let probes = &e.ns_spawns;
    let spawn = Readout {
        label: "median sandbox test",
        value: k.said(p50, |v| format!("{v:.0}"), "not measured yet"),
        unit: "ms",
        ink: p.text(),
        target: "target 35 ms",
        history: probes,
        datum: Some(SPAWN_TARGET_MS),
        span: counted(
            probes.samples.len(),
            if probes.from_daemon { "probe" } else { "poll" },
        ),
        missing: match p50 {
            Reading::Pending => "tbd times an empty sandbox while no run is active".to_owned(),
            _ => format!("tbd {} sends no spawn timings", e.version),
        },
        show: |v| format!("{v:.0} ms"),
    };
    ui::section(
        p,
        "local-ns",
        "local-ns",
        leftover.then(|| note(p, "Check for leftover sandboxes")),
        instrument(ledger.child(facts), readout(p, spawn)),
    )
}

/// `path` with this user's home as `~`.
fn home(path: &str) -> String {
    std::env::var("HOME")
        .ok()
        .filter(|h| h.len() > 1)
        .and_then(|h| path.strip_prefix(&h)?.strip_prefix('/').map(str::to_owned))
        .map_or_else(|| path.to_owned(), |rest| format!("~/{rest}"))
}

fn tigris(k: Panel) -> El {
    let (p, e) = (k.p, k.e);
    let off = e.tigris_configured == Some(false);
    let (health, ink) = match (e.tigris_healthy, e.tigris_configured) {
        (Some(true), _) => (Said::Figure("ok".into()), p.text()),
        (Some(false), _) => (Said::Figure("upload failed".into()), p.danger()),
        _ if !e.polled => (Said::Quiet(DASH), p.faint()),
        (None, Some(true)) => (Said::Quiet("no upload yet"), p.faint()),
        (None, Some(false)) => (Said::Figure("not configured".into()), p.muted()),
        (None, None) => (Said::Quiet(ABSENT), p.faint()),
    };
    let mut ledger = col()
        .mt(LEDGER_LIFT)
        .child(fact(p, "health", health, ink))
        .child(fact(
            p,
            "bucket",
            k.said(&e.tigris_bucket, String::clone, "none"),
            p.text(),
        ));
    if !off {
        ledger = ledger.child(fact(
            p,
            "synced since start",
            k.said(
                &e.synced_bytes,
                |&n| match n {
                    0 => "none yet".to_owned(),
                    n => ui::bytes(n),
                },
                ABSENT,
            ),
            p.text(),
        ));
    }
    let queue = Readout {
        label: "pending uploads",
        // With nowhere to upload to, an empty queue is not a reading.
        value: if off {
            Said::Quiet("sync disabled")
        } else if e.polled && e.pending_uploads == 0 && !e.queue.samples.iter().any(|&n| n > 0.) {
            Said::Quiet("queue empty")
        } else {
            Said::new(e.polled, || ui::thousands(e.pending_uploads))
        },
        unit: "",
        ink: p.text(),
        target: "",
        history: &e.queue,
        datum: None,
        span: span(k, &e.queue, "poll"),
        missing: if off {
            "Set storage.bucket in config.toml to upload runs."
        } else if !e.telemetry && e.queue.measured() < 2 {
            "collecting upload history"
        } else {
            ""
        }
        .to_owned(),
        show: |v| format!("{v:.0}"),
    };
    ui::section(
        p,
        "tigris",
        "Tigris sync",
        (e.tigris_healthy == Some(false)).then(|| note(p, "Check credentials and bucket access")),
        instrument(ledger, readout(p, queue)),
    )
}

/// A table column: a fixed width set left or right, or the one that takes what is left.
#[derive(Clone, Copy)]
enum Track {
    Left(f32),
    Right(f32),
    Flex,
}

fn place(cell: El, track: Track) -> El {
    match track {
        Track::Left(w) => cell.w(w),
        Track::Right(w) => cell.w(w).align(Align::End),
        Track::Flex => cell.flex_basis(0.).grow(1.0).min_w(0.0),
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
    line(row().key("head").h(14.0).mb(6.0), tracks, labels)
}

fn mono(p: Paint, copy: impl Into<String>, ink: Color) -> El {
    text(copy.into())
        .font(ui::fig(p, 12.0))
        .color(ink)
        .truncate()
        .min_w(0.0)
}

const ENGINE_TRACKS: [Track; 5] = [
    Track::Left(60.0),
    Track::Left(100.0),
    Track::Flex,
    Track::Right(48.0),
    Track::Right(92.0),
];

/// Only the missing defaults imply an optional backend hasn't been set up.
/// A configured host that's unreachable or a broken custom plugin is a fault.
fn unconfigured(r: &EngineRow) -> bool {
    !r.available
        && matches!(
            (r.kind.as_str(), cause(&r.note)),
            ("ssh", "invalid SSH host \"\"")
                | (
                    "plugin",
                    "could not start plugin tb-engine-plugin: No such file or directory"
                )
        )
}

fn launcher_only(r: &EngineRow) -> bool {
    r.kind == "modal" && r.state() == EngineState::Ready
}

fn readiness(r: &EngineRow) -> &'static str {
    if unconfigured(r) {
        "not set"
    } else if launcher_only(r) {
        "launcher only"
    } else {
        r.state().word()
    }
}

/// Keep the scope of a successful check honest. In particular Modal checks its
/// local worker and launcher, not credentials or remote sandbox creation.
fn guidance(r: &EngineRow) -> &str {
    let why = cause(&r.note);
    match (r.kind.as_str(), r.state()) {
        ("modal", EngineState::Ready) => "Cloud access unchecked. Try an oracle run.",
        ("local-ns", EngineState::Ready) => "Namespace isolation available",
        ("docker", EngineState::Ready) => "Docker daemon responding",
        (_, EngineState::Ready) => "Health check passed",
        ("local-ns", _) if why.contains("without isolation") => {
            "No isolation. Enable user namespaces or use another engine."
        }
        ("docker", _) if why.contains("Permission denied") => {
            "Give tbd access to the Docker socket."
        }
        ("docker", _) if why.contains("docker.sock") => "Check Docker and its socket path.",
        ("modal", _) if why.starts_with("cannot run uv:") => "Check that uv is on tbd’s PATH.",
        ("ssh", _) if why == "invalid SSH host \"\"" => "Set TB_SSH_HOST for tbd.",
        ("plugin", _)
            if why.starts_with("could not start plugin ") && why.contains("No such file") =>
        {
            "Set TB_ENGINE_PLUGIN to the plugin path."
        }
        (_, _) if why == "engine health check timed out" => "Check timed out. Try Check now.",
        _ => why,
    }
}

fn engine_table(s: &App, k: Panel) -> El {
    let (p, e) = (k.p, k.e);
    let timed = e.rows.iter().any(|r| r.p50_ms.taken().is_some());
    let columns = if timed { 5 } else { 4 };
    let mut table = col().key("engine-rows").w_full().instant_changes();
    if e.rows.is_empty() {
        table = table.child(if e.polled {
            nothing(p, "no engines registered", "tb doctor")
        } else {
            unread(p)
        });
    } else {
        table = table.child(head(
            p,
            &ENGINE_TRACKS[..columns],
            &[
                "engine",
                "state",
                "check / next step",
                "active",
                "median setup",
            ][..columns],
        ));
    }
    let at = s.engines.row.min(e.rows.len().saturating_sub(1));
    for (i, r) in e.rows.iter().enumerate() {
        table = table.child(engine_row(k, r, i == at, columns));
    }
    let mut body = col().key("engines").w_full().gap(8.0).child(table);
    if let Some(r) = e.rows.get(at) {
        if !r.note.is_empty() && guidance(r) != cause(&r.note) {
            body = body.child(aside(p, format!("{}: {}", r.kind, cause(&r.note))));
        } else if let Some(&slow) = r.p99_ms.taken() {
            body = body.child(note(
                p,
                format!(
                    "{} · 99% of recent setups took {} or less",
                    r.kind,
                    ms(slow)
                ),
            ));
        }
    }
    body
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

/// An old trial is worth inspecting, but elapsed time alone cannot prove a stall.
fn activity(s: &App, k: Panel) -> El {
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
    let (workers, pending) = worker_counts(e);
    let summary = match (e.active_runs, workers) {
        (0, 0) if pending > 0 => "No active runs reported".into(),
        (0, 0) if runs.clone().next().is_none() => "No active runs or workers reported".into(),
        (0, 0) => "Run counts differ. Refresh Runs to check.".into(),
        (0, w) => format!(
            "{} busy · no active runs reported. Check Runs.",
            counted(w as usize, "worker")
        ),
        (n, 0) if pending > 0 => format!("{} active", counted(n as usize, "run")),
        (n, 0) => format!(
            "{} active · no workers reported",
            counted(n as usize, "run")
        ),
        (n, w) => format!(
            "{} active · {} busy",
            counted(n as usize, "run"),
            counted(w as usize, "worker")
        ),
    };
    let mut body = col().w_full().gap(5.).child(mono(
        p,
        summary,
        if workers > 0 { k.live() } else { p.muted() },
    ));
    if pending > 0 {
        body = body.child(mono(
            p,
            format!(
                "Awaiting {} from Modal",
                counted(pending as usize, "result")
            ),
            k.live(),
        ));
    }
    let section = |body| {
        ui::section(
            p,
            "activity",
            "Worker activity",
            Some(note(
                p,
                if !k.current {
                    "last check"
                } else if s.is_demo() {
                    "demo"
                } else {
                    "daemon"
                },
            )),
            body,
        )
    };
    let Some((run, trial, elapsed)) = oldest else {
        if let Some(run) = runs.clone().next() {
            body = body.child(mono(p, format!("{} · {}", run.engine, run.name), p.text()));
        }
        return section(body);
    };
    let phase = match trial.rec.status {
        tb_core::TrialStatus::Preparing => "setup",
        tb_core::TrialStatus::Grading => "grading",
        _ => "agent",
    };
    let age = if elapsed > 0 {
        ui::dur(elapsed)
    } else {
        DASH.into()
    };
    let id = run.id.clone();
    let tid = trial.rec.trial_id.clone();
    let mut detail = col()
        .grow(1.)
        .min_w(0.)
        .gap(3.)
        .child(mono(
            p,
            format!("{} · {}", trial.rec.task_id, run.name),
            p.text(),
        ))
        .child(mono(
            p,
            format!(
                "oldest visible trial · {} · {phase} · {age}",
                trial.rec.engine_kind
            ),
            p.muted(),
        ));
    if let Some(step) = trial.steps.last()
        && let Some(at) = step
            .timestamp
            .as_deref()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        && at.timestamp() <= k.now_unix
    {
        detail = detail.child(note(
            p,
            format!(
                "last visible step {} · {} ago",
                step.step_id,
                ui::age(k.now_unix, at.timestamp())
            ),
        ));
    }
    let body = body.child(
        row().w_full().center_y().gap(8.).child(detail).child(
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
    );
    section(body)
}

fn engine_row(k: Panel, r: &EngineRow, selected: bool, columns: usize) -> El {
    let p = k.p;
    let kind = r.kind.clone();
    let base = row()
        .key(format!("engine-{}", r.kind))
        .role("button")
        .label(format!("{}, {}, {}", r.kind, readiness(r), guidance(r)))
        .min_h(38.0)
        .py(4.0)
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
    let quiet = if selected {
        ornament::selected_inks(p).1
    } else {
        p.muted()
    };
    let ink = match r.state() {
        EngineState::Ready | EngineState::Degraded => quiet,
        EngineState::Down => p.danger(),
    };
    let time = |r: &Reading<f32>, ink: Color| match r.taken() {
        Some(&v) => mono(p, ms(v), ink),
        None => mono(p, DASH, p.faint()),
    };
    let active_ink = if r.active > 0 { k.live() } else { quiet };
    let ink = if k.current && !unconfigured(r) {
        ink
    } else {
        quiet
    };
    let strong = if selected {
        ornament::selected_inks(p).0
    } else {
        p.text()
    };
    line(
        base,
        &ENGINE_TRACKS[..columns],
        vec![
            mono(p, r.kind.clone(), strong),
            mono(p, readiness(r), ink),
            text(guidance(r).to_owned())
                .font(ui::sans(p, 12., 400.))
                .color(quiet)
                .max_lines(3),
            mono(
                p,
                match r.active {
                    0 if !r.available => DASH.into(),
                    0 => "idle".into(),
                    n => ui::thousands(n),
                },
                active_ink,
            ),
            time(&r.p50_ms, strong),
        ],
    )
}

/// An empty table: what is not there, and the command that would put something there.
fn nothing(p: Paint, what: &str, cmd: &str) -> El {
    col()
        .pt(2.0)
        .gap(3.0)
        .child(mono(p, what, p.muted()))
        .child(aside(p, cmd))
}

/// A table the daemon has not answered for yet.
fn unread(p: Paint) -> El {
    row()
        .h(ui::ROW_H)
        .center_y()
        .child(mono(p, DASH, p.faint()))
}

/// The columns at least one row has something for, with their labels.
fn columns<const N: usize>(all: [(&'static str, Track, bool); N]) -> Vec<(&'static str, Track)> {
    all.into_iter()
        .filter(|(_, _, used)| *used)
        .map(|(label, track, _)| (label, track))
        .collect()
}

fn sandboxes(k: Panel) -> El {
    let (p, e) = (k.p, k.e);
    let active = e.row("modal").map_or(0, |r| r.active);
    let mut table = col().w_full().gap(8.0);
    if let Some(why) = k.down("modal") {
        table = table.child(fault(p, "modal is down", why));
    }
    let list = e.sandboxes.as_deref().unwrap_or_default();

    let body = if !list.is_empty() {
        sandbox_table(k, list)
    } else if !e.polled {
        unread(p)
    } else if active > 0 {
        nothing(
            p,
            &format!("{} active", counted(active as usize, "sandbox")),
            "Trial details unavailable. Check Runs.",
        )
    } else if e.sandboxes.is_none() {
        let sends = format!("tbd {} counts them but does not list them", e.version);
        nothing(p, &format!("trials {ABSENT}"), &sends)
    } else if k.down("modal").is_some() {
        el()
    } else {
        mono(p, "No outstanding Modal trials", p.muted())
    };
    ui::section(
        p,
        "modal",
        "Modal trials",
        (!list.is_empty()).then(|| note(p, "awaiting results")),
        table.child(body),
    )
}

fn sandbox_table(k: Panel, list: &[Sandbox]) -> El {
    let p = k.p;
    let any = |has: fn(&Sandbox) -> bool| list.iter().any(has);
    let columns = columns([
        ("trial", Track::Left(58.0), true),
        ("task", Track::Flex, true),
        ("run", Track::Left(92.0), any(|b| b.run.is_some())),
        ("state", Track::Left(62.0), any(|b| b.state.is_some())),
        ("age", Track::Right(60.0), true),
        ("cpu", Track::Right(54.0), any(|b| b.cpu.is_some())),
        ("region", Track::Right(54.0), any(|b| b.region.is_some())),
    ]);
    let (labels, tracks): (Vec<_>, Vec<_>) = columns.into_iter().unzip();
    let mut table = col().w_full().child(head(p, &tracks, &labels));
    for b in list {
        let cells = labels.iter().map(|l| sandbox_cell(k, b, l)).collect();
        let base = row().key(b.id.clone()).h(ui::ROW_H);
        table = table.child(line(base, &tracks, cells));
    }
    table
}

fn sandbox_cell(k: Panel, b: &Sandbox, column: &str) -> El {
    let p = k.p;
    let or_dash = |v: Option<String>, ink: Color| match v {
        Some(v) => mono(p, v, ink),
        None => mono(p, DASH, p.faint()),
    };
    match column {
        "trial" => mono(p, short_id(&b.id), p.muted()),
        "task" => mono(p, b.task.clone(), p.text()),
        "run" => or_dash(b.run.clone(), p.muted()).truncate_middle(),
        "age" => or_dash(
            b.age_secs.map(|s| {
                if s == 0 {
                    "< 1 s".to_owned()
                } else {
                    ui::dur(s.saturating_mul(1000))
                }
            }),
            p.text(),
        ),
        "region" => or_dash(b.region.clone(), p.muted()),
        "cpu" => match b.cpu.map(f64::from) {
            Some(cpu) => mono(p, ui::pct(cpu), p.text()).align(Align::End),
            None => or_dash(None, p.faint()),
        },
        _ => {
            let Some(state) = &b.state else {
                return or_dash(None, p.faint());
            };
            let (mark, ink) = match state.as_str() {
                "running" if k.current => (ui::live_dot(p.accent(), 6.0), p.text()),
                "booting" if k.current => (ui::dot(p.muted(), 6.0), p.text()),
                "failed" | "error" | "errored" => (ui::dot(p.danger(), 6.0), p.danger()),
                _ => (ui::dot(p.faint(), 6.0), p.muted()),
            };
            row()
                .gap(6.0)
                .center_y()
                .child(mark)
                .child(mono(p, state.clone(), ink))
        }
    }
}

fn layers(k: Panel) -> El {
    let (p, e) = (k.p, k.e);
    let list = e.layers.as_deref().unwrap_or_default();
    let body = if !list.is_empty() {
        layer_table(k, list)
    } else if !e.polled {
        unread(p)
    } else if e.layers.is_none() {
        let sends = format!(
            "tbd {} sends no layer cache; list it with tb harnesses",
            e.version
        );
        nothing(p, &format!("layers {ABSENT}"), &sends)
    } else {
        nothing(p, "no layers baked", "tb harnesses bake")
    };
    ui::section(p, "layers", "Harness layers", None, body)
}

fn layer_table(k: Panel, list: &[Layer]) -> El {
    let p = k.p;
    let used = |l: &Layer| l.in_use || l.used_unix.is_some();
    let columns = columns([
        ("harness", Track::Left(82.0), true),
        ("version", Track::Left(60.0), true),
        ("digest", Track::Flex, true),
        ("size", Track::Right(72.0), true),
        (
            "hits",
            Track::Right(48.0),
            list.iter().any(|l| l.hits.is_some()),
        ),
        ("used", Track::Right(48.0), list.iter().any(used)),
        ("built", Track::Right(40.0), true),
    ]);
    let (labels, tracks): (Vec<_>, Vec<_>) = columns.into_iter().unzip();
    let mut table = col().w_full().child(head(p, &tracks, &labels));
    for l in list {
        let cells = labels.iter().map(|c| layer_cell(k, l, c)).collect();
        let base = row()
            .key(format!("{}-{}-{}", l.harness, l.version, l.digest))
            .h(ui::ROW_H);
        table = table.child(line(base, &tracks, cells));
    }
    table
}

fn layer_cell(k: Panel, l: &Layer, column: &str) -> El {
    let p = k.p;
    let age = |at: Option<i64>| at.map(|at| ui::age(k.now_unix, at));
    let (value, ink) = match column {
        "harness" => (Some(l.harness.clone()), p.text()),
        "version" => (Some(l.version.clone()), p.text()),
        "digest" => (
            (!l.digest.is_empty()).then(|| short_digest(&l.digest)),
            p.muted(),
        ),
        "size" => (l.bytes.map(ui::bytes), p.text()),
        "hits" => (l.hits.map(ui::thousands), p.text()),
        "used" if l.in_use => (Some("in use".to_owned()), k.live()),
        "used" => (age(l.used_unix), p.muted()),
        _ => (age(l.built_unix), p.muted()),
    };
    match value {
        Some(v) => mono(p, v, ink),
        None => mono(p, DASH, p.faint()),
    }
}

fn copy_smoke(s: &mut App, tx: &mut Tx) {
    let rows = &s.data.engines.rows;
    let Some(r) = rows.get(s.engines.row).or_else(|| rows.last()) else {
        return;
    };
    let cmd = format!(
        "tb run {} --oracle --engine {}",
        shell(&format!("@{}", smoke_suite(s))),
        shell(&r.kind)
    );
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
    let mut hints: Vec<Hint> = vec![(&["o"], "options"), (&["Tab"], "controls & readings")];
    if !s.data.engines.rows.is_empty() {
        hints.push((&["↵"], "copy smoke test"));
    }
    hints
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_engine_modal_and_layer_row_matches_its_header() {
        for size in [crate::app::WINDOW, (960., 640.)] {
            let mut app = App::demo();
            crate::scene_engines(
                &mut app,
                include_str!("../../fixtures/engines-telemetry.json"),
            );
            let mut rt = rune::Runtime::new(app, crate::app::view, size, rune::Env::new(true, 1.));
            rt.frame(0.);
            rt.frame(0.1);
            let all = rt.elements();
            let children = |parent: &rune::ElementInfo| {
                all.iter()
                    .filter(|e| {
                        !e.exiting
                            && e.path
                                .rsplit_once('/')
                                .is_some_and(|(path, _)| path == parent.path)
                    })
                    .collect::<Vec<_>>()
            };
            let tracks = |parent: &rune::ElementInfo| {
                children(parent)
                    .into_iter()
                    .filter(|e| e.text.is_some())
                    .map(|e| (e.rect[0], e.rect[2]))
                    .collect::<Vec<_>>()
            };
            let mut tables = 0;
            for head in all
                .iter()
                .filter(|e| e.key.as_deref() == Some("head") && e.path.contains("/engines-grid/"))
            {
                let expected = tracks(head);
                let parent = all
                    .iter()
                    .find(|e| e.path == head.path.rsplit_once('/').unwrap().0)
                    .unwrap();
                let rows = children(parent);
                assert!(rows.len() > 1 && expected.len() >= 4);
                for row in rows {
                    assert_eq!(tracks(row), expected, "{size:?} {}", row.path);
                }
                tables += 1;
            }
            assert_eq!(tables, 3);
        }
    }

    #[test]
    fn keyboard_switches_layout_and_chooses_a_smoke_suite() {
        use rune::{Env, Key, KeyEvent, Runtime};
        let mut app = App::demo();
        app.view = crate::app::View::Engines;
        let mut rt = Runtime::new(
            app,
            crate::app::view,
            crate::app::WINDOW,
            Env::new(true, 2.),
        );
        rt.frame(0.);
        rt.update(|s, tx| assert!(on_key(s, Press::Char('o'), tx)));
        rt.frame(0.1);
        for key in [
            Key::Enter,
            Key::Tab,
            Key::Enter,
            Key::Text("j".into()),
            Key::Enter,
            Key::Escape,
        ] {
            rt.key(KeyEvent {
                key,
                mods: Default::default(),
            });
            rt.frame(0.1);
            rt.frame(0.1);
        }
        assert!(rt.state.engines.compact);
        assert!(rt.state.engines.suite.is_some());
        assert!(!rt.state.engines.options);
    }

    #[test]
    fn cold_pool_leaves_the_last_harness_clear_of_the_footer() {
        use crate::app::{self, WINDOW};
        use rune::{Env, Runtime};

        for size in [WINDOW, (960., 640.)] {
            let mut app = App::demo();
            crate::scene_engines(
                &mut app,
                include_str!("../../fixtures/engines-telemetry.json"),
            );
            app.data.runs.retain(|r| !r.live());
            let e = &mut app.data.engines;
            e.active_runs = 0;
            for r in &mut e.rows {
                r.active = 0;
                if matches!(r.kind.as_str(), "local-ns" | "docker") {
                    r.p99_ms = 1300.0.into();
                }
            }
            e.pool = vec![Slot::Empty; 16];
            e.pool_checkouts = (0, 0).into();
            e.pool_hit_rate = Reading::Pending;
            e.oracle_p50_ms = Reading::Pending;
            e.sandboxes = Some(vec![]);
            let mut rt = Runtime::new(app, app::view, size, Env::new(true, 2.));
            rt.frame(0.);
            for label in ["launcher only", "not set", "2 not configured"] {
                let cell = rt
                    .elements()
                    .into_iter()
                    .find(|el| el.text.as_deref() == Some(label))
                    .expect(label);
                assert!(
                    !cell.text_cut && cell.visible[2] >= cell.rect[2] - 0.5,
                    "{size:?}: {cell:?}"
                );
            }
            // The narrow window stacks sections. The desktop should need no scrolling.
            if size != WINDOW {
                rt.wheel(500., 430., -3000.);
                rt.frame(1. / 60.);
                rt.settle_all();
            }
            let last = rt
                .elements()
                .into_iter()
                .find(|el| el.text.as_deref() == Some("pi"))
                .expect("last harness");
            assert!(last.visible[3] >= last.rect[3] - 0.5, "{size:?}: {last:?}");
            assert!(
                last.rect[1] + last.rect[3] < size.1 - 54.,
                "{size:?}: {last:?}"
            );
        }
    }

    #[test]
    fn missing_defaults_are_distinct_from_broken_configuration() {
        let mut row = EngineRow {
            kind: "ssh".into(),
            note: "invalid SSH host \"\"".into(),
            ..Default::default()
        };
        assert_eq!(readiness(&row), "not set");
        row.note = "exe.dev: no route to host".into();
        assert_eq!(readiness(&row), "down");
        row.kind = "plugin".into();
        row.note =
            "could not start plugin tb-engine-plugin: No such file or directory (os error 2)"
                .into();
        assert_eq!(readiness(&row), "not set");
        row.note =
            "could not start plugin /opt/example: No such file or directory (os error 2)".into();
        assert_eq!(readiness(&row), "down");
    }

    #[test]
    fn pending_modal_imports_are_not_busy_workers() {
        let mut e = Engines::default();
        for (kind, active) in [("modal", 2), ("docker", 5), ("local-ns", 1)] {
            e.rows.push(EngineRow {
                kind: kind.into(),
                active,
                ..Default::default()
            });
        }
        assert_eq!(worker_counts(&e), (6, 2));
    }

    #[test]
    fn readiness_distinguishes_local_checks_from_remote_access() {
        let mut row = EngineRow {
            kind: "modal".into(),
            available: true,
            ..Default::default()
        };
        assert!(guidance(&row).contains("Cloud access unchecked"));
        assert_eq!(readiness(&row), "launcher only");
        row.kind = "local-ns".into();
        assert_eq!(readiness(&row), "ready");
        row.note = "running without isolation: unshare: Operation not permitted".into();
        assert!(guidance(&row).contains("No isolation"));
        row.available = false;
        row.kind = "docker".into();
        row.note = "connect /var/run/docker.sock: Permission denied (os error 13)".into();
        assert!(guidance(&row).contains("Docker socket"));
        row.note = "unrecognized failure".into();
        assert_eq!(guidance(&row), row.note);
    }

    #[test]
    fn changing_or_pausing_the_interval_keeps_the_last_answer_as_origin() {
        let mut s = State::default();
        s.answered(50.);
        s.set_interval(std::time::Duration::from_secs(3));
        assert_eq!(s.due(), 53.);
        s.paused = true;
        assert!(!s.ask(100.));
        assert!(s.due().is_infinite());
        s.paused = false;
        assert!(s.ask(100.));
        s.set_interval(std::time::Duration::from_secs(20));
        assert!(!s.ask(150.));
        s.answered(151.);
        assert_eq!(s.due(), 171.);
    }

    #[test]
    fn polls_wait_for_their_answer_then_rest() {
        let mut s = State::default();
        assert!(s.ask(0.0));
        assert!(!s.ask(100.0), "one poll at a time");
        assert_eq!(s.due(), f64::INFINITY);
        s.answered(100.0);
        assert!(!s.ask(100.0 + POLL_SECS - 0.1));
        assert_eq!(s.due(), 100.0 + POLL_SECS);
        assert!(s.ask(100.0 + POLL_SECS));
    }

    #[test]
    fn gaps_split_a_trend_without_moving_it() {
        let n = f32::NAN;
        let samples = [n, 1.0, 2.0, n, n, 3.0];
        let runs: Vec<_> = stretches(&samples).collect();
        assert_eq!(runs, [(1, &[1.0, 2.0][..]), (5, &[3.0][..])]);
        assert_eq!(stretches(&[n, n]).count(), 0);
    }

    #[test]
    fn warm_slots_fill_their_rows() {
        for (n, cols) in [
            (1, 1),
            (8, 8),
            (9, 9),
            (16, 8),
            (20, 10),
            (24, 8),
            (32, 8),
            (96, 8),
        ] {
            assert_eq!(columns_for(n), cols, "{n}");
            assert_eq!(n % cols, 0, "{n}");
        }
        // No width divides a prime: one cell short at most is the best there is.
        assert_eq!(columns_for(17), 9);
    }

    #[test]
    fn a_cut_saves_at_least_three_characters() {
        let path = "~/.cache/tetrabench/local-ns";
        assert_eq!(elide(path, 28), path);
        for room in 0..28 {
            let cut = elide(path, room);
            let kept = cut.chars().count() - 1;
            assert!(28 - kept >= 3 && kept <= room, "{room}: {cut}");
        }
        assert_eq!(elide("abcdefghij", 7), "abc\u{2026}hij");
    }

    #[test]
    fn causes_drop_the_errno() {
        assert_eq!(cause("no uv: not found (os error 2)"), "no uv: not found");
        assert_eq!(cause("  "), "no cause given");
        assert_eq!(
            cause("exe.dev: no route to host"),
            "exe.dev: no route to host"
        );
    }
}
