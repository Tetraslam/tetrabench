//! Pareto & Analytics: accuracy against cost, then reliability, suites and latency as small
//! multiples. Every label sits on its data; teal is the highlighted run and nothing else.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use rune::{Color, El, LineCap, ScrollSpec, Shape, Tx, canvas, col, el, row, text};
use rune_ui::{EmptyState, Paint, Segmented, icons};
use tb_core::{ParetoPoint, RunStatus, TrialStatus, pareto_frontier, wilson_ci_95};

use super::Hint;
use crate::app::{App, Press, View};
use crate::data::{Dataset, Run, RunStats, Trial, reliability as task_reliability};

use crate::ui;

/// Advance of one CommitMono cell, in ems.
const CELL: f32 = 0.6;
const FIG: f32 = 11.0;
const NOTE: f32 = 11.5;
const LINE: f32 = 15.0;
const COL_GAP: f32 = 36.0;
/// Section header and gap in `ui::section`.
const HEAD: f32 = 34.0;
/// Below this column width the small multiples stack.
const COL_MIN: f32 = 300.0;
/// Most runs a small multiple lists at once; the rest are counted in its caption.
const ROWS_MAX: usize = 6;

const X: [&str; 4] = ["Cost/task", "Total cost", "Median wall", "Tokens/task"];
const Y: [&str; 3] = ["pass@1", "pass@k", "pass^k"];
pub struct State {
    pub highlight: Option<String>,
    pub x_axis: usize,
    pub log: bool,
    y_axis: usize,
    wilson: bool,
    oracle: bool,
    running: bool,
    singles: bool,
    suite: Option<String>,
    picker: Option<usize>,
    option: Option<usize>,
    figure: usize,
}
impl Default for State {
    fn default() -> Self {
        Self {
            highlight: None,
            x_axis: 0,
            log: true,
            y_axis: 0,
            wilson: true,
            oracle: false,
            running: true,
            singles: false,
            suite: None,
            picker: None,
            option: None,
            figure: 0,
        }
    }
}
impl State {
    fn x_label(&self) -> &'static str {
        X.get(self.x_axis).copied().unwrap_or(X[0])
    }
    fn format_x(&self, v: f64) -> String {
        match self.x_axis {
            2 => ui::dur(v.round() as u64),
            3 => format!("{v:.0}"),
            _ => ui::usd(v),
        }
    }
}

fn suite_options(data: &Dataset) -> Vec<&str> {
    std::iter::once("")
        .chain(
            data.runs
                .iter()
                .flat_map(|r| &r.trials)
                .map(|t| data.suite_of(&t.rec.task_id))
                .collect::<BTreeSet<_>>(),
        )
        .collect()
}

fn suite_picker(s: &App, p: Paint, at: usize) -> El {
    let options = suite_options(&s.data);
    let mut list = col()
        .key("suite-list")
        .w_full()
        .max_h(112.)
        .px(ui::PAD)
        .scroll(ScrollSpec::default());
    for (i, name) in options.into_iter().enumerate() {
        let label = if name.is_empty() { "All suites" } else { name };
        let suite = (!name.is_empty()).then(|| name.to_owned());
        list = list.child(
            ui::tactile(row(), p)
                .key(format!("pareto-suite-option-{i}"))
                .role("option")
                .label(label.to_owned())
                .a11y_selected(i == at)
                .h(28.)
                .w_full()
                .center_y()
                .on_press(move |s: &mut App| {
                    s.pareto.suite = suite.clone();
                    s.pareto.picker = None;
                })
                .child(ui::word(
                    p,
                    label,
                    if i == at { p.accent() } else { p.text() },
                )),
        );
    }
    ui::scroller(p, list)
}

fn option_focus(p: Paint, st: &State, i: usize, control: El) -> El {
    let ink = if st.option == Some(i) {
        p.accent()
    } else {
        p.spec.border.alpha(0.)
    };
    row()
        .pb(3.)
        .border_sides([0., 0., 2., 0.], ink)
        .child(control)
}

fn controls(s: &App, p: Paint) -> El {
    let st = &s.pareto;
    let axes = row()
        .center_y()
        .gap(12.)
        .child(option_focus(
            p,
            st,
            0,
            Segmented::new("pareto-x", &X, Some(st.x_axis))
                .compact(true)
                .label("Horizontal axis")
                .on_pick(|s: &mut App, i, _| {
                    s.pareto.option = Some(0);
                    s.pareto.picker = None;
                    s.pareto.x_axis = i;
                })
                .build(p),
        ))
        .child(option_focus(
            p,
            st,
            1,
            Segmented::new("pareto-y", &Y, Some(st.y_axis))
                .compact(true)
                .label("Vertical axis")
                .on_pick(|s: &mut App, i, _| {
                    s.pareto.option = Some(1);
                    s.pareto.picker = None;
                    s.pareto.y_axis = i;
                })
                .build(p),
        ));
    let suite = ui::tactile(row(), p)
        .key("pareto-suite-trigger")
        .role("button")
        .label("Suite")
        .expanded(st.picker.is_some())
        .w(146.)
        .h(28.)
        .px(6.)
        .gap(8.)
        .center_y()
        .on_press(|s: &mut App, tx: &mut Tx| {
            s.pareto.option = Some(2);
            let key = if s.pareto.picker.is_some() {
                Press::Esc
            } else {
                Press::Enter
            };
            on_key(s, key, tx);
        })
        .child(
            ui::word(p, st.suite.as_deref().unwrap_or("All suites"), p.text())
                .truncate()
                .grow(1.)
                .min_w(0.),
        )
        .child(ui::word(p, "⌄", p.muted()));
    let toggle = |i, name: &'static str, enabled: bool, field: fn(&mut State) -> &mut bool| {
        option_focus(
            p,
            st,
            i,
            ui::tactile(row(), p)
                .key(name)
                .role("button")
                .label(format!("{name}: {}", if enabled { "on" } else { "off" }))
                .a11y_selected(enabled)
                .h(28.)
                .px(5.)
                .center_y()
                .gap(5.)
                .on_press(move |s: &mut App| {
                    s.pareto.option = Some(i);
                    s.pareto.picker = None;
                    let v = field(&mut s.pareto);
                    *v = !*v;
                })
                .child(ui::dot(if enabled { p.accent() } else { p.faint() }, 5.))
                .child(ui::word(
                    p,
                    name,
                    if enabled { p.text() } else { p.muted() },
                )),
        )
    };
    let filters = row()
        .gap(4.)
        .center_y()
        .child(option_focus(p, st, 2, suite))
        .child(toggle(3, "Wilson", st.wilson, |s| &mut s.wilson))
        .child(toggle(4, "Oracle", st.oracle, |s| &mut s.oracle))
        .child(toggle(5, "Running", st.running, |s| &mut s.running))
        .child(toggle(6, "Single-task", st.singles, |s| &mut s.singles));
    let bar = if s.pane_w() < 1160. {
        col().gap(5.)
    } else {
        row().center_y().gap(16.)
    };
    bar.key("pareto-controls")
        .w_full()
        .px(ui::PAD)
        .py(6.)
        .child(axes)
        .child(filters)
}

/// One run as the figures need it.
struct Item<'a> {
    index: usize,
    run: Cow<'a, Run>,
    x: f64,
    y: f64,
    ci: Option<[f64; 2]>,
    stats: RunStats,
    label: String,
    total_tasks: usize,
    measured_tasks: u64,
}

impl Item<'_> {
    fn complete(&self) -> bool {
        self.run.status == RunStatus::Completed
            && self.stats.scored == self.stats.trials
            && self.measured_tasks == self.total_tasks as u64
    }
    fn coverage(&self) -> String {
        format!("{}/{} tasks", self.measured_tasks, self.total_tasks)
    }
    fn attempts(&self) -> String {
        let cancelled = self
            .run
            .trials
            .iter()
            .filter(|t| t.rec.status == TrialStatus::Cancelled)
            .count();
        let mut copy = format!("{}/{} passed", self.stats.passed, self.stats.scored);
        if cancelled > 0 {
            copy.push_str(&format!(" · {cancelled} cancelled"));
        }
        copy
    }
}

fn is_oracle(r: &Run) -> bool {
    r.harness == "oracle" || r.model == "oracle"
}

#[derive(Default)]
struct Counts {
    unscored: usize,
    ineligible: usize,
    singles: usize,
}

fn run_label(run: &Run) -> String {
    let model = ui::short_model(&run.model);
    let model = if model.is_empty() { &run.name } else { model };
    let id = ui::short_id(&run.id);
    let suffix = id.get(id.len().saturating_sub(4)..).unwrap_or(id);
    format!("{model} #{suffix}")
}

// Keep traces and log buffers out of the filtered projection. Run::stats and all
// three small multiples consume the same records, including partially graded runs.
fn project<'a>(d: &'a Dataset, r: &'a Run, suite: Option<&str>) -> Cow<'a, Run> {
    let Some(suite) = suite else {
        return Cow::Borrowed(r);
    };
    let trials = r
        .trials
        .iter()
        .filter(|t| d.suite_of(&t.rec.task_id) == suite)
        .map(|t| Trial {
            rec: tb_core::TrialRecord {
                task_id: t.rec.task_id.clone(),
                status: t.rec.status,
                cost_usd: t.rec.cost_usd,
                agent_ms: t.wall_ms(),
                tokens_in: t.rec.tokens_in,
                tokens_out: t.rec.tokens_out,
                ..Default::default()
            },
            ..Default::default()
        })
        .collect();
    Cow::Owned(Run {
        id: r.id.clone(),
        name: r.name.clone(),
        model: r.model.clone(),
        harness: r.harness.clone(),
        status: r.status,
        k: r.k,
        started_unix: r.started_unix,
        trials,
        ..Default::default()
    })
}

fn items<'a>(d: &'a Dataset, st: &State) -> (Vec<Item<'a>>, Vec<Item<'a>>, Counts) {
    let mut counts = Counts::default();
    let all = d
        .runs
        .iter()
        .enumerate()
        .filter(|(_, r)| st.running || !r.live())
        .filter_map(|(index, r)| {
            let run = project(d, r, st.suite.as_deref());
            if st.suite.is_some() && run.trials.is_empty() {
                return None;
            }
            let stats = run.stats();
            if stats.scored == 0 {
                counts.unscored += 1;
                return None;
            }
            let label = run_label(r);
            let x = match st.x_axis {
                1 => stats.cost_usd,
                2 => stats.median_wall_ms as f64,
                3 => {
                    run.trials
                        .iter()
                        .map(|t| t.rec.tokens_in as f64 + t.rec.tokens_out as f64)
                        .sum::<f64>()
                        / stats.tasks.max(1) as f64
                }
                _ => stats.cost_per_task,
            };
            let Some(y) = (match st.y_axis {
                1 => stats.pass_at_k,
                2 => stats.pass_pow_k,
                _ => Some(stats.pass_at_1),
            }) else {
                counts.ineligible += 1;
                return None;
            };
            let measured_tasks = if st.y_axis == 0 {
                stats.tasks
            } else {
                stats.eligible_tasks
            };
            let total_tasks = run
                .trials
                .iter()
                .map(|t| &t.rec.task_id)
                .collect::<BTreeSet<_>>()
                .len();
            let ci = if !st.wilson {
                None
            } else if st.y_axis == 0 {
                Some(stats.wilson)
            } else {
                // A task is one any/all observation. With more than k trials
                // the combinatorial estimator isn't a binary observation.
                let k = u64::from(run.k.max(1));
                let mut counts = tally(&run);
                counts.retain(|_, (n, _)| *n >= k);
                counts.values().all(|&(n, _)| n == k).then(|| {
                    let successes = counts
                        .values()
                        .filter(|&&(n, c)| if st.y_axis == 1 { c > 0 } else { c == n })
                        .count();
                    let interval = wilson_ci_95(successes as u64, measured_tasks);
                    [interval.low, interval.high]
                })
            };
            Some(Item {
                index,
                run,
                stats,
                label,
                x,
                y,
                ci,
                total_tasks,
                measured_tasks,
            })
        });
    let (oracle, mut rest): (Vec<_>, Vec<_>) = all.partition(|i| !st.oracle && is_oracle(&i.run));
    // Never hide the whole dataset, or discard a one-task suite projection.
    if st.suite.is_none() && rest.iter().any(|i| i.stats.tasks > 1) {
        counts.singles = rest.iter().filter(|i| i.stats.tasks == 1).count();
        if !st.singles {
            rest.retain(|i| i.stats.tasks > 1);
        }
    }
    rest.sort_by(|a, b| a.x.total_cmp(&b.x).then(a.index.cmp(&b.index)));
    (rest, oracle, counts)
}

/// Where the highlight is in `rest`.
fn highlighted(s: &State, rest: &[Item]) -> Option<usize> {
    s.highlight
        .as_ref()
        .and_then(|id| rest.iter().position(|i| &i.run.id == id))
        .or_else(|| {
            rest.iter()
                .enumerate()
                .filter(|(_, i)| i.complete())
                .max_by(|a, b| a.1.y.total_cmp(&b.1.y).then(b.1.x.total_cmp(&a.1.x)))
                .map(|(at, _)| at)
                .or_else(|| (!rest.is_empty()).then_some(0))
        })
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
    let stacked = stacked(s.pane_w());
    let st = &mut s.pareto;
    if let Some(at) = st.picker {
        let options = suite_options(&s.data);
        let last = options.len() - 1;
        let to = match press {
            Press::Down | Press::Right | Press::Tab => (at + 1) % options.len(),
            Press::Up | Press::Left => {
                if at == 0 {
                    last
                } else {
                    (at - 1).min(last)
                }
            }
            Press::Home => 0,
            Press::End => last,
            Press::Esc | Press::Enter | Press::Char('o') => {
                if press == Press::Enter
                    && let Some(&o) = options.get(at)
                {
                    st.suite = (!o.is_empty()).then(|| o.to_owned());
                }
                if press == Press::Char('o') {
                    st.option = None;
                }
                st.picker = None;
                tx.blur();
                return true;
            }
            _ => return false,
        };
        st.picker = Some(to);
        tx.scroll_into_view_in("suite-list", format!("pareto-suite-option-{to}"));
        return true;
    }
    if press == Press::Char('o') || (press == Press::Esc && st.option.is_some()) {
        st.option = st.option.is_none().then_some(0);
        tx.blur();
        return true;
    }
    if let Some(i) = st.option {
        let cycle = |at: usize, n| {
            if press == Press::Left {
                (at + n - 1) % n
            } else {
                (at + 1) % n
            }
        };
        match press {
            Press::Tab | Press::Down => st.option = Some((i + 1) % 7),
            Press::Up => st.option = Some((i + 6) % 7),
            Press::Left | Press::Right | Press::Enter => match i {
                0 => st.x_axis = cycle(st.x_axis, X.len()),
                1 => st.y_axis = cycle(st.y_axis, Y.len()),
                2 => {
                    let at = suite_options(&s.data)
                        .iter()
                        .position(|&name| Some(name) == st.suite.as_deref())
                        .unwrap_or(0);
                    st.picker = Some(at);
                    tx.scroll_into_view_in("suite-list", format!("pareto-suite-option-{at}"));
                }
                3 => st.wilson = !st.wilson,
                4 => st.oracle = !st.oracle,
                5 => st.running = !st.running,
                _ => st.singles = !st.singles,
            },
            _ => return false,
        }
        tx.instant();
        return true;
    }
    if press == Press::Tab {
        let figures = ["hero", "reliability", "suites", "latency"];
        st.figure = (st.figure + 1) % if stacked { figures.len() } else { 2 };
        tx.scroll_into_view_in("pareto-scroll", figures[st.figure]);
        return true;
    }
    if press == Press::Esc && st.figure != 0 {
        st.figure = 0;
        tx.blur();
        tx.scroll_into_view_in("pareto-scroll", "hero");
        return true;
    }
    if press == Press::Char('s') {
        s.pareto.log = !s.pareto.log;
        tx.instant();
        return true;
    }
    let (rest, _, _) = items(&s.data, &s.pareto);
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
    if s.pareto.picker.is_some() {
        return vec![
            (&["j", "k"], "suite"),
            (&["Enter"], "choose"),
            (&["Esc"], "cancel"),
        ];
    }
    if s.pareto.option.is_some() {
        return vec![
            (&["Tab"], "next option"),
            (&["h", "l"], "adjust"),
            (&["Esc"], "close"),
        ];
    }
    vec![
        (&["←", "→"], "run by x"),
        (&["o"], "options"),
        (&["Tab"], "figures"),
        (&["\u{21b5}"], "open run"),
        (
            &["S"],
            if !s.pareto.log {
                "log scale"
            } else {
                "linear scale"
            },
        ),
    ]
}

fn stacked(width: f32) -> bool {
    width - 2. * ui::PAD - 2. * COL_GAP < 3. * COL_MIN
}

pub fn view(s: &App, p: Paint) -> El {
    let (pane_w, pane_h) = (s.pane_w(), s.pane_h());
    let (rest, oracle, counts) = items(&s.data, &s.pareto);
    let at = highlighted(&s.pareto, &rest);
    let tasks = rest
        .iter()
        .flat_map(|i| &i.run.trials)
        .filter(|t| t.scored())
        .map(|t| &t.rec.task_id)
        .collect::<BTreeSet<_>>()
        .len();
    let runs = rest.len();

    let mut context = format!(
        "{runs} {} · {tasks} {}",
        if runs == 1 { "run" } else { "runs" },
        if tasks == 1 { "task" } else { "tasks" },
    );
    if counts.unscored > 0 {
        context.push_str(&format!(" · {} unscored hidden", counts.unscored));
    }
    if counts.ineligible > 0 {
        context.push_str(&format!(" · {} below k hidden", counts.ineligible));
    }
    if counts.singles > 0 && !s.pareto.singles {
        context.push_str(&format!(" · {} single-task hidden", counts.singles));
    }
    if let Some(suite) = &s.pareto.suite {
        context.push_str(&format!(" · {suite}"));
    }
    let expanded = s.pareto.option.is_some();
    let actions = vec![
        ui::tactile(row(), p)
            .key("pareto-options")
            .role("button")
            .label("Plot options")
            .expanded(expanded)
            .h(28.)
            .pl(8.)
            .center_y()
            .gap(8.)
            .on_press(|s: &mut App, tx: &mut Tx| {
                on_key(s, Press::Char('o'), tx);
            })
            .child(ui::word(
                p,
                "Options",
                if expanded { p.accent() } else { p.text() },
            ))
            .child(ui::keys(p, "options-key", &["o"])),
    ];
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
            actions,
        ))
        .children(expanded.then(|| controls(s, p)))
        .children(s.pareto.picker.map(|at| suite_picker(s, p, at)))
        .child(ui::hrule(p));

    if rest.is_empty() {
        let running = s.data.runs.iter().any(Run::live);
        return root.child(
            col().w_full().grow(1.0).center().child(
                EmptyState::new(
                    "pareto-empty",
                    &icons::CHART,
                    if counts.ineligible > 0 {
                        "Not enough attempts for k"
                    } else {
                        "Nothing scored yet"
                    },
                )
                .description(if counts.ineligible > 0 {
                    "Select pass@1 or wait for k scored attempts on one task."
                } else if s
                    .data
                    .runs
                    .iter()
                    .any(|r| r.trials.iter().any(Trial::scored))
                {
                    "Try another suite or include oracle and running runs."
                } else if running {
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
    let avail = pane_h
        - ui::BAR_H
        - if !expanded {
            0.
        } else if pane_w < 1160. {
            85.
        } else {
            48.
        };
    let stacked = stacked(pane_w);
    let inset = ui::PAD;
    let gap = 28.0;
    let shown = &rest[window(rest.len(), at, ROWS_MAX)];
    // Reserve each run's two readings and the common axis before sizing the frontier.
    let min_small = HEAD + 18. + 38. * shown.len().max(5) as f32;
    let room = avail - gap - 2. * inset - p.hair.max(0.5);
    let hero_h = if stacked {
        (avail * 0.64).max(366.)
    } else {
        (avail * 0.64).min(room - min_small).max(366.)
    };
    let small_h = (room - hero_h).max(min_small);
    let small_w = if stacked {
        w
    } else {
        (w - 2.0 * COL_GAP) / 3.0
    };

    let plot = [small_w, small_h - HEAD];
    let hi = at.and_then(|a| rest.get(a)).map(|i| i.index);
    let reliability_key = if shown.len() < rest.len() {
        format!("{} of {} runs · @ any · ^ all", shown.len(), rest.len())
    } else {
        "pass@k any · pass^k all".to_owned()
    };
    let suite_key = (shown.len() > 1).then(|| {
        let live = p.accent();
        row()
            .center_y()
            .gap(6.0)
            .child(ui::dot(live, 6.0))
            .child(ui::word(p, "selected", live))
            .child(ui::dot(p.muted(), 4.0))
            .child(ui::word(p, "other runs", p.muted()))
    });
    // Off the axis, so the runs' rows stand level with the same runs' in Reliability.
    let reference = oracle
        .iter()
        .filter(|o| o.complete())
        .max_by_key(|o| o.run.started_unix)
        .map(|o| {
            ui::word(
                p,
                &format!("oracle median {}", ui::dur(o.stats.median_wall_ms)),
                p.muted(),
            )
        });
    let multiples = [
        ui::section(
            p,
            "reliability",
            "Reliability",
            Some(ui::word(p, &reliability_key, p.muted())),
            reliability(p, shown, hi, plot),
        ),
        ui::section(
            p,
            "suites",
            "By suite",
            suite_key,
            suites(&s.data, p, shown, hi, plot),
        ),
        ui::section(
            p,
            "latency",
            "Wall time",
            reference,
            latency(p, shown, hi, plot),
        ),
    ];
    let mut small = if stacked {
        col().gap(gap)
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
                    .pt(inset)
                    .pb(inset)
                    .gap(gap)
                    .child(hero(s, p, &rest, &oracle, at, [w, hero_h]))
                    .child(small.key("multiples").w_full()),
            ),
    ))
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
fn frontier(rest: &[Item]) -> Vec<usize> {
    let points: Vec<ParetoPoint> = rest
        .iter()
        .enumerate()
        .filter(|(_, i)| i.complete())
        .map(|(at, i)| ParetoPoint {
            id: at.to_string(),
            accuracy: i.y,
            cost_usd: Some(i.x),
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
    let hair = p.hair.max(0.5);
    let plot_h = h - HEAD;
    let (left, right, top, base) = (42.0, w - 14.0, 36.0, plot_h - 52.0);
    let y = |a: f64| base - a.clamp(0.0, 1.0) as f32 * (base - top);

    let drawn: Vec<_> = rest.iter().enumerate().collect();
    let costs: Vec<f64> = drawn.iter().map(|(_, i)| i.x).collect();
    let under = |i: &Item| {
        let mut line = format!("{:.2}  {}", i.y, s.pareto.format_x(i.x));
        if !i.complete() {
            let status = match i.run.status {
                RunStatus::Running if s.offline() => "was running",
                RunStatus::Completed => "partial",
                status => status.as_str(),
            };
            line.push_str(&format!("  {status} · {}", i.coverage()));
        }
        line
    };
    let label_w = |i: &Item| mono_w(&i.label, FIG).max(mono_w(&under(i), FIG));
    let room = drawn
        .iter()
        .max_by(|a, b| a.1.x.total_cmp(&b.1.x))
        .map_or(0.0, |(_, i)| label_w(i) + CLEAR + 4.0);
    let axis = cost_axis(&costs, !s.pareto.log, room, left + 10.0, right);
    let xy = |i: &Item| [axis.at(i.x), y(i.y)];
    let of = |ids: &[usize]| -> Vec<[f32; 2]> {
        ids.iter().filter_map(|&i| rest.get(i)).map(&xy).collect()
    };
    let on_solid = frontier(rest);
    let solid_line = steps(&of(&on_solid));
    let hi = at.and_then(|a| rest.get(a));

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
    let mut tick_edge = 0.0;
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
        let copy = if s.pareto.x_axis < 2 {
            tick_usd(*t)
        } else {
            s.pareto.format_x(*t)
        };
        let half = mono_w(&copy, FIG) / 2.0;
        let x = tx.min(w - half);
        let clash = hi.is_some_and(|i| {
            let reach = half + mono_w(&s.pareto.format_x(i.x), FIG) / 2.0 + 8.0;
            (xy(i)[0] - x).abs() < reach
        });
        if !clash && x - half >= tick_edge {
            marks.push(at_mid(p, copy, x, base + 11.0, FIG, p.muted()));
            tick_edge = x + half + 10.0;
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
        Y[s.pareto.y_axis],
        left + 10.0,
        top - 17.0,
        FIG,
        p.muted(),
    ));
    if let Some(o) = oracle
        .iter()
        .filter(|o| o.complete())
        .max_by_key(|o| o.run.started_unix)
    {
        let oy = y(o.y);
        shape = shape.line(
            [left + 10.0, oy],
            [right, oy],
            1.0,
            LineCap::Butt,
            p.muted(),
        );
        solid.push([left, oy - 1.0, right - left, 2.0]);
        let copy = format!("oracle {}", ui::rate(o.y));
        let copy_w = mono_w(&copy, FIG);
        solid.push([right - copy_w - 4.0, oy - 17.0, copy_w + 4.0, 16.0]);
        marks.push(at_right(p, copy, right, oy - 17.0, FIG, p.muted()));
    }

    if let Some(i) = hi {
        let [x, py] = xy(i);
        let ink = p.accent().alpha(0.6);
        shape = shape
            .line([left + 5.0, py], [x, py], hair, LineCap::Butt, ink)
            .line([x, py], [x, base + 5.0], hair, LineCap::Butt, ink);
        soft.push([left, py - 1.0, x - left, 2.0]);
        soft.push([x - 1.0, py, 2.0, base - py]);
        marks.push(at_right(
            p,
            format!("{:.2}", i.y),
            left - 6.0,
            py - 8.0,
            FIG,
            p.accent(),
        ));
        marks.push(at_mid(
            p,
            s.pareto.format_x(i.x),
            x,
            base + 11.0,
            FIG,
            p.accent(),
        ));
    }

    let chosen = |i: &Item| hi.is_some_and(|h| h.index == i.index);
    let ink_of = |n: usize, i: &Item| {
        if chosen(i) {
            p.accent()
        } else if on_solid.contains(&n) {
            p.text()
        } else {
            p.faint()
        }
    };
    let mut whiskers: Vec<Rect> = Vec::new();
    // Whiskers go under the frontier; their caps still show where a riser covers the stem.
    for (n, i) in &drawn {
        let x = xy(i)[0];
        let Some(interval) = i.ci else {
            continue;
        };
        let [lo, up] = interval.map(y);
        let ink = ink_of(*n, i).alpha(0.6);
        shape = if i.complete() {
            shape.line([x, lo], [x, up], 1.0, LineCap::Butt, ink)
        } else {
            dashed(shape, &[[x, lo], [x, up]], ink)
        };
        for end in [lo, up] {
            shape = shape.line([x - 3.0, end], [x + 3.0, end], 1.0, LineCap::Butt, ink);
        }
        whiskers.push([x - 9.0, up - 4.0, 18.0, lo - up + 8.0]);
    }
    if solid_line.len() > 1 {
        shape = shape.stroke(solid_line.clone(), 1.75, p.text());
    }
    for pair in solid_line.windows(2) {
        let [a, b] = [pair[0], pair[1]];
        soft.push([
            a[0].min(b[0]) - 2.0,
            a[1].min(b[1]) - 2.0,
            (a[0] - b[0]).abs() + 4.0,
            (a[1] - b[1]).abs() + 4.0,
        ]);
    }

    let mut pulses = Vec::new();
    // A selected point stays visible even when several runs coincide.
    let mut dots = drawn.clone();
    dots.sort_by_key(|(_, i)| chosen(i));
    for (n, i) in &dots {
        let [x, py] = xy(i);
        let ink = ink_of(*n, i);
        solid.push([x - 6.0, py - 6.0, 12.0, 12.0]);
        let r = if chosen(i) { 5.0 } else { 4.0 };
        shape = disc(shape, [x, py], r, ink);
        if !i.complete() {
            shape = disc(shape, [x, py], r - 1.5, p.spec.bg_window);
            if i.run.live() && !s.offline() {
                pulses.push(ui::live_dot(p.accent(), 3.0).absolute(x - 1.5, py - 1.5));
            }
        }
    }

    // Frontier runs are labelled first, then the rest, so crowding costs the least.
    let mut order: Vec<&(usize, &Item)> = drawn.iter().collect();
    order.sort_by_key(|(n, i)| (hi.is_none_or(|h| h.index != i.index), !on_solid.contains(n)));
    let extra = |i: &Item| (!i.complete()).then(|| i.attempts());
    let boxes: Vec<([f32; 2], [f32; 2])> = order
        .iter()
        .map(|(_, i)| {
            let (w, h) =
                extra(i).map_or((label_w(i), 2.), |s| (label_w(i).max(mono_w(&s, FIG)), 3.));
            (xy(i), [w, h * LINE])
        })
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
    for (((n, i), spot), (point, size)) in order.iter().zip(spots).zip(&boxes) {
        let Some([bx, by]) = spot else {
            continue;
        };
        let (name, figs) = if chosen(i) {
            (p.accent(), p.text())
        } else if on_solid.contains(n) {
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
            pick(p, col(), &i.run)
                .key(format!("label-{}", i.run.id))
                .absolute(bx, by)
                .w(size[0])
                .h(size[1])
                .child(
                    flush(col().w_full())
                        .child(line(i.label.clone(), name))
                        .child(line(under(i), figs))
                        .children(extra(i).map(|s| line(s, figs))),
                ),
        );
    }
    // The dots answer the pointer too, over a target larger than the mark.
    for (_, i) in &dots {
        let [x, py] = xy(i);
        marks.push(
            pick(p, el(), &i.run)
                .key(format!("dot-{}", i.run.id))
                .absolute(x - 10.0, py - 10.0)
                .size(20.0, 20.0)
                .radius(10.0),
        );
    }
    let copy = if let Some(best) = on_solid.last().and_then(|&n| rest.get(n)) {
        format!(
            "Completed frontier · {} · {} {} at {} · {}",
            best.label,
            Y[s.pareto.y_axis],
            ui::rate(best.y),
            s.pareto.format_x(best.x),
            best.coverage()
        )
    } else {
        "No completed runs · partial results are unranked".to_owned()
    };
    if mono_w(&copy, NOTE) + 120. <= w {
        marks.push(at_left(p, copy, left, base + 32., NOTE, p.text()));
    }
    marks.push(at_right(
        p,
        s.pareto.x_label(),
        right,
        base + 32.0,
        NOTE,
        p.muted(),
    ));

    let plot = el()
        .key("scatter")
        .role("img")
        .label(format!(
            "{} against {} for {} runs",
            Y[s.pareto.y_axis],
            s.pareto.x_label(),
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
    let readout = hi.and_then(|i| {
        let ci = if let Some([lo, up]) = i.ci {
            format!("  95% CI [{lo:.2}, {up:.2}]")
        } else {
            String::new()
        };
        let short = format!("{}  {}", i.label, i.attempts());
        let full = format!("{short}{ci}  median {}", ui::dur(i.stats.median_wall_ms));
        [full, short, i.label.clone()]
            .into_iter()
            .find(|r| mono_w(r, 11.5) + 270.0 <= w)
    });
    let trailing = row()
        .gap(20.0)
        .center_y()
        .children(readout.map(|r| ui::word(p, &r, p.accent())))
        .child(scale_words(p, !s.pareto.log));
    ui::section(
        p,
        "hero",
        &format!("{} vs {}", Y[s.pareto.y_axis], s.pareto.x_label()),
        Some(trailing),
        plot,
    )
}

/// A press highlights the run; pressing the highlighted run opens it.
fn pick(p: Paint, target: El, run: &Run) -> El {
    let id = run.id.clone();
    ui::tactile(target, p)
        .role("button")
        .label(format!("Highlight {} · {}", run.name, run.id))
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
        .label("Toggle log or linear scale")
        .h(24.0)
        .pl(6.0)
        .center_y()
        .gap(8.0)
        .on_press(|s: &mut App| s.pareto.log = !s.pareto.log)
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
    let k = u64::from(run.k.max(1));
    let full: Vec<(u64, u64)> = tally.into_values().filter(|t| t.0 >= k).collect();
    if full.is_empty() {
        return Vec::new();
    }
    (1..=k)
        .map(|k| {
            let (any, all) = full
                .iter()
                .filter_map(|&(n, c)| task_reliability(n, c, k))
                .fold((0., 0.), |(a, b), (x, y)| (a + x, b + y));
            (any / full.len() as f64, all / full.len() as f64)
        })
        .collect()
}

/// Room for the run names at the left of a small multiple.
fn name_w(items: &[Item], w: f32) -> f32 {
    let longest = items
        .iter()
        .map(|i| mono_w(&i.label, NOTE))
        .fold(0.0, f32::max);
    (longest + 12.0).min(w * 0.50)
}

fn name(p: Paint, i: &Item, chosen: bool, y: f32, w: f32) -> El {
    let ink = if chosen { p.accent() } else { p.muted() };
    let line = |s: &str| {
        text(s.to_owned())
            .font(ui::fig(p, NOTE))
            .color(ink)
            .truncate()
    };
    let content = match i.label.rsplit_once(' ') {
        Some((model, id)) if mono_w(&i.label, NOTE) > w - 8. => row()
            .w_full()
            .gap(6.)
            .child(line(model).shrink().min_w(0.))
            .child(line(id).nowrap()),
        _ => line(&i.label),
    };
    pick(p, row(), &i.run)
        .key(format!("name-{}", i.run.id))
        .absolute(0.0, y - 8.0)
        .w(w - 8.0)
        .h(32.0)
        .center_y()
        .child(content)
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

/// One strip per run: pass@k over pass^k, with the gap shaded.
fn reliability(p: Paint, items: &[Item], hi: Option<usize>, [w, h]: [f32; 2]) -> El {
    let hair = p.hair.max(0.5);
    let names = name_w(items, w);
    let most = items
        .iter()
        .map(|i| i.run.k.max(1))
        .max()
        .unwrap_or(1)
        .max(2);
    let readout = mono_w(&format!("pass@{most} 0.00"), NOTE);
    let x0 = names + 4.0;
    let x1 = (w - readout - 10.0).min(x0 + 168. * (most - 1) as f32);
    let base = h - 18.0;
    let pitch = base / items.len().max(1) as f32;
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
        let ink = if chosen { p.accent() } else { p.muted() };
        let c = curves(&i.run);
        let any: Vec<[f32; 2]> = c.iter().enumerate().map(|(k, c)| [x(k), y(c.0)]).collect();
        let all: Vec<[f32; 2]> = c.iter().enumerate().map(|(k, c)| [x(k), y(c.1)]).collect();
        let Some(&(at, pow)) = c.last() else {
            marks.push(at_left(
                p,
                format!("need k = {}", i.run.k),
                x0,
                mid - 8.0,
                NOTE,
                p.muted(),
            ));
            continue;
        };
        if c.len() == 1 {
            shape = disc(shape, [x(0), y(at)], 2.0, ink);
            marks.push(at_left(
                p,
                format!("pass@1 {at:.2}"),
                x0 + 8.0,
                mid - 8.0,
                NOTE,
                if chosen { p.accent() } else { p.text() },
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
        let half = ((yb - ya) / 2.0).max(8.5).min(pitch / 2.0 - 9.0);
        let centre = ((ya + yb) / 2.0).clamp(top + half + 3.5, foot - half - 3.5);
        let end = x(c.len() - 1) + 10.0;
        let figs = if chosen { p.accent() } else { p.text() };
        let k = c.len();
        for (op, value, y) in [('@', at, centre - half), ('^', pow, centre + half)] {
            let label = format!("pass{op}{k}");
            let value_x = end + mono_w(&label, NOTE) + NOTE * CELL;
            marks.push(at_left(p, label, end, y - 8.5, NOTE, ink));
            marks.push(at_left(
                p,
                format!("{value:.2}"),
                value_x,
                y - 8.5,
                NOTE,
                figs,
            ));
        }
    }
    // Keep both endpoints when the intermediate ticks would run together.
    marks.push(at_right(p, "k", x0 - 10.0, base + 2.0, NOTE, p.muted()));
    let last = most as usize - 1;
    let spacing = mono_w(&most.to_string(), NOTE) + 10.0;
    let intervals = ((x1 - x0) / spacing).floor().max(1.0) as usize;
    let stride = last.div_ceil(intervals);
    for k in (0..last)
        .step_by(stride)
        .filter(|&k| k == 0 || x1 - x(k) >= spacing)
        .chain([last])
    {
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
    let hair = p.hair.max(0.5);
    let rate = |i: &Item, suite: &str| {
        let (n, c) = tally(&i.run)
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
    names.retain(|name| {
        items.iter().any(|i| {
            i.run
                .trials
                .iter()
                .any(|t| d.suite_of(&t.rec.task_id) == *name)
        })
    });
    let longest = names.iter().map(|n| mono_w(n, NOTE)).fold(0.0, f32::max);
    let min_band = 8.0 + 6.0 * items.len().max(2) as f32;
    let h = h.max(min_band * names.len() as f32 + 18.0);
    let (x0, x1, base) = ((longest + 20.0).min(w * 0.42), w - 88.0, h - 18.0);
    let x = |a: f64| x0 + a as f32 * (x1 - x0);
    let band = base / names.len().max(1) as f32;
    let pitch = ((band - 8.0) / items.len().max(1) as f32).min(9.0);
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
            let ink = if chosen { p.accent() } else { p.muted() };

            shape = disc(shape, [x(a), y], if chosen { 3.0 } else { 2.0 }, ink);
            if chosen {
                let full = format!("{a:.2} {c:>2}/{n}");
                figure = (
                    if mono_w(&full, NOTE) + 10.0 <= w - x1 {
                        full
                    } else {
                        format!("{a:.2}")
                    },
                    p.accent(),
                );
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
        let y = (n as f32 + 0.5) * pitch;
        let chosen = hi == Some(i.index);
        marks.push(name(p, i, chosen, y - 8.0, names));
        let (Some(&first), Some(&last)) = (t.first(), t.last()) else {
            marks.push(at_right(p, "\u{2013}", w, y - 8.0, NOTE, p.faint()));
            continue;
        };
        let ink = if chosen { p.accent() } else { p.muted() };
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
        let figs = if chosen { p.accent() } else { p.text() };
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
    fn sparse_runs_are_counted_and_single_task_runs_can_be_restored() {
        let mut d = crate::demo::dataset();
        let mut st = State::default();
        d.runs[0].trials.clear();
        d.runs[1].trials.truncate(1);
        for r in &mut d.runs {
            r.model = "provider/same-latest".to_owned();
        }
        let (rest, _, counts) = items(&d, &st);
        assert_eq!((counts.unscored, counts.singles), (1, 1));
        assert!(rest.iter().all(|i| i.stats.tasks > 1));
        assert!(rest.iter().all(|i| i.label.starts_with("same #")));
        st.singles = true;
        let (shown, _, _) = items(&d, &st);
        assert_eq!(shown.len(), rest.len() + 1);
        d.runs.truncate(2);
        let (only, _, _) = items(&d, &State::default());
        assert_eq!(only.len(), 1);
        assert_eq!(only[0].label, "same #0418");
    }

    #[test]
    fn partial_runs_never_displace_completed_results() {
        let mut d = crate::demo::messy();
        let st = State::default();
        let (rest, _, _) = items(&d, &st);
        let best = highlighted(&st, &rest).unwrap();
        assert_eq!(frontier(&rest), vec![best]);
        assert_eq!(rest[best].label, "deepseek-flash #554d");
        let cancelled = rest.iter().find(|i| i.index == 2).unwrap();
        assert_eq!(cancelled.coverage(), "8/17 tasks");
        assert_eq!(cancelled.attempts(), "20/21 passed · 30 cancelled");
        assert!(!cancelled.complete());
        d.runs
            .retain(|r| r.live() || r.status == RunStatus::Cancelled);
        let (partial, _, _) = items(&d, &st);
        assert!(frontier(&partial).is_empty());
        for run in &mut d.runs {
            run.k = 4;
            assert!(curves(run).is_empty());
        }
        let (hidden, _, counts) = items(&d, &State { y_axis: 2, ..st });
        assert!(hidden.is_empty());
        assert_eq!(counts.ineligible, 2);
    }

    #[test]
    fn the_frontier_climbs_and_leaves_the_oracle_out() {
        let d = crate::demo::dataset();
        let (rest, oracle, _) = items(&d, &State::default());
        assert_eq!(oracle.len(), 1);
        assert_eq!(rest.len() + oracle.len(), d.runs.len());
        let on = frontier(&rest);
        assert!(!on.is_empty());
        for pair in on.windows(2) {
            assert!(rest[pair[0]].stats.pass_at_1 < rest[pair[1]].stats.pass_at_1);
            assert!(rest[pair[0]].stats.cost_per_task < rest[pair[1]].stats.cost_per_task);
        }
        assert!(on.iter().all(|&i| !rest[i].run.live()));
    }

    #[test]
    fn keyboard_options_reach_every_filter_and_cancel_the_suite_list() {
        use Press::*;
        let mut s = App::demo();
        let mut tx = Tx::default();
        for key in [
            Char('o'),
            Right,
            Tab,
            Enter,
            Down,
            Enter,
            Down,
            Esc,
            Enter,
            Down,
            Enter,
            Tab,
            Enter,
            Down,
            Left,
            Tab,
            Right,
            Tab,
            Enter,
            Esc,
        ] {
            assert!(on_key(&mut s, key, &mut tx), "{key:?}");
        }
        let st = &s.pareto;
        assert!(st.option.is_none() && st.picker.is_none());
        assert_eq!((st.x_axis, st.y_axis), (1, 1));
        assert!(st.suite.is_some() && !st.wilson && st.oracle && !st.running && st.singles);
        assert!(on_key(&mut s, Tab, &mut tx));
        assert_eq!(s.pareto.figure, 1);
        assert!(on_key(&mut s, Esc, &mut tx));
        assert_eq!(s.pareto.figure, 0);
    }

    #[test]
    fn figure_headers_match_their_plots_and_outer_gutters() {
        for size in [(720., 540.), (1280., 820.), (1440., 900.)] {
            let mut app = App::demo();
            app.view = View::Pareto;
            let mut rt = rune::Runtime::new(app, crate::app::view, size, rune::Env::new(true, 1.));
            rt.frame(0.);
            rt.frame(0.2);
            let els = rt.elements();
            let rect = |key: &str| {
                els.iter()
                    .find(|e| e.key.as_deref() == Some(key))
                    .unwrap_or_else(|| panic!("{key} missing"))
                    .rect
            };
            let bounds = rect("pareto-head");
            for (section, plot) in [
                ("hero", "scatter"),
                ("reliability", "reliability-plot"),
                ("suites", "suites-plot"),
                ("latency", "latency-plot"),
            ] {
                let h = rect(section);
                let body = rect(plot);
                assert_eq!((h[0], h[2]), (body[0], body[2]), "{section} at {size:?}");
            }
            assert_eq!(rect("hero")[0], bounds[0] + ui::PAD);
            assert_eq!(rect("reliability")[0], bounds[0] + ui::PAD);
            let last = rect("latency");
            assert!((last[0] + last[2] - bounds[0] - bounds[2] + ui::PAD).abs() < 0.1);
        }
    }

    #[test]
    fn controls_update_the_projected_runs() {
        let mut app = App::demo();
        app.view = View::Pareto;
        let mut rt = rune::Runtime::new(
            app,
            crate::app::view,
            crate::app::WINDOW,
            rune::Env::new(true, 1.),
        );
        rt.frame(0.);
        for key in [
            "pareto-options",
            "pareto-x-2",
            "pareto-y-1",
            "Wilson",
            "Oracle",
            "Running",
            "pareto-suite-trigger",
            "pareto-suite-option-1",
        ] {
            rt.click(key);
            rt.frame(0.2);
        }
        let st = &rt.state.pareto;
        assert_eq!((st.x_axis, st.y_axis), (2, 1));
        assert!(st.suite.is_some() && st.oracle && !st.running && !st.wilson);
        let (shown, reference, _) = items(&rt.state.data, st);
        assert!(reference.is_empty() && !shown.is_empty());
        assert!(shown.iter().all(|i| i.ci.is_none() && !i.run.live()));
    }

    #[test]
    fn suite_projection_recomputes_both_axes_and_preserves_the_source_index() {
        let mut d = crate::demo::dataset();
        let source = d
            .runs
            .iter()
            .position(|r| !r.live() && !is_oracle(r))
            .unwrap();
        let suite = d.suite_of(&d.runs[source].trials[0].rec.task_id).to_owned();
        d.runs[source].trials[0].rec.tokens_in = 12345;
        let mut expected = d.runs[source].clone();
        expected
            .trials
            .retain(|t| d.suite_of(&t.rec.task_id) == suite);
        assert!(expected.trials.len() < d.runs[source].trials.len());
        let stats = expected.stats();
        let tokens: u64 = expected
            .trials
            .iter()
            .map(|t| t.rec.tokens_in + t.rec.tokens_out)
            .sum();
        let mut st = State {
            suite: Some(suite),
            running: false,
            oracle: true,
            ..State::default()
        };
        assert!(st.log);
        for (x, value) in [
            stats.cost_per_task,
            stats.cost_usd,
            stats.median_wall_ms as f64,
            tokens as f64 / stats.tasks as f64,
        ]
        .into_iter()
        .enumerate()
        {
            st.x_axis = x;
            for (y, rate) in [
                stats.pass_at_1,
                stats.pass_at_k.unwrap(),
                stats.pass_pow_k.unwrap(),
            ]
            .into_iter()
            .enumerate()
            {
                st.y_axis = y;
                let (shown, reference, _) = items(&d, &st);
                assert!(reference.is_empty());
                assert!(shown.iter().any(|i| is_oracle(&i.run)));
                assert!(shown.iter().all(|i| !i.run.live()));
                let point = shown.iter().find(|i| i.index == source).unwrap();
                assert_eq!((point.x, point.y), (value, rate));
                let [lo, hi] = point.ci.unwrap();
                assert!(lo <= rate && hi >= rate);
                assert_eq!(curves(&point.run), curves(&expected));
            }
        }
    }

    #[test]
    fn curves_part_and_agree_with_the_run() {
        let d = crate::demo::dataset();
        for r in d.runs.iter().filter(|r| !r.live()) {
            let c = curves(r);
            assert_eq!(c.len(), r.k as usize);
            assert!(c.windows(2).all(|w| w[0].0 <= w[1].0 && w[0].1 >= w[1].1));
            let (last, s) = (c[c.len() - 1], r.stats());
            assert!(
                (last.0 - s.pass_at_k.unwrap()).abs() < 1e-9
                    && (last.1 - s.pass_pow_k.unwrap()).abs() < 1e-9
            );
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
                s.pareto.log = !linear;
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
