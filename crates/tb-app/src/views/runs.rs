//! Runs & Matrix: the run rail, the selected run in three figures, and the model x task
//! heat-grid. Every cell is one run's attempts at one task; Enter on it opens the trace.

use rune::{El, GrowthSpec, ScrollSpec, Tx, col, el, row, text};
use rune_ui::{Button, ConfirmButton, Paint, interact, ornament};
use tb_core::RunStatus;

use super::Hint;
use crate::app::{App, Press};
use crate::data::{Cell, Run};
use crate::theme::verdict;
use crate::ui;

mod controls;
use controls::{Filters, Projection};

/// Which half of the workspace the arrows move in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pane {
    #[default]
    Rail,
    Matrix,
}

#[derive(Default)]
pub struct State {
    /// The selected run: the rail's row and the matrix's column.
    pub run: usize,
    /// The matrix cursor's row, as an index into `Dataset::matrix_tasks`.
    pub task: usize,
    pub pane: Pane,
    /// pass@1, pass@k, pass^k, cost, wall.
    pub metric: usize,
    filters: Filters,
    sort: usize,
    sort_picker: rune_ui::PickerState,
}

const RAIL_W: f32 = 268.0;
const RAIL_ROW: f32 = 50.0;
/// Room for a 31-character task id in 12 pt mono, and a gutter.
const TASK_W: f32 = 232.0;
const CELL_H: f32 = 28.0;
const CELL_GAP: f32 = 3.0;
const HEAD_H: f32 = 62.0;
const FOOT_H: f32 = 34.0;
const SUITE_H: f32 = 21.0;
const MARGIN_W: f32 = 66.0;
const METER_W: f32 = 24.0;
const COL_PASS: f32 = 38.0;

/// Under this pane width the rail gives its room to the matrix.
const NARROW: f32 = 980.0;

fn narrow(s: &App) -> bool {
    s.pane_w() < NARROW
}

fn main_w(s: &App) -> f32 {
    s.pane_w() - if narrow(s) { 0.0 } else { RAIL_W + 1.0 }
}

/// The task column gives way only when the cells would be too narrow to hold their figures.
fn task_w(s: &App) -> f32 {
    if main_w(s) < 800.0 { 176.0 } else { TASK_W }
}

/// Width of one run's column in the matrix.
fn cell_w(s: &App, count: usize) -> f32 {
    let n = count.max(1) as f32;
    let room = main_w(s) - 2.0 * ui::PAD - task_w(s) - MARGIN_W - CELL_GAP;
    (room / n - CELL_GAP).max(0.0)
}

/// Whether another run goes by the same name, so a name alone does not say which is meant.
pub fn namesake(s: &App, run: &Run) -> bool {
    s.data
        .runs
        .iter()
        .any(|r| r.id != run.id && r.name == run.name)
}

/// Use the same suffix in both panes, extending it when two ids share a tail.
fn suffix<'a>(s: &App, run: &'a Run) -> &'a str {
    run.id
        .char_indices()
        .rev()
        .skip(3)
        .map(|(i, _)| &run.id[i..])
        .find(|tail| {
            !s.data
                .runs
                .iter()
                .any(|r| r.id != run.id && r.id.ends_with(tail))
        })
        .unwrap_or(&run.id)
}

fn suffix_mark(s: &App, p: Paint, run: &Run, compact: bool) -> El {
    let sep = if compact { "·" } else { " · " };
    text(format!("{sep}{}", suffix(s, run)))
        .font(ui::fig(p, 11.0))
        .color(p.muted())
        .nowrap()
}

/// The end of a run's id beside its name, where the name is shared.
pub fn id_mark(s: &App, p: Paint, run: &Run) -> Option<El> {
    namesake(s, run).then(|| ui::word(p, ui::short_id(&run.id), p.muted()))
}

pub fn view(s: &App, p: Paint) -> El {
    let grid = Projection::new(s);
    let mut layer = Vec::new();
    let mut r = row().key("runs").w_full().h_full().min_h(0.0);
    if !narrow(s) {
        r = r.child(rail(s, p, &grid)).child(ui::vrule(p));
    }
    r.child(main(s, p, &grid, &mut layer)).children(layer)
}

fn status_mark(p: Paint, run: &Run, stale: bool) -> El {
    let v = verdict(p);
    let slot = |mark: El| row().w(16.0).h(16.0).center().child(mark);
    match run.status {
        RunStatus::Running => slot(ui::run_dot(p, stale, 7.0)),
        RunStatus::Queued => slot(el().size(7.0, 7.0).radius(3.5).border(1.0, p.faint())),
        RunStatus::Completed => slot(ui::dot(p.faint(), 5.0)),
        RunStatus::Failed => slot(ui::dot(v.fail, 7.0)),
        RunStatus::Cancelled => slot(ui::dot(v.warn, 7.0)),
    }
}

fn rail(s: &App, p: Paint, grid: &Projection) -> El {
    let n = grid.columns.len();
    let live = grid
        .columns
        .iter()
        .filter(|&&i| s.data.runs[i].live())
        .count();
    let ids = grid.columns.clone();
    let rows = ids.clone();
    let context = if live > 0 {
        let was = if s.offline() { "was " } else { "" };
        format!("{n} · {live} {was}running")
    } else {
        n.to_string()
    };
    col()
        .key("rail")
        .w(RAIL_W)
        .h_full()
        .min_h(0.0)
        .child(ui::header(p, "rail-title", "Runs", &context, vec![]))
        .child(ui::hrule(p))
        .child(el().h(8.0))
        .child(ui::scroller(
            p,
            col()
                .key("rail-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(
                    col()
                        .key("rail-rows")
                        .w_full()
                        .instant_changes()
                        .growth(GrowthSpec::default())
                        .virtual_rows(
                            n,
                            RAIL_ROW,
                            move |s: &App, i| format!("run-{}", s.data.runs[ids[i]].id).into(),
                            move |s: &App, i| rail_row(s, p, rows[i]),
                        ),
                ),
        ))
}

fn run_help(s: &App, run: &Run) -> String {
    format!(
        "{} · {} · {} ago",
        run.name,
        run.id,
        ui::age(s.data.now_unix, run.started_unix)
    )
}

fn rail_row(s: &App, p: Paint, i: usize) -> El {
    let run = &s.data.runs[i];
    let on = s.runs.run == i;
    let st = run.stats();
    let (on_ink, on_muted) = ornament::selected_inks(p);
    let ink = if on { on_ink } else { p.text() };
    let muted = if on { on_muted } else { p.muted() };
    let age = ui::age(s.data.now_unix, run.started_unix);
    let cost = ui::usd(st.cost_usd);
    let id = run.id.clone();
    let mut r = row()
        .key(format!("run-{}", run.id))
        .w_full()
        .h(RAIL_ROW)
        .pl(ui::PAD - 4.0)
        .pr(ui::PAD)
        .gap(8.0)
        .center_y();
    r = if on {
        ornament::selected(r, p, 0.0)
    } else {
        interact::hover_row(r, p, 0.0)
    };
    r.press(p.k.c.pressed)
        .role("row")
        .label(format!("{} {} · {cost} · {age} ago", run.id, run.name))
        .help(run_help(s, run))
        .on_press(move |s: &mut App| {
            if let Some(i) = s.data.run_index(&id) {
                s.select_run(i);
                s.runs.pane = Pane::Rail;
            }
        })
        .child(status_mark(p, run, s.offline()))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(
                    row()
                        .w_full()
                        .items_baseline()
                        .child(
                            text(run.name.clone())
                                .font(if on { p.strong() } else { p.row_title() })
                                .color(ink)
                                .truncate()
                                .shrink()
                                .min_w(0.0),
                        )
                        .children(namesake(s, run).then(|| suffix_mark(s, p, run, false))),
                )
                .child(
                    text(format!("{cost} · {age} ago"))
                        .font(ui::fig(p, 11.0))
                        .color(muted)
                        .truncate(),
                ),
        )
        .child(
            row().w(COL_PASS).justify_end().child(
                text(if st.scored == 0 {
                    "–".to_owned()
                } else {
                    ui::pct(st.pass_at_1)
                })
                .font(ui::fig_strong(p, 12.0))
                .color(muted)
                .nowrap(),
            ),
        )
}

fn main(s: &App, p: Paint, grid: &Projection, layer: &mut Vec<El>) -> El {
    let toolbar = controls::toolbar(s, p, layer);
    let main = col()
        .key("runs-main")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .min_h(0.0);
    if !grid.columns.contains(&s.runs.run) {
        // Keep the search field in place when a keystroke removes the last match.
        let (message, action) = match grid.columns.first() {
            None => (
                "No runs match these filters",
                controls::reset(p).key("empty-reset"),
            ),
            Some(&first) => (
                "Selected run no longer matches",
                Button::new("Select first match")
                    .on_press(move |s: &mut App| s.select_run(first))
                    .build(p),
            ),
        };
        return main
            .child(ui::header(p, "run-head", "Runs", "", vec![]))
            .child(ui::hrule(p))
            .child(
                row()
                    .h(STRIP_H)
                    .px(ui::PAD)
                    .gap(12.0)
                    .center_y()
                    .child(ui::word(p, message, p.muted()))
                    .child(action),
            )
            .child(ui::hrule(p))
            .child(toolbar);
    }
    let run = &s.data.runs[s.runs.run];
    let st = run.stats();
    let mut facts = vec![
        format!("{} total", ui::usd(st.cost_usd)),
        format!("{} ago", ui::age(s.data.now_unix, run.started_unix)),
    ];
    if namesake(s, run) {
        facts.push(suffix(s, run).to_owned());
    }
    let mut actions = Vec::new();
    if narrow(s) && grid.columns.len() > 1 {
        actions.push(switcher(s, p, &grid.columns));
    }
    if run.live() && main_w(s) >= 800.0 {
        actions.push(
            row()
                .gap(7.0)
                .center_y()
                .child(ui::run_dot(p, s.offline(), 6.0))
                .child(
                    text(format!("{}/{} trials", st.scored, st.trials))
                        .font(ui::fig(p, 11.5))
                        .color(p.muted())
                        .nowrap(),
                ),
        );
    }
    if run.live() {
        actions.push(
            ConfirmButton::new("cancel-run", "Cancel run", s.cancel, |s: &mut App| {
                &mut s.cancel
            })
            .confirm_label("Press x to cancel")
            .danger_at_rest(true)
            .disabled(s.offline())
            .on_confirm(|s: &mut App, tx: &mut Tx| s.cancel_selected(tx))
            .build(p),
        );
    }
    if s.data.previous_of(s.runs.run).is_some() {
        actions.push(
            Button::new("Compare")
                .key("compare")
                .help("Against the previous run on this model")
                .on_press_tx(|s: &mut App, tx: &mut Tx| s.compare_previous(tx))
                .build(p),
        );
    }

    let none = st.scored == 0;
    let dash = |v: String| if none { "–".to_owned() } else { v };
    let strip = ui::stat_strip(
        p,
        "summary",
        vec![
            ui::stat(
                p,
                "s-pass1",
                "pass@1",
                &dash(format!("{:.2}", st.pass_at_1)),
                "",
                &dash(format!(
                    "Wilson 95% CI {:.2}–{:.2} · pass^{} {:.2}",
                    st.wilson[0], st.wilson[1], run.k, st.pass_pow_k
                )),
            )
            .min_w(264.0),
            ui::stat(
                p,
                "s-cost",
                "cost/task",
                &dash(ui::usd(st.cost_per_task)),
                "",
                "",
            ),
            ui::stat(
                p,
                "s-wall",
                "median wall",
                &dash(ui::dur(st.median_wall_ms)),
                "",
                "",
            ),
        ],
    );

    main.child(ui::header_with(
        p,
        "run-head",
        &run.name,
        ui::facts(p, &facts),
        actions,
    ))
    .child(ui::hrule(p))
    .child(
        row()
            .w_full()
            .h(STRIP_H)
            .px(ui::PAD)
            .center_y()
            .child(strip),
    )
    .child(ui::hrule(p))
    .child(toolbar)
    .child(matrix(s, p, grid))
}

const STRIP_H: f32 = 88.0;

/// Steps through the runs by hand where there is no room for the rail that lists them.
fn switcher(s: &App, p: Paint, columns: &[usize]) -> El {
    let n = columns.len();
    let at = columns
        .iter()
        .position(|&i| i == s.runs.run)
        .unwrap_or_default();
    let arrow = |key: &str, glyph: &str, said: &str, to: Option<usize>| {
        let b = row()
            .key(key.to_owned())
            .role("button")
            .label(said.to_owned())
            .size(24.0, 24.0)
            .center()
            .child(
                text(glyph.to_owned())
                    .font(ui::fig(p, 13.0))
                    .color(if to.is_some() { p.text() } else { p.faint() })
                    .nowrap(),
            );
        match to {
            Some(to) => ui::tactile(b, p).on_press(move |s: &mut App| s.select_run(to)),
            None => b.disabled(true),
        }
    };
    row()
        .key("run-switcher")
        .role("group")
        .label("Pick a run")
        .h(28.0)
        .px(2.0)
        .center_y()
        .border(p.hair.max(0.5), p.spec.border_strong)
        .radius(p.m.radii.sm)
        .child(arrow(
            "run-prev",
            "\u{2190}",
            "Newer run",
            at.checked_sub(1).map(|i| columns[i]),
        ))
        .child(
            text(format!("run {}/{n}", at + 1))
                .font(ui::fig(p, 11.5))
                .color(p.muted())
                .nowrap(),
        )
        .child(arrow(
            "run-next",
            "\u{2192}",
            "Older run",
            columns.get(at + 1).copied(),
        ))
}

/// A harness in few enough letters to stand under its model.
fn harness_short(h: &str) -> &str {
    match h {
        "claude-code" => "claude",
        h => h,
    }
}

/// A model's name on as many lines as its column needs, two at most, broken after a hyphen.
fn name_lines(model: &str, width: f32) -> Vec<String> {
    // Inter at 11.5 pt averages under 6.4 points a letter in these names.
    let fits = (width / 6.4).floor() as usize;
    if model.chars().count() <= fits {
        return vec![model.to_owned()];
    }
    let at = model
        .rmatch_indices('-')
        .map(|(i, _)| i + 1)
        .find(|&i| i <= fits && i < model.len());
    match at {
        Some(i) => vec![model[..i].to_owned(), model[i..].to_owned()],
        None => vec![model.to_owned()],
    }
}

fn matrix(s: &App, p: Paint, grid: &Projection) -> El {
    let tasks = &grid.rows;
    let runs = &s.data.runs;
    let in_matrix = s.runs.pane == Pane::Matrix || narrow(s);

    // The selected model is underlined.
    let width = cell_w(s, grid.columns.len());
    let mut head = row()
        .key("matrix-head")
        .w_full()
        .h(HEAD_H)
        .px(ui::PAD)
        .gap(CELL_GAP)
        .items_end()
        .child(
            row()
                .w(task_w(s))
                .pb(7.0)
                .child(ui::eyebrow(p, "task \u{00d7} model")),
        );
    for &ci in &grid.columns {
        let run = &runs[ci];
        let on = ci == s.runs.run;
        let repeated = runs
            .iter()
            .any(|r| r.id != run.id && r.model == run.model && r.harness == run.harness);
        let names = name_lines(&run.model, width).into_iter().map(|line| {
            text(line)
                .font(ui::sans(p, 11.5, if on { 600.0 } else { 450.0 }).lh(14.0))
                .color(if on { p.text() } else { p.muted() })
                .truncate()
                .max_w_full()
        });
        head = head.child(
            ui::tactile(col(), p)
                .key(format!("mhead-{}", run.id))
                .grow(1.0)
                .flex_basis(0.0)
                .min_w(0.0)
                .pb(6.0)
                .gap(1.0)
                .items_center()
                .border_sides(
                    [0.0, 0.0, if on { 2.0 } else { 0.0 }, 0.0],
                    if on { p.accent() } else { p.spec.border },
                )
                .role("button")
                .label(format!("Select {} {}", run.name, run.id))
                .help(run_help(s, run))
                .on_press(move |s: &mut App| s.select_run(ci))
                .children(names)
                .child(
                    row()
                        .max_w_full()
                        .items_baseline()
                        .child(
                            text(harness_short(&run.harness).to_owned())
                                .font(ui::fig(p, 11.0))
                                .color(p.muted())
                                .truncate()
                                .shrink()
                                .min_w(0.0),
                        )
                        .children(repeated.then(|| suffix_mark(s, p, run, width < 84.0))),
                ),
        );
    }
    head = head.child(
        row()
            .w(MARGIN_W)
            .pb(7.0)
            .justify_end()
            // The oracle is the ceiling, not a contender: it is in no figure of this column.
            .child(ui::eyebrow(
                p,
                if grid.columns.iter().any(|&i| runs[i].harness == "oracle") {
                    "ex oracle"
                } else {
                    "all runs"
                },
            )),
    );

    let mut rows = col()
        .key("matrix-rows")
        .w_full()
        .px(ui::PAD)
        .pb(6.0)
        .gap(CELL_GAP)
        .instant_changes();
    let mut suite = "";
    // Where each row ends, so the viewport can be cut between two of them.
    let (mut foot_at, mut feet) = (0.0, Vec::with_capacity(tasks.len()));
    let ceiling = if matches!(s.runs.metric, 3 | 4) {
        tasks
            .iter()
            .flat_map(|(_, task)| {
                grid.columns.iter().filter_map(move |&i| {
                    let run = &runs[i];
                    measure(s.runs.metric, run, task, run.cell(task))
                })
            })
            .fold(0.0, f64::max)
    } else {
        1.0
    };
    for (ti, task) in tasks {
        let this = s.data.suite_of(task);
        if s.runs.sort == 0 && this != suite {
            suite = this;
            let above = if feet.is_empty() { 2.0 } else { 6.0 };
            foot_at += above + SUITE_H + CELL_GAP;
            rows = rows.child(
                row()
                    .key(format!("suite-{this}"))
                    .w_full()
                    .h(SUITE_H)
                    .mt(above)
                    .gap(10.0)
                    .center_y()
                    .child(ui::eyebrow(p, this))
                    .child(row().grow(1.0).child(ui::hrule(p))),
            );
        }
        foot_at += CELL_H;
        feet.push(foot_at + CELL_GAP);
        foot_at += CELL_GAP;
        rows = rows.child(task_row(s, p, *ti, task, in_matrix, &grid.columns, ceiling));
    }

    // Column feet: each run's attempts passed, so a column can be read without the rail.
    let mut foot = row()
        .key("matrix-foot")
        .w_full()
        .h(FOOT_H)
        .px(ui::PAD)
        .gap(CELL_GAP)
        .center_y()
        .child(row().w(task_w(s)).child(ui::eyebrow(p, "attempts passed")));
    let (mut passed, mut scored) = (0, 0);
    for &ci in &grid.columns {
        let run = &runs[ci];
        let st = run.stats();
        if run.harness != "oracle" {
            passed += st.passed;
            scored += st.scored;
        }
        foot = foot.child(
            row()
                .grow(1.0)
                .flex_basis(0.0)
                .min_w(0.0)
                .justify_center()
                .child(
                    text(format!("{}/{}", st.passed, st.scored))
                        .font(ui::fig(p, 11.5))
                        .color(p.muted())
                        .nowrap(),
                ),
        );
    }
    // The margin's own total, over the runs the margin counts.
    foot = foot.child(
        row()
            .key("foot-all")
            .w(MARGIN_W)
            .justify_end()
            .child(ui::word(p, &format!("{passed}/{scored}"), p.text())),
    );
    let room = s.pane_h() - ui::BAR_H - STRIP_H - HEAD_H - FOOT_H - controls::height(s) - 3.0;

    col()
        .key("matrix")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(head)
        .child(ui::scroller(
            p,
            col()
                .key("matrix-scroll")
                .w_full()
                .h(ui::whole_rows(&feet, 0.0..0.0, room.max(CELL_H)))
                .shrink()
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(rows),
        ))
        .child(el().grow(1.0))
        .child(ui::hrule(p))
        .child(foot)
}

fn measure(metric: usize, run: &Run, task: &str, c: Cell) -> Option<f64> {
    if c.scored == 0 {
        return None;
    }
    let n = u64::from(c.scored);
    let passed = u64::from(c.passes);
    let k = u64::from(run.k.max(1)).min(n);
    match metric {
        1 => tb_core::pass_at_k(n, passed, k),
        2 => tb_core::pass_pow_k(n, passed, k),
        3 => Some(c.cost_usd),
        4 => {
            let mut walls: Vec<_> = run
                .trials_for(task)
                .filter(|(_, t)| t.scored())
                .map(|(_, t)| t.wall_ms())
                .collect();
            walls.sort_unstable();
            walls.get(walls.len() / 2).map(|&ms| ms as f64)
        }
        _ => c.rate(),
    }
}

fn figure(metric: usize, v: f64) -> String {
    match metric {
        3 => ui::usd(v),
        4 => ui::dur(v.round() as u64),
        _ => ui::rate(v),
    }
}

fn task_row(
    s: &App,
    p: Paint,
    ti: usize,
    task: &str,
    in_matrix: bool,
    columns: &[usize],
    ceiling: f64,
) -> El {
    let cursor_row = s.runs.task == ti;
    let mut r = row()
        .key(format!("mrow-{task}"))
        .w_full()
        .h(CELL_H)
        .gap(CELL_GAP)
        .center_y()
        .child(
            row().w(task_w(s)).pr(6.0).child(
                text(task.to_owned())
                    .font(ui::fig(p, 12.0))
                    .color(if cursor_row && in_matrix {
                        p.text()
                    } else {
                        p.muted()
                    })
                    .truncate(),
            ),
        );
    // Pool attempts for pass@1, average the per-run estimates for the other metrics.
    let (mut total, mut weight) = (0.0, 0.0);
    for &ci in columns {
        let run = &s.data.runs[ci];
        let c = run.cell(task);
        let value = measure(s.runs.metric, run, task, c);
        if run.harness != "oracle"
            && let Some(v) = value
        {
            let w = if s.runs.metric == 0 {
                f64::from(c.scored)
            } else {
                1.0
            };
            total += v * w;
            weight += w;
        }
        r = r.child(cell(s, p, ti, ci, task, c, (value, ceiling, in_matrix)));
    }
    let overall = (weight > 0.0).then(|| total / weight);
    let quantitative = matches!(s.runs.metric, 3 | 4);
    r.child(
        row()
            .w(MARGIN_W)
            .gap(8.0)
            .justify_end()
            .center_y()
            .child(match overall.filter(|_| !quantitative) {
                Some(v) => ui::meter(p, v, METER_W, 3.0, p.muted()),
                None => el(),
            })
            .child(
                row()
                    .w(if quantitative { MARGIN_W } else { 30.0 })
                    .justify_end()
                    .child(
                        text(overall.map_or_else(
                            || "–".to_owned(),
                            |v| {
                                if quantitative {
                                    figure(s.runs.metric, v)
                                } else {
                                    ui::mean_rate(v)
                                }
                            },
                        ))
                        .font(ui::fig(p, 11.5))
                        .color(p.muted())
                        .nowrap(),
                    ),
            ),
    )
}

fn cell(
    s: &App,
    p: Paint,
    ti: usize,
    ci: usize,
    task: &str,
    c: Cell,
    reading: (Option<f64>, f64, bool),
) -> El {
    let (value, ceiling, in_matrix) = reading;
    let v = verdict(p);
    let on_col = s.runs.run == ci;
    let cursor = in_matrix && on_col && s.runs.task == ti;
    let metric = s.runs.metric;
    let (ink, fill) = match value {
        Some(v) => {
            let ratio = (v / ceiling.max(f64::EPSILON)).clamp(0.0, 1.0) as f32;
            let (color, strength) = match metric {
                3 | 4 => (p.data_ramp()[metric - 3], 0.16 * ratio),
                _ => {
                    // Lift intermediate rates off the ground without saturating the endpoints.
                    let peak = if p.dark() { 0.17 } else { 0.20 };
                    let ink = if ratio >= 0.5 {
                        verdict(p).pass
                    } else {
                        verdict(p).fail
                    };
                    (ink, peak * (2.0 * ratio - 1.0).abs().sqrt())
                }
            };
            (
                p.text(),
                rune_ui::color::mix_srgb(p.spec.bg_card, color, strength),
            )
        }
        None => (p.muted(), p.spec.bg_card),
    };
    let stale = s.offline();
    let content = if let Some(steps) = c.live_steps {
        // Running now: where the attempt has got to, not a measurement.
        row()
            .gap(6.0)
            .center_y()
            .child(ui::run_dot(p, stale, 5.0))
            .child(
                text(format!("step {steps}"))
                    .font(ui::fig(p, 11.5))
                    .color(if stale { p.muted() } else { v.live })
                    .nowrap(),
            )
    } else if c.total == 0 {
        row()
    } else if c.scored == 0 {
        row().child(
            text("queued")
                .font(ui::fig(p, 11.0))
                .color(p.muted())
                .nowrap(),
        )
    } else {
        row().child(
            text(value.map_or_else(String::new, |v| figure(metric, v)))
                .font(if on_col {
                    ui::fig_strong(p, 12.0)
                } else {
                    ui::fig(p, 12.0)
                })
                .color(ink)
                .nowrap(),
        )
    };
    let task_id = task.to_owned();
    let label = match (c.live_steps, value) {
        (Some(n), _) => format!("{task}: running, step {n}"),
        (None, Some(r)) => {
            format!(
                "{task}: {} {}, {} of {} passed",
                controls::METRICS.get(metric).unwrap_or(&"pass@1"),
                figure(metric, r),
                c.passes,
                c.scored
            )
        }
        _ => format!("{task}: not scored"),
    };
    let mut well = p
        .corner(
            row()
                .key(format!("cell-{ci}"))
                .grow(1.0)
                .flex_basis(0.0)
                .min_w(0.0)
                .h(CELL_H)
                .center(),
            p.m.radii.sm,
        )
        .fill(if c.live_steps.is_some() && stale {
            p.spec.bg_card
        } else if c.live_steps.is_some() {
            rune_ui::color::mix_srgb(p.spec.bg_card, v.live, 0.1)
        } else {
            fill
        })
        .role("gridcell")
        .label(label)
        .hover(p.k.c.hover)
        .press(p.k.c.pressed)
        .on_press(move |s: &mut App, tx: &mut Tx| {
            s.select_run(ci);
            s.runs.task = ti;
            s.runs.pane = Pane::Matrix;
            open(s, &task_id, tx);
        })
        .child(content);
    if cursor {
        well = well.border(1.5, p.accent());
    } else if c.total == 0 {
        well = well
            .fill(p.spec.bg_panel)
            .border(p.hair.max(0.5), p.spec.border);
    }
    well
}

/// Opens the attempt a cell stands for in the Trajectory Inspector.
fn open(s: &mut App, task: &str, tx: &mut Tx) {
    let run = s.runs.run;
    match s.data.runs.get(run).and_then(|r| r.representative(task)) {
        Some(trial) => s.open_trial(run, trial, tx),
        None => s.toast(
            rune_ui::Toast::new(format!("No attempt at {task} in this run")),
            tx,
        ),
    }
}

fn step(at: usize, by: isize, len: usize) -> usize {
    (at as isize + by).clamp(0, len.saturating_sub(1) as isize) as usize
}

pub fn on_key(s: &mut App, press: Press, tx: &mut Tx) -> bool {
    if controls::on_key(s, press, tx) {
        return true;
    }
    let grid = Projection::new(s);
    let n_runs = grid.columns.len();
    if n_runs == 0 {
        return false;
    }
    let tasks = &grid.rows;
    let col = grid
        .columns
        .iter()
        .position(|&i| i == s.runs.run)
        .unwrap_or_default();
    let row = tasks
        .iter()
        .position(|r| r.0 == s.runs.task)
        .unwrap_or_default();
    if narrow(s) {
        // No rail to be in: the arrows belong to the matrix.
        s.runs.pane = Pane::Matrix;
    }
    let before = (s.runs.run, s.runs.task, s.runs.pane);
    match (s.runs.pane, press) {
        (Pane::Rail, Press::Down) => s.runs.run = grid.columns[step(col, 1, n_runs)],
        (Pane::Rail, Press::Up) => s.runs.run = grid.columns[step(col, -1, n_runs)],
        (Pane::Rail, Press::Home) => s.runs.run = grid.columns[0],
        (Pane::Rail, Press::End) => s.runs.run = grid.columns[n_runs - 1],
        (Pane::Rail, Press::Right | Press::Enter) => s.runs.pane = Pane::Matrix,
        (Pane::Matrix, Press::Down | Press::Up | Press::Home | Press::End) => {
            let next = match press {
                Press::Down => step(row, 1, tasks.len()),
                Press::Up => step(row, -1, tasks.len()),
                Press::Home => 0,
                _ => tasks.len().saturating_sub(1),
            };
            if let Some((ti, _)) = tasks.get(next) {
                s.runs.task = *ti;
            }
        }
        (Pane::Matrix, Press::Right) => s.runs.run = grid.columns[step(col, 1, n_runs)],
        (Pane::Matrix, Press::Left) if col == 0 && !narrow(s) => s.runs.pane = Pane::Rail,
        (Pane::Matrix, Press::Left) => s.runs.run = grid.columns[col.saturating_sub(1)],
        (Pane::Matrix, Press::Esc) if !narrow(s) => s.runs.pane = Pane::Rail,
        (Pane::Matrix, Press::Enter) => {
            if grid.columns.contains(&s.runs.run)
                && let Some((_, task)) = tasks.iter().find(|r| r.0 == s.runs.task)
            {
                open(s, task, tx);
            }
            return true;
        }
        _ => return false,
    }
    if before.0 != s.runs.run {
        s.cancel.disarm();
        if let Some(r) = s.data.runs.get(s.runs.run) {
            tx.scroll_into_view_in("rail-scroll", format!("run-{}", r.id));
        }
    }
    if before.1 != s.runs.task
        && let Some((_, t)) = tasks.iter().find(|r| r.0 == s.runs.task)
    {
        tx.scroll_into_view_in("matrix-scroll", format!("mrow-{t}"));
    }
    tx.instant();
    true
}

pub fn hints(s: &App) -> Vec<Hint> {
    let mut out: Vec<Hint> = if s.runs.pane == Pane::Matrix || narrow(s) {
        vec![(&["\u{21b5}"], "inspect")]
    } else {
        vec![(&["↵"], "matrix")]
    };
    out.push((&["D"], "compare"));
    if !s.offline() {
        out.push((&["N"], "new run"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_use_scored_attempts_and_the_runs_k() {
        let mut run = Run {
            k: 2,
            ..Default::default()
        };
        for i in 1..=3 {
            let mut t = crate::data::Trial::default();
            t.rec.task_id = "a".into();
            t.rec.status = if i == 1 {
                tb_core::TrialStatus::Failed
            } else {
                tb_core::TrialStatus::Passed
            };
            t.rec.cost_usd = 0.25;
            t.rec.agent_ms = i * 1000;
            run.trials.push(t);
        }
        let value = |metric| measure(metric, &run, "a", run.cell("a")).unwrap();
        assert_eq!(value(0), 2.0 / 3.0);
        assert_eq!(value(1), 1.0);
        assert!((value(2) - 1.0 / 3.0).abs() < 1e-9);
        assert_eq!(value(3), 0.75);
        assert_eq!(value(4), 2000.0);
        for i in 0..5 {
            assert_eq!(measure(i, &run, "missing", Cell::default()), None);
        }
    }

    #[test]
    fn toolbar_changes_the_matrix_through_real_clicks() {
        use crate::app::{WINDOW, view};
        let mut rt = rune::Runtime::new(App::demo(), view, WINDOW, rune::Env::new(true, 2.0));
        rt.frame(0.0);
        let mut click = |key: &str| {
            rt.click(key);
            rt.frame(0.1);
            rt.frame(0.3);
        };
        click("matrix-metric-4");
        click("matrix-sort-trigger");
        click("matrix-sort-option-2");
        click("matrix-filters");
        click("include-Oracle");
        click("matrix-Status-trigger");
        click("matrix-Status-option-1");
        assert_eq!(rt.state.runs.metric, 4);
        assert_eq!(rt.state.runs.sort, 2);
        let grid = Projection::new(&rt.state);
        assert!(!grid.columns.is_empty());
        assert!(grid.columns.iter().all(|&i| {
            let r = &rt.state.data.runs[i];
            r.status == RunStatus::Completed && r.harness != "oracle"
        }));
    }

    #[test]
    fn sorting_and_filtering_keep_the_original_cell_address() {
        let mut s = App::demo();
        let mut tx = Tx::default();
        s.runs.pane = Pane::Matrix;
        s.runs.sort = 3;
        let grid = Projection::new(&s);
        assert!(grid.rows.windows(2).all(|w| w[0].1 <= w[1].1));
        assert!(on_key(&mut s, Press::Home, &mut tx));
        assert_eq!(s.runs.task, grid.rows[0].0);
        let id = s.data.runs.last().unwrap().id.clone();
        s.runs.filters.search.edit = rune::TextEdit::new(&id);
        controls::reselect(&mut s);
        assert_eq!(s.data.runs[s.runs.run].id, id);
        assert!(on_key(&mut s, Press::Left, &mut tx));
        assert_eq!(s.data.runs[s.runs.run].id, id);
        s.runs.filters.search.edit = rune::TextEdit::new("missing-run");
        assert!(Projection::new(&s).columns.is_empty());
        assert!(!on_key(&mut s, Press::Enter, &mut tx));
    }

    #[test]
    fn suffix_only_extends_for_a_shared_tail() {
        let mut s = App::demo();
        s.data.runs[0].id = "r-0411".into();
        s.data.runs[1].id = "r-1418".into();
        s.data.runs.truncate(2);
        assert_eq!(suffix(&s, &s.data.runs[0]), "0411");
        s.data.runs[1].id = "r-b0411".into();
        assert_eq!(suffix(&s, &s.data.runs[1]), "b0411");
    }

    #[test]
    fn runs_that_share_a_name_are_told_apart_by_id() {
        let mut s = App::demo();
        let marked = |s: &App| -> Vec<bool> {
            s.data
                .runs
                .iter()
                .map(|r| namesake(s, r))
                .collect::<Vec<_>>()
        };
        assert_eq!(marked(&s).iter().filter(|m| **m).count(), 2);
        // The daemon names a run after its selector, so there they often all share one.
        for (i, r) in s.data.runs.iter_mut().enumerate() {
            r.name = "systems-hard".to_owned();
            r.id = format!("20261225-03561{i}-ab12cd3{i}");
        }
        assert!(marked(&s).iter().all(|m| *m));
        let mut ids: Vec<&str> = s.data.runs.iter().map(|r| ui::short_id(&r.id)).collect();
        ids.dedup();
        assert_eq!(ids.len(), s.data.runs.len());
    }

    #[test]
    fn a_long_model_name_breaks_after_a_hyphen() {
        assert_eq!(name_lines("oracle", 90.0), ["oracle"]);
        assert_eq!(
            name_lines("deepseek-v4.1-flash", 90.0),
            ["deepseek-v4.1-", "flash"]
        );
        assert_eq!(name_lines("onewordthatistoolong", 60.0).len(), 1);
    }
}
