//! Pareto & Analytics: accuracy against cost, then reliability, suites and latency as small
//! multiples. Every label sits on its data; teal is the highlighted run and nothing else.

use std::collections::BTreeMap;

use rune::{Color, El, LineCap, ScrollSpec, Shape, Tx, canvas, col, el, row, text};
use rune_ui::{EmptyState, Paint, icons};
use tb_core::{ParetoPoint, pareto_frontier, pass_at_k, pass_pow_k};

use super::Hint;
use crate::app::{App, Press, View};
use crate::data::{Dataset, Run, RunStats};
use crate::theme::verdict;
use crate::ui;

/// Advance of one CommitMono cell, in ems.
const CELL: f32 = 0.6;
const FIG: f32 = 11.0;
const NOTE: f32 = 10.5;
const LINE: f32 = 15.0;
const COL_GAP: f32 = 28.0;
/// Below this column width the small multiples stack.
const COL_MIN: f32 = 300.0;
/// Most runs a small multiple lists at once; the rest are counted in its caption.
const ROWS_MAX: usize = 6;

#[derive(Default)]
pub struct State {
    /// The highlighted run's id; `None` highlights the most accurate finished run.
    pub highlight: Option<String>,
    /// Cost on a linear axis instead of a log one.
    pub linear: bool,
}

/// One run as the figures need it.
struct Item<'a> {
    index: usize,
    run: &'a Run,
    stats: RunStats,
    label: String,
}

fn is_oracle(r: &Run) -> bool {
    r.harness == "oracle" || r.model == "oracle"
}

/// Model names, told apart by age (or id, when ages tie) where two runs share one.
fn labels(d: &Dataset) -> Vec<String> {
    let base = |r: &Run| {
        if r.model.is_empty() {
            r.id.clone()
        } else {
            r.model.clone()
        }
    };
    let age = |r: &Run| ui::age(d.now_unix, r.started_unix);
    d.runs
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let twins: Vec<&Run> = d
                .runs
                .iter()
                .enumerate()
                .filter(|(j, o)| *j != i && base(o) == base(r))
                .map(|(_, o)| o)
                .collect();
            if twins.is_empty() {
                base(r)
            } else if twins.iter().all(|o| age(o) != age(r)) {
                format!("{} · {}", base(r), age(r))
            } else {
                format!("{} · {}", base(r), r.id)
            }
        })
        .collect()
}

/// Every run but the oracle, cheapest first; and the oracle runs.
fn items(d: &Dataset) -> (Vec<Item<'_>>, Vec<Item<'_>>) {
    let all = d
        .runs
        .iter()
        .zip(labels(d))
        .enumerate()
        .map(|(index, (run, label))| Item {
            index,
            run,
            stats: run.stats(),
            label,
        });
    let (oracle, mut rest): (Vec<_>, Vec<_>) = all.partition(|i| is_oracle(i.run));
    // Runs with nothing scored have no cost per task yet, so they go last.
    rest.sort_by(|a, b| {
        (a.stats.scored == 0)
            .cmp(&(b.stats.scored == 0))
            .then(a.stats.cost_per_task.total_cmp(&b.stats.cost_per_task))
            .then(a.index.cmp(&b.index))
    });
    (rest, oracle)
}

/// Where the highlight is in `rest`.
fn highlighted(s: &State, rest: &[Item]) -> Option<usize> {
    s.highlight
        .as_ref()
        .and_then(|id| rest.iter().position(|i| &i.run.id == id))
        .or_else(|| {
            let best = |live: bool| {
                rest.iter()
                    .enumerate()
                    .filter(|(_, i)| i.stats.scored > 0 && i.run.live() == live)
                    .max_by(|a, b| a.1.stats.pass_at_1.total_cmp(&b.1.stats.pass_at_1))
                    .map(|(at, _)| at)
            };
            best(false).or_else(|| best(true))
        })
        .or_else(|| (!rest.is_empty()).then_some(0))
}

/// The slice of `n` rows that fits in `max` and holds `at`.
fn window(n: usize, at: Option<usize>, max: usize) -> std::ops::Range<usize> {
    let start = at
        .unwrap_or(0)
        .saturating_sub(max / 2)
        .min(n.saturating_sub(max));
    start..(start + max).min(n)
}

pub fn on_key(s: &mut App, press: Press, tx: &mut Tx) -> bool {
    if press == Press::Char('s') {
        s.pareto.linear = !s.pareto.linear;
        tx.instant();
        return true;
    }
    let (rest, _) = items(&s.data);
    let Some(at) = highlighted(&s.pareto, &rest) else {
        return false;
    };
    let last = rest.len() - 1;
    let to = match press {
        Press::Left | Press::Up => at.saturating_sub(1),
        Press::Right | Press::Down => (at + 1).min(last),
        Press::Home => 0,
        Press::End => last,
        Press::Enter => {
            let run = rest.get(at).map(|i| i.index);
            if let Some(run) = run {
                open(s, run, tx);
            }
            return true;
        }
        _ => return false,
    };
    let id = rest.get(to).map(|i| i.run.id.clone());
    s.pareto.highlight = id;
    tx.instant();
    true
}

fn open(s: &mut App, run: usize, tx: &mut Tx) {
    s.runs.run = run;
    s.go(View::Runs);
    tx.instant();
}

pub fn hints(s: &App) -> Vec<Hint> {
    if s.data.runs.iter().all(is_oracle) {
        return vec![];
    }
    vec![
        (&["←", "→"], "run by cost"),
        (&["\u{21b5}"], "open run"),
        (
            &["S"],
            if s.pareto.linear {
                "log cost"
            } else {
                "linear cost"
            },
        ),
    ]
}

pub fn view(s: &App, p: Paint) -> El {
    let (pane_w, pane_h) = (s.pane_w(), s.pane_h());
    let (rest, oracle) = items(&s.data);
    let at = highlighted(&s.pareto, &rest);
    let tasks = s.data.matrix_tasks().len();
    let runs = s.data.runs.len();
    let context = format!(
        "{runs} {} · {tasks} {} · accuracy is pass@1 over scored attempts",
        if runs == 1 { "run" } else { "runs" },
        if tasks == 1 { "task" } else { "tasks" },
    );
    let root = col()
        .key("pareto")
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(ui::header(
            p,
            "pareto-head",
            View::Pareto.title(),
            &context,
            vec![],
        ))
        .child(ui::hrule(p));

    if rest.iter().chain(&oracle).all(|i| i.stats.scored == 0) {
        let running = s.data.runs.iter().any(Run::live);
        return root.child(
            col().w_full().grow(1.0).center().child(
                EmptyState::new("pareto-empty", &icons::CHART, "Nothing scored yet")
                    .description(if running {
                        "The first graded attempt draws the first point."
                    } else {
                        "Figures need at least one graded attempt. Start a run to draw them."
                    })
                    .hint(&["N"])
                    .build(p),
            ),
        );
    }

    let w = (pane_w - 2.0 * ui::PAD).max(320.0);
    let avail = pane_h - ui::BAR_H - 1.0;
    let stacked = (w - 2.0 * COL_GAP) / 3.0 < COL_MIN;
    let hero_h = (avail * 0.55).max(320.0);
    let small_h = if stacked {
        270.0
    } else {
        (avail - hero_h - 30.0).max(270.0)
    };
    let small_w = if stacked {
        w
    } else {
        ((w - 2.0 * COL_GAP) / 3.0).floor()
    };

    // Section heads take 34 pt and captions 21; what is left is plot.
    let plot = [small_w, small_h - 34.0 - 21.0];
    let shown = &rest[window(rest.len(), at, ROWS_MAX)];
    let hi = at.and_then(|a| rest.get(a)).map(|i| i.index);
    let left_out = |oracle_note: &str| {
        let mut parts = Vec::new();
        if shown.len() < rest.len() {
            parts.push(format!("{} of {} runs", shown.len(), rest.len()));
        }
        if !oracle.is_empty() && !oracle_note.is_empty() {
            parts.push(oracle_note.to_owned());
        }
        parts.join(" · ")
    };
    // Off the axis, so the runs' rows stand level with the same runs' in Reliability.
    let reference = oracle
        .iter()
        .find(|o| o.stats.scored > 0)
        .map(|o| format!("oracle median {}", ui::dur(o.stats.median_wall_ms)))
        .unwrap_or_default();
    let multiples = [
        multiple(
            p,
            "reliability",
            "Reliability",
            "pass@k over pass^k, task mean, 0 to 1; gap = flakiness",
            left_out("oracle not shown"),
            reliability(p, shown, hi, [plot[0].min(560.0), plot[1]]),
        ),
        multiple(
            p,
            "suites",
            "Pass rate by suite",
            "passes / scored attempts; runs ordered as in Reliability",
            left_out("oracle not shown"),
            suites(&s.data, p, shown, hi, plot),
        ),
        multiple(
            p,
            "latency",
            "Wall time per attempt",
            "min to max, quartile bar, median dot; log scale",
            left_out(&reference),
            latency(p, shown, hi, plot),
        ),
    ];
    let mut small = if stacked {
        col().gap(16.0)
    } else {
        row().gap(COL_GAP).items_start()
    };
    for m in multiples {
        small = small.child(m.w(small_w));
    }

    root.child(ui::scroller(
        p,
        col()
            .key("pareto-scroll")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec::default())
            .scroll_edge_fade(16.0)
            .instant_changes()
            .child(
                col()
                    .key("figures")
                    .w_full()
                    .px(ui::PAD)
                    .pt(6.0)
                    .pb(10.0)
                    .gap(12.0)
                    .child(hero(s, p, &rest, &oracle, at, [w, hero_h]))
                    .child(small.key("multiples").w_full()),
            ),
    ))
}

fn multiple(p: Paint, key: &str, title: &str, caption: &str, left_out: String, plot: El) -> El {
    let body = col()
        .w_full()
        .gap(6.0)
        .child(note(p, caption.to_owned()).truncate())
        .child(plot);
    let trailing = (!left_out.is_empty()).then(|| ui::word(p, &left_out, p.muted()));
    ui::section(p, key, title, trailing, body)
}

fn note(p: Paint, copy: String) -> El {
    text(copy).font(ui::fig(p, NOTE)).color(p.muted())
}

fn mono_w(copy: &str, size: f32) -> f32 {
    copy.chars().count() as f32 * size * CELL
}

/// Figures at an absolute place, starting at `x`.
fn at_left(p: Paint, copy: impl Into<String>, x: f32, y: f32, size: f32, ink: Color) -> El {
    text(copy.into())
        .font(ui::fig(p, size))
        .color(ink)
        .nowrap()
        .absolute(x, y)
}

/// Figures at an absolute place, ending at `x`.
fn at_right(p: Paint, copy: impl Into<String>, x: f32, y: f32, size: f32, ink: Color) -> El {
    let copy = copy.into();
    let x = x - mono_w(&copy, size);
    at_left(p, copy, x, y, size, ink)
}

fn at_mid(p: Paint, copy: impl Into<String>, x: f32, y: f32, size: f32, ink: Color) -> El {
    let copy = copy.into();
    let x = x - mono_w(&copy, size) / 2.0;
    at_left(p, copy, x, y, size, ink)
}

fn disc(shape: Shape, [x, y]: [f32; 2], r: f32, ink: Color) -> Shape {
    shape.rounded_rect([x - r, y - r, 2.0 * r, 2.0 * r], r, ink)
}

fn dashed(mut shape: Shape, points: &[[f32; 2]], ink: Color) -> Shape {
    for pair in points.windows(2) {
        let [a, b] = [pair[0], pair[1]];
        let len = (b[0] - a[0]).hypot(b[1] - a[1]);
        let mut d = 0.0;
        while d < len {
            let at = |d: f32| {
                let t = d.min(len) / len;
                [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]
            };
            shape = shape.line(at(d), at(d + 4.0), 1.25, LineCap::Butt, ink);
            d += 8.0;
        }
    }
    shape
}

// ---------------------------------------------------------------------------------------------
// Scales

/// A cost or time axis, log or linear.
#[derive(Clone, Copy, Debug)]
struct Axis {
    lo: f64,
    hi: f64,
    log: bool,
    from: f32,
    to: f32,
}

impl Axis {
    fn at(&self, v: f64) -> f32 {
        let t = if self.log {
            let v = v.max(self.lo);
            (v / self.lo).ln() / (self.hi / self.lo).ln()
        } else {
            (v - self.lo) / (self.hi - self.lo)
        };
        self.from + t.clamp(0.0, 1.0) as f32 * (self.to - self.from)
    }
}

/// Cost axis over the positive costs in `costs`, with `room` points past the dearest for its label.
fn cost_axis(costs: &[f64], linear: bool, room: f32, from: f32, to: f32) -> Axis {
    let used = f64::from(1.0 - room / (to - from).max(1.0)).clamp(0.5, 0.95);
    let paid = || costs.iter().copied().filter(|c| c.is_finite() && *c > 0.0);
    let max = paid().fold(0.0, f64::max);
    let min = paid().fold(f64::INFINITY, f64::min);
    if max <= 0.0 {
        return Axis {
            lo: 0.0,
            hi: 1.0,
            log: false,
            from,
            to,
        };
    }
    if linear {
        Axis {
            lo: 0.0,
            hi: max / used,
            log: false,
            from,
            to,
        }
    } else {
        let lo = min / 1.6;
        Axis {
            lo,
            hi: lo * (max / lo).powf(1.0 / used),
            log: true,
            from,
            to,
        }
    }
}

/// 1, 2, 5 per decade inside the axis, or round linear steps.
fn cost_ticks(a: &Axis) -> Vec<f64> {
    if a.log {
        let (first, last) = (a.lo.log10().floor() as i32, a.hi.log10().ceil() as i32);
        return (first..=last)
            .flat_map(|e| [1.0, 2.0, 5.0].map(|m| m * 10f64.powi(e)))
            .filter(|v| (a.lo..=a.hi).contains(v))
            .collect();
    }
    let raw = (a.hi - a.lo) / 6.0;
    let mag = 10f64.powf(raw.log10().floor());
    let step = [1.0, 2.0, 5.0, 10.0]
        .map(|m| m * mag)
        .into_iter()
        .find(|s| *s >= raw)
        .unwrap_or(raw);
    (0..=12)
        .map(|i| f64::from(i) * step)
        .take_while(|v| *v <= a.hi)
        .collect()
}

/// A tick's dollars, cents always and more places only where it needs them: `$0.005`, `$2.00`.
fn tick_usd(v: f64) -> String {
    let mut s = format!("{v:.5}");
    let cents = s.find('.').map_or(s.len(), |dot| dot + 3);
    s.truncate(s.trim_end_matches('0').len().max(cents));
    format!("${s}")
}

// ---------------------------------------------------------------------------------------------
// Accuracy against cost

type Rect = [f32; 4];

/// From a point to its label: past the whisker's cap, and air after that.
const CLEAR: f32 = 14.0;

fn overlap(a: Rect, b: Rect) -> f32 {
    let w = (a[0] + a[2]).min(b[0] + b[2]) - a[0].max(b[0]);
    let h = (a[1] + a[3]).min(b[1] + b[3]) - a[1].max(b[1]);
    if w > 0.0 && h > 0.0 { w * h } else { 0.0 }
}

/// [`place`], tried again with whatever found no room moved to the front of the queue. Labels
/// keep off the whiskers as they do off the points, unless that would leave one out.
fn place_all(
    points: &[([f32; 2], [f32; 2])],
    frame: Rect,
    solid: &[Rect],
    whiskers: &[Rect],
    soft: &[Rect],
) -> Vec<Option<[f32; 2]>> {
    let missing = |spots: &[Option<[f32; 2]>]| spots.iter().filter(|s| s.is_none()).count();
    let mut order: Vec<usize> = (0..points.len()).collect();
    let mut best = vec![None; points.len()];
    let clear: Vec<Rect> = solid.iter().chain(whiskers).copied().collect();
    let crossed: Vec<Rect> = soft.iter().chain(whiskers).copied().collect();
    for turn in 0..12 {
        let (solid, soft) = if turn < 6 {
            (clear.as_slice(), soft)
        } else {
            (solid, crossed.as_slice())
        };
        let queue: Vec<_> = order
            .iter()
            .filter_map(|&i| points.get(i).copied())
            .collect();
        let mut spots = vec![None; points.len()];
        for (&i, spot) in order.iter().zip(place(&queue, frame, solid, soft)) {
            spots[i] = spot;
        }
        if turn == 0 || missing(&spots) < missing(&best) {
            best.clone_from(&spots);
        }
        if missing(&best) == 0 {
            break;
        }
        order.sort_by_key(|&i| spots[i].is_some());
    }
    best
}

/// Places a `size` box beside each point, clear of the frame, the other boxes and `solid`
/// marks, and off the `soft` ones where it can be. A box with no clear place is `None`.
fn place(
    points: &[([f32; 2], [f32; 2])],
    frame: Rect,
    solid: &[Rect],
    soft: &[Rect],
) -> Vec<Option<[f32; 2]>> {
    let mut taken: Vec<Rect> = Vec::new();
    points
        .iter()
        .map(|&([x, y], [w, h])| {
            let mut best: Option<(f32, Rect)> = None;
            for reach in [0.0f32, 8.0, 17.0, 26.0, 36.0, 48.0] {
                let (right, left) = (x + CLEAR, x - CLEAR - w);
                let spots = [
                    [right, y - h / 2.0 - reach],
                    [right, y - h / 2.0 + reach],
                    [left, y - h / 2.0 - reach],
                    [left, y - h / 2.0 + reach],
                ];
                for (i, [bx, by]) in spots.into_iter().enumerate() {
                    let b = [bx, by, w, h];
                    let inside = bx >= frame[0]
                        && by >= frame[1]
                        && bx + w <= frame[0] + frame[2]
                        && by + h <= frame[1] + frame[3];
                    if !inside || taken.iter().chain(solid).any(|r| overlap(b, *r) > 0.0) {
                        continue;
                    }
                    let crossed: f32 = soft.iter().map(|r| overlap(b, *r)).sum();
                    let score = crossed * 4.0 + reach * 2.0 + i as f32;
                    if best.is_none_or(|(s, _)| score < s) {
                        best = Some((score, b));
                    }
                }
            }
            best.map(|(_, b)| {
                taken.push([b[0] - 4.0, b[1] - 2.0, b[2] + 8.0, b[3] + 4.0]);
                [b[0], b[1]]
            })
        })
        .collect()
}

/// Non-dominated runs on accuracy and cost alone, cheapest first, as positions in `rest`.
fn frontier(rest: &[Item], with_live: bool) -> Vec<usize> {
    let points: Vec<ParetoPoint> = rest
        .iter()
        .enumerate()
        .filter(|(_, i)| i.stats.scored > 0 && (with_live || !i.run.live()))
        .map(|(at, i)| ParetoPoint {
            id: at.to_string(),
            accuracy: i.stats.pass_at_1,
            cost_usd: Some(i.stats.cost_per_task),
            wall_ms: None,
        })
        .collect();
    pareto_frontier(&points)
        .iter()
        .filter_map(|f| f.id.parse().ok())
        .collect()
}

/// The best accuracy money buys so far: flat until the next frontier run, then up to it.
fn steps(points: &[[f32; 2]]) -> Vec<[f32; 2]> {
    let mut out: Vec<[f32; 2]> = Vec::new();
    for &[x, y] in points {
        if let Some(&[_, py]) = out.last()
            && py != y
        {
            out.push([x, py]);
        }
        out.push([x, y]);
    }
    out
}

fn hero(
    s: &App,
    p: Paint,
    rest: &[Item],
    oracle: &[Item],
    at: Option<usize>,
    [w, h]: [f32; 2],
) -> El {
    let v = verdict(p);
    let hair = p.hair.max(0.5);
    let plot_h = h - 34.0 - 21.0;
    let (left, right, top, base) = (33.0, w - 1.0, 20.0, plot_h - 41.0);
    let y = |a: f64| base - a.clamp(0.0, 1.0) as f32 * (base - top);

    let drawn: Vec<(usize, &Item)> = rest
        .iter()
        .enumerate()
        .filter(|(_, i)| i.stats.scored > 0)
        .collect();
    let costs: Vec<f64> = drawn.iter().map(|(_, i)| i.stats.cost_per_task).collect();
    let under = |i: &Item| {
        let mut line = format!(
            "{:.2}  {}",
            i.stats.pass_at_1,
            ui::usd(i.stats.cost_per_task)
        );
        if i.run.live() {
            line.push_str(if s.offline() {
                "  was running"
            } else {
                "  running"
            });
        }
        line
    };
    let label_w = |i: &Item| mono_w(&i.label, FIG).max(mono_w(&under(i), FIG));
    let room = drawn
        .iter()
        .max_by(|a, b| a.1.stats.cost_per_task.total_cmp(&b.1.stats.cost_per_task))
        .map_or(0.0, |(_, i)| label_w(i) + CLEAR + 4.0);
    let axis = cost_axis(&costs, s.pareto.linear, room, left + 10.0, right);
    let xy = |i: &Item| [axis.at(i.stats.cost_per_task), y(i.stats.pass_at_1)];
    let of = |ids: &[usize]| -> Vec<[f32; 2]> {
        ids.iter().filter_map(|&i| rest.get(i)).map(&xy).collect()
    };
    let on_solid = frontier(rest, false);
    let on_any = frontier(rest, true);
    let solid_line = steps(&of(&on_solid));
    let live_line = if on_any == on_solid {
        Vec::new()
    } else {
        steps(&of(&on_any))
    };
    let hi = at.and_then(|a| rest.get(a)).filter(|i| i.stats.scored > 0);

    let mut shape = Shape::new();
    let mut marks = Vec::new();
    let ticks = if costs.is_empty() {
        Vec::new()
    } else {
        cost_ticks(&axis)
    };
    let grid = p.spec.border.alpha(0.55);
    for a in [0.0, 0.2, 0.4, 0.6, 0.8, 1.0] {
        let ty = y(a);
        shape = shape
            .line([left + 10.0, ty], [right, ty], hair, LineCap::Butt, grid)
            .line(
                [left, ty],
                [left + 5.0, ty],
                1.0,
                LineCap::Butt,
                p.spec.border_strong,
            );
        let clash = hi.is_some_and(|i| (xy(i)[1] - ty).abs() < 13.0);
        if !clash {
            marks.push(at_right(
                p,
                format!("{a:.1}"),
                left - 6.0,
                ty - 8.0,
                FIG,
                p.muted(),
            ));
        }
    }
    for t in &ticks {
        let tx = axis.at(*t);
        shape = shape
            .line([tx, top], [tx, base], hair, LineCap::Butt, grid)
            .line(
                [tx, base + 5.0],
                [tx, base + 10.0],
                1.0,
                LineCap::Butt,
                p.spec.border_strong,
            );
        let copy = tick_usd(*t);
        let clash = hi.is_some_and(|i| {
            let reach =
                (mono_w(&copy, FIG) + mono_w(&ui::usd(i.stats.cost_per_task), FIG)) / 2.0 + 8.0;
            (xy(i)[0] - tx).abs() < reach
        });
        if !clash {
            let x = tx.min(w - mono_w(&copy, FIG) / 2.0);
            marks.push(at_mid(p, copy, x, base + 11.0, FIG, p.muted()));
        }
    }
    // Range frame: each axis is drawn only as far as the data reaches.
    let span = |vals: &mut dyn Iterator<Item = f32>| {
        vals.fold(None, |s: Option<(f32, f32)>, v| {
            Some(s.map_or((v, v), |(a, b)| (a.min(v), b.max(v))))
        })
    };
    if let Some((a, b)) = span(&mut drawn.iter().map(|(_, i)| xy(i)[0])) {
        shape = shape.line(
            [a, base + 5.0],
            [b, base + 5.0],
            1.0,
            LineCap::Butt,
            p.muted(),
        );
    }
    if let Some((a, b)) = span(&mut drawn.iter().map(|(_, i)| xy(i)[1])) {
        shape = shape.line(
            [left + 5.0, a],
            [left + 5.0, b],
            1.0,
            LineCap::Butt,
            p.muted(),
        );
    }

    // The reference ceiling.
    let mut soft: Vec<Rect> = Vec::new();
    let mut solid: Vec<Rect> = vec![[left + 10.0, top - 17.0, 60.0, 16.0]];
    marks.push(at_left(
        p,
        "accuracy",
        left + 10.0,
        top - 17.0,
        FIG,
        p.muted(),
    ));
    let mut ceiling_note = "no oracle run to set a ceiling".to_owned();
    if let Some(o) = oracle
        .iter()
        .filter(|o| o.stats.scored > 0)
        .max_by_key(|o| o.run.started_unix)
    {
        let oy = y(o.stats.pass_at_1);
        shape = shape.line(
            [left + 10.0, oy],
            [right, oy],
            1.0,
            LineCap::Butt,
            p.muted(),
        );
        solid.push([left, oy - 1.0, right - left, 2.0]);
        let copy = format!("oracle {}", ui::rate(o.stats.pass_at_1));
        let copy_w = mono_w(&copy, FIG);
        solid.push([right - copy_w - 4.0, oy - 17.0, copy_w + 4.0, 16.0]);
        marks.push(at_right(p, copy, right, oy - 17.0, FIG, p.muted()));
        ceiling_note = format!(
            "oracle ({}) is the ceiling, off the frontier",
            ui::usd(o.stats.cost_per_task)
        );
    }

    if let Some(i) = hi {
        let [x, py] = xy(i);
        let ink = v.live.alpha(0.6);
        shape = shape
            .line([left + 5.0, py], [x, py], hair, LineCap::Butt, ink)
            .line([x, py], [x, base + 5.0], hair, LineCap::Butt, ink);
        soft.push([left, py - 1.0, x - left, 2.0]);
        soft.push([x - 1.0, py, 2.0, base - py]);
        marks.push(at_right(
            p,
            format!("{:.2}", i.stats.pass_at_1),
            left - 6.0,
            py - 8.0,
            FIG,
            v.live,
        ));
        marks.push(at_mid(
            p,
            ui::usd(i.stats.cost_per_task),
            x,
            base + 11.0,
            FIG,
            v.live,
        ));
    }

    let chosen = |i: &Item| hi.is_some_and(|h| h.index == i.index);
    let ink_of = |n: usize, i: &Item| {
        if chosen(i) {
            v.live
        } else if on_any.contains(&n) {
            p.text()
        } else {
            p.faint()
        }
    };
    let mut whiskers: Vec<Rect> = Vec::new();
    // Whiskers go under the frontier; their caps still show where a riser covers the stem.
    for (n, i) in &drawn {
        let x = xy(i)[0];
        let [lo, up] = i.stats.wilson.map(y);
        let ink = ink_of(*n, i).alpha(0.6);
        shape = shape.line([x, lo], [x, up], 1.0, LineCap::Butt, ink);
        for end in [lo, up] {
            shape = shape.line([x - 3.0, end], [x + 3.0, end], 1.0, LineCap::Butt, ink);
        }
        whiskers.push([x - 9.0, up - 4.0, 18.0, lo - up + 8.0]);
    }
    shape = dashed(shape, &live_line, p.muted());
    if solid_line.len() > 1 {
        shape = shape.stroke(solid_line.clone(), 1.75, p.text());
    }
    for pair in solid_line.windows(2).chain(live_line.windows(2)) {
        let [a, b] = [pair[0], pair[1]];
        soft.push([
            a[0].min(b[0]) - 2.0,
            a[1].min(b[1]) - 2.0,
            (a[0] - b[0]).abs() + 4.0,
            (a[1] - b[1]).abs() + 4.0,
        ]);
    }

    let mut pulses = Vec::new();
    for (n, i) in &drawn {
        let [x, py] = xy(i);
        let ink = ink_of(*n, i);
        solid.push([x - 6.0, py - 6.0, 12.0, 12.0]);
        let r = if chosen(i) { 5.0 } else { 4.0 };
        shape = disc(shape, [x, py], r, ink);
        if i.run.live() {
            shape = disc(shape, [x, py], r - 1.5, p.spec.bg_window);
            if !s.offline() {
                pulses.push(ui::live_dot(v.live, 3.0).absolute(x - 1.5, py - 1.5));
            }
        }
    }

    // Frontier runs are labelled first, then the rest, so crowding costs the least.
    let mut order: Vec<&(usize, &Item)> = drawn.iter().collect();
    order.sort_by_key(|(n, i)| (hi.is_none_or(|h| h.index != i.index), !on_any.contains(n)));
    let boxes: Vec<([f32; 2], [f32; 2])> = order
        .iter()
        .map(|(_, i)| (xy(i), [label_w(i), 2.0 * LINE]))
        .collect();
    let spots = place_all(
        &boxes,
        [
            left + 10.0,
            top - 16.0,
            right - left - 10.0,
            base - top + 16.0,
        ],
        &solid,
        &whiskers,
        &soft,
    );
    let mut unlabelled = 0;
    for (((n, i), spot), (point, size)) in order.iter().zip(spots).zip(&boxes) {
        let Some([bx, by]) = spot else {
            unlabelled += 1;
            continue;
        };
        let (name, figs) = if chosen(i) {
            (v.live, p.text())
        } else if on_any.contains(n) {
            (p.text(), p.muted())
        } else {
            (p.muted(), p.muted())
        };
        // A label on the left reads up to its point.
        let flush = |c: El| {
            if bx < point[0] {
                c.items_end()
            } else {
                c.items_start()
            }
        };
        let line = |copy: String, ink: Color| {
            let mut f = ui::fig(p, FIG);
            f.line_height = LINE;
            text(copy).font(f).color(ink).nowrap()
        };
        marks.push(
            pick(p, col(), i.run)
                .key(format!("label-{}", i.run.id))
                .absolute(bx, by)
                .w(size[0])
                .h(size[1])
                .child(
                    flush(col().w_full())
                        .child(line(i.label.clone(), name))
                        .child(line(under(i), figs)),
                ),
        );
    }
    // The dots answer the pointer too, over a target larger than the mark.
    for (_, i) in &drawn {
        let [x, py] = xy(i);
        marks.push(
            pick(p, el(), i.run)
                .key(format!("dot-{}", i.run.id))
                .absolute(x - 10.0, py - 10.0)
                .size(20.0, 20.0)
                .radius(10.0),
        );
    }
    marks.push(at_right(
        p,
        "$ / task, all k attempts",
        right,
        base + 26.0,
        NOTE,
        p.muted(),
    ));

    let mut caption = "whiskers Wilson 95%; ".to_owned();
    if !live_line.is_empty() {
        caption.push_str("dashed: frontier if running runs hold; ");
    }
    caption.push_str(&ceiling_note);
    if !axis.lo.eq(&0.0) && costs.contains(&0.0) {
        caption.push_str("; $0 runs sit at the left edge");
    }
    let waiting = rest.len() - drawn.len();
    if waiting > 0 {
        caption.push_str(&format!("; {waiting} with nothing scored not drawn"));
    }
    if unlabelled > 0 {
        caption.push_str(&format!("; labels hidden where crowded: {unlabelled}"));
    }

    let plot = el()
        .key("scatter")
        .role("img")
        .label(format!(
            "Accuracy against cost per task for {} runs",
            drawn.len()
        ))
        .w(w)
        .h(plot_h)
        .child(
            canvas(shape.view_box(w, plot_h))
                .absolute(0.0, 0.0)
                .size(w, plot_h)
                .a11y_hidden(),
        )
        .children(pulses)
        .children(marks);
    let body = col()
        .w_full()
        .gap(6.0)
        .child(note(p, caption).w_full().wrap())
        .child(plot);
    let readout = hi.map(|i| {
        let [lo, up] = i.stats.wilson;
        format!(
            "{}  {}/{} passed  [{lo:.2}, {up:.2}]  median {}",
            i.run.harness,
            i.stats.passed,
            i.stats.scored,
            ui::dur(i.stats.median_wall_ms),
        )
    });
    let trailing = row()
        .gap(20.0)
        .center_y()
        .children(readout.map(|r| ui::word(p, &r, v.live)))
        .child(scale_words(p, s.pareto.linear));
    ui::section(p, "hero", "Accuracy vs cost", Some(trailing), body)
}

/// A press highlights the run; pressing the highlighted run opens it.
fn pick(p: Paint, target: El, run: &Run) -> El {
    let id = run.id.clone();
    ui::tactile(target, p)
        .role("button")
        .label(format!("Highlight {}", run.name))
        .on_press(move |s: &mut App, tx: &mut Tx| {
            if s.pareto.highlight.as_ref() == Some(&id) {
                if let Some(i) = s.data.run_index(&id) {
                    open(s, i, tx);
                }
            } else {
                s.pareto.highlight = Some(id.clone());
                tx.instant();
            }
        })
}

fn scale_words(p: Paint, linear: bool) -> El {
    let ink = |on: bool| if on { p.text() } else { p.muted() };
    ui::tactile(row(), p)
        .key("scale")
        .role("button")
        .label("Toggle log or linear cost")
        .h(24.0)
        .px(6.0)
        .center_y()
        .gap(8.0)
        .on_press(|s: &mut App| s.pareto.linear = !s.pareto.linear)
        .child(ui::word(p, "log", ink(!linear)))
        .child(ui::word(p, "linear", ink(linear)))
}

// ---------------------------------------------------------------------------------------------
// Small multiples

/// Attempts and passes per task, scored attempts only.
fn tally(run: &Run) -> BTreeMap<&str, (u64, u64)> {
    let mut out: BTreeMap<&str, (u64, u64)> = BTreeMap::new();
    for t in run.trials.iter().filter(|t| t.scored()) {
        let e = out.entry(&t.rec.task_id).or_default();
        e.0 += 1;
        e.1 += u64::from(t.passed());
    }
    out
}

/// `(pass@k, pass^k)` for k = 1.., averaged over the tasks whose attempts are all in, so every
/// k is measured on the same tasks.
fn curves(run: &Run) -> Vec<(f64, f64)> {
    let tally = tally(run);
    let most = tally.values().map(|t| t.0).max().unwrap_or(0);
    let k = u64::from(run.k.max(1)).min(most);
    let full: Vec<(u64, u64)> = tally.into_values().filter(|t| t.0 >= k).collect();
    if full.is_empty() {
        return Vec::new();
    }
    let mean = |f: fn(u64, u64, u64) -> Option<f64>, k: u64| {
        full.iter().filter_map(|&(n, c)| f(n, c, k)).sum::<f64>() / full.len() as f64
    };
    (1..=k)
        .map(|k| (mean(pass_at_k, k), mean(pass_pow_k, k)))
        .collect()
}

/// Room for the run names at the left of a small multiple.
fn name_w(items: &[Item], w: f32) -> f32 {
    let longest = items
        .iter()
        .map(|i| mono_w(&i.label, NOTE))
        .fold(0.0, f32::max);
    (longest + 12.0).min(w * 0.42)
}

fn name(p: Paint, i: &Item, chosen: bool, y: f32, w: f32) -> El {
    let ink = if chosen { verdict(p).live } else { p.muted() };
    pick(p, row(), i.run)
        .key(format!("name-{}", i.run.id))
        // A press target taller than its 16 pt line, centred on it.
        .absolute(0.0, y - 4.0)
        .w(w - 8.0)
        .h(24.0)
        .center_y()
        .child(
            text(i.label.clone())
                .font(ui::fig(p, NOTE))
                .color(ink)
                .truncate(),
        )
}

fn frame(key: &str, [w, h]: [f32; 2], shape: Shape, marks: Vec<El>) -> El {
    el().key(key.to_owned())
        .w(w)
        .h(h)
        .child(
            canvas(shape.view_box(w, h))
                .absolute(0.0, 0.0)
                .size(w, h)
                .a11y_hidden(),
        )
        .children(marks)
}

/// One strip per run: pass@k over pass^k, the gap between them washed and measured.
fn reliability(p: Paint, items: &[Item], hi: Option<usize>, [w, h]: [f32; 2]) -> El {
    let v = verdict(p);
    let hair = p.hair.max(0.5);
    let names = name_w(items, w);
    let (x0, x1, base) = (names + 4.0, w - 122.0, h - 18.0);
    let pitch = base / items.len().max(1) as f32;
    let most = items
        .iter()
        .map(|i| i.run.k.max(1))
        .max()
        .unwrap_or(1)
        .max(2);
    let x = |k: usize| x0 + (x1 - x0) * k as f32 / (most - 1) as f32;
    let mut shape = Shape::new();
    let mut marks = Vec::new();
    for (n, i) in items.iter().enumerate() {
        let chosen = hi == Some(i.index);
        let (top, foot) = (n as f32 * pitch + 5.0, (n + 1) as f32 * pitch - 5.0);
        let mid = (top + foot) / 2.0;
        marks.push(name(p, i, chosen, mid - 8.0, names));
        let y = |a: f64| foot - a as f32 * (foot - top);
        for edge in [top, foot] {
            shape = shape.line([x0, edge], [x1, edge], hair, LineCap::Butt, p.spec.border);
        }
        let ink = if chosen { v.live } else { p.muted() };
        let c = curves(i.run);
        let any: Vec<[f32; 2]> = c.iter().enumerate().map(|(k, c)| [x(k), y(c.0)]).collect();
        let all: Vec<[f32; 2]> = c.iter().enumerate().map(|(k, c)| [x(k), y(c.1)]).collect();
        let Some(&(at, pow)) = c.last() else {
            marks.push(at_left(p, "nothing scored", x0, mid - 8.0, NOTE, p.muted()));
            continue;
        };
        if c.len() == 1 {
            shape = disc(shape, [x(0), y(at)], 2.0, ink);
            marks.push(at_left(
                p,
                format!("{at:.2} at k = 1"),
                x0 + 8.0,
                mid - 8.0,
                NOTE,
                p.muted(),
            ));
            continue;
        }
        let mut wash = any.clone();
        wash.extend(all.iter().rev());
        shape = shape
            .fill(wash, ink.alpha(0.16))
            .stroke(any.clone(), 1.25, ink)
            .stroke(all.clone(), 1.25, ink);
        // Two figures a line apart at least, centred on the ends they name.
        let (ya, yb) = (y(at), y(pow));
        let (centre, half) = ((ya + yb) / 2.0, ((yb - ya) / 2.0).max(6.5));
        let end = x(c.len() - 1) + 6.0;
        let figs = if chosen { p.text() } else { p.muted() };
        let k = c.len();
        marks.push(at_left(
            p,
            format!("@{k} {at:.2}"),
            end,
            centre - half - 8.0,
            NOTE,
            figs,
        ));
        marks.push(at_left(
            p,
            format!("^{k} {pow:.2}"),
            end,
            centre + half - 8.0,
            NOTE,
            figs,
        ));
        marks.push(at_right(
            p,
            format!("gap {:.2}", at - pow),
            w,
            mid - 8.0,
            NOTE,
            ink,
        ));
    }
    // Every k under its own point of the ribbons; the letter stands outside the plot.
    marks.push(at_right(p, "k", x0 - 10.0, base + 2.0, NOTE, p.muted()));
    for k in 0..most as usize {
        shape = shape.line(
            [x(k), base - 5.0],
            [x(k), base - 1.0],
            1.0,
            LineCap::Butt,
            p.spec.border_strong,
        );
        let copy = (k + 1).to_string();
        marks.push(at_mid(p, copy, x(k), base + 2.0, NOTE, p.muted()));
    }
    frame("reliability-plot", [w, h], shape, marks)
}

/// Passes over scored attempts per suite: a band of rows per suite, one row per run.
fn suites(d: &Dataset, p: Paint, items: &[Item], hi: Option<usize>, [w, h]: [f32; 2]) -> El {
    let v = verdict(p);
    let hair = p.hair.max(0.5);
    let rate = |i: &Item, suite: &str| {
        let (n, c) = tally(i.run)
            .into_iter()
            .filter(|(task, _)| d.suite_of(task) == suite)
            .fold((0, 0), |a, (_, t)| (a.0 + t.0, a.1 + t.1));
        if n > 0 {
            Some((c as f64 / n as f64, c, n))
        } else {
            None
        }
    };
    let mut names = d.suites();
    let stray = |i: &Item| {
        i.run
            .trials
            .iter()
            .any(|t| d.suite_of(&t.rec.task_id) == "other")
    };
    if !names.contains(&"other") && items.iter().any(stray) {
        names.push("other");
    }
    let longest = names.iter().map(|n| mono_w(n, NOTE)).fold(0.0, f32::max);
    let (x0, x1, base) = ((longest + 20.0).min(w * 0.42), w - 82.0, h - 18.0);
    let x = |a: f64| x0 + a as f32 * (x1 - x0);
    let band = base / names.len().max(1) as f32;
    let pitch = ((band - 10.0) / items.len().max(1) as f32).min(9.0);
    let mut shape = Shape::new();
    let mut marks = Vec::new();
    for a in [0.0, 0.5, 1.0] {
        shape = shape.line(
            [x(a), 0.0],
            [x(a), base],
            hair,
            LineCap::Butt,
            p.spec.border,
        );
        marks.push(at_mid(
            p,
            format!("{a:.1}"),
            x(a),
            base + 2.0,
            NOTE,
            p.muted(),
        ));
    }
    for (n, suite) in names.iter().enumerate() {
        let mid = (n as f32 + 0.5) * band;
        let top = mid - pitch * items.len() as f32 / 2.0;
        marks.push(
            row().absolute(0.0, mid - 8.0).w(x0 - 10.0).child(
                text((*suite).to_owned())
                    .font(ui::fig(p, NOTE))
                    .color(p.muted())
                    .truncate(),
            ),
        );
        let mut figure = ("\u{2013}".to_owned(), p.faint());
        for (r, i) in items.iter().enumerate() {
            let chosen = hi == Some(i.index);
            let y = top + (r as f32 + 0.5) * pitch;
            let Some((a, c, n)) = rate(i, suite) else {
                continue;
            };
            let ink = if chosen { v.live } else { p.muted() };
            shape = shape.line(
                [x0, y],
                [x(a), y],
                1.0,
                LineCap::Butt,
                if chosen { ink } else { p.spec.border_strong },
            );
            shape = disc(shape, [x(a), y], if chosen { 3.0 } else { 2.0 }, ink);
            if chosen {
                figure = (format!("{a:.2} {c:>2}/{n}"), v.live);
            }
        }
        marks.push(at_right(p, figure.0, w, mid - 8.0, NOTE, figure.1));
    }
    frame("suites-plot", [w, h], shape, marks)
}

/// Linear-interpolated quantile of sorted times.
fn quantile(sorted: &[u64], q: f64) -> f64 {
    let Some(last) = sorted.len().checked_sub(1) else {
        return 0.0;
    };
    let at = q * last as f64;
    let (lo, up) = (
        sorted[at.floor() as usize] as f64,
        sorted[at.ceil() as usize] as f64,
    );
    lo + (up - lo) * at.fract()
}

/// Tufte quartile plots of wall time, on one log axis.
fn latency(p: Paint, items: &[Item], hi: Option<usize>, [w, h]: [f32; 2]) -> El {
    let v = verdict(p);
    let hair = p.hair.max(0.5);
    let rows: Vec<(&Item, Vec<u64>)> = items
        .iter()
        .map(|i| {
            let mut t: Vec<u64> = i
                .run
                .trials
                .iter()
                .filter(|t| t.scored())
                .map(|t| t.wall_ms().max(1))
                .collect();
            t.sort_unstable();
            (i, t)
        })
        .collect();
    let names = name_w(items, w);
    let (x0, x1, base) = (names + 4.0, w - 56.0, h - 18.0);
    let all = || rows.iter().flat_map(|(_, t)| t.iter().copied());
    let lo = all().min().unwrap_or(1_000) as f64;
    let up = all().max().unwrap_or(60_000) as f64;
    let axis = Axis {
        lo: lo / 1.15,
        hi: up * 1.15,
        log: true,
        from: x0,
        to: x1,
    };
    let mut shape = Shape::new();
    let mut marks = Vec::new();
    let mut edge = f32::MIN;
    for (ms, copy) in [
        (100.0, "100 ms"),
        (1_000.0, "1 s"),
        (10_000.0, "10 s"),
        (30_000.0, "30 s"),
        (60_000.0, "1 min"),
        (120_000.0, "2 min"),
        (300_000.0, "5 min"),
        (600_000.0, "10 min"),
        (1_200_000.0, "20 min"),
        (3_600_000.0, "1 h"),
        (10_800_000.0, "3 h"),
        (36_000_000.0, "10 h"),
    ] {
        if !(axis.lo..=axis.hi).contains(&ms) {
            continue;
        }
        let x = axis.at(ms);
        let half = mono_w(copy, NOTE) / 2.0;
        if x - half > edge + 10.0 {
            shape = shape.line([x, 0.0], [x, base], hair, LineCap::Butt, p.spec.border);
            marks.push(at_mid(p, copy, x, base + 2.0, NOTE, p.muted()));
            edge = x + half;
        }
    }
    let pitch = base / rows.len().max(1) as f32;
    for (n, (i, t)) in rows.iter().enumerate() {
        let y = ((n as f32 + 0.5) * pitch).round();
        let chosen = hi == Some(i.index);
        marks.push(name(p, i, chosen, y - 8.0, names));
        let (Some(&first), Some(&last)) = (t.first(), t.last()) else {
            marks.push(at_right(p, "\u{2013}", w, y - 8.0, NOTE, p.faint()));
            continue;
        };
        let ink = if chosen { v.live } else { p.muted() };
        let at = |v: f64| axis.at(v);
        // The run's own median, so this figure and every other view's agree.
        let median = i.stats.median_wall_ms;
        shape = shape
            .line(
                [at(first as f64), y],
                [at(last as f64), y],
                1.0,
                LineCap::Butt,
                ink.alpha(0.7),
            )
            .line(
                [at(quantile(t, 0.25)), y],
                [at(quantile(t, 0.75)), y],
                4.0,
                LineCap::Butt,
                ink.alpha(0.5),
            );
        shape = disc(
            shape,
            [at(median as f64), y],
            3.5,
            if chosen { ink } else { p.text() },
        );
        let figs = if chosen { v.live } else { p.muted() };
        marks.push(at_right(p, ui::dur(median), w, y - 8.0, NOTE, figs));
    }
    frame("latency-plot", [w, h], shape, marks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_never_overlap_each_other_or_the_frame() {
        let frame = [0.0, 0.0, 600.0, 300.0];
        let points: Vec<_> = (0..12)
            .map(|i| {
                (
                    [40.0 + 45.0 * i as f32, 150.0 + (i % 3) as f32 * 9.0],
                    [120.0, 30.0],
                )
            })
            .collect();
        let spots = place(&points, frame, &[], &[]);
        let boxes: Vec<Rect> = spots
            .iter()
            .flatten()
            .map(|s| [s[0], s[1], 120.0, 30.0])
            .collect();
        assert!(boxes.len() >= 4);
        for (i, a) in boxes.iter().enumerate() {
            assert!(a[0] >= 0.0 && a[1] >= 0.0 && a[0] + a[2] <= 600.0 && a[1] + a[3] <= 300.0);
            for b in &boxes[i + 1..] {
                assert_eq!(overlap(*a, *b), 0.0);
            }
        }
    }

    #[test]
    fn the_frontier_climbs_and_leaves_the_oracle_out() {
        let d = crate::demo::dataset();
        let (rest, oracle) = items(&d);
        assert_eq!(oracle.len(), 1);
        assert_eq!(rest.len() + oracle.len(), d.runs.len());
        let on = frontier(&rest, false);
        assert!(!on.is_empty());
        for pair in on.windows(2) {
            assert!(rest[pair[0]].stats.pass_at_1 < rest[pair[1]].stats.pass_at_1);
            assert!(rest[pair[0]].stats.cost_per_task < rest[pair[1]].stats.cost_per_task);
        }
        assert!(on.iter().all(|&i| !rest[i].run.live()));
    }

    #[test]
    fn curves_part_and_agree_with_the_run() {
        let d = crate::demo::dataset();
        for r in d.runs.iter().filter(|r| !r.live()) {
            let c = curves(r);
            assert_eq!(c.len(), r.k as usize);
            assert!(c.windows(2).all(|w| w[0].0 <= w[1].0 && w[0].1 >= w[1].1));
            let (last, s) = (c[c.len() - 1], r.stats());
            assert!((last.0 - s.pass_at_k).abs() < 1e-9 && (last.1 - s.pass_pow_k).abs() < 1e-9);
        }
        assert!(curves(&Run::default()).is_empty());
    }

    #[test]
    fn a_crowded_label_gets_a_second_try() {
        // The first box takes the only row the second fits in, until the second goes first.
        let points = [
            ([150.0, 50.0], [100.0, 30.0]),
            ([170.0, 16.0], [130.0, 30.0]),
        ];
        let frame = [0.0, 0.0, 200.0, 120.0];
        assert!(
            place_all(&points, frame, &[], &[], &[])
                .iter()
                .all(Option::is_some)
        );
    }

    #[test]
    fn every_shape_of_data_draws() {
        let p = crate::theme::instrument(true, rune_ui::Density::Compact, 2.0);
        let draw = |edit: &dyn Fn(&mut App)| {
            let mut s = App::demo();
            edit(&mut s);
            for linear in [false, true] {
                s.pareto.linear = linear;
                let _ = view(&s, p);
                let _ = hints(&s);
            }
        };
        draw(&|_| {});
        draw(&|s| s.data = Dataset::default());
        draw(&|s| s.data.runs.truncate(1));
        draw(&|s| s.data.runs.retain(is_oracle));
        draw(&|s| s.data.runs.retain(|r| !is_oracle(r)));
        draw(&|s| s.data.tasks.clear());
        draw(&|s| s.data.runs.iter_mut().for_each(|r| r.trials.clear()));
        draw(&|s| s.data.runs[1].trials.clear());
        draw(&|s| s.data.runs[1].trials.truncate(1));
        draw(&|s| s.pareto.highlight = Some("gone".into()));
        draw(&|s| {
            for t in s.data.runs.iter_mut().skip(2).flat_map(|r| &mut r.trials) {
                t.rec.cost_usd = 0.0;
            }
        });
        draw(&|s| {
            let runs = s.data.runs.clone();
            for n in 0..8 {
                s.data.runs.extend(runs.iter().cloned().map(|mut r| {
                    r.id = format!("{}-{n}", r.id);
                    r
                }));
            }
        });
    }

    #[test]
    fn ticks_read_as_money_and_windows_hold_the_highlight() {
        assert_eq!(tick_usd(0.05), "$0.05");
        assert_eq!(tick_usd(0.005), "$0.005");
        assert_eq!(tick_usd(0.5), "$0.50");
        assert_eq!(tick_usd(2.0), "$2.00");
        assert_eq!(tick_usd(20.0), "$20.00");
        assert_eq!(window(40, Some(39), 6), 34..40);
        assert_eq!(window(3, None, 6), 0..3);
        assert_eq!(window(0, None, 6), 0..0);
    }
}
