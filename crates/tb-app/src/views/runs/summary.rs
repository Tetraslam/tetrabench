//! Run selection, headline and the optional detail sheet.
use super::{Pane, Projection, controls, run_help, suffix};
use crate::app::App;
use crate::data::{Run, RunStats};
use crate::ui;
use rune::{El, GrowthSpec, ScrollSpec, Tx, col, el, row, text};
use rune_ui::{Button, ButtonSize, ButtonTone, Paint, SearchBar, interact, ornament};
use tb_core::{RunStatus, TrialStatus};

const RAIL_ROW: f32 = 60.;

pub(super) fn rail(s: &App, p: Paint, grid: &Projection) -> El {
    let w = super::rail_w(s);
    let mut head = row()
        .key("rail-title")
        .h(54.)
        .w_full()
        .px(ui::PAD)
        .center_y();
    if s.runs.search.is_active() {
        head = head.child(
            SearchBar::new("run-search", &s.runs.search, |s: &mut App| {
                &mut s.runs.search
            })
            .placeholder("Find runs")
            .always_open(true)
            .width(w - 2. * ui::PAD)
            .on_change(|s, _| super::reconcile(s))
            .build(p),
        );
    } else {
        head = head
            .child(text("Runs").font(ui::title(p, 16.)).color(p.text()))
            .child(el().grow(1.))
            .child(
                Button::new("/")
                    .key("run-search")
                    .size(ButtonSize::Small)
                    .tone(ButtonTone::GhostMuted)
                    .help("Find runs (/)")
                    .on_press_tx(super::search)
                    .build(p),
            );
    }
    let mut counts = std::collections::BTreeMap::new();
    let rows: Vec<_> = grid
        .columns
        .iter()
        .map(|&i| {
            let name = title(&s.data.runs[i]);
            *counts.entry(name.clone()).or_insert(0) += 1;
            (i, name)
        })
        .collect();
    let ids = grid.columns.clone();
    let body = col()
        .key("rail-scroll")
        .w_full()
        .grow(1.)
        .min_h(0.)
        .scroll(ScrollSpec::default())
        .child(
            col()
                .key("rail-rows")
                .w_full()
                .instant_changes()
                .growth(GrowthSpec::default())
                .virtual_rows(
                    ids.len(),
                    RAIL_ROW,
                    move |s: &App, i| format!("run-{}", s.data.runs[ids[i]].id).into(),
                    move |s: &App, i| {
                        let (index, name) = &rows[i];
                        rail_row(s, p, *index, name, counts[name] > 1)
                    },
                ),
        );
    let count = s
        .data
        .runs
        .iter()
        .filter(|r| controls::incomplete(r))
        .count();
    let action = if s.runs.show_all { "Hide" } else { "Show" };
    let footer = row()
        .key("rail-zero")
        .role("button")
        .h(42.)
        .w_full()
        .px(ui::PAD)
        .center_y()
        .child(
            text(if w < 240. {
                format!("{count} incomplete")
            } else {
                format!("{action} {count} incomplete")
            })
            .font(ui::sans(p, 12., 450.))
            .color(p.muted()),
        )
        .child(el().grow(1.))
        .child(ui::word(p, "Shift+H", p.muted()));
    col()
        .key("rail")
        .w(w)
        .h_full()
        .min_h(0.)
        .child(head)
        .child(ui::hrule(p))
        .child(ui::scroller(p, body))
        .children((count > 0).then(|| ui::hrule(p)))
        .children((count > 0).then(|| ui::tactile(footer, p).on_press(super::toggle)))
}

fn rail_row(s: &App, p: Paint, i: usize, name: &str, collision: bool) -> El {
    let run = &s.data.runs[i];
    let id = run.id.clone();
    let st = run.stats();
    let selected = s.runs.run == i;
    let focused = selected && s.runs.pane == Pane::Rail && !s.runs.info;
    let score = match run.status {
        RunStatus::Running => format!("{}/{}", st.scored, st.trials),
        RunStatus::Completed if st.scored > 0 => ui::pct(st.pass_at_1),
        RunStatus::Completed if run.archived_passes > 0 => {
            format!("{} passed", run.archived_passes)
        }
        RunStatus::Queued => "queued".into(),
        _ => "stopped".into(),
    };
    let mut detail = format!(
        "{} · {} ago",
        run.harness,
        ui::age(s.data.now_unix, run.started_unix)
    );
    if collision {
        detail.push_str(&format!(" · #{}", suffix(s, run)));
    }
    let line = row()
        .key(format!("run-{id}"))
        .w_full()
        .h(RAIL_ROW)
        .px(ui::PAD)
        .center_y();
    let line = if focused {
        ornament::selected(line, p, 0.)
    } else {
        interact::hover_row(line, p, 0.)
    };
    let ink = if selected && !focused {
        p.accent()
    } else {
        p.text()
    };
    line.role("row")
        .label(format!("{name} {score} {detail}"))
        .help(run_help(s, run))
        .press(p.k.c.pressed)
        .on_press(move |s: &mut App, tx: &mut Tx| {
            if let Some(i) = s.data.run_index(&id) {
                super::select(s, i, tx);
            }
        })
        .child(
            col()
                .w_full()
                .gap(3.)
                .child(
                    row()
                        .w_full()
                        .center_y()
                        .gap(5.)
                        .child(
                            text(name.to_owned())
                                .font(ui::sans(p, 13., if selected { 600. } else { 500. }))
                                .color(ink)
                                .grow(1.)
                                .shrink()
                                .min_w(0.)
                                .truncate(),
                        )
                        .children(run.live().then(|| ui::run_dot(p, s.offline(), 6.)))
                        .child(
                            text(score)
                                .font(ui::fig(p, 12.))
                                .color(if run.live() && !s.offline() {
                                    p.accent()
                                } else {
                                    ink
                                })
                                .nowrap(),
                        ),
                )
                .child(
                    text(detail)
                        .font(ui::sans(p, 12., 450.))
                        .color(p.muted())
                        .truncate()
                        .max_w_full(),
                ),
        )
}

pub(crate) fn title(run: &Run) -> String {
    let name = run.name.trim();
    let dated = name.strip_prefix("run-").is_some_and(|date| {
        date.starts_with(|c: char| c.is_ascii_digit())
            && date.chars().all(|c| c.is_ascii_digit() || c == '-')
    });
    if !name.is_empty() && !name.eq_ignore_ascii_case("all") && !dated {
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
    match run.task_ids().as_slice() {
        [] => model.to_owned(),
        [task] => format!("{model} · {task}"),
        tasks => format!("{model} · {} tasks", tasks.len()),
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
    String::new()
}

fn statistics(st: &RunStats, k: u32) -> String {
    if st.scored == 0 {
        return "No scored attempts".into();
    }
    let rate = |v: Option<f64>| v.map_or("unavailable".into(), |v| format!("{v:.3}"));
    format!(
        "pass@1 {:.3} · pass@{k} {} · pass^{k} {} ({} eligible) · Wilson 95% {:.3}–{:.3} · {} median",
        st.pass_at_1,
        rate(st.pass_at_k),
        rate(st.pass_pow_k),
        st.eligible_tasks,
        st.wilson[0],
        st.wilson[1],
        ui::dur(st.median_wall_ms)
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
                .color(p.text())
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
    let r = &s.data.runs[s.runs.run];
    let st = r.stats();
    let compact = width < 660.;
    let score = if r.live() {
        format!("{}/{} done", st.scored, st.trials)
    } else if st.scored > 0 {
        format!("{}/{} · {}", st.passed, st.scored, ui::pct(st.pass_at_1))
    } else {
        r.status.to_string()
    };
    let failed = st.scored - st.passed;
    let action = |key: &str, label: &str, shortcut: &str| {
        let a = row()
            .key(key.to_owned())
            .role("button")
            .label(label.to_owned())
            .h(30.)
            .px(5.)
            .center_y()
            .gap(5.)
            .child(
                text(label.to_owned())
                    .font(ui::sans(p, 13., 500.))
                    .color(p.text())
                    .nowrap(),
            )
            .children((!compact).then(|| ui::word(p, shortcut, p.muted())));
        ui::tactile(a, p).help(format!("{label} ({shortcut})"))
    };
    let mut top = row()
        .key("run-head")
        .w_full()
        .h(54.)
        .center_y()
        .gap(if compact { 5. } else { 10. })
        .child(
            text(title(r))
                .role("heading")
                .level(1)
                .font(ui::title(p, if compact { 15. } else { 17. }))
                .color(p.text())
                .grow(1.)
                .shrink()
                .min_w(0.)
                .truncate()
                .help(run_help(s, r)),
        )
        .child(
            text(score)
                .font(ui::fig_strong(p, 13.))
                .color(if r.live() && !s.offline() {
                    p.accent()
                } else {
                    p.text()
                })
                .nowrap(),
        )
        .children((failed > 0).then(|| ui::word(p, &format!("{failed} failed"), p.muted())))
        .child(ui::word(p, &ui::usd(st.cost_usd), p.muted()))
        .child(el().w(if compact { 2. } else { 10. }))
        .child(action("run-info", "Info", "i").on_press(|s: &mut App| s.runs.info = !s.runs.info))
        .child(action("compare", "Diff", "d").on_press(App::compare_previous));
    if r.live() {
        top = top.child(
            action(
                "cancel-run",
                if s.cancel.is_armed() {
                    "Confirm cancel"
                } else {
                    "Cancel"
                },
                "x",
            )
            .disabled(s.offline())
            .on_press(App::press_cancel),
        );
    } else if s.can_resume() {
        top = top.child(
            action(
                "resume-run",
                if s.resume.is_armed() {
                    "Confirm resume"
                } else {
                    "Resume"
                },
                "R",
            )
            .disabled(s.offline())
            .on_press(App::resume_selected),
        );
    }
    let mut block = col().key("summary").w_full().px(ui::PAD).child(top);
    if s.cancel.is_armed() || s.resume.is_armed() {
        block = block.child(confirmation(p, &st, &Progress::new(r), s.cancel.is_armed()));
    }
    block
}

fn command(run: &Run) -> String {
    use crate::picker::shell;
    if let Some(cmd) = &run.command {
        return cmd.clone();
    }
    let mut args = vec!["tb run".to_owned()];
    args.extend(run.task_ids().into_iter().map(shell));
    if run.harness == "oracle" {
        args.push("--oracle".into());
    } else {
        args.push(format!("--harness {}", shell(&run.harness)));
        if !run.model.is_empty() {
            args.push(format!("--model {}", shell(&run.model)));
        }
    }
    if !matches!(run.mod_name.as_str(), "" | "none") {
        args.push(format!("--mod {}", shell(&run.mod_name)));
    }
    args.push(format!(
        "--engine {} -k {}",
        shell(&run.engine),
        run.k.max(1)
    ));
    args.extend(run.tags.iter().map(|tag| format!("--tag {}", shell(tag))));
    if !run.name.is_empty() {
        args.push(format!("--name {}", shell(&run.name)));
    }
    args.join(" ")
}

pub(super) fn copy(s: &mut App, tx: &mut Tx, cli: bool) {
    let run = &s.data.runs[s.runs.run];
    tx.copy(if cli { command(run) } else { run.id.clone() });
    s.toast(
        rune_ui::Toast::new(if cli { "CLI copied" } else { "ID copied" }),
        tx,
    );
}

pub(super) fn toggle_matrix(s: &mut App) {
    s.runs.compare = !s.runs.compare;
    s.runs.info = false;
    s.runs.pane = Pane::Rail;
    super::reconcile(s);
}

pub(super) fn info(s: &App, p: Paint) -> El {
    let r = &s.data.runs[s.runs.run];
    let st = r.stats();
    let progress = Progress::new(r);
    let button = |key: &str, label: &str| {
        Button::new(label.to_owned())
            .key(key.to_owned())
            .size(ButtonSize::Small)
            .tone(ButtonTone::Ghost)
    };
    let mut body = col()
        .key("run-info-sheet")
        .w_full()
        .grow(1.)
        .min_h(0.)
        .scroll(ScrollSpec::default())
        .px(ui::PAD)
        .gap(14.)
        .py(14.)
        .child(
            row()
                .w_full()
                .center_y()
                .child(text("Run info").font(ui::title(p, 16.)).color(p.text()))
                .child(el().grow(1.))
                .child(
                    button(
                        "matrix-compare",
                        if s.runs.compare {
                            "Single run  m"
                        } else {
                            "Matrix  m"
                        },
                    )
                    .on_press(toggle_matrix)
                    .build(p),
                )
                .child(
                    button("run-info-close", "Close  Esc")
                        .on_press(|s: &mut App| s.runs.info = false)
                        .build(p),
                ),
        );
    for (label, value) in [
        ("ID", r.id.clone()),
        ("CLI", command(r)),
        ("Name", r.name.clone()),
        ("Status", r.status.to_string()),
        (
            "Started",
            format!(
                "{} ago · {} Unix",
                ui::age(s.data.now_unix, r.started_unix),
                r.started_unix
            ),
        ),
        ("Elapsed", r.duration_ms.map(ui::dur).unwrap_or_default()),
        ("Model", r.model.clone()),
        ("Harness", r.harness.clone()),
        ("Engine", r.engine.clone()),
        ("Mod", r.mod_name.clone()),
        ("Git", r.git_sha.clone()),
        ("Tags", r.tags.join(", ")),
        ("Results", results(r, &st, &progress)),
        (
            "Tasks",
            format!(
                "{}/{} evaluated · {} passed · k={}",
                st.tasks,
                r.task_ids().len(),
                st.tasks_passed,
                r.k
            ),
        ),
        (
            "Cost",
            format!(
                "{} total · {}/task",
                ui::usd(st.cost_usd),
                ui::usd(st.cost_per_task)
            ),
        ),
        ("Statistics", statistics(&st, r.k.max(1))),
        ("Details", context(r, &st, &progress, s.data.now_unix)),
    ] {
        if value.is_empty() {
            continue;
        }
        let mut field = row()
            .w_full()
            .gap(10.)
            .child(row().w(90.).child(ui::eyebrow(p, label)))
            .child(
                text(value.clone())
                    .font(ui::fig(p, 13.))
                    .color(p.text())
                    .wrap()
                    .selectable(true)
                    .flex_basis(0.)
                    .grow(1.)
                    .shrink()
                    .min_w(0.),
            );
        if matches!(label, "ID" | "CLI") {
            field = field.child(
                button(
                    &format!("run-copy-{}", label.to_lowercase()),
                    if label == "ID" { "Copy  y" } else { "Copy  c" },
                )
                .on_press_tx(move |s: &mut App, tx: &mut Tx| copy(s, tx, label == "CLI"))
                .build(p),
            );
        }
        body = body.child(field);
    }
    ui::scroller(p, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::Trial;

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
        let detail = |r: &Run| statistics(&r.stats(), r.k);
        assert!(detail(&run).contains("pass^2 unavailable (0 eligible)"));
        run.trials.push(trial("lock", Passed));
        run.trials.push(trial("rebase", Failed));
        assert!(detail(&run).contains("pass^2 0.000 (1 eligible)"));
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
