//! The run list and the selected run's scoreboard. Both bars count attempts, not tasks.

use rune::{Color, El, GrowthSpec, ScrollSpec, Tx, col, el, row, text};
use rune_ui::{Button, ButtonSize, ButtonTone, Paint, Segmented, interact, ornament};
use tb_core::{RunStatus, TrialStatus};

use super::{Pane, Projection, RAIL_W, controls, run_help, suffix};
use crate::app::App;
use crate::data::{Run, RunStats, Trial};
use crate::theme::verdict;
use crate::ui;

const RAIL_ROW: f32 = 56.0;

#[derive(Default)]
pub(super) struct RailState {
    filter: usize,
    hide_zero: bool,
}

impl RailState {
    pub(super) fn accepts(&self, run: &Run) -> bool {
        let matches = match self.filter {
            1 => run.trials.iter().any(Trial::scored),
            2 => run.live(),
            _ => true,
        };
        matches && (!self.hide_zero || run.trials.iter().any(Trial::passed))
    }
}

pub(crate) fn title(run: &Run) -> String {
    run_title(run, false)
}

fn run_title(run: &Run, compact: bool) -> String {
    let name = run.name.trim();
    let dated = name.strip_prefix("run-").is_some_and(|date| {
        date.starts_with(|c: char| c.is_ascii_digit())
            && date.chars().all(|c| c.is_ascii_digit() || c == '-')
    });
    if !name.is_empty() && !name.eq_ignore_ascii_case("all") && !dated {
        if compact && name.len() > 29 && !run.engine.is_empty() {
            // The second line already identifies the engine.
            return name.replacen(&format!("-{}-", run.engine), "-", 1);
        }
        return name.to_owned();
    }
    let model = ui::short_model(&run.model);
    let model = if model.is_empty() {
        &run.harness
    } else {
        model
    };
    if model.is_empty() {
        return name.to_owned();
    }
    if compact && run.status == RunStatus::Cancelled && run.trials.iter().any(Trial::scored) {
        return model.to_owned();
    }
    match run.task_ids().as_slice() {
        [] => model.to_owned(),
        [task] => {
            let scope = if compact {
                task.match_indices('-')
                    .nth(1)
                    .map_or(*task, |(i, _)| &task[..i])
            } else {
                task
            };
            format!("{model} · {scope}")
        }
        tasks => format!("{model} · {} tasks", tasks.len()),
    }
}

fn status_ink(p: Paint, run: &Run) -> Color {
    let v = verdict(p);
    match run.status {
        RunStatus::Running => v.live,
        RunStatus::Queued => p.faint(),
        RunStatus::Completed => p.muted(),
        RunStatus::Failed => v.fail,
        RunStatus::Cancelled => v.warn,
    }
}

fn mark(s: &App, p: Paint, run: &Run) -> El {
    match run.status {
        RunStatus::Running => ui::run_dot(p, s.offline(), 7.0),
        RunStatus::Queued => el().size(7.0, 7.0).radius(3.5).border(1.0, p.faint()),
        _ => ui::dot(status_ink(p, run), 6.0),
    }
}

#[derive(Default)]
struct Progress {
    active: usize,
    cancelled: usize,
    queued: usize,
}

impl Progress {
    fn new(run: &Run) -> Self {
        let mut counts = Self::default();
        for t in &run.trials {
            match t.rec.status {
                TrialStatus::Cancelled => counts.cancelled += 1,
                TrialStatus::Queued => counts.queued += 1,
                _ if t.live() => counts.active += 1,
                _ => {}
            }
        }
        counts
    }

    fn bar(&self, p: Paint, st: &RunStats, h: f32) -> El {
        let v = verdict(p);
        let mut bar = row().w_full().h(h).fill(p.spec.border).a11y_hidden();
        for (count, color) in [
            (st.passed, v.pass),
            (st.scored - st.passed, v.fail),
            (self.active as u64, v.live),
            (self.cancelled as u64, p.faint()),
            (self.queued as u64, p.spec.border_strong),
        ] {
            if count > 0 {
                bar = bar.child(el().w(0.0).grow(count as f32).h(h).fill(color));
            }
        }
        bar
    }
}

pub(super) fn rail(s: &App, p: Paint, grid: &Projection) -> El {
    let n = grid.columns.len();
    let ids = grid.columns.clone();
    let rows = ids.clone();
    let state = &s.runs.rail;
    let toggle = Button::new(if state.hide_zero {
        "Show 0-pass"
    } else {
        "Hide 0-pass"
    })
    .key("rail-zero")
    .size(ButtonSize::Small)
    .tone(if state.hide_zero {
        ButtonTone::Neutral
    } else {
        ButtonTone::GhostMuted
    })
    .on_press(|s: &mut App| {
        s.runs.rail.hide_zero = !s.runs.rail.hide_zero;
        controls::reselect(s);
    })
    .build(p);
    col()
        .key("rail")
        .w(RAIL_W)
        .h_full()
        .min_h(0.0)
        .child(ui::header(
            p,
            "rail-title",
            "Runs",
            &n.to_string(),
            vec![toggle],
        ))
        .child(
            row().px(14.0).h(36.0).child(
                Segmented::new(
                    "rail-filter",
                    &["All", "Scored", "Running"],
                    Some(state.filter),
                )
                .label("Filter runs")
                .on_pick(|s: &mut App, i, _| {
                    s.runs.rail.filter = i;
                    controls::reselect(s);
                })
                .build(p),
            ),
        )
        .child(controls::rail_search(s, p))
        .child(ui::hrule(p))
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

fn rail_row(s: &App, p: Paint, i: usize) -> El {
    let run = &s.data.runs[i];
    let on = s.runs.run == i;
    let st = run.stats();
    let progress = Progress::new(run);
    let partial = run.status == RunStatus::Cancelled && st.scored > 0;
    let (ink, muted) = if on {
        ornament::selected_inks(p)
    } else {
        (p.text(), p.muted())
    };
    let (score, color) = match run.status {
        RunStatus::Running => (
            format!("{}/{} done", st.scored, st.trials),
            status_ink(p, run),
        ),
        RunStatus::Cancelled if partial => (partial_score(&st, &progress), status_ink(p, run)),
        RunStatus::Completed if st.scored > 0 => (
            format!("{} {}/{}", ui::pct(st.pass_at_1), st.passed, st.scored),
            ink,
        ),
        _ => (run.status.to_string(), status_ink(p, run)),
    };
    let detail = format!("{}/{}", run.harness, run.engine);
    let facts = format!(
        "{}  {} ago  #{}",
        ui::usd(st.cost_usd),
        ui::age(s.data.now_unix, run.started_unix),
        suffix(s, run)
    );
    let id = run.id.clone();
    let title = run_title(run, true);
    let title_size = if partial { 11.5 } else { 12.5 };
    let r = row()
        .key(format!("run-{id}"))
        .w_full()
        .h(RAIL_ROW)
        .px(12.0)
        .gap(8.0)
        .center_y();
    let r = if on {
        ornament::selected(r, p, 0.0)
    } else {
        interact::hover_row(r, p, 0.0)
    };
    r.press(p.k.c.pressed)
        .role("row")
        .label(format!("{id} {title} · {score} · {detail} · {facts}"))
        .help(run_help(s, run))
        .on_press(move |s: &mut App| {
            if let Some(i) = s.data.run_index(&id) {
                s.select_run(i);
                s.runs.pane = Pane::Rail;
            }
        })
        .child(row().w(8.0).center().child(mark(s, p, run)))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(3.0)
                .child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .items_baseline()
                        .child(
                            text(title)
                                .font(ui::sans(p, title_size, if on { 600.0 } else { 500.0 }))
                                .color(ink)
                                .truncate()
                                .grow(1.0)
                                .shrink()
                                .min_w(0.0),
                        )
                        .child(
                            text(score)
                                .font(if partial {
                                    p.tabular(ui::sans(p, 11.0, 500.0))
                                } else {
                                    ui::fig_strong(p, 11.5)
                                })
                                .color(color)
                                .nowrap(),
                        ),
                )
                .child(
                    row()
                        .w_full()
                        .gap(6.0)
                        .items_baseline()
                        .child(
                            text(detail)
                                .font(ui::fig(p, 10.5))
                                .color(muted)
                                .truncate()
                                .grow(1.0)
                                .shrink()
                                .min_w(0.0),
                        )
                        .child(text(facts).font(ui::fig(p, 10.5)).color(muted).nowrap()),
                )
                .child(progress.bar(p, &st, 2.0)),
        )
}

fn partial_score(st: &RunStats, progress: &Progress) -> String {
    format!(
        "{}/{} passed · {} cancelled",
        st.passed, st.scored, progress.cancelled
    )
}

fn results(run: &Run, st: &RunStats, progress: &Progress) -> String {
    if st.trials == 0 {
        return "No trials recorded".into();
    }
    if run.status == RunStatus::Cancelled && st.scored > 0 {
        return format!(
            "{} · {:.1}% passed · {} failed",
            partial_score(st, progress),
            st.pass_at_1 * 100.0,
            st.scored - st.passed
        );
    }
    let mut parts = Vec::new();
    if run.live() {
        parts.push(format!(
            "{}/{} complete ({})",
            st.scored,
            st.trials,
            ui::pct(st.scored as f64 / st.trials as f64)
        ));
        parts.push(format!("{} passed", st.passed));
        parts.push(format!("{} failed", st.scored - st.passed));
    } else if st.scored > 0 {
        parts.push(format!(
            "{}/{} attempts passed ({:.1}%)",
            st.passed,
            st.scored,
            100.0 * st.pass_at_1
        ));
        let failed = st.scored - st.passed;
        let affected = if failed > 0 {
            run.trials
                .iter()
                .filter(|t| t.scored() && !t.passed())
                .map(|t| &t.rec.task_id)
                .collect::<std::collections::BTreeSet<_>>()
                .len() as u64
        } else {
            0
        };
        if affected > 0 {
            let noun = if affected == 1 { "task" } else { "tasks" };
            parts.push(format!("{failed} failed across {affected} {noun}"));
        }
        if st.trials == st.scored && run.k > 1 && run.status == RunStatus::Completed {
            parts.push(format!(
                "{}/{} tasks passed all attempts",
                st.tasks - affected,
                st.tasks
            ));
        }
    } else if run.status.is_terminal() {
        parts.push("No trials scored".into());
    }
    for (count, label) in [
        (progress.active, "active"),
        (progress.cancelled, "cancelled"),
        (progress.queued, "queued"),
    ] {
        if count > 0 {
            parts.push(format!("{count} {label}"));
        }
    }
    parts.join("  ·  ")
}

fn context(run: &Run, st: &RunStats, progress: &Progress, now: i64) -> String {
    if run.live() {
        if run.started_unix <= 0 {
            return String::new();
        }
        let elapsed = (now.saturating_sub(run.started_unix).max(0) as u64).saturating_mul(1000);
        let mut context = format!("{} elapsed", ui::dur(elapsed));
        let remaining = (progress.active + progress.queued) as u64;
        if st.scored > 0 && remaining > 0 && elapsed > 0 {
            let eta = elapsed.saturating_mul(remaining) / st.scored;
            context.push_str(&format!("  ·  ETA ~{}", ui::dur_coarse(eta)));
        }
        return context;
    }
    if run.status == RunStatus::Failed
        && let Some(error) = run
            .trials
            .iter()
            .filter_map(|t| t.rec.error.as_deref())
            .find_map(|e| e.trim().lines().next())
    {
        return format!("First error: {error}");
    }
    if st.scored == 0 {
        return String::new();
    }
    let k = run.k.max(1);
    let reliability = match st.pass_pow_k {
        Some(rate) => format!("pass^{k} {rate:.2} ({} eligible)", st.eligible_tasks),
        None => format!("pass^{k} unavailable (0 eligible)"),
    };
    format!(
        "{}/task · {} median · pass@1 {:.2} · {reliability} · Wilson 95% {:.2}–{:.2}",
        ui::usd(st.cost_per_task),
        ui::dur(st.median_wall_ms),
        st.pass_at_1,
        st.wilson[0],
        st.wilson[1]
    )
}

fn impact(st: &RunStats, progress: &Progress, cancel: bool) -> String {
    if st.trials == 0 {
        if cancel {
            "Cancel all remaining attempts"
        } else {
            "Retry all non-passing attempts"
        }
        .to_owned()
    } else if cancel {
        format!(
            "Cancel {} remaining · keeps {} scored",
            progress.active + progress.queued,
            st.scored
        )
    } else {
        let groups = [
            (progress.cancelled as u64, "cancelled"),
            (st.scored - st.passed, "failed"),
            ((progress.active + progress.queued) as u64, "unfinished"),
        ];
        let retry = groups
            .into_iter()
            .filter(|(n, _)| *n > 0)
            .map(|(n, label)| format!("{n} {label} trial{}", if n == 1 { "" } else { "s" }))
            .collect::<Vec<_>>()
            .join(" + ");
        format!("Resume {retry} · keeps {} passed", st.passed)
    }
}

fn confirmation(p: Paint, st: &RunStats, progress: &Progress, cancel: bool) -> El {
    row()
        .key("run-confirmation")
        .w_full()
        .center_y()
        .justify_end()
        .gap(10.0)
        .child(
            text(impact(st, progress, cancel))
                .font(ui::sans(p, 13.0, 550.0))
                .color(verdict(p).warn)
                .nowrap(),
        )
        .child(
            Button::new("Back")
                .key("run-confirm-back")
                .size(ButtonSize::Small)
                .help("Keep this run unchanged (Esc)")
                .on_press(|s: &mut App| {
                    s.cancel.disarm();
                    s.resume.disarm();
                })
                .build(p),
        )
}

pub(super) fn header(s: &App, p: Paint, width: f32) -> El {
    let run = &s.data.runs[s.runs.run];
    let st = run.stats();
    let progress = Progress::new(run);
    let mut top = row()
        .key("run-head")
        .w_full()
        .h(36.0)
        .center_y()
        .gap(9.0)
        .child(mark(s, p, run))
        .child(
            text(if run.live() && s.offline() {
                "was running".into()
            } else {
                run.status.to_string()
            })
            .color(status_ink(p, run))
            .font(ui::sans(p, 13.0, 600.0))
            .nowrap(),
        )
        .child(
            text(title(run))
                .role("heading")
                .level(1)
                .font(ui::title(p, if width < 760.0 { 16.0 } else { 18.0 }))
                .color(p.text())
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate()
                .help(run_help(s, run)),
        );
    if run.live() {
        top = top.child(
            Button::new(if s.cancel.is_armed() {
                "Confirm cancel"
            } else {
                "Cancel run"
            })
            .key("cancel-run")
            .disabled(s.offline())
            .on_press_tx(App::press_cancel)
            .build(p),
        );
    } else if matches!(run.status, RunStatus::Failed | RunStatus::Cancelled) {
        top = top.child(
            Button::new(if s.resume.is_armed() {
                "Confirm resume"
            } else {
                "Resume"
            })
            .key("resume-run")
            .disabled(s.offline() || !s.can_resume())
            .on_press_tx(App::resume_selected)
            .build(p),
        );
    }
    top = top.child(
        Button::new("Diff Lab")
            .key("compare")
            .help("Compare against the run with the most shared scored tasks")
            .on_press_tx(App::compare_previous)
            .build(p),
    );
    let meta = format!(
        "{} · {} · {} · k={} · {} ago · {} total · #{}",
        run.model,
        run.harness,
        run.engine,
        run.k.max(1),
        ui::age(s.data.now_unix, run.started_unix),
        ui::usd(st.cost_usd),
        suffix(s, run)
    );
    let detail = if run.live() && s.offline() {
        String::new()
    } else {
        context(run, &st, &progress, s.data.now_unix)
    };
    let line = |copy: String| {
        text(copy.clone())
            .font(ui::fig(p, 11.5))
            .color(p.muted())
            .w_full()
            .truncate()
            .help(copy)
    };
    let summary = results(run, &st, &progress);
    let mut block = col()
        .key("summary")
        .w_full()
        .px(ui::PAD)
        .py(9.0)
        .gap(4.0)
        .child(top)
        .children(
            ((run.live() && s.cancel.is_armed()) || (s.can_resume() && s.resume.is_armed()))
                .then(|| confirmation(p, &st, &progress, run.live())),
        )
        .child(line(meta))
        .child(el().h(1.0))
        .child(progress.bar(p, &st, 7.0))
        .child(
            text(summary.clone())
                .font(ui::sans(p, 14.0, 550.0))
                .color(p.text())
                .w_full()
                .truncate()
                .help(summary),
        );
    if !detail.is_empty() {
        block = block.child(line(detail));
    }
    if run.live() && progress.active > 0 {
        block = block.child(active_strip(s, p, run, progress.active));
    }
    block
}

fn active_strip(s: &App, p: Paint, run: &Run, count: usize) -> El {
    let heading = if s.offline() {
        "Last active"
    } else {
        "Active now"
    };
    let mut list = col()
        .key("active-list")
        .w_full()
        .h(24.0 * count.min(4) as f32)
        .scroll(ScrollSpec::default());
    for t in run.trials.iter().filter(|t| t.live()) {
        let run_id = run.id.clone();
        let trial_id = t.rec.trial_id.clone();
        let signal = t.signal(s.data.now_unix);
        let label = format!("{} · a{} · {signal}", t.rec.task_id, t.rec.attempt);
        let item = row()
            .key(format!("active-{trial_id}"))
            .w_full()
            .h(24.0)
            .center_y()
            .gap(10.0)
            .pr(8.0)
            .role("button")
            .label(label.clone())
            .help(label)
            .child(ui::run_dot(p, s.offline(), 5.0))
            .child(
                text(format!("a{}", t.rec.attempt))
                    .font(ui::fig(p, 12.0))
                    .color(p.muted())
                    .nowrap(),
            )
            .child(
                text(t.rec.task_id.clone())
                    .font(ui::fig(p, 12.0))
                    .color(p.text())
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .truncate(),
            )
            .child(
                text(signal)
                    .font(ui::fig(p, 12.0))
                    .color(verdict(p).live)
                    .truncate()
                    .shrink()
                    .min_w(0.0),
            );
        list = list.child(
            ui::tactile(item, p).on_press(move |s: &mut App, tx: &mut Tx| {
                if let Some(ri) = s.data.run_index(&run_id)
                    && let Some(ti) = s.data.runs[ri]
                        .trials
                        .iter()
                        .position(|t| t.rec.trial_id == trial_id)
                {
                    s.open_trial(ri, ti, tx);
                }
            }),
        );
    }
    col()
        .key("active")
        .w_full()
        .gap(3.0)
        .child(ui::eyebrow(p, &format!("{heading} ({count})")))
        .child(ui::scroller(p, list))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trial(task: &str, status: TrialStatus) -> Trial {
        let mut trial = Trial::default();
        trial.rec.task_id = task.into();
        trial.rec.status = status;
        trial
    }

    #[test]
    fn generated_titles_count_distinct_tasks_not_attempts() {
        let mut run = Run {
            name: "run-20261225-060432".into(),
            model: "local/model-latest".into(),
            trials: vec![trial("rebase", TrialStatus::Passed); 3],
            ..Default::default()
        };
        assert_eq!(title(&run), "model · rebase");
        run.name = "all".into();
        run.trials.push(trial("lock", TrialStatus::Queued));
        assert_eq!(title(&run), "model · 2 tasks");
        run.name = "run-2-retry".into();
        assert_eq!(title(&run), "run-2-retry");
    }

    #[test]
    fn partial_score_excludes_stopped_and_unfinished_attempts() {
        use TrialStatus::*;
        let run = Run {
            status: RunStatus::Running,
            trials: [Passed, Errored, RunningAgent, Cancelled, Queued]
                .map(|status| trial("rebase", status))
                .into(),
            ..Default::default()
        };
        let summary = results(&run, &run.stats(), &Progress::new(&run));
        assert_eq!(
            summary,
            "2/5 complete (40%)  ·  1 passed  ·  1 failed  ·  1 active  ·  1 cancelled  ·  1 queued"
        );
    }

    #[test]
    fn partial_run_reports_only_tasks_eligible_for_the_requested_k() {
        use TrialStatus::*;
        let mut run = Run {
            k: 2,
            status: RunStatus::Cancelled,
            trials: vec![trial("rebase", Passed), trial("lock", Cancelled)],
            ..Default::default()
        };
        let detail = |r: &Run| context(r, &r.stats(), &Progress::new(r), 0);
        assert!(detail(&run).contains("pass^2 unavailable (0 eligible)"));
        run.trials.push(trial("lock", Passed));
        run.trials.push(trial("rebase", Failed));
        assert!(detail(&run).contains("pass^2 0.00 (1 eligible)"));
    }

    #[test]
    fn resume_retries_verifier_failures_too() {
        use TrialStatus::*;
        let mut run = Run {
            status: RunStatus::Cancelled,
            trials: vec![trial("lock", Cancelled); 2],
            ..Default::default()
        };
        let copy = |r: &Run| impact(&r.stats(), &Progress::new(r), false);
        assert_eq!(copy(&run), "Resume 2 cancelled trials · keeps 0 passed");
        run.trials
            .extend([trial("rebase", Failed), trial("rebase", Passed)]);
        let stats = run.stats();
        let progress = Progress::new(&run);
        assert_eq!(partial_score(&stats, &progress), "1/2 passed · 2 cancelled");
        assert!(results(&run, &stats, &progress).starts_with("1/2 passed · 2 cancelled"));
        assert_eq!(
            copy(&run),
            "Resume 2 cancelled trials + 1 failed trial · keeps 1 passed"
        );
    }
}
