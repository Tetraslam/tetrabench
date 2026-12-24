//! The instrument's small parts, shared by every workspace so they read as one machine:
//! engraved labels, tabular figures, hairline panels, code wells, diffs and unit formatting.

use rune::tok::TextStyle;
use rune::{Color, El, LoopSpec, Shape, Tx, canvas, col, el, row, text};
use rune_kit::{ScrollBar, ScrollBarStyle};
use rune_ui::color::mix_srgb;
use rune_ui::{Button, Paint, surface};
use tb_core::GateResult;

use crate::app::App;
use crate::theme::{Verdict, verdict};

/// Inset shared by every pane's content.
pub const PAD: f32 = 20.0;
/// Height of a pane's toolbar row.
pub const BAR_H: f32 = 44.0;
/// Height of a dense table row.
pub const ROW_H: f32 = 28.0;

const PULSE: LoopSpec = LoopSpec::opacity(1.6, 0.0, 1.0, 0.35);

/// Tabular mono figures at `size`: every digit one cell wide, so columns of numbers align.
pub fn fig(p: Paint, size: f32) -> TextStyle {
    let mut f = p.tabular(p.mono());
    f.line_height = (size * 1.45).round();
    f.size = size;
    f
}

/// `fig` at a heavier weight, for the figure a row is about.
pub fn fig_strong(p: Paint, size: f32) -> TextStyle {
    let mut f = fig(p, size);
    f.weight = 500.0;
    f
}

/// UI copy at an explicit size, in the body face.
pub fn sans(p: Paint, size: f32, weight: f32) -> TextStyle {
    let mut f = p.row_title();
    f.size = size;
    f.weight = weight;
    f.line_height = (size * 1.4).round();
    f
}

/// A page's title: Inter semi-bold, tracked tight.
pub fn title(p: Paint, size: f32) -> TextStyle {
    let mut f = p.title();
    f.size = size;
    f.weight = 600.0;
    f.tracking = -0.02 * size;
    f.line_height = (size * 1.25).round();
    f
}

/// An engraved label: small, upright, tracked capitals in the muted ink. It names the figure
/// under it, so it has to be readable.
pub fn eyebrow(p: Paint, copy: &str) -> El {
    let mut f = p.meta();
    f.size = 10.5;
    f.weight = 550.0;
    f.tracking = 0.7;
    f.line_height = 14.0;
    text(copy.to_uppercase()).font(f).color(p.muted()).nowrap()
}

pub fn hrule(p: Paint) -> El {
    el().w_full()
        .h(p.hair.max(0.5))
        .fill(p.spec.border)
        .a11y_hidden()
}

pub fn vrule(p: Paint) -> El {
    el().h_full()
        .w(p.hair.max(0.5))
        .fill(p.spec.border)
        .a11y_hidden()
}

pub fn dot(color: Color, size: f32) -> El {
    el().size(size, size)
        .radius(size / 2.0)
        .fill(color)
        .a11y_hidden()
}

/// A dot that breathes: something is running right now.
pub fn live_dot(color: Color, size: f32) -> El {
    dot(color, size).looping(PULSE)
}

/// A dot with nothing behind it any more: what was running when the daemon was last heard from.
pub fn stale_dot(p: Paint, size: f32) -> El {
    el().size(size, size)
        .radius(size / 2.0)
        .border(1.0, p.muted())
        .a11y_hidden()
}

/// The mark of something running, or of something that was when the daemon went away.
pub fn run_dot(p: Paint, stale: bool, size: f32) -> El {
    if stale {
        stale_dot(p, size)
    } else {
        live_dot(verdict(p).live, size)
    }
}

/// A scroll viewport with the instrument's thumb at its edge: a hairline that is there whenever
/// something is out of sight, and only then.
pub fn scroller(p: Paint, viewport: El) -> El {
    viewport.scroll_bar_styled(
        ScrollBarStyle::native(p.faint(), p.muted())
            .inside()
            .width(3.0)
            .hover_width(5.0)
            .always_visible(),
    )
}

/// Keeps `slot` at the height `block` is laid out at. A move without a resize, as in a scroll,
/// rebuilds nothing.
pub fn measured(block: El, slot: fn(&mut App) -> &mut f32) -> El {
    block.on_layout_tx(move |s: &mut App, [_, _, _, h]: [f32; 4], tx: &mut Tx| {
        let slot = slot(s);
        if (*slot - h).abs() < 0.5 {
            tx.live_only();
        } else {
            *slot = h;
        }
    })
}

/// How much of `room` a list should show so that it ends between two rows, given each row's
/// foot. Where `room` ends inside `flowing`, content with no rows to end between, all of it.
pub fn whole_rows(feet: &[f32], flowing: std::ops::Range<f32>, room: f32) -> f32 {
    match feet.last() {
        Some(&all) if all > room && !flowing.contains(&room) => feet
            .iter()
            .rev()
            .copied()
            .find(|f| *f <= room)
            .unwrap_or(room),
        _ => room,
    }
}

/// The primary action: the theme's teal wash and ink inside a teal hairline.
pub fn primary(p: Paint, button: Button) -> El {
    button
        .tone(rune_ui::ButtonTone::Primary)
        .build(p)
        .border(p.spec.border_width.max(1.0), p.accent().alpha(0.55))
}

/// Facts in order of worth, on one line. Those that do not fit are left off whole, last first;
/// none is cut short.
pub fn facts(p: Paint, facts: &[String]) -> El {
    let f = fig(p, 11.5);
    let mut line = row()
        .key("facts")
        .grow(1.0)
        .shrink()
        .flex_basis(0.0)
        .min_w(0.0)
        .h(f.line_height)
        .flex_wrap()
        .clip_soft(0.0);
    for (i, fact) in facts.iter().enumerate() {
        let copy = if i == 0 {
            fact.clone()
        } else {
            format!(" \u{b7} {fact}")
        };
        line = line.child(
            row()
                .h(f.line_height)
                .child(text(copy).font(f).color(p.muted()).nowrap()),
        );
    }
    line
}

/// A run id short enough to tell two runs apart in a row: `r-0418` as it is, and the random
/// tail of the daemon's `20261225-035612-ab12cd34`.
pub fn short_id(id: &str) -> &str {
    if id.len() <= 12 {
        return id;
    }
    id.rsplit('-').find(|s| !s.is_empty()).unwrap_or(id)
}

/// A hand-built control's hover and press, washed over whatever it is filled with.
pub fn tactile(control: El, p: Paint) -> El {
    control.hover(p.k.c.hover).press(p.k.c.pressed)
}

pub fn keys(p: Paint, key: &str, caps: &[&str]) -> El {
    surface::mini_caps(p, key, caps, 17.0)
}

/// A figure over its engraved label, with an optional unit and a quiet note beneath.
pub fn stat(p: Paint, key: &str, label: &str, value: &str, unit: &str, note: &str) -> El {
    stat_ink(p, key, label, value, unit, note, p.text())
}

pub fn stat_ink(
    p: Paint,
    key: &str,
    label: &str,
    value: &str,
    unit: &str,
    note: &str,
    ink: Color,
) -> El {
    let mut value_row = row().gap(5.0).items_baseline().child(
        text(value.to_owned())
            .font(fig_strong(p, 22.0))
            .color(ink)
            .nowrap(),
    );
    if !unit.is_empty() {
        value_row = value_row.child(
            text(unit.to_owned())
                .font(fig(p, 11.5))
                .color(p.muted())
                .nowrap(),
        );
    }
    let mut c = col()
        .key(key.to_owned())
        .grow(1.0)
        .min_w(0.0)
        .gap(3.0)
        .child(eyebrow(p, label))
        .child(value_row);
    if !note.is_empty() {
        c = c.child(
            text(note.to_owned())
                .font(fig(p, 11.0))
                .color(p.muted())
                .truncate(),
        );
    }
    c
}

/// Figures side by side in one ruled strip, a hairline between each.
pub fn stat_strip(p: Paint, key: &str, cells: Vec<El>) -> El {
    let mut strip = row().key(key.to_owned()).w_full().items_stretch();
    for (i, cell) in cells.into_iter().enumerate() {
        if i > 0 {
            strip = strip.child(row().px(18.0).child(vrule(p)));
        }
        strip = strip.child(cell);
    }
    strip
}

/// A hairline-ruled section: an engraved title, an optional trailing figure, then its content.
pub fn section(p: Paint, key: &str, title: &str, trailing: Option<El>, body: El) -> El {
    let mut head = row()
        .w_full()
        .h(26.0)
        .gap(10.0)
        .center_y()
        .child(eyebrow(p, title))
        .child(row().grow(1.0).min_w(0.0).child(hrule(p)));
    if let Some(t) = trailing {
        head = head.child(t);
    }
    col()
        .key(key.to_owned())
        .w_full()
        .gap(8.0)
        .child(head)
        .child(body)
}

/// A recessed well for code, logs and cells: the card surface inside a hairline.
pub fn well(p: Paint, content: El) -> El {
    p.corner(content, p.m.radii.md)
        .fill(p.spec.bg_card)
        .border(p.hair.max(0.5), p.spec.border)
}

/// `… 1 more line`, `… 12 more lines`.
pub fn more_lines(n: usize) -> String {
    format!("… {n} more line{}", if n == 1 { "" } else { "s" })
}

/// Monospace lines in a well, cut to `max_lines` with a count of what was left out.
pub fn code(p: Paint, key: &str, src: &str, max_lines: Option<usize>, ink: Color) -> El {
    let f = fig(p, 12.0);
    let total = src.lines().count();
    let shown = max_lines.map_or(total, |m| m.min(total));
    let mut block = col().key(key.to_owned()).w_full().px(12.0).py(9.0);
    for (i, line) in src.lines().take(shown).enumerate() {
        block = block.child(
            text(if line.is_empty() {
                " ".to_owned()
            } else {
                line.to_owned()
            })
            .key(format!("l{i}"))
            .font(f)
            .color(ink)
            .truncate()
            .selectable(true),
        );
    }
    if shown < total {
        block = block.child(
            text(more_lines(total - shown))
                .font(f)
                .color(p.muted())
                .nowrap(),
        );
    }
    well(p, block)
}

/// One command in a well, wrapped rather than cut: a command is only useful whole.
pub fn command(p: Paint, key: &str, cmd: &str) -> El {
    well(
        p,
        row().key(key.to_owned()).w_full().px(12.0).py(9.0).child(
            text(cmd.to_owned())
                .font(fig(p, 12.0))
                .color(p.text())
                .wrap()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .selectable(true),
        ),
    )
}

/// A unified diff: additions and removals in the verdict inks over a faint wash, hunk headers
/// in the accent, context quiet.
pub fn diff(p: Paint, key: &str, patch: &str, max_lines: Option<usize>) -> El {
    let v = verdict(p);
    let f = fig(p, 12.0);
    let total = patch.lines().count();
    let shown = max_lines.map_or(total, |m| m.min(total));
    let mut block = col().key(key.to_owned()).w_full().py(6.0);
    for (i, line) in patch.lines().take(shown).enumerate() {
        let (ink, wash) = match line.as_bytes().first() {
            Some(b'+') if !line.starts_with("+++") => (v.pass, Some(v.pass.alpha(0.09))),
            Some(b'-') if !line.starts_with("---") => (v.fail, Some(v.fail.alpha(0.09))),
            Some(b'@') => (v.live, None),
            Some(b'd' | b'+' | b'-' | b'i') => (p.faint(), None),
            _ => (p.muted(), None),
        };
        let mut r = row().key(format!("d{i}")).w_full().px(12.0).child(
            text(if line.is_empty() {
                " ".to_owned()
            } else {
                line.to_owned()
            })
            .font(f)
            .color(ink)
            .truncate()
            .selectable(true),
        );
        if let Some(w) = wash {
            r = r.fill(w);
        }
        block = block.child(r);
    }
    if shown < total {
        block = block.child(
            row().px(12.0).child(
                text(more_lines(total - shown))
                    .font(f)
                    .color(p.muted())
                    .nowrap(),
            ),
        );
    }
    well(p, block)
}

/// `(added, removed)` line counts of a unified diff.
pub fn diff_stat(patch: &str) -> (usize, usize) {
    patch.lines().fold((0, 0), |(a, r), l| {
        if l.starts_with('+') && !l.starts_with("+++") {
            (a + 1, r)
        } else if l.starts_with('-') && !l.starts_with("---") {
            (a, r + 1)
        } else {
            (a, r)
        }
    })
}

/// A plain word in a tone: the badge idiom of this instrument is ink, not a capsule.
pub fn word(p: Paint, copy: &str, ink: Color) -> El {
    text(copy.to_owned()).font(fig(p, 11.5)).color(ink).nowrap()
}

/// Tags as quiet mono words with a dot between each.
pub fn tags(p: Paint, tags: &[String]) -> El {
    dotted(p, tags, p.muted())
}

/// Short mono phrases set one after another, a dot between each, over as many lines as they
/// need. The dot stays with the phrase before it, so no line starts on one.
pub fn dotted(p: Paint, tags: &[String], ink: Color) -> El {
    let mut r = row().w_full().flex_wrap().min_w(0.0);
    for (i, t) in tags.iter().enumerate() {
        let mut tag = row().child(word(p, t, ink));
        if i + 1 < tags.len() {
            tag = tag.child(word(p, " \u{b7} ", p.faint()));
        }
        r = r.child(tag);
    }
    r
}

/// The ink and well a pass rate is drawn in. Failures carry the weight; a clean pass is quiet.
pub fn heat(p: Paint, rate: Option<f64>) -> (Color, Color) {
    let v = verdict(p);
    let ground = p.spec.bg_card;
    match rate {
        None => (p.faint(), ground),
        Some(r) if r >= 0.999 => (v.pass, mix_srgb(ground, v.pass, 0.07)),
        Some(r) if r <= 0.001 => (v.fail, mix_srgb(ground, v.fail, 0.24)),
        Some(r) if r >= 0.5 => (v.warn, mix_srgb(ground, v.warn, 0.11)),
        Some(_) => (v.warn, mix_srgb(ground, v.fail, 0.14)),
    }
}

/// The ink for a verdict word.
pub fn verdict_ink(p: Paint, v: Verdict, passed: Option<bool>) -> Color {
    match passed {
        Some(true) => v.pass,
        Some(false) => v.fail,
        None => p.faint(),
    }
}

/// A horizontal measure: `frac` of `width` filled in `ink` over a hairline track.
pub fn meter(p: Paint, frac: f64, width: f32, height: f32, ink: Color) -> El {
    let w = (frac.clamp(0.0, 1.0) as f32 * width).round();
    let shape = Shape::new()
        .rect([0.0, 0.0, width, height], p.spec.border)
        .rect([0.0, 0.0, w, height], ink);
    canvas(shape.view_box(width, height))
        .size(width, height)
        .a11y_hidden()
}

/// A Wilson interval on a 0..1 scale: a hairline for the range, a tick at the estimate.
pub fn interval(p: Paint, lo: f64, hi: f64, at: f64, width: f32, ink: Color) -> El {
    let h = 10.0;
    let x = |v: f64| (v.clamp(0.0, 1.0) as f32 * (width - 1.0)).round();
    let shape = Shape::new()
        .rect([0.0, h / 2.0 - 0.5, width, 1.0], p.spec.border)
        .rect(
            [x(lo), h / 2.0 - 1.0, (x(hi) - x(lo)).max(1.0), 2.0],
            ink.alpha(0.55),
        )
        .rect([x(at) - 1.0, 0.0, 2.0, h], ink);
    canvas(shape.view_box(width, h))
        .size(width, h)
        .a11y_hidden()
}

/// A pane's first row: its title, a line of context, and whatever acts on it.
pub fn header(p: Paint, key: &str, heading: &str, context: &str, trailing: Vec<El>) -> El {
    let context = text(context.to_owned())
        .font(fig(p, 11.5))
        .color(p.muted())
        .truncate()
        .grow(1.0)
        .shrink()
        .min_w(0.0);
    header_with(p, key, heading, context, trailing)
}

/// [`header`] with a context line of the caller's own, which takes the room left over.
pub fn header_with(p: Paint, key: &str, heading: &str, context: El, trailing: Vec<El>) -> El {
    let mut r = row()
        .key(key.to_owned())
        .w_full()
        .h(BAR_H)
        .px(PAD)
        .gap(12.0)
        .center_y()
        .child(
            text(heading.to_owned())
                .role("heading")
                .level(1)
                .font(title(p, 15.0))
                .color(p.text())
                .nowrap(),
        )
        .child(context);
    for t in trailing {
        r = r.child(t);
    }
    r
}

/// `$0.014`, `$0.21`, `$12.40`: three places under ten cents, two above and for nothing at all.
pub fn usd(v: f64) -> String {
    if v != 0.0 && v.abs() < 0.1 {
        format!("${v:.3}")
    } else {
        format!("${v:.2}")
    }
}

/// `412 ms`, `3.2 s`, `4m 12s`, `1h 07m`.
pub fn dur(ms: u64) -> String {
    match ms {
        0..=999 => format!("{ms} ms"),
        1000..=59_999 => format!("{:.1} s", ms as f64 / 1000.0),
        60_000..=3_599_999 => format!("{}m {:02}s", ms / 60_000, ms % 60_000 / 1000),
        _ => format!("{}h {:02}m", ms / 3_600_000, ms % 3_600_000 / 60_000),
    }
}

/// [`dur`] for a column of long ones, where seconds are noise: `53m`, `1h 54m`.
pub fn dur_coarse(ms: u64) -> String {
    match ms {
        60_000..=3_599_999 => format!("{}m", ms / 60_000),
        _ => dur(ms),
    }
}

/// How long ago, in one unit: `14m`, `3h`, `2d`.
pub fn age(now_unix: i64, then_unix: i64) -> String {
    let s = (now_unix - then_unix).max(0);
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        3600..=86_399 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86_400),
    }
}

pub fn pct(v: f64) -> String {
    format!("{:.0}%", v * 100.0)
}

/// A pass rate as the matrix prints it: `1.0`, `0.67`, `0.0`.
pub fn rate(v: f64) -> String {
    if v >= 0.999 {
        "1.0".to_owned()
    } else if v <= 0.001 {
        "0.0".to_owned()
    } else {
        format!("{v:.2}")
    }
}

/// A mean of rates, to the places a mean has: `1.00`, `0.67`.
pub fn mean_rate(v: f64) -> String {
    format!("{v:.2}")
}

pub fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `812 KiB`, `184.2 MiB`, `1.8 GiB`.
pub fn bytes(n: u64) -> String {
    const KIB: f64 = 1024.0;
    let v = n as f64;
    if v < KIB * KIB {
        format!("{:.0} KiB", v / KIB)
    } else if v < KIB * KIB * KIB {
        format!("{:.1} MiB", v / KIB / KIB)
    } else {
        format!("{:.1} GiB", v / KIB / KIB / KIB)
    }
}

/// `1,420`, `0.95`: at most three decimals, none of them idle. What three would round away to
/// nothing keeps its size: `1e-5`.
pub fn number(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        let digits = thousands(v.abs() as u64);
        return if v < 0.0 {
            format!("\u{2212}{digits}")
        } else {
            digits
        };
    }
    if v.abs() < 0.001 {
        return format!("{v:.1e}").replace(".0e", "e");
    }
    let s = format!("{v:.3}");
    s.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// What a gate read against its bar: `41 ms \u{2264} 250 ms`, `0.99 x \u{2265} 0.95 x`. The sign
/// is the gate's rule, not whether it held. The wire has no direction, but the verdict gives it
/// away unless the reading sits exactly on the bar: `200 of 200 / bar 200`.
pub fn gate_reading(g: &GateResult) -> String {
    let unit = g.unit.as_deref().unwrap_or_default();
    let figure = |v: f64| match unit {
        "" => number(v),
        u => format!("{} {u}", number(v)),
    };
    // "163 of 200" already names its whole.
    let bar = |t: f64| match unit.starts_with("of ") {
        true => number(t),
        false => figure(t),
    };
    match (g.value, g.threshold) {
        (Some(v), Some(t)) if v == t => format!("{} / bar {}", figure(v), bar(t)),
        (Some(v), Some(t)) => {
            let sign = if (v < t) == g.passed {
                '\u{2264}'
            } else {
                '\u{2265}'
            };
            format!("{} {sign} {}", figure(v), bar(t))
        }
        (Some(v), None) => figure(v),
        (None, Some(t)) => format!("bar {}", bar(t)),
        (None, None) => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gate_reads_against_its_bar() {
        let g = |passed, value, threshold, unit: &str| {
            gate_reading(&GateResult {
                passed,
                value,
                threshold,
                unit: Some(unit.into()),
                message: None,
            })
        };
        assert_eq!(
            g(true, Some(41.0), Some(250.0), "ms"),
            "41 ms \u{2264} 250 ms"
        );
        assert_eq!(
            g(false, Some(300.0), Some(250.0), "ms"),
            "300 ms \u{2264} 250 ms"
        );
        assert_eq!(
            g(true, Some(0.99), Some(0.95), "x"),
            "0.99 x \u{2265} 0.95 x"
        );
        assert_eq!(
            g(false, Some(163.0), Some(200.0), "of 200"),
            "163 of 200 \u{2265} 200"
        );
        assert_eq!(
            g(true, Some(200.0), Some(200.0), "of 200"),
            "200 of 200 / bar 200"
        );
        assert_eq!(g(true, Some(1420.0), None, ""), "1,420");
        assert_eq!(g(true, None, Some(5.0), "s"), "bar 5 s");
        assert_eq!(g(true, None, None, "s"), "");
        assert_eq!(
            g(true, Some(0.000_003_2), Some(0.000_01), ""),
            "3.2e-6 \u{2264} 1e-5"
        );
    }

    #[test]
    fn a_list_is_cut_between_rows() {
        let feet = [50.0, 77.0, 104.0, 163.0];
        let none = 0.0..0.0;
        assert_eq!(whole_rows(&feet, none.clone(), 200.0), 200.0);
        assert_eq!(whole_rows(&feet, none.clone(), 150.0), 104.0);
        assert_eq!(whole_rows(&feet, none.clone(), 104.0), 104.0);
        assert_eq!(whole_rows(&[], none, 90.0), 90.0);
        // Prose or a patch has no rows: the room is used whole.
        assert_eq!(whole_rows(&feet, 104.0..163.0, 150.0), 150.0);
    }

    #[test]
    fn units_read_exactly() {
        assert_eq!(usd(0.0142), "$0.014");
        assert_eq!(usd(0.214), "$0.21");
        assert_eq!(usd(12.4), "$12.40");
        assert_eq!(usd(0.0), "$0.00");
        assert_eq!(dur_coarse(53 * 60_000), "53m");
        assert_eq!(dur_coarse(114 * 60_000), "1h 54m");
        assert_eq!(mean_rate(1.0), "1.00");
        assert_eq!(short_id("r-0418"), "r-0418");
        assert_eq!(short_id("20261225-035612-ab12cd34"), "ab12cd34");
        assert_eq!(dur(412), "412 ms");
        assert_eq!(dur(3_210), "3.2 s");
        assert_eq!(dur(252_000), "4m 12s");
        assert_eq!(dur(4_020_000), "1h 07m");
        assert_eq!(age(10_000, 10_000 - 14 * 60), "14m");
        assert_eq!(age(200_000, 0), "2d");
        assert_eq!(rate(1.0), "1.0");
        assert_eq!(rate(2.0 / 3.0), "0.67");
        assert_eq!(rate(0.0), "0.0");
        assert_eq!(thousands(1_284_911), "1,284,911");
        assert_eq!(bytes(1_932_735_283), "1.8 GiB");
    }

    #[test]
    fn diffs_count_their_own_lines_only() {
        let patch = "--- a/x\n+++ b/x\n@@ -1,2 +1,3 @@\n a\n-b\n+c\n+d\n";
        assert_eq!(diff_stat(patch), (2, 1));
    }
}
