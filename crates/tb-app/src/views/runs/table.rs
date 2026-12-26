//! Task rows retain the exact source attempt indices, including within a matrix cell.
use super::{
    App, Pane, Projection, controls::Column, figure, harness_short, main_w, name_lines, run_help,
    suffix, ui,
};
use crate::{data::Trial, theme::verdict};
use rune::{Color, El, GrowthSpec, ScrollSpec, Tx, col, el, row, text};
use rune_ui::{Paint, color::mix_srgb};
use tb_core::TrialStatus;

const HEIGHT: f32 = 54.;
const TICK: f32 = 15.;
const MIN_COLUMN: f32 = 120.;
const COST: f32 = 76.;
const WALL: f32 = 78.;

#[derive(Clone, Copy)]
struct Columns {
    trials: f32,
    signal: f32,
    totals: bool,
}

/// Keep complete columns in view. At six columns the task gutter yields first.
pub(super) fn visible_columns(s: &App, count: usize) -> usize {
    (((main_w(s) - 2. * ui::PAD - 170.) / MIN_COLUMN).floor() as usize).clamp(1, count.max(1))
}

pub(super) fn measure(metric: usize, k: u32, trials: &[&Trial]) -> Option<f64> {
    let n = trials.iter().filter(|t| t.scored()).count() as u64;
    if n == 0 {
        return None;
    }
    let passed = trials.iter().filter(|t| t.passed()).count() as u64;
    match metric {
        1 | 2 => crate::data::reliability(n, passed, u64::from(k))
            .map(|(any, all)| if metric == 1 { any } else { all }),
        3 => Some(trials.iter().map(|t| t.rec.cost_usd).sum()),
        4 => {
            let mut ms: Vec<_> = trials
                .iter()
                .filter(|t| t.scored())
                .map(|t| t.wall_ms())
                .collect();
            ms.sort_unstable();
            Some(ms[ms.len() / 2] as f64)
        }
        _ => Some(passed as f64 / n as f64),
    }
}

fn ink(s: &App, p: Paint, t: &Trial) -> Color {
    if t.live() && !s.offline() {
        p.accent()
    } else if t.scored() && !t.passed() {
        verdict(p).fail
    } else if t.passed() {
        p.muted()
    } else {
        p.spec.border_strong
    }
}

fn tick(s: &App, p: Paint, ti: usize, i: usize, width: f32, strip: bool) -> El {
    let ri = s.runs.run;
    let t = &s.data.runs[ri].trials[i];
    let active = s.runs.pane == Pane::Attempt && s.runs.attempt == i;
    let prefix = if strip { "tick" } else { "attempt" };
    let label = format!(
        "{} · attempt {} · {} · {} · {}",
        t.rec.task_id,
        t.rec.attempt,
        t.signal(s.data.now_unix),
        ui::dur(t.elapsed_ms(s.data.now_unix)),
        ui::usd(t.rec.cost_usd)
    );
    let mut item = row()
        .key(format!("{prefix}-{ri}-{i}"))
        .role("button")
        .label(label.clone())
        .help(label)
        .size(width, 32.)
        .center()
        .hover(p.k.c.hover)
        .press(p.k.c.pressed);
    if active {
        item = item.border(1., p.accent());
    }
    item.child(
        el().size((width * 0.5).min(4.), if strip { 21. } else { 18. })
            .fill(ink(s, p, t)),
    )
    .on_press(move |s: &mut App, tx: &mut Tx| super::open(s, tx, ri, ti, i, Pane::Attempt))
}

pub(super) fn strip(s: &App, p: Paint, grid: &Projection) -> El {
    let run = &s.data.runs[s.runs.run];
    let room = main_w(s) - 2. * ui::PAD;
    let gaps = grid.rows.len().saturating_sub(1) as f32 * 4.;
    let width = ((room - gaps) / run.trials.len().max(1) as f32).clamp(6., 18.);
    let mut groups = row().gap(4.).center_y().h(40.);
    for (ti, name) in &grid.rows {
        let mut group = row().center_y();
        for cell in grid.cells.iter().filter(|c| c.run == s.runs.run) {
            if let Some(ids) = cell.attempts.get(name) {
                for &i in ids {
                    group = group.child(tick(s, p, *ti, i, width, true));
                }
            }
        }
        groups = groups.child(group);
    }
    row().px(ui::PAD).w_full().pb(10.).child(
        row()
            .key("run-ticks")
            .w_full()
            .min_w(0.)
            .scroll_x()
            .child(groups),
    )
}

fn right(width: f32, content: El) -> El {
    row().w(width).justify_end().child(content)
}

fn failure_detail(t: &Trial) -> Option<String> {
    if t.rec.status != TrialStatus::Failed {
        return None;
    }
    if let Some((_, gate)) = t.gates().into_iter().find(|(_, g)| !g.passed) {
        if let (Some(actual), Some(target)) = (gate.value, gate.threshold) {
            return Some(format!(
                "{} / target {} {}",
                ui::number(actual),
                ui::number(target),
                gate.unit.as_deref().unwrap_or("")
            ));
        }
        if let Some(message) = gate.message.as_deref().filter(|m| !m.trim().is_empty()) {
            return Some(ui::diagnostic(message));
        }
        let reading = ui::gate_reading(gate);
        if !reading.is_empty() {
            return Some(reading);
        }
    }
    t.verifier_log
        .lines()
        .find(|line| !line.trim().is_empty())
        .map(str::to_owned)
}

fn detail(s: &App, p: Paint, line: El, cell: &Column, ti: usize, task: &str, cols: Columns) -> El {
    let ri = cell.run;
    let run = &s.data.runs[ri];
    let ids = &cell.attempts[task];
    let i = cell.representative(s, task).unwrap();
    let t = &run.trials[i];
    let mut marks = row().w(cols.trials).center();
    let mut cost = 0.;
    let mut times = Vec::new();
    for &id in ids {
        marks = marks.child(tick(s, p, ti, id, TICK, false));
        let trial = &run.trials[id];
        cost += trial.rec.cost_usd;
        if trial.scored() {
            times.push(trial.wall_ms());
        }
    }
    times.sort_unstable();
    let time = times
        .get(times.len() / 2)
        .copied()
        .unwrap_or_else(|| t.elapsed_ms(s.data.now_unix));
    let signal = t.signal(s.data.now_unix);
    let gate = signal.strip_prefix("fail: ");
    let extra = failure_detail(t);
    let help = extra
        .as_ref()
        .map_or_else(|| signal.clone(), |e| format!("{signal} · {e}"));
    let queued = ids
        .iter()
        .all(|&id| run.trials[id].rec.status == TrialStatus::Queued);
    let mut cause = row().w(cols.signal).center_y().gap(6.).help(help);
    if !t.passed() && !queued {
        cause = cause.child(
            text(gate.unwrap_or(&signal).to_owned())
                .font(ui::sans(p, 13., 500.))
                .color(if gate.is_some() || t.live() {
                    ink(s, p, t)
                } else {
                    p.muted()
                })
                .truncate()
                .max_w_full(),
        );
        if let Some(extra) = extra {
            cause = cause.child(
                text(extra)
                    .font(ui::sans(p, 13., 400.))
                    .color(p.muted())
                    .grow(1.)
                    .flex_basis(0.)
                    .truncate()
                    .shrink()
                    .min_w(0.),
            );
        }
    }
    let mut line = line
        .hover(p.k.c.hover)
        .on_press(move |s: &mut App, tx: &mut Tx| super::open(s, tx, ri, ti, i, Pane::Matrix))
        .child(marks)
        .child(cause);
    if cols.totals {
        line = line
            .child(right(
                COST,
                ui::word(
                    p,
                    &if queued && cost == 0. {
                        String::new()
                    } else {
                        ui::usd(cost)
                    },
                    p.muted(),
                ),
            ))
            .child(right(
                WALL,
                ui::word(
                    p,
                    &if queued && time == 0 {
                        String::new()
                    } else {
                        ui::dur(time)
                    },
                    p.muted(),
                ),
            ));
    }
    line
}

fn heading(s: &App, p: Paint, cell: &Column, j: usize, width: f32, compare: bool) -> El {
    let run = &s.data.runs[cell.run];
    let rec = &run.trials[cell.attempts.values().next().unwrap()[0]].rec;
    let model = ui::short_model(if rec.model.is_empty() {
        &run.model
    } else {
        &rec.model
    });
    let harness = harness_short(if rec.harness.is_empty() {
        &run.harness
    } else {
        &rec.harness
    });
    let detail = if compare {
        format!("{harness} · #{}", suffix(s, run))
    } else {
        let variation = if rec.mod_name.is_empty() {
            &rec.engine_kind
        } else {
            &rec.mod_name
        };
        format!("{} · {variation} · {harness}", j + 1)
    };
    let mut head = row()
        .key(format!("mhead-{j}"))
        .w(width)
        .justify_center()
        .help(format!(
            "{} · {} · {} · {} · {} · {}",
            run_help(s, run),
            rec.model,
            harness,
            rec.mod_name,
            rec.mod_digest,
            rec.engine_kind
        ));
    if compare && cell.run == s.runs.run {
        head = head.pb(4.).border_sides([0., 0., 2., 0.], p.accent());
    }
    let mut title = col().items_center().w(width - 6.0);
    for part in name_lines(model, width - 6.) {
        title = title.child(
            text(part)
                .font(ui::sans(p, 12., 600.))
                .color(p.text())
                .truncate()
                .max_w_full(),
        );
    }
    head = head.child(
        title.child(
            text(detail)
                .font(ui::fig(p, 11.))
                .color(p.muted())
                .truncate()
                .max_w_full(),
        ),
    );
    let run_index = cell.run;
    head.role("button")
        .hover(p.k.c.hover)
        .on_press(move |s: &mut App, tx: &mut Tx| {
            if compare {
                s.select_run(run_index);
                s.runs.column = 0;
                tx.scroll_into_view_in("rail-scroll", format!("run-{}", s.data.runs[run_index].id));
                super::reveal_column(tx, 0);
            } else {
                s.runs.column = j;
            }
            s.runs.pane = Pane::Matrix;
        })
}

fn matrix_cell(
    s: &App,
    p: Paint,
    (j, cell): (usize, &Column),
    task: &str,
    ti: usize,
    width: f32,
    cursor: bool,
) -> El {
    let ri = cell.run;
    let r = &s.data.runs[ri];
    let mut well = row()
        .w(width - 4.)
        .h(34.)
        .center()
        .gap(6.)
        .role("gridcell")
        .radius(3.0);
    if cursor {
        well = well.border(1.5, p.accent());
    }
    let Some(i) = cell.representative(s, task) else {
        return well.child(ui::word(p, "–", p.faint()));
    };
    let t = &r.trials[i];
    let metric = s.runs.metric;
    let trials: Vec<_> = cell.attempts[task].iter().map(|&i| &r.trials[i]).collect();
    let value = measure(metric, r.k, &trials);
    let mut fill = p.spec.bg_card;
    let copy = if t.live() {
        fill = mix_srgb(p.spec.bg_card, ink(s, p, t), 0.1);
        well = well.child(ui::run_dot(p, s.offline(), 5.));
        format!("step {}", t.steps.last().map_or(0, |step| step.step_id))
    } else if value.is_none() && trials.iter().any(|t| t.scored()) {
        format!("n < {}", r.k)
    } else {
        value.map_or_else(|| t.signal(s.data.now_unix), |v| figure(metric, v))
    };
    well.key(format!("cell-{ti}-{ri}-{i}"))
        .fill(fill)
        .hover(p.k.c.hover)
        .press(p.k.c.pressed)
        .help(format!(
            "{task} · {} · {} attempts",
            t.signal(s.data.now_unix),
            trials.len()
        ))
        .child(
            text(copy)
                .font(ui::fig(p, 12.))
                .color(if value.is_none() || t.live() {
                    ink(s, p, t)
                } else {
                    p.text()
                })
                .nowrap(),
        )
        .on_press(move |s: &mut App, tx: &mut Tx| {
            s.runs.column = j;
            super::open(s, tx, ri, ti, i, Pane::Matrix)
        })
}

pub(super) fn view(s: &App, p: Paint, grid: &Projection) -> El {
    if grid.rows.is_empty() {
        return row().px(ui::PAD).h(60.).center_y().child(ui::word(
            p,
            "No attempts recorded",
            p.muted(),
        ));
    }
    let matrix = grid.matrix();
    let pad = ui::PAD;
    let room = main_w(s) - 2. * pad;
    let cells = grid.cells.clone();
    let visible = visible_columns(s, cells.len()) as f32;
    let preferred = (room * if room < 660. { 0.44 } else { 0.36 }).clamp(198., 326.);
    let task_w = if matrix {
        preferred.min((room - visible * MIN_COLUMN).max(170.))
    } else {
        preferred
    };
    let width = if matrix {
        ((room - task_w) / visible).max(MIN_COLUMN)
    } else {
        cells[0]
            .attempts
            .values()
            .map(|ids| ids.len() as f32 * TICK + 12.)
            .fold(70., f32::max)
    };
    let totals = room >= 660.;
    let figures = if totals { COST + WALL } else { 0. };
    let full = if matrix {
        task_w + width * cells.len() as f32
    } else {
        room.max(task_w + width + 154. + figures)
    } + 2. * pad;
    let cols = Columns {
        trials: width,
        totals,
        signal: full - 2. * pad - task_w - width - figures,
    };
    let mut head = row()
        .key("matrix-head")
        .w_full()
        .px(pad)
        .h(if matrix { 60. } else { 36. })
        .center_y()
        .child(
            row()
                .key("matrix-tasks")
                .w(task_w)
                .child(ui::eyebrow(p, "Task")),
        );
    if matrix {
        for (j, c) in cells.iter().enumerate() {
            head = head.child(heading(s, p, c, j, width, grid.comparing));
        }
    } else {
        head = head
            .child(
                row()
                    .w(cols.trials)
                    .center()
                    .child(ui::eyebrow(p, "Trials")),
            )
            .child(row().w(cols.signal).child(ui::eyebrow(p, "Signal")));
        if cols.totals {
            head = head.child(right(COST, ui::eyebrow(p, "Cost"))).child(right(
                WALL,
                ui::eyebrow(p, "Wall").help("Median scored wall time, else elapsed"),
            ));
        }
    }
    let tasks = grid.rows.clone();
    let first_suite = s.data.suite_of(&tasks[0].1);
    let show_suite = tasks
        .iter()
        .any(|(_, task)| s.data.suite_of(task) != first_suite);
    let keys = tasks
        .iter()
        .map(|(_, t)| format!("mrow-{t}"))
        .collect::<Vec<_>>();
    let cursor = grid.cursor(s);
    let rows = col()
        .key("task-rows")
        .w_full()
        .growth(GrowthSpec::default())
        .instant_changes()
        .virtual_rows(
            tasks.len(),
            HEIGHT,
            move |_: &App, i| keys[i].clone().into(),
            move |s: &App, i| {
                let (ti, task) = &tasks[i];
                let focused = s.runs.pane != Pane::Rail && s.runs.task == *ti;
                let line = row()
                    .key(format!("mrow-{task}"))
                    .w_full()
                    .h(HEIGHT)
                    .px(pad)
                    .center_y()
                    .border_sides([0., 0., p.hair.max(0.5), 0.], p.spec.border);
                let line = if focused {
                    rune_ui::ornament::selected(line, p, 0.0)
                } else {
                    line
                };
                let (name, suite) = if focused {
                    rune_ui::ornament::selected_inks(p)
                } else {
                    (p.text(), p.muted())
                };
                let quiet = !matrix
                    && cells[0].attempts[task]
                        .iter()
                        .all(|&i| s.data.runs[cells[0].run].trials[i].passed());
                let mut line = line.child(
                    col()
                        .w(task_w)
                        .pr(if matrix { 6. } else { 12. })
                        .help(task.clone())
                        .child(
                            text(task.clone())
                                .font(ui::fig(p, if task_w < 218. { 12. } else { 13. }))
                                .color(if quiet && !focused { p.muted() } else { name })
                                .truncate()
                                .max_w_full(),
                        )
                        .children(show_suite.then(|| {
                            text(s.data.suite_of(task).to_owned())
                                .font(ui::sans(p, 12., 450.))
                                .color(suite)
                                .truncate()
                                .max_w_full()
                        })),
                );
                if !matrix {
                    return detail(s, p, line, &cells[0], *ti, task, cols);
                }
                for (j, c) in cells.iter().enumerate() {
                    line = line.child(row().w(width).center().child(matrix_cell(
                        s,
                        p,
                        (j, c),
                        task,
                        *ti,
                        width,
                        focused && cursor == j,
                    )));
                }
                line
            },
        );
    let body = ui::scroller(
        p,
        col()
            .key("matrix-scroll")
            .grow(1.)
            .min_h(0.)
            .w_full()
            .scroll(ScrollSpec::default())
            .child(rows),
    );
    ui::scroller(
        p,
        row()
            .key("matrix-horizontal")
            .w_full()
            .min_w(0.)
            .grow(1.)
            .min_h(0.)
            .scroll_x()
            .child(
                col()
                    .w(full)
                    .h_full()
                    .min_h(0.)
                    .child(head)
                    .child(ui::hrule(p))
                    .child(body),
            ),
    )
}
