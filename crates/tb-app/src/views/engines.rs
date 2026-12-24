//! Engines & Workers: the daemon, its sandboxes, its caches and its uploads as one ruled panel
//! of readings. A healthy system is quiet: teal is work in flight, amber a missed target, red a
//! fault. A reading nobody has taken is a dash, never a zero.

use rune::{Align, Color, El, LoopSpec, ScrollSpec, Shape, Tx, canvas_with, col, el, row, text};
use rune_ui::{Paint, Toast, interact, ornament};

use super::Hint;
use crate::app::{App, Conn, Press};
use crate::data::{EngineRow, Engines, Layer, Sandbox, Slot};
use crate::theme::verdict;
use crate::ui;

/// The narrowest a grid cell gets: a pane with no room for two stacks them.
const CELL_MIN: f32 = 530.0;
/// The ledger column every instrument shares, so its figures end on one rail.
const LEDGER_W: f32 = 252.0;
const LEDGER_H: f32 = 24.0;
/// Sets a ledger's first line level with the engraved label beside it.
const LEDGER_LIFT: f32 = -5.0;
const TREND_H: f32 = 64.0;
/// Rows reach this far past the cell's text, so the selection bar clears it.
const BLEED: f32 = 10.0;
/// Slots drawn before the rest are only counted.
const SLOTS_DRAWN: usize = 96;
const DASH: &str = "\u{2013}";

const SEARCH_TARGET_MS: f32 = 5.0;
const HIT_TARGET: f32 = 0.95;
const WARM_TARGET_MS: f32 = 250.0;
const SPAWN_TARGET_MS: f32 = 35.0;

const BOOTING: LoopSpec = LoopSpec::opacity(1.6, 0.0, 1.0, 0.35);

#[derive(Default)]
pub struct State {
    /// The engine row the cursor is on.
    row: usize,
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
            verdict(self.p).live
        } else {
            self.p.muted()
        }
    }

    fn count(&self, n: u64) -> String {
        if self.seen {
            ui::thousands(n)
        } else {
            DASH.to_owned()
        }
    }

    /// Text ink for a reading that met its target, amber for one that did not.
    fn judged(&self, met: bool) -> Color {
        if !self.seen {
            self.p.faint()
        } else if met {
            self.p.text()
        } else {
            verdict(self.p).warn
        }
    }

    fn pulse(&self, el: El) -> El {
        if !self.p.reduced_motion {
            el.looping(BOOTING)
        } else {
            el
        }
    }
}

/// A measured quantity, or `None` when it was never taken.
fn taken(v: f32) -> Option<f32> {
    (v.is_finite() && v > 0.0).then_some(v)
}

fn ms(v: f32) -> String {
    taken(v).map_or_else(|| DASH.to_owned(), |v| ui::dur(v.round() as u64))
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

pub fn view(s: &App, p: Paint) -> El {
    let e = &s.data.engines;
    let k = Panel {
        p,
        e,
        now_unix: s.data.now_unix,
        seen: !e.version.is_empty(),
        current: matches!(s.conn, Conn::Demo | Conn::Online { .. }),
    };
    let faults = e.rows.iter().filter(|r| !r.available).count();
    let context = match (k.seen, faults) {
        (false, _) => "no readings yet".to_owned(),
        (true, 0) => "all engines ready".to_owned(),
        (true, 1) => "1 engine down".to_owned(),
        (true, n) => format!("{n} engines down"),
    };
    let paired = s.pane_w() >= 2.0 * CELL_MIN;
    let grid = col()
        .key("engines-grid")
        .w_full()
        .min_h_frac(1.0)
        // The header's rule stands in for the first band's.
        .mt(-p.hair.max(0.5))
        .child(band("band-daemon", 0.0, paired, daemon(s, k), store(k), p))
        .child(band(
            "band-pool",
            1.0,
            paired,
            pool(k),
            engine_table(s, k),
            p,
        ))
        .child(band("band-ns", 1.0, paired, local_ns(k), sandboxes(k), p))
        .child(band("band-sync", 1.0, paired, tigris(k), layers(k), p));
    col()
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(ui::header(
            p,
            "engines-head",
            "Engines & Workers",
            &context,
            vec![],
        ))
        .child(ui::hrule(p))
        .child(
            col()
                .key("engines-scroll")
                .scroll(ScrollSpec::default())
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(grid),
        )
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
            .pt(10.0)
            .pb(14.0)
            .border_sides([hair, 0.0, 0.0, divide], p.spec.border)
            .child(body);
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

fn note(p: Paint, copy: impl Into<String>) -> El {
    text(copy.into())
        .font(ui::fig(p, 11.0))
        .color(p.faint())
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

/// The ink for a reading: a dash is always faint, whatever the figure would have been.
fn ink_for(p: Paint, value: &str, ink: Color) -> Color {
    if value == DASH { p.faint() } else { ink }
}

fn figure(p: Paint, value: impl Into<String>, ink: Color) -> El {
    let value = value.into();
    let ink = ink_for(p, &value, ink);
    text(value)
        .font(ui::fig_strong(p, 14.0))
        .color(ink)
        .nowrap()
}

fn strip(cells: Vec<El>) -> El {
    row().w_full().gap(10.0).items_start().children(cells)
}

fn daemon(s: &App, k: Panel) -> El {
    let (p, e) = (k.p, k.e);
    let v = verdict(p);
    let (mark, word, ink) = match &s.conn {
        Conn::Demo => (ui::dot(p.muted(), 6.0), "demo fixture", p.text()),
        Conn::Connecting { .. } => (ui::live_dot(p.faint(), 6.0), "connecting", p.muted()),
        Conn::Online { .. } => (ui::dot(v.pass, 6.0), "online", p.text()),
        Conn::Offline { .. } => (ui::dot(v.warn, 6.0), "offline", v.warn),
    };
    let version = match &s.conn {
        Conn::Online { version } if !k.seen => version.as_str(),
        _ if k.seen => e.version.as_str(),
        _ => DASH,
    };
    let up = if k.seen {
        uptime(e.uptime_secs)
    } else {
        DASH.to_owned()
    };
    let rate = if k.seen {
        format!("{:.1}", e.events_per_sec)
    } else {
        DASH.to_owned()
    };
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
    body = body.child(strip(vec![
        gauge(p, "health", health, None),
        gauge(p, "version", figure(p, version, p.text()), None),
        gauge(p, "uptime", figure(p, up, p.text()), None),
        gauge(
            p,
            "active runs",
            figure(p, k.count(e.active_runs), runs_ink),
            None,
        ),
        gauge(p, "events/s", figure(p, rate, p.text()), None),
    ]));
    let address = s
        .daemon
        .trim_start_matches("http://")
        .trim_start_matches("https://");
    ui::section(p, "tbd", "tbd", Some(note(p, address)), body)
}

fn store(k: Panel) -> El {
    let (p, e) = (k.p, k.e);
    let search = taken(e.search_p99_ms);
    let value = search.map_or_else(|| DASH.to_owned(), |v| format!("{v:.1} ms"));
    let ink = k.judged(search.is_none_or(|v| v < SEARCH_TARGET_MS));
    let target = row()
        .gap(6.0)
        .center_y()
        .children(search.map(|v| against(p, v, SEARCH_TARGET_MS, 32.0)))
        .child(note(p, "< 5 ms"));
    let size = if k.seen {
        ui::bytes(e.db.bytes)
    } else {
        DASH.to_owned()
    };
    let plain = |label: &str, v: String| gauge(p, label, figure(p, v, p.text()), None);
    let body = strip(vec![
        gauge(p, "search p99", figure(p, value, ink), Some(target)),
        plain("runs", k.count(e.db.runs)),
        plain("trials", k.count(e.db.trials)),
        plain("steps", k.count(e.db.steps)),
        plain("size", size),
    ]);
    ui::section(
        p,
        "store",
        "Run store",
        Some(note(p, "sqlite + fts5")),
        body,
    )
}

/// How much of its budget a latency has used.
fn against(p: Paint, value: f32, target: f32, width: f32) -> El {
    let frac = f64::from(value / target);
    let ink = if frac > 1.0 {
        verdict(p).warn
    } else {
        p.muted()
    };
    ui::meter(p, frac, width, 3.0, ink)
}

/// A labelled fact on the shared ledger rail.
fn fact(p: Paint, label: &str, value: impl Into<String>, ink: Color) -> El {
    let value = value.into();
    let ink = ink_for(p, &value, ink);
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

/// The figure an instrument is about, over its recent history.
struct Readout<'a> {
    label: &'a str,
    value: String,
    unit: &'a str,
    ink: Color,
    target: &'a str,
    values: &'a [f32],
    datum: Option<f32>,
    span: &'a str,
    show: fn(f32) -> String,
}

fn readout(p: Paint, r: Readout) -> El {
    let mut value = row().grow(1.0).gap(5.0).items_baseline().child(
        text(r.value)
            .font(ui::fig_strong(p, 24.0))
            .color(r.ink)
            .nowrap(),
    );
    if !r.unit.is_empty() {
        value = value.child(
            text(r.unit.to_owned())
                .font(ui::fig(p, 12.0))
                .color(p.muted())
                .nowrap(),
        );
    }
    let mut c = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(2.0)
        .child(ui::eyebrow(p, r.label))
        .child(
            row()
                .w_full()
                .items_baseline()
                .child(value)
                .child(note(p, r.target)),
        );
    if r.values.len() > 1 {
        let (lo, hi) = extent(r.values);
        c = c.child(trend(p, r.values, r.datum)).child(
            row()
                .w_full()
                .child(note(p, r.span))
                .child(el().grow(1.0))
                .child(note(p, format!("{} to {}", (r.show)(lo), (r.show)(hi)))),
        );
    }
    c
}

fn extent(values: &[f32]) -> (f32, f32) {
    values
        .iter()
        .filter(|v| v.is_finite())
        .fold((f32::MAX, f32::MIN), |(lo, hi), &v| (lo.min(v), hi.max(v)))
}

/// A sparkline as wide as its cell, with a rule at `datum` and a point on the latest reading.
fn trend(p: Paint, values: &[f32], datum: Option<f32>) -> El {
    let values: Vec<f32> = values.iter().copied().filter(|v| v.is_finite()).collect();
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
        let points: Vec<[f32; 2]> = values
            .iter()
            .enumerate()
            .map(|(i, &v)| [i as f32 * step, y(v)])
            .collect();
        let mut shape = Shape::new();
        if let Some(d) = datum {
            shape = shape.rect([0.0, y(d).round(), w, hair], rule);
        }
        let last = points.last().copied();
        if points.len() > 1 {
            shape = shape.stroke(points, 1.25, line);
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
    let of = |slot: Slot| e.pool.iter().filter(|s| **s == slot).count();
    let (busy, idle, booting) = (e.busy(), of(Slot::Idle), of(Slot::Booting));
    let counts = (!e.pool.is_empty()).then(|| {
        let busy_ink = if busy > 0 { k.live() } else { p.faint() };
        row()
            .child(ui::word(p, &format!("{busy} busy"), busy_ink))
            .child(ui::word(
                p,
                &format!(
                    " · {idle} idle · {booting} booting · {} slots",
                    e.pool.len()
                ),
                p.muted(),
            ))
    });
    let warm = taken(e.warm_trial_p50_ms);
    let mut ledger = col().gap(8.0);
    ledger = if e.pool.is_empty() {
        ledger.child(note(p, if k.seen { "no warm containers" } else { DASH }))
    } else {
        ledger.child(slots(k))
    };
    ledger = ledger.child(
        col()
            .child(fact(
                p,
                "warm oracle trial p50",
                ms(e.warm_trial_p50_ms),
                k.judged(warm.is_none_or(|v| v < WARM_TARGET_MS)),
            ))
            .child(
                row()
                    .w(LEDGER_W)
                    .gap(8.0)
                    .center_y()
                    .children(warm.map(|v| against(p, v, WARM_TARGET_MS, 180.0)))
                    .child(el().grow(1.0))
                    .child(note(p, "< 250 ms")),
            ),
    );
    let rate = (!e.pool.is_empty() || e.pool_hit_rate > 0.0).then_some(e.pool_hit_rate);
    let hit = Readout {
        label: "hit rate",
        value: rate.map_or_else(|| DASH.to_owned(), |r| format!("{:.1}", r * 100.0)),
        unit: if rate.is_some() { "%" } else { "" },
        ink: k.judged(rate.is_none_or(|r| r >= HIT_TARGET)),
        target: "target 95%",
        values: &e.pool_hits,
        datum: Some(HIT_TARGET),
        span: "last hour",
        show: |v| format!("{:.1}%", v * 100.0),
    };
    ui::section(
        p,
        "pool",
        "Docker warm pool",
        counts,
        instrument(ledger, readout(p, hit)),
    )
}

/// One square per container: filled is busy, hollow is idle, amber and breathing is booting.
fn slots(k: Panel) -> El {
    let (p, e) = (k.p, k.e);
    let (per_row, size) = if e.pool.len() > 32 {
        (16, 12.0)
    } else {
        (8, 28.0)
    };
    let hair = p.hair.max(0.5);
    let shown = e.pool.len().min(SLOTS_DRAWN);
    let mut grid = col().key("slots").gap(4.0).role("img").label(format!(
        "{} of {} containers busy",
        e.busy(),
        e.pool.len()
    ));
    for (r, chunk) in e
        .pool
        .iter()
        .take(shown)
        .collect::<Vec<_>>()
        .chunks(per_row)
        .enumerate()
    {
        let mut line = row().key(format!("r{r}")).gap(4.0);
        for (i, slot) in chunk.iter().enumerate() {
            let cell = p.corner(el().key(format!("c{i}")).size(size, size), p.m.radii.sm);
            line = line.child(match slot {
                Slot::Busy => cell.fill(k.live()),
                Slot::Idle => cell
                    .fill(p.spec.bg_card)
                    .border(hair.max(1.0), p.spec.border_strong),
                Slot::Booting if k.current => k.pulse(cell.border(1.5, verdict(p).warn)),
                Slot::Booting => cell.border(1.5, p.muted()),
            });
        }
        grid = grid.child(line);
    }
    if shown < e.pool.len() {
        grid = grid.child(note(p, format!("{} more not drawn", e.pool.len() - shown)));
    }
    grid
}

fn local_ns(k: Panel) -> El {
    let (p, e) = (k.p, k.e);
    let v = verdict(p);
    let dash = || DASH.to_owned();
    let active = e.rows.iter().any(|r| r.kind == "local-ns" && r.active > 0);
    let leaked = k.seen && e.ns_snapshots > 0 && !active;
    let (fs, fs_ink) = match (k.seen, e.btrfs) {
        (false, _) => (DASH, p.faint()),
        (true, true) => ("btrfs CoW", p.text()),
        (true, false) => ("overlayfs fallback", v.warn),
    };
    let path = if e.ns_subvolume.is_empty() {
        dash()
    } else {
        e.ns_subvolume.clone()
    };
    let snapshots = if leaked {
        format!("{} leaked", ui::thousands(e.ns_snapshots))
    } else {
        k.count(e.ns_snapshots)
    };
    let free = taken(e.ns_free_gib).map_or_else(dash, |g| format!("{g:.1} GiB"));
    let ledger = col()
        .mt(LEDGER_LIFT)
        .child(fact(p, "filesystem", fs, fs_ink))
        .child(fact(p, "subvolume", path, p.text()))
        .child(fact(
            p,
            "live snapshots",
            snapshots,
            if leaked { v.warn } else { p.text() },
        ))
        .child(fact(p, "free space", free, p.text()));
    let p50 = taken(e.ns_spawn_p50_ms);
    let spawn = Readout {
        label: "spawn + exec + teardown p50",
        value: p50.map_or_else(dash, |v| format!("{v:.0}")),
        unit: if p50.is_some() { "ms" } else { "" },
        ink: k.judged(p50.is_none_or(|v| v < SPAWN_TARGET_MS)),
        target: "target 35 ms",
        values: &e.ns_spawns,
        datum: Some(SPAWN_TARGET_MS),
        span: "recent spawns",
        show: |v| format!("{v:.0} ms"),
    };
    ui::section(
        p,
        "local-ns",
        "local-ns",
        None,
        instrument(ledger, readout(p, spawn)),
    )
}

fn tigris(k: Panel) -> El {
    let (p, e) = (k.p, k.e);
    let (health, ink) = match e.tigris_healthy {
        Some(true) => ("ok", p.text()),
        Some(false) => ("unreachable", verdict(p).fail),
        None if k.seen => ("not configured", p.muted()),
        None => (DASH, p.faint()),
    };
    let bucket = if e.tigris_bucket.is_empty() {
        DASH
    } else {
        &e.tigris_bucket
    };
    let synced = if k.seen {
        ui::bytes((f64::from(e.synced_mib.max(0.0)) * 1_048_576.0) as u64)
    } else {
        DASH.to_owned()
    };
    let ledger = col()
        .mt(LEDGER_LIFT)
        .child(fact(p, "health", health, ink))
        .child(fact(p, "bucket", bucket, p.text()))
        .child(fact(p, "synced", synced, p.text()));
    let queue = Readout {
        label: "pending uploads",
        value: k.count(e.pending_uploads),
        unit: "",
        ink: if k.seen { p.text() } else { p.faint() },
        target: "",
        values: &e.queue,
        datum: None,
        span: "queue depth",
        show: |v| format!("{v:.0}"),
    };
    ui::section(
        p,
        "tigris",
        "Tigris sync",
        None,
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
        Track::Left(w) => row().w(w).center_y().child(cell),
        Track::Right(w) => row().w(w).center_y().justify_end().child(cell),
        Track::Flex => row().grow(1.0).min_w(0.0).center_y().child(cell),
    }
}

fn line(r: El, tracks: &[Track], cells: Vec<El>) -> El {
    let mut r = r.gap(12.0).center_y();
    for (cell, &track) in cells.into_iter().zip(tracks) {
        r = r.child(place(cell, track));
    }
    r
}

fn head(p: Paint, tracks: &[Track], labels: &[&str]) -> El {
    let labels = labels.iter().map(|l| ui::eyebrow(p, l)).collect();
    line(row().key("head").w_full().h(14.0).mb(6.0), tracks, labels)
}

fn mono(p: Paint, copy: impl Into<String>, ink: Color) -> El {
    let copy = copy.into();
    let ink = ink_for(p, &copy, ink);
    text(copy)
        .font(ui::fig(p, 12.0))
        .color(ink)
        .truncate()
        .min_w(0.0)
}

const ENGINE_TRACKS: [Track; 5] = [
    Track::Left(72.0),
    Track::Left(48.0),
    Track::Flex,
    Track::Right(52.0),
    Track::Right(76.0),
];

fn engine_table(s: &App, k: Panel) -> El {
    let (p, e) = (k.p, k.e);
    let ready = e.rows.iter().filter(|r| r.available).count();
    let trailing = (!e.rows.is_empty()).then(|| note(p, format!("{ready}/{} ready", e.rows.len())));
    let mut table = col().key("engine-rows").w_full().instant_changes();
    if e.rows.is_empty() {
        table = table.child(nothing(
            p,
            if k.seen {
                "no engines registered"
            } else {
                DASH
            },
        ));
    } else {
        table = table.child(head(
            p,
            &ENGINE_TRACKS,
            &["engine", "state", "note", "active", "setup p50"],
        ));
    }
    let at = s.engines.row.min(e.rows.len().saturating_sub(1));
    for (i, r) in e.rows.iter().enumerate() {
        table = table.child(engine_row(k, r, i == at));
    }
    ui::section(p, "engines", "Engines", trailing, table)
}

fn engine_row(k: Panel, r: &EngineRow, selected: bool) -> El {
    let p = k.p;
    let kind = r.kind.clone();
    let base = row()
        .key(format!("engine-{}", r.kind))
        .role("button")
        .label(format!(
            "{}, {}",
            r.kind,
            if r.available { "ready" } else { "down" }
        ))
        .h(ui::ROW_H)
        .mx(-BLEED)
        .px(BLEED)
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
    let (state, state_ink, note_ink) = if r.available {
        ("ready", quiet, quiet)
    } else {
        ("down", verdict(p).fail, verdict(p).fail)
    };
    let active_ink = if r.active > 0 { k.live() } else { quiet };
    let strong = if selected {
        ornament::selected_inks(p).0
    } else {
        p.text()
    };
    line(
        base,
        &ENGINE_TRACKS,
        vec![
            mono(p, r.kind.clone(), strong),
            mono(p, state, state_ink),
            mono(p, r.note.clone(), note_ink),
            mono(p, ui::thousands(r.active), active_ink),
            mono(p, ms(r.p50_ms), strong),
        ],
    )
}

fn nothing(p: Paint, copy: &str) -> El {
    row()
        .h(ui::ROW_H)
        .center_y()
        .child(mono(p, copy, p.faint()))
}

const SANDBOX_TRACKS: [Track; 6] = [
    Track::Left(82.0),
    Track::Flex,
    Track::Left(72.0),
    Track::Right(54.0),
    Track::Right(72.0),
    Track::Right(58.0),
];

fn sandboxes(k: Panel) -> El {
    let (p, e) = (k.p, k.e);
    let mut table = col().w_full();
    if e.sandboxes.is_empty() {
        table = table.child(nothing(
            p,
            if k.seen {
                "no detached sandboxes"
            } else {
                DASH
            },
        ));
    } else {
        table = table.child(head(
            p,
            &SANDBOX_TRACKS,
            &["sandbox", "task", "state", "age", "cpu", "region"],
        ));
    }
    for b in &e.sandboxes {
        table = table.child(sandbox_row(k, b));
    }
    let running = e.sandboxes.iter().filter(|b| b.state == "running").count();
    let trailing = (!e.sandboxes.is_empty())
        .then(|| note(p, format!("{running}/{} running", e.sandboxes.len())));
    ui::section(p, "modal", "Modal sandboxes", trailing, table)
}

fn sandbox_row(k: Panel, b: &Sandbox) -> El {
    let p = k.p;
    let v = verdict(p);
    let (mark, ink) = match b.state.as_str() {
        "running" if k.current => (ui::live_dot(v.live, 6.0), p.text()),
        "failed" | "error" | "errored" => (ui::dot(v.fail, 6.0), v.fail),
        _ => (ui::dot(p.faint(), 6.0), p.muted()),
    };
    let state = row()
        .gap(6.0)
        .center_y()
        .child(mark)
        .child(mono(p, b.state.clone(), ink));
    let cpu = row()
        .gap(6.0)
        .center_y()
        .child(ui::meter(p, f64::from(b.cpu), 34.0, 3.0, p.muted()))
        .child(
            mono(p, ui::pct(f64::from(b.cpu)), p.text())
                .w(30.0)
                .align(Align::End),
        );
    line(
        row().key(b.id.clone()).w_full().h(ui::ROW_H),
        &SANDBOX_TRACKS,
        vec![
            mono(p, b.id.clone(), p.muted()),
            mono(p, b.task.clone(), p.text()),
            state,
            mono(p, ui::dur(b.age_secs * 1000), p.text()),
            cpu,
            mono(p, b.region.clone(), p.muted()),
        ],
    )
}

const LAYER_TRACKS: [Track; 6] = [
    Track::Left(72.0),
    Track::Left(64.0),
    Track::Flex,
    Track::Right(76.0),
    Track::Right(52.0),
    Track::Right(52.0),
];

fn layers(k: Panel) -> El {
    let (p, e) = (k.p, k.e);
    let mut table = col().w_full();
    if e.layers.is_empty() {
        table = table.child(nothing(p, if k.seen { "no layers built" } else { DASH }));
    } else {
        table = table.child(head(
            p,
            &LAYER_TRACKS,
            &["harness", "version", "digest", "size", "hits", "built"],
        ));
    }
    for l in &e.layers {
        table = table.child(layer_row(k, l));
    }
    let caption = note(p, "content-addressed, mounted read-only, 0 ms install");
    ui::section(p, "layers", "Harness layers", Some(caption), table)
}

fn layer_row(k: Panel, l: &Layer) -> El {
    let p = k.p;
    line(
        row()
            .key(format!("{}-{}", l.harness, l.version))
            .w_full()
            .h(ui::ROW_H),
        &LAYER_TRACKS,
        vec![
            mono(p, l.harness.clone(), p.text()),
            mono(p, l.version.clone(), p.text()),
            mono(p, short_digest(&l.digest), p.muted()),
            mono(p, format!("{:.1} MiB", l.size_mib), p.text()),
            mono(p, ui::thousands(l.hits), p.text()),
            mono(p, ui::age(k.now_unix, l.built_unix), p.muted()),
        ],
    )
}

pub fn on_key(s: &mut App, press: Press, tx: &mut Tx) -> bool {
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
            let Some(r) = rows.get(at) else {
                return false;
            };
            // The oracle over one suite is the cheapest end-to-end proof that an engine works.
            let cmd = format!("tb run @systems-hard --oracle --engine {}", r.kind);
            tx.copy(cmd.clone());
            s.toast(Toast::new("Copied smoke-test command").description(cmd), tx);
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
    if s.data.engines.rows.is_empty() {
        return vec![];
    }
    vec![(&["J", "K"], "engine"), (&["\u{21b5}"], "copy smoke test")]
}
