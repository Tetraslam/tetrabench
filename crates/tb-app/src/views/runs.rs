//! Runs & Matrix: the run rail, the selected run in five figures, and the model x task
//! heat-grid. Every cell is one run's attempts at one task; Enter on it opens the trace.

use rune::{El, GrowthSpec, ScrollSpec, Tx, col, el, row, text};
use rune_ui::{Button, ConfirmButton, Paint, interact, ornament};
use tb_core::RunStatus;

use super::Hint;
use crate::app::{App, Press};
use crate::data::{Cell, Run};
use crate::theme::verdict;
use crate::ui;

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
}

const RAIL_W: f32 = 328.0;
const RAIL_ROW: f32 = 32.0;
/// Room for a 31-character task id in 12 pt mono, and a gutter.
const TASK_W: f32 = 232.0;
const CELL_H: f32 = 25.0;
const CELL_GAP: f32 = 2.0;
const HEAD_H: f32 = 58.0;
const FOOT_H: f32 = 30.0;
const SUITE_H: f32 = 24.0;
const MARGIN_W: f32 = 66.0;
const METER_W: f32 = 24.0;
const COL_PASS: f32 = 38.0;
const COL_COST: f32 = 52.0;
const COL_AGE: f32 = 32.0;

/// Under this pane width the rail gives its room to the matrix.
const NARROW: f32 = 980.0;

fn narrow(s: &App) -> bool {
    s.pane_w() < NARROW
}

/// The task column gives way only when the cells would be too narrow to hold their figures.
fn task_w(s: &App) -> f32 {
    if s.pane_w() < 800.0 { 176.0 } else { TASK_W }
}

/// Width of one run's column in the matrix.
fn cell_w(s: &App) -> f32 {
    let n = s.data.runs.len().max(1) as f32;
    let rail = if narrow(s) { 0.0 } else { RAIL_W + 1.0 };
    let room = s.pane_w() - rail - 2.0 * ui::PAD - task_w(s) - MARGIN_W - CELL_GAP;
    (room / n - CELL_GAP).max(0.0)
}

/// Whether another run goes by the same name, so a name alone does not say which is meant.
pub fn namesake(s: &App, run: &Run) -> bool {
    s.data
        .runs
        .iter()
        .any(|r| r.id != run.id && r.name == run.name)
}

/// The end of a run's id beside its name, where the name is shared.
pub fn id_mark(s: &App, p: Paint, run: &Run) -> Option<El> {
    namesake(s, run).then(|| ui::word(p, ui::short_id(&run.id), p.muted()))
}

pub fn view(s: &App, p: Paint) -> El {
    let mut r = row().key("runs").w_full().h_full().min_h(0.0);
    if !narrow(s) {
        r = r.child(rail(s, p)).child(ui::vrule(p));
    }
    r.child(main(s, p))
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

fn rail(s: &App, p: Paint) -> El {
    let n = s.data.runs.len();
    let live = s.data.runs.iter().filter(|r| r.live()).count();
    let label = |copy: &str, w: f32| row().w(w).justify_end().child(ui::eyebrow(p, copy));
    let head = row()
        .key("rail-head")
        .w_full()
        .h(26.0)
        .pl(ui::PAD + 16.0)
        .pr(14.0)
        .center_y()
        .child(row().grow(1.0).min_w(0.0).child(ui::eyebrow(p, "run")))
        .child(label("pass", COL_PASS))
        .child(label("cost", COL_COST))
        .child(label("age", COL_AGE));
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
        .child(head)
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
                            |s: &App, i| format!("run-{}", s.data.runs[i].id).into(),
                            move |s: &App, i| rail_row(s, p, i),
                        ),
                ),
        ))
}

fn rail_row(s: &App, p: Paint, i: usize) -> El {
    let run = &s.data.runs[i];
    let on = s.runs.run == i;
    let st = run.stats();
    let (on_ink, on_muted) = ornament::selected_inks(p);
    let ink = if on { on_ink } else { p.text() };
    let quiet = if on { on_muted } else { p.muted() };
    let id = run.id.clone();
    let mut r = row()
        .key(format!("run-{}", run.id))
        .w_full()
        .h(RAIL_ROW)
        .pl(ui::PAD - 4.0)
        .pr(14.0)
        .gap(4.0)
        .center_y();
    r = if on {
        ornament::selected(r, p, 0.0)
    } else {
        interact::hover_row(r, p, 0.0)
    };
    r.press(p.k.c.pressed)
        .role("row")
        .label(format!("{} {}", run.id, run.name))
        .on_press(move |s: &mut App| {
            if let Some(i) = s.data.run_index(&id) {
                s.select_run(i);
                s.runs.pane = Pane::Rail;
            }
        })
        .child(status_mark(p, run, s.offline()))
        .child(
            row()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(7.0)
                .items_baseline()
                .child(
                    text(run.name.clone())
                        .font(if on { p.strong() } else { p.row_title() })
                        .color(ink)
                        .truncate()
                        .shrink()
                        .min_w(0.0),
                )
                .children(id_mark(s, p, run)),
        )
        .child(
            row().w(COL_PASS).justify_end().child(
                text(if st.scored == 0 {
                    "–".to_owned()
                } else {
                    ui::pct(st.pass_at_1)
                })
                .font(ui::fig_strong(p, 12.0))
                .color(ink)
                .nowrap(),
            ),
        )
        .child(
            row().w(COL_COST).justify_end().child(
                text(ui::usd(st.cost_usd))
                    .font(ui::fig(p, 11.5))
                    .color(if on { on_muted } else { p.muted() })
                    .nowrap(),
            ),
        )
        .child(
            row().w(COL_AGE).justify_end().child(
                text(ui::age(s.data.now_unix, run.started_unix))
                    .font(ui::fig(p, 11.5))
                    .color(quiet)
                    .nowrap(),
            ),
        )
}

fn main(s: &App, p: Paint) -> El {
    let Some(run) = s.data.runs.get(s.runs.run) else {
        return el();
    };
    let st = run.stats();
    // Most telling first: what does not fit is dropped from the end.
    let mut facts = vec![
        run.id.clone(),
        run.model.clone(),
        run.harness.clone(),
        format!("k={}", run.k),
    ];
    if run.mod_name != "none" && !run.mod_name.is_empty() {
        facts.push(format!("mod {}", run.mod_name));
    }
    facts.push(run.engine.clone());
    facts.push(run.git_sha.clone());
    facts.retain(|f| !f.is_empty());
    let mut actions = Vec::new();
    if narrow(s) && s.data.runs.len() > 1 {
        actions.push(switcher(s, p));
    }
    if run.live() {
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
                &format!("{}/{} attempts", st.passed, st.scored),
            ),
            ui::stat(
                p,
                "s-powk",
                &format!("pass^{}", run.k),
                &dash(format!("{:.2}", st.pass_pow_k)),
                "",
                &format!("pass@{} {:.2}", run.k, st.pass_at_k),
            ),
            col()
                .key("s-wilson")
                .grow(1.0)
                .min_w(0.0)
                .gap(3.0)
                .child(ui::eyebrow(p, "wilson 95% ci"))
                .child(
                    text(dash(format!(
                        "{:.2}\u{2013}{:.2}",
                        st.wilson[0], st.wilson[1]
                    )))
                    .font(ui::fig_strong(p, 22.0))
                    .color(p.text())
                    .nowrap(),
                )
                .child(row().h(16.0).center_y().child(ui::interval(
                    p,
                    st.wilson[0],
                    st.wilson[1],
                    st.pass_at_1,
                    120.0,
                    if none { p.faint() } else { p.text() },
                ))),
            ui::stat(
                p,
                "s-cost",
                "$ / task",
                &dash(ui::usd(st.cost_per_task)),
                "",
                &format!("{} total", ui::usd(st.cost_usd)),
            ),
            ui::stat(
                p,
                "s-wall",
                "median wall",
                &dash(ui::dur(st.median_wall_ms)),
                "",
                &format!("{}/{} tasks pass", st.tasks_passed, st.tasks),
            ),
        ],
    );

    col()
        .key("runs-main")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .min_h(0.0)
        .child(ui::header_with(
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
        .child(matrix(s, p))
}

/// Height of the five figures over the matrix.
const STRIP_H: f32 = 92.0;

/// Steps through the runs by hand where there is no room for the rail that lists them.
fn switcher(s: &App, p: Paint) -> El {
    let n = s.data.runs.len();
    let at = s.runs.run;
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
            at.checked_sub(1),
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
            Some(at + 1).filter(|i| *i < n),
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

fn matrix(s: &App, p: Paint) -> El {
    let tasks = s.data.matrix_tasks();
    let runs = &s.data.runs;
    let in_matrix = s.runs.pane == Pane::Matrix || narrow(s);

    // Column heads: the model, and under it the run's age and harness, which tell two runs of
    // one model apart. The selected run's is underlined.
    let width = cell_w(s);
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
    for (ci, run) in runs.iter().enumerate() {
        let on = ci == s.runs.run;
        let names = name_lines(&run.model, width).into_iter().map(|line| {
            text(line)
                .font(ui::sans(p, 11.5, if on { 600.0 } else { 450.0 }).lh(14.0))
                .color(if on { p.text() } else { p.muted() })
                .truncate()
                .max_w_full()
        });
        let age = ui::age(s.data.now_unix, run.started_unix);
        let mut under = format!("{age} · {}", harness_short(&run.harness));
        if under.chars().count() as f32 * 6.0 > width {
            under = age;
        }
        head = head.child(
            ui::tactile(col(), p)
                .key(format!("mhead-{}", run.id))
                .grow(1.0)
                .flex_basis(0.0)
                .min_w(0.0)
                .pb(5.0)
                .gap(1.0)
                .items_center()
                .border_sides(
                    [0.0, 0.0, if on { 2.0 } else { 0.0 }, 0.0],
                    if on { p.accent() } else { p.spec.border },
                )
                .role("button")
                .label(format!("Select {}", run.name))
                .on_press(move |s: &mut App| s.select_run(ci))
                .children(names)
                .child(text(under).font(ui::fig(p, 10.0)).color(p.muted()).nowrap()),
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
                if runs.iter().any(|r| r.harness == "oracle") {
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
    for (ti, task) in tasks.iter().enumerate() {
        let this = s.data.suite_of(task);
        if this != suite {
            suite = this;
            let n = tasks.iter().filter(|t| s.data.suite_of(t) == this).count();
            let above = if ti == 0 { 2.0 } else { 6.0 };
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
                    .child(row().grow(1.0).child(ui::hrule(p)))
                    .child(ui::word(
                        p,
                        &format!("{n} {}", if n == 1 { "task" } else { "tasks" }),
                        p.muted(),
                    )),
            );
        }
        foot_at += CELL_H;
        feet.push(foot_at + CELL_GAP);
        foot_at += CELL_GAP;
        rows = rows.child(task_row(s, p, ti, task, in_matrix));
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
    for run in runs {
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
    let room = s.pane_h() - ui::BAR_H - STRIP_H - HEAD_H - FOOT_H - 3.0;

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

fn task_row(s: &App, p: Paint, ti: usize, task: &str, in_matrix: bool) -> El {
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
    // The margin: this task across every scored attempt of every run but the oracle.
    let (mut passes, mut scored) = (0u32, 0u32);
    for (ci, run) in s.data.runs.iter().enumerate() {
        let c = run.cell(task);
        if run.harness != "oracle" {
            passes += c.passes;
            scored += c.scored;
        }
        r = r.child(cell(s, p, ti, ci, task, c, in_matrix));
    }
    let overall = if scored > 0 {
        Some(f64::from(passes) / f64::from(scored))
    } else {
        None
    };
    r.child(
        row()
            .w(MARGIN_W)
            .gap(8.0)
            .justify_end()
            .center_y()
            .child(match overall {
                Some(v) => ui::meter(p, v, METER_W, 3.0, p.muted()),
                None => el(),
            })
            .child(
                row().w(30.0).justify_end().child(
                    text(overall.map_or_else(|| "–".to_owned(), ui::mean_rate))
                        .font(ui::fig(p, 11.5))
                        .color(p.muted())
                        .nowrap(),
                ),
            ),
    )
}

fn cell(s: &App, p: Paint, ti: usize, ci: usize, task: &str, c: Cell, in_matrix: bool) -> El {
    let v = verdict(p);
    let on_col = s.runs.run == ci;
    let cursor = in_matrix && on_col && s.runs.task == ti;
    let (ink, fill) = ui::heat(p, c.rate());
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
            text(c.rate().map_or_else(String::new, ui::rate))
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
    let label = match (c.live_steps, c.rate()) {
        (Some(n), _) => format!("{task}: running, step {n}"),
        (None, Some(r)) => {
            format!("{task}: {} of {} passed", c.passes, c.scored).replace("1.0", &ui::rate(r))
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
    let n_runs = s.data.runs.len();
    if n_runs == 0 {
        return false;
    }
    let tasks = s.data.matrix_tasks();
    if narrow(s) {
        // No rail to be in: the arrows belong to the matrix.
        s.runs.pane = Pane::Matrix;
    }
    let before = (s.runs.run, s.runs.task, s.runs.pane);
    match (s.runs.pane, press) {
        (Pane::Rail, Press::Down) => s.runs.run = step(s.runs.run, 1, n_runs),
        (Pane::Rail, Press::Up) => s.runs.run = step(s.runs.run, -1, n_runs),
        (Pane::Rail, Press::Home) => s.runs.run = 0,
        (Pane::Rail, Press::End) => s.runs.run = n_runs - 1,
        (Pane::Rail, Press::Right | Press::Enter) => s.runs.pane = Pane::Matrix,
        (Pane::Matrix, Press::Down) => s.runs.task = step(s.runs.task, 1, tasks.len()),
        (Pane::Matrix, Press::Up) => s.runs.task = step(s.runs.task, -1, tasks.len()),
        (Pane::Matrix, Press::Home) => s.runs.task = 0,
        (Pane::Matrix, Press::End) => s.runs.task = tasks.len().saturating_sub(1),
        (Pane::Matrix, Press::Right) => s.runs.run = step(s.runs.run, 1, n_runs),
        (Pane::Matrix, Press::Left) if s.runs.run == 0 && !narrow(s) => s.runs.pane = Pane::Rail,
        (Pane::Matrix, Press::Left) if s.runs.run == 0 => {}
        (Pane::Matrix, Press::Left) => s.runs.run -= 1,
        (Pane::Matrix, Press::Esc) if !narrow(s) => s.runs.pane = Pane::Rail,
        (Pane::Matrix, Press::Enter) => {
            if let Some(task) = tasks.get(s.runs.task).cloned() {
                open(s, &task, tx);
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
        && let Some(t) = tasks.get(s.runs.task)
    {
        tx.scroll_into_view_in("matrix-scroll", format!("mrow-{t}"));
    }
    tx.instant();
    true
}

pub fn hints(s: &App) -> Vec<Hint> {
    let mut out: Vec<Hint> = if s.runs.pane == Pane::Matrix || narrow(s) {
        vec![(&["h", "j", "k", "l"], "cell"), (&["\u{21b5}"], "inspect")]
    } else {
        vec![(&["j", "k"], "run"), (&["l"], "matrix")]
    };
    out.push((&["D"], "compare"));
    out.push((&["N"], "new run"));
    if s.data.runs.get(s.runs.run).is_some_and(Run::live) {
        out.push((&["X"], "cancel"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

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
