use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Trace {
    All,
    Calls,
    Think,
    Errors,
}

impl Trace {
    pub(super) fn includes(self, step: &AtifStep) -> bool {
        match self {
            Self::All => true,
            Self::Calls => {
                !step.tool_calls.is_empty()
                    || matches!(step.kind(), StepKind::ToolCall | StepKind::ToolResult)
            }
            Self::Think => {
                step.kind() == StepKind::Thinking
                    || step
                        .reasoning_content
                        .as_deref()
                        .is_some_and(|r| !r.trim().is_empty())
            }
            Self::Errors => step.kind() == StepKind::Error,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Rollouts {
    All,
    Live,
    Failed,
    Passed,
}

impl State {
    pub(super) fn includes(&self, trial: &Trial) -> bool {
        let accepted = match self.rollouts {
            Rollouts::All => true,
            Rollouts::Live => trial.live(),
            Rollouts::Failed => trial.scored() && !trial.passed(),
            Rollouts::Passed => trial.passed(),
        };
        let q = self.rollout_search.query().as_bytes();
        let contains = |text: &str| {
            text.as_bytes()
                .windows(q.len())
                .any(|w| w.eq_ignore_ascii_case(q))
        };
        accepted
            && (q.is_empty()
                || contains(&trial.rec.task_id)
                || contains(&trial.rec.model)
                || contains(&trial.rec.trial_id))
    }
}

fn control(p: Paint, key: &str, label: &str, on: bool) -> El {
    ui::tactile(
        row()
            .key(key.to_owned())
            .role("button")
            .label(label.to_owned())
            .h(24.0)
            .px(5.0)
            .center()
            .child(ui::word(p, label, if on { p.accent() } else { p.muted() })),
        p,
    )
}

pub(super) fn rollouts(s: &App, p: Paint) -> El {
    let mut bar = row()
        .key("rollout-controls")
        .h(38.0)
        .w_full()
        .px(10.0)
        .center_y();
    for (filter, label) in [
        (Rollouts::All, "all"),
        (Rollouts::Live, "live"),
        (Rollouts::Failed, "failed"),
        (Rollouts::Passed, "passed"),
    ] {
        bar = bar.child(
            control(
                p,
                &format!("rollouts-{label}"),
                label,
                filter == s.traj.rollouts,
            )
            .on_press(move |s: &mut App, tx: &mut Tx| {
                s.traj.rollouts = filter;
                tx.scroll_to_instant(ROLLOUTS_SCROLL, 0.0, 0.0);
                reveal_rollout(s, tx);
            }),
        );
    }
    bar.child(el().grow(1.0)).child(
        SearchBar::new("rollout-search", &s.traj.rollout_search, |s: &mut App| {
            &mut s.traj.rollout_search
        })
        .always_open(true)
        .shortcut_hint("")
        .width(128.0)
        .placeholder("Task or model")
        .build(p),
    )
}

pub(super) fn expand(s: &mut App, tx: &mut Tx) {
    s.traj.expand_all = !s.traj.expand_all;
    s.traj.expanded = false;
    tx.instant();
}

pub(super) fn set_trace(s: &mut App, filter: Trace, tx: &mut Tx) {
    let at = selected(s);
    s.traj.trace = filter;
    if !s.traj.follow {
        s.traj.step = at;
        s.traj.step = selected(s);
        if s.traj.step != at {
            s.traj.expanded = false;
        }
    }
    if !s.traj.query().is_empty() {
        find::refold(s);
        to_match(s);
    }
    tx.instant();
    if let Some((_, t)) = current(s) {
        tx.scroll_into_view_in(scroll_key(t, Tab::Timeline), row_key(selected(s)));
    }
}

pub(super) fn trace(s: &App, p: Paint) -> El {
    let t = &s.traj;
    let mut bar = row()
        .key("trace-controls")
        .w_full()
        .h(30.0)
        .px(ui::PAD - 5.0)
        .center_y();
    for (filter, label) in [
        (Trace::All, "all"),
        (Trace::Calls, "calls"),
        (Trace::Think, "think"),
        (Trace::Errors, "errors"),
    ] {
        bar = bar.child(
            control(p, &format!("trace-{label}"), label, t.trace == filter)
                .on_press(move |s: &mut App, tx: &mut Tx| set_trace(s, filter, tx)),
        );
    }
    bar.child(el().grow(1.0))
        .child(
            control(
                p,
                "trace-preview",
                &format!(
                    "{} line{}",
                    t.preview_lines,
                    if t.preview_lines == 1 { "" } else { "s" }
                ),
                false,
            )
            .help("Cycle output preview length")
            .on_press(|s: &mut App, tx: &mut Tx| {
                s.traj.preview_lines = [1, 3, 6, 12, 16]
                    .into_iter()
                    .find(|&n| n > s.traj.preview_lines)
                    .unwrap_or(1);
                s.settings.defaults.preview_lines = s.traj.preview_lines;
                tx.instant();
            }),
        )
        .child(
            control(
                p,
                "trace-expand",
                if t.expand_all {
                    "fold all"
                } else {
                    "expand all"
                },
                t.expand_all,
            )
            .help("Toggle all steps  E")
            .on_press(expand),
        )
        .child(
            control(p, "trace-wrap", "wrap", t.wrap)
                .help("Wrap tool output")
                .on_press(|s: &mut App, tx: &mut Tx| {
                    s.traj.wrap = !s.traj.wrap;
                    tx.instant();
                }),
        )
        .child(
            control(
                p,
                "trace-time",
                if t.wall_time { "wall" } else { "relative" },
                t.wall_time,
            )
            .help("Switch between elapsed time and recorded wall time")
            .on_press(|s: &mut App, tx: &mut Tx| {
                s.traj.wall_time = !s.traj.wall_time;
                tx.instant();
            }),
        )
}
