//! Task rows retain the exact source attempt indices, including within a matrix cell.
use super::{
    App, Pane, Projection, controls::Column, figure, harness_short, main_w, name_lines, narrow,
    run_help, suffix, ui,
};
use crate::{data::Trial, theme::verdict};
use rune::{Color, El, GrowthSpec, ScrollSpec, Tx, col, row, text};
use rune_ui::{Paint, color::mix_srgb};
use tb_core::TrialStatus;

const HEIGHT: f32 = 42.0;
const SCORE: f32 = 94.0;
const COST: f32 = 68.0;
const TIME: f32 = 72.0;
const MATRIX_PAD: f32 = 8.;
const MIN_COLUMN: f32 = 120.;

/// Keep complete columns in view. At six columns the task gutter yields first.
pub(super) fn visible_columns(s: &App, count: usize) -> usize {
    (((main_w(s) - 2. * MATRIX_PAD - 170.) / MIN_COLUMN).floor() as usize).clamp(1, count.max(1))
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
    let v = verdict(p);
    match t.rec.status {
        TrialStatus::Passed => v.pass,
        TrialStatus::Cancelled => v.warn,
        TrialStatus::Queued => p.muted(),
        _ if t.live() => {
            if s.offline() {
                p.muted()
            } else {
                v.live
            }
        }
        _ => v.fail,
    }
}

fn pill_width(t: &Trial) -> f32 {
    let base = if t.live() { 60.0 } else { 32.0 };
    base + 7.0 * t.rec.attempt.max(1).ilog10() as f32
}

fn pill(s: &App, p: Paint, ri: usize, ti: usize, i: usize) -> El {
    let t = &s.data.runs[ri].trials[i];
    let color = ink(s, p, t);
    let mark = match t.rec.status {
        TrialStatus::Passed => "✓",
        TrialStatus::Failed => "×",
        TrialStatus::Errored => "!",
        TrialStatus::TimedOut => "T",
        TrialStatus::Cancelled => "/",
        TrialStatus::Queued => "·",
        TrialStatus::Preparing => "P",
        TrialStatus::Grading => "G",
        TrialStatus::RunningAgent => "▶",
    };
    let label = format!(
        "{} · attempt {} · {}",
        t.rec.task_id,
        t.rec.attempt,
        t.signal(s.data.now_unix)
    );
    let mark = if t.live() {
        format!("{mark}{}", t.steps.last().map_or(0, |step| step.step_id))
    } else {
        mark.to_owned()
    };
    row()
        .key(format!("attempt-{ri}-{i}"))
        .role("button")
        .label(label.clone())
        .help(label)
        .size(pill_width(t), 22.0)
        .center()
        .radius(4.0)
        .fill(mix_srgb(p.spec.bg_panel, color, 0.12))
        .hover(mix_srgb(p.spec.bg_panel, color, 0.3))
        .press(p.k.c.pressed)
        .child(
            text(format!("{} {mark}", t.rec.attempt))
                .font(ui::fig_strong(p, 12.0))
                .color(color)
                .nowrap(),
        )
        .on_press(move |s: &mut App, tx: &mut Tx| inspect(s, tx, ri, ti, i))
}

fn inspect(s: &mut App, tx: &mut Tx, run: usize, task: usize, trial: usize) {
    s.runs.task = task;
    s.runs.pane = Pane::Matrix;
    s.open_trial(run, trial, tx);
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

fn detail(s: &App, p: Paint, line: El, cell: &Column, ti: usize, task: &str, width: f32) -> El {
    let ri = cell.run;
    let run = &s.data.runs[ri];
    let ids = &cell.attempts[task];
    let i = cell.representative(s, task).unwrap();
    let t = &run.trials[i];
    let signal = t.signal(s.data.now_unix);
    let extra = failure_detail(t);
    let help = extra
        .as_ref()
        .map_or_else(|| signal.clone(), |e| format!("{signal}\n{e}"));
    let mut marks = row().w(width).center_y().gap(4.0);
    let mut passed = 0;
    let mut scored = 0;
    let mut cost = 0.;
    let mut times = Vec::new();
    for &id in ids {
        let a = &run.trials[id];
        marks = marks.child(pill(s, p, ri, ti, id));
        passed += usize::from(a.passed());
        scored += usize::from(a.scored());
        cost += a.rec.cost_usd;
        if a.scored() {
            times.push(a.wall_ms());
        }
    }
    times.sort_unstable();
    let time = times
        .get(times.len() / 2)
        .copied()
        .unwrap_or_else(|| t.elapsed_ms(s.data.now_unix));
    let rate = if scored > 0 {
        format!(
            "{passed}/{scored} {}",
            ui::pct(passed as f64 / scored as f64)
        )
    } else {
        "–".into()
    };
    let label = |copy: String| text(copy).font(ui::fig(p, 12.0)).color(p.text()).nowrap();
    line.hover(p.k.c.hover)
        .on_press(move |s: &mut App, tx: &mut Tx| inspect(s, tx, ri, ti, i))
        .child(marks)
        .child(row().w(SCORE).child(label(rate)))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .flex_basis(0.)
                .help(help)
                .child(
                    text(signal)
                        .font(ui::sans(p, 12.5, 500.))
                        .color(if t.passed() { p.muted() } else { ink(s, p, t) })
                        .truncate()
                        .max_w_full(),
                )
                .children(extra.map(|detail| {
                    text(detail)
                        .font(ui::sans(p, 11., 450.))
                        .color(p.muted())
                        .truncate()
                        .max_w_full()
                })),
        )
        .child(right(COST, label(ui::usd(cost))))
        .child(right(
            TIME,
            label(if time == 0 && scored == 0 {
                "–".into()
            } else {
                ui::dur(time)
            }),
        ))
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
    let mut fill = if metric < 3 {
        ui::heat(p, value).1
    } else {
        p.spec.bg_card
    };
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
            inspect(s, tx, ri, ti, i)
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
    let pad = if matrix { MATRIX_PAD } else { ui::PAD };
    let room = main_w(s) - 2. * pad;
    let cells = grid.cells.clone();
    let visible = visible_columns(s, cells.len()) as f32;
    let preferred = (room * 0.30).clamp(218., 320.);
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
            .map(|ids| {
                ids.iter()
                    .map(|&id| pill_width(&s.data.runs[cells[0].run].trials[id]) + 4.0)
                    .sum::<f32>()
                    + 10.
            })
            .fold(88., f32::max)
    };
    let full = if matrix {
        task_w + width * cells.len() as f32
    } else {
        room.max(task_w + width + SCORE + COST + TIME + 146.)
    } + 2. * pad;
    let mut head = row()
        .key("matrix-head")
        .w_full()
        .px(pad)
        .h(if matrix { 60. } else { 30. })
        .center_y()
        .child(
            row()
                .key("matrix-tasks")
                .w(task_w)
                .child(ui::eyebrow(p, "Task / suite")),
        );
    if matrix {
        for (j, c) in cells.iter().enumerate() {
            head = head.child(heading(s, p, c, j, width, grid.comparing));
        }
    } else {
        head = head
            .child(row().w(width).child(ui::eyebrow(p, "Attempts")))
            .child(row().w(SCORE).child(ui::eyebrow(p, "Score")))
            .child(row().grow(1.).child(ui::eyebrow(p, "Signal")))
            .child(right(COST, ui::eyebrow(p, "Cost")))
            .child(right(
                TIME,
                ui::eyebrow(p, "Wall").help("Median wall time of scored attempts, else elapsed"),
            ));
    }
    let tasks = grid.rows.clone();
    let keys = tasks
        .iter()
        .map(|(_, t)| format!("mrow-{t}"))
        .collect::<Vec<_>>();
    let (active, cursor) = if s.runs.pane == Pane::Rail && !narrow(s) {
        grid.attention(s)
            .map_or((grid.rows[0].0, 0), |(i, j, _)| (i, j))
    } else {
        let row = grid
            .rows
            .iter()
            .find(|(i, _)| s.runs.pane == Pane::Matrix && *i == s.runs.task);
        (row.unwrap_or(&grid.rows[0]).0, grid.cursor(s))
    };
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
                let focused = active == *ti;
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
                let mut line = line.child(
                    col()
                        .w(task_w)
                        .pr(if matrix { 6. } else { 12. })
                        .help(task.clone())
                        .child(
                            text(task.clone())
                                .font(ui::fig(p, if task_w < 218. { 11. } else { 12. }))
                                .color(name)
                                .truncate()
                                .max_w_full(),
                        )
                        .child(
                            text(s.data.suite_of(task).to_owned())
                                .font(ui::sans(p, 11., 450.))
                                .color(suite)
                                .truncate()
                                .max_w_full(),
                        ),
                );
                if !matrix {
                    return detail(s, p, line, &cells[0], *ti, task, width);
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
