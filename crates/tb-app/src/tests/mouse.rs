//! The cockpit answers the hand. Every test here sends pointer moves, presses and releases
//! through the runtime's own hit-testing at a drawn element's visible centre; no handler is
//! called directly. Where a key does the same thing, both are driven and must agree.
//!
//! Targets come from the fixture at test time, never by name.

use rune::{ElementInfo, Key, KeyEvent, Runtime};
use rune_ui::Toast;

use super::{ch, ctrl, key, runtime};
use crate::app::{self, App, Conn, Dialog, Launch, MIN, View, WINDOW};
use crate::data::{Dataset, Trial};
use crate::views::runs::Pane;
use crate::views::trajectory::Tab;

const DT: f64 = 1.0 / 60.0;

type Rt = Runtime<App>;

fn open(app: App) -> Rt {
    let mut rt = runtime(app, WINDOW, true);
    rt.frame(0.0);
    rt
}

fn at(view: View) -> Rt {
    let mut app = App::demo();
    app.view = view;
    open(app)
}

/// Moves the pointer to the visible centre of `key`, presses and releases there.
#[track_caller]
fn click(rt: &mut Rt, key: &str) {
    rt.click(key);
    rt.frame(DT);
}

/// [`click`] on the element keyed `key` inside `ancestor`.
#[track_caller]
fn click_in(rt: &mut Rt, ancestor: &str, key: &str) {
    let path = inside(rt, ancestor, key);
    click(rt, &path);
}

fn click_at(rt: &mut Rt, x: f32, y: f32) {
    rt.pointer_move(x, y);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(DT);
    rt.frame(DT);
}

/// The same key path the window uses, against the same runtime.
fn press(rt: &mut Rt, ev: &KeyEvent) -> bool {
    let mut handled = false;
    rt.update(|s, tx| handled = app::on_key(s, ev, tx));
    rt.frame(DT);
    rt.frame(DT);
    handled
}

fn type_keys(rt: &mut Rt, chars: &str) {
    for c in chars.chars() {
        assert!(press(rt, &ch(c)), "{c:?} was not handled");
    }
}

/// Live elements whose path ends in `suffix`.
fn found(rt: &Rt, suffix: &str) -> Vec<ElementInfo> {
    rt.elements()
        .into_iter()
        .filter(|e| !e.exiting && (e.path == suffix || e.path.ends_with(&format!("/{suffix}"))))
        .collect()
}

/// The full path of the element keyed `key` somewhere inside `ancestor`.
#[track_caller]
fn inside(rt: &Rt, ancestor: &str, key: &str) -> String {
    let (within, end) = (format!("/{ancestor}/"), format!("/{key}"));
    rt.elements()
        .into_iter()
        .filter(|e| !e.exiting)
        .map(|e| e.path)
        .find(|p| p.contains(&within) && p.ends_with(&end))
        .unwrap_or_else(|| panic!("no {key} inside {ancestor}"))
}

fn shown(rt: &Rt, suffix: &str) -> bool {
    !found(rt, suffix).is_empty()
}

/// Whether the row named `key` carries the selection bar.
fn barred(rt: &Rt, key: &str) -> bool {
    shown(rt, &format!("{key}/select-bar"))
}

fn says(rt: &Rt, copy: &str) -> bool {
    rt.elements()
        .iter()
        .any(|e| !e.exiting && e.text.as_deref().is_some_and(|t| t.contains(copy)))
}

fn live_pill(app: &App) -> String {
    let (run, trial) = live_trial(app);
    format!("attempt-{run}-{trial}")
}

fn live_trial(app: &App) -> (usize, usize) {
    app.data
        .runs
        .iter()
        .enumerate()
        .find_map(|(r, run)| Some((r, run.trials.iter().position(Trial::live)?)))
        .expect("the fixture has a live attempt")
}

/// What a click could disturb, for the tests that say nothing moved.
fn state(rt: &Rt) -> impl PartialEq + std::fmt::Debug + use<> {
    let s = &rt.state;
    (
        (s.view, s.back.clone(), s.dialog, s.ws.palette.is_open()),
        (s.runs.run, s.runs.task, s.runs.pane),
        (s.traj.trial, s.traj.step, s.traj.tab, s.traj.expanded),
        (s.pareto.highlight.clone(), !s.pareto.log),
        (s.diff.a, s.diff.b),
        s.tasks.miner,
        (s.ws.is_dark(), s.ws.toasts.len()),
    )
}

// ---- runs & matrix ----

#[test]
fn a_rail_row_selects_its_run_as_j_does() {
    let mut mouse = at(View::Runs);
    let mut keys = at(View::Runs);
    for i in 1..mouse.state.data.runs.len() {
        let row = format!("run-{}", mouse.state.data.runs[i].id);
        click(&mut mouse, &row);
        type_keys(&mut keys, "j");
        assert_eq!(mouse.state.runs.run, i);
        assert_eq!(mouse.state.runs.pane, Pane::Rail);
        assert_eq!(mouse.state.runs.run, keys.state.runs.run);
        assert!(barred(&mouse, &row) && barred(&keys, &row));
    }
}

#[test]
fn a_matrix_heading_selects_its_run() {
    let mut rt = at(View::Runs);
    assert!(!shown(&rt, "mhead-0"));
    click(&mut rt, "run-info");
    click(&mut rt, "matrix-compare");
    click(&mut rt, "mhead-1");
    assert_ne!(rt.state.runs.run, 0);
    assert_eq!(rt.state.view, View::Runs);
}

#[test]
fn a_task_row_opens_its_trial_as_enter_does_and_esc_returns() {
    let (mut mouse, mut keys) = (at(View::Runs), at(View::Runs));
    type_keys(&mut keys, "jl");
    let row = keys.state.runs.task;
    let task = keys.state.data.matrix_tasks()[row].clone();
    let id = mouse.state.data.runs[1].id.clone();
    click(&mut mouse, &format!("run-{id}"));
    click(&mut mouse, &format!("mrow-{task}"));
    assert_eq!(mouse.state.view, View::Trajectory);
    let (r, t) = mouse.state.traj.trial.expect("a trial is open");
    assert_eq!(r, 1);
    let trial = &mouse.state.data.runs[r].trials[t];
    assert_eq!(trial.rec.task_id, task);
    assert!(!trial.passed(), "a cell opens on its first failure");
    assert!(press(&mut keys, &key(Key::Enter)));
    assert_eq!(state(&mouse), state(&keys));
    assert!(press(&mut mouse, &key(Key::Escape)));
    assert_eq!(mouse.state.view, View::Runs);
    let runs = &mouse.state.runs;
    assert_eq!((runs.run, runs.task, runs.pane), (1, row, Pane::Matrix));
}

#[test]
fn rail_enter_marks_the_first_actionable_row_and_enter_opens_it() {
    let mut app = App::demo();
    app.load_fixture(crate::demo::messy());
    let completed = app
        .data
        .runs
        .iter()
        .position(|r| r.stats().passed == 47)
        .unwrap();
    app.select_run(completed);
    let mut rt = open(app);
    for _ in 0..2 {
        assert!(press(&mut rt, &key(Key::Enter)));
        assert_eq!(rt.state.runs.pane, Pane::Matrix);
        let task = rt
            .state
            .data
            .matrix_tasks()
            .into_iter()
            .find(|task| barred(&rt, &format!("mrow-{task}")))
            .expect("the rail's Enter target is highlighted");
        let prefix = format!("/mrow-{task}/");
        let elements = rt.elements();
        let row = || {
            elements
                .iter()
                .filter(|e| !e.exiting && e.path.contains(&prefix))
        };
        let wash = row()
            .position(|e| e.path.ends_with("/select-wash"))
            .unwrap();
        let ink = row()
            .position(|e| e.text.as_deref() == Some(&task))
            .unwrap();
        assert!(wash < ink, "selection must paint beneath {task}");
        assert!(press(&mut rt, &key(Key::Enter)));
        let (r, i) = rt.state.traj.trial.unwrap();
        assert_eq!(r, completed);
        let trial = &rt.state.data.runs[r].trials[i];
        assert_eq!(trial.rec.task_id, task);
        assert!(trial.scored() && !trial.passed());
        assert!(press(&mut rt, &key(Key::Escape)));
        assert!(press(&mut rt, &key(Key::Escape)));
    }
}

#[test]
fn every_attempt_on_a_failed_task_opens_the_exact_rollout() {
    let mut app = App::demo();
    app.load_fixture(crate::demo::messy());
    let index = app
        .data
        .runs
        .iter()
        .position(|r| r.stats().passed == 47)
        .unwrap();
    app.select_run(index);
    let run = &app.data.runs[index];
    let task = &run
        .trials
        .iter()
        .find(|t| t.scored() && !t.passed())
        .unwrap()
        .rec
        .task_id;
    let trials: Vec<_> = run.trials_for(task).map(|(i, _)| i).collect();
    assert_eq!(trials.len(), 3);
    let mut rt = open(app);
    for target in ["attempt", "tick"] {
        for &i in &trials {
            click(&mut rt, &format!("{target}-{index}-{i}"));
            assert_eq!(rt.state.view, View::Trajectory);
            assert_eq!(rt.state.traj.trial, Some((index, i)));
            assert!(press(&mut rt, &key(Key::Escape)));
        }
    }
}

#[test]
fn an_active_strip_row_opens_its_live_stream() {
    let mut app = App::demo();
    app.load_fixture(crate::demo::messy());
    let (r, t) = live_trial(&app);
    let mut rt = open(app);
    click(&mut rt, &format!("tick-{r}-{t}"));
    assert_eq!(rt.state.traj.trial, Some((r, t)));
    assert!(rt.state.traj.follow);
}

#[test]
fn a_resume_confirmation_belongs_to_one_run_and_demo_never_submits() {
    let mut app = App::demo();
    app.load_fixture(crate::demo::messy());
    app.reveal_run(0);
    let mut rt = open(app);
    click(&mut rt, "resume-run");
    assert!(rt.state.resume.is_armed());
    assert!(press(&mut rt, &key(Key::Escape)));
    assert!(!rt.state.resume.is_armed());
    click(&mut rt, "resume-run");
    type_keys(&mut rt, "jk");
    assert!(!rt.state.resume.is_armed());
    click(&mut rt, "resume-run");
    click(&mut rt, "resume-run");
    assert!(!rt.state.resume.is_armed());
    assert!(says(&rt, "no trials restarted"));
    assert_eq!(rt.state.data.runs[0].status, tb_core::RunStatus::Cancelled);
}

#[test]
fn a_live_cell_opens_the_running_attempt_following_it() {
    let mut rt = at(View::Runs);
    let (run, trial) = live_trial(&rt.state);
    click(&mut rt, &format!("attempt-{run}-{trial}"));
    assert_eq!(rt.state.view, View::Trajectory);
    let (r, t) = rt.state.traj.trial.expect("a trial is open");
    assert_eq!(r, run);
    assert!(rt.state.data.runs[r].trials[t].live());
    assert!(rt.state.traj.follow);
    // The way back by hand is the nav.
    click(&mut rt, "nav-runs");
    assert_eq!(rt.state.view, View::Runs);
    assert_eq!(rt.state.runs.run, run);
}

#[test]
fn selecting_another_run_by_hand_withdraws_a_pending_cancel() {
    let (live, _) = live_trial(&App::demo());
    let mut app = App::demo();
    app.runs.run = live;
    let other = (0..app.data.runs.len()).find(|&i| i != live).unwrap();
    let id = app.data.runs[other].id.clone();
    let mut rt = open(app);
    type_keys(&mut rt, "x");
    assert!(rt.state.cancel.is_armed());
    click(&mut rt, &format!("run-{id}"));
    assert_eq!(rt.state.runs.run, other);
    assert!(!rt.state.cancel.is_armed());
    assert!(rt.state.data.runs[live].live());
    assert_eq!(rt.state.view, View::Runs);
}

#[test]
fn cancel_run_asks_on_the_first_click_and_cancels_on_the_second() {
    let (live, _) = live_trial(&App::demo());
    let mut app = App::demo();
    app.runs.run = live;
    let mut rt = open(app);
    click(&mut rt, "cancel-run");
    assert!(rt.state.cancel.is_armed());
    assert!(rt.state.data.runs[live].live());
    click(&mut rt, "cancel-run");
    assert!(!rt.state.data.runs[live].live());
}

#[test]
fn compare_opens_the_pair_d_opens() {
    let (mut mouse, mut keys) = (at(View::Runs), at(View::Runs));
    click(&mut mouse, "compare");
    type_keys(&mut keys, "d");
    assert_eq!(mouse.state.view, View::Diff);
    assert_eq!(state(&mouse), state(&keys));
}

// ---- workspaces ----

#[test]
fn every_nav_item_switches_workspace_as_its_digit_does() {
    let (mut mouse, mut keys) = (at(View::Runs), at(View::Runs));
    for v in View::ALL.into_iter().rev() {
        click(&mut mouse, &format!("nav-{}", v.key()));
        type_keys(&mut keys, &v.digit().to_string());
        assert_eq!(mouse.state.view, v);
        assert_eq!(state(&mouse), state(&keys));
        assert!(shown(&mouse, &format!("view-{}", v.key())));
    }
}

#[test]
fn the_compact_top_bar_reaches_every_workspace() {
    let mut rt = runtime(App::demo(), MIN, true);
    rt.frame(0.0);
    for v in View::ALL.into_iter().chain([View::Runs]) {
        let item = format!("nav-{}", v.key());
        bring_across(&mut rt, &item);
        click(&mut rt, &item);
        assert_eq!(rt.state.view, v);
    }
    let nav = found(&rt, "nav-runs").remove(0);
    assert!(nav.rect[1] < 60.0, "the nav is a top bar: {:?}", nav.rect);
}

/// Wheels the compact strip sideways until `key` is wholly inside the window, as a hand would.
fn bring_across(rt: &mut Rt, key: &str) {
    for _ in 0..40 {
        rt.settle_all();
        rt.frame(DT);
        let e = found(rt, key).remove(0);
        let (rect, seen) = (e.rect, e.visible);
        if seen[2] >= rect[2] - 0.5 {
            return;
        }
        let left = rect[0] < seen[0] || rect[0] < 0.0;
        rt.wheel_xy(
            MIN.0 / 2.0,
            rect[1] + rect[3] / 2.0,
            if left { 60.0 } else { -60.0 },
            0.0,
        );
        rt.frame(DT);
    }
    panic!("{key} cannot be scrolled into the top bar");
}

#[test]
fn a_running_run_in_the_sidebar_opens_it() {
    let mut rt = at(View::Engines);
    let (live, _) = live_trial(&rt.state);
    rt.state.runs.run = rt.state.data.runs.len() - 1;
    let id = rt.state.data.runs[live].id.clone();
    click(&mut rt, &format!("live-{id}"));
    assert_eq!((rt.state.view, rt.state.runs.run), (View::Runs, live));
}

#[test]
fn the_theme_control_toggles_as_t_does_in_the_sidebar_and_the_rail() {
    for size in [WINDOW, (960.0, 640.0)] {
        let mut mouse = runtime(App::demo(), size, true);
        let mut keys = runtime(App::demo(), size, true);
        mouse.frame(0.0);
        keys.frame(0.0);
        let resting = look(&mouse, "theme-toggle");
        let (x, y) = mouse.find("theme-toggle").expect("a theme control");
        mouse.pointer_move(x, y);
        mouse.frame(DT);
        mouse.settle_all();
        mouse.frame(DT);
        assert_ne!(resting, look(&mouse, "theme-toggle"), "{size:?} hover");
        for dark in [false, true] {
            click(&mut mouse, "theme-toggle");
            type_keys(&mut keys, "t");
            assert_eq!(mouse.state.ws.is_dark(), dark, "{size:?}");
            assert_eq!(state(&mouse), state(&keys));
        }
    }
}

// ---- trajectory ----

#[test]
fn trajectory_details_are_optional_and_preserve_the_selected_step() {
    for size in [WINDOW, (960.0, 640.0)] {
        let mut app = App::demo();
        app.view = View::Trajectory;
        let mut rt = runtime(app, size, true);
        rt.frame(0.0);
        type_keys(&mut rt, "jj");
        let trial = rt.state.traj.trial;
        assert!(shown(&rt, "rollouts") || shown(&rt, "rollout-switcher"));
        assert!(!says(&rt, "cache read"));
        type_keys(&mut rt, "i");
        assert!(says(&rt, "cache read"));
        assert!(!shown(&rt, "rollouts"));
        click(&mut rt, "details-toggle");
        assert!(!says(&rt, "cache read"));
        assert_eq!(rt.state.traj.trial, trial);
        assert_eq!(rt.state.traj.step, 2);
        assert!(shown(&rt, "step-2/selection"));
    }
}

#[test]
fn every_trajectory_tab_opens_as_tab_does() {
    let (mut mouse, mut keys) = (at(View::Trajectory), at(View::Trajectory));
    for (id, tab) in [
        ("prompt", Tab::Prompt),
        ("verifier", Tab::Verifier),
        ("diff", Tab::Diff),
        ("logs", Tab::Logs),
        ("timeline", Tab::Timeline),
    ] {
        click(&mut mouse, &format!("traj-tabs/tab-{id}"));
        assert!(press(&mut keys, &key(Key::Tab)));
        assert_eq!(mouse.state.traj.tab, tab);
        assert_eq!(state(&mouse), state(&keys));
        let active = format!("tab-{id}/label");
        let weight = found(&mouse, &active)[0]
            .text_style
            .as_ref()
            .unwrap()
            .weight;
        assert!(mouse.elements().iter().any(|el| {
            el.path.contains("/traj-tabs/tab-")
                && el.path.ends_with("/label")
                && el
                    .text_style
                    .as_ref()
                    .is_some_and(|style| style.weight < weight)
        }));
    }
}

#[test]
fn the_brief_link_opens_the_prompt_without_toggling_expansion() {
    let mut rt = at(View::Trajectory);
    // The launch context and the instruction are one card with one way to the Prompt tab.
    click(&mut rt, "show-prompt-0");
    assert_eq!(rt.state.traj.tab, Tab::Prompt);
    assert!(!rt.state.traj.expanded);
    assert!(shown(&rt, "prompt-task"));
    click(&mut rt, "traj-tabs/tab-timeline");
    for i in 0..2 {
        click(&mut rt, &format!("step-{i}"));
        if i == 1 {
            click(&mut rt, "step-1");
        }
        assert!(rt.state.traj.expanded);
        click(&mut rt, &format!("step-{i}"));
        assert!(!rt.state.traj.expanded);
    }
}

#[test]
fn a_step_selects_and_pressing_it_again_opens_its_output_as_enter_does() {
    let (mut mouse, mut keys) = (at(View::Trajectory), at(View::Trajectory));
    for i in 1..4 {
        mouse.update(move |_, tx| tx.scroll_key_to(format!("step-{i}"), 0.));
        mouse.frame(DT);
        mouse.settle_all();
        mouse.frame(DT);
        click(&mut mouse, &format!("step-{i}"));
        type_keys(&mut keys, "j");
        assert_eq!(mouse.state.traj.step, i);
        assert!(shown(&mouse, &format!("step-{i}/selection")));
        assert_eq!(state(&mouse), state(&keys));
    }
    for open in [true, false] {
        click(&mut mouse, "step-3");
        assert!(press(&mut keys, &key(Key::Enter)));
        assert_eq!(mouse.state.traj.expanded, open);
        assert_eq!(state(&mouse), state(&keys));
    }
}

#[test]
fn dragging_across_a_selected_steps_text_does_not_fold_it() {
    let mut rt = at(View::Trajectory);
    let (r, t) = rt.state.traj.trial.unwrap();
    let step = rt.state.data.runs[r].trials[t]
        .steps
        .iter()
        .position(|s| s.observation.is_some())
        .expect("a step with output");
    rt.update(|s, _| {
        s.traj.step = step;
        s.traj.expanded = true;
    });
    rt.settle_all();
    rt.frame(DT);
    let out = rt
        .elements()
        .into_iter()
        .find(|e| {
            e.path.contains(&format!("/step-{step}/"))
                && e.path.contains("/out-")
                && e.text.is_some()
        })
        .expect("its output is drawn");
    let [x, y, _, _] = out.visible;
    rt.pointer_move(x + 2.0, y + 6.0);
    rt.pointer_down(x + 2.0, y + 6.0);
    rt.pointer_move(x + 60.0, y + 6.0);
    rt.frame(DT);
    rt.pointer_up(x + 60.0, y + 6.0);
    rt.frame(DT);
    assert!(rt.elements().iter().any(|e| e.selected.is_some()));
    assert!(rt.state.traj.expanded, "selecting text is not a press");
    assert_eq!(rt.state.traj.step, step);
}

#[test]
fn attempts_switch_by_click_and_keyboard() {
    let mut app = App::demo();
    app.view = View::Trajectory;
    let (run, first, second) = app
        .data
        .runs
        .iter()
        .enumerate()
        .find_map(|(r, run)| {
            let task = &run.trials.first()?.rec.task_id;
            let mut same = run.trials_for(task).map(|(i, _)| i);
            Some((r, same.next()?, same.next()?))
        })
        .expect("a task tried twice");
    app.traj.open(run, first, false);
    let mut mouse = open(app);
    click(&mut mouse, "traj-tabs/tab-verifier");
    click(&mut mouse, &format!("attempt-{second}"));
    assert_eq!(mouse.state.traj.trial, Some((run, second)));
    assert_eq!(mouse.state.traj.tab, Tab::Verifier, "the tab is kept");
    assert!(press(&mut mouse, &ch('-')));
    assert_eq!(mouse.state.traj.trial, Some((run, first)));
    assert!(press(&mut mouse, &ch('=')));
    assert_eq!(mouse.state.traj.trial, Some((run, second)));
    assert!(press(&mut mouse, &ch(',')));
    assert_eq!(mouse.state.dialog, Some(Dialog::Settings));
}

#[test]
fn follow_pauses_and_resumes_by_click_as_f_does() {
    let live = || {
        let mut app = App::demo();
        let (r, t) = live_trial(&app);
        app.view = View::Trajectory;
        app.traj.open(r, t, true);
        open(app)
    };
    let (mut mouse, mut keys) = (live(), live());
    for on in [false, true] {
        click(&mut mouse, "follow");
        type_keys(&mut keys, "f");
        assert_eq!(mouse.state.traj.follow, on);
        assert_eq!(keys.state.traj.follow, on);
        assert_eq!(state(&mouse), state(&keys));
    }
    // Pressing an earlier step stops following too.
    let earlier = earlier_step(&mouse);
    click(&mut mouse, &format!("step-{earlier}"));
    assert!(!mouse.state.traj.follow);
    assert_eq!(mouse.state.traj.step, earlier);
}

#[test]
fn a_rollout_row_opens_its_rollout_as_the_brackets_do() {
    let (mut mouse, mut keys) = (at(View::Trajectory), at(View::Trajectory));
    let (run, first) = mouse
        .state
        .traj
        .trial
        .expect("the fixture opens on a trial");
    for i in [first + 1, first + 2, first + 1] {
        let by = if i > mouse.state.traj.trial.unwrap().1 {
            ']'
        } else {
            '['
        };
        click_in(&mut mouse, "rollouts", &format!("rollout-{i}"));
        assert!(press(&mut keys, &ch(by)));
        assert_eq!(mouse.state.traj.trial, Some((run, i)));
        assert!(shown(&mouse, &format!("rollout-{i}/selection")));
        assert_eq!(state(&mouse), state(&keys));
        // The header names what was opened, and its steps are the ones drawn.
        let t = &mouse.state.data.runs[run].trials[i];
        assert!(says(&mouse, &t.rec.task_id));
        let attempt = inside(&mouse, "attempts", &format!("attempt-{i}"));
        let label = format!("a{}", t.rec.attempt);
        assert!(mouse.elements().iter().any(|e| {
            e.path.starts_with(&attempt) && e.text.as_deref() == Some(label.as_str())
        }));
        assert_eq!(mouse.state.traj.step, 0);
    }
    // The tab in hand is kept, as when flipping attempts.
    click(&mut mouse, "traj-tabs/tab-verifier");
    click_in(&mut mouse, "rollouts", &format!("rollout-{first}"));
    assert_eq!(mouse.state.traj.trial, Some((run, first)));
    assert_eq!(mouse.state.traj.tab, Tab::Verifier);
}

#[test]
fn a_live_rollout_row_opens_following_and_the_run_arrows_change_run() {
    let mut rt = at(View::Trajectory);
    let (run, _) = rt.state.traj.trial.unwrap();
    // The arrows walk to the run that is running; its live rollout is the one it opens on.
    let (live_run, live) = live_trial(&rt.state);
    while rt.state.traj.trial.unwrap().0 != live_run {
        let before = rt.state.traj.trial;
        let arrow = if live_run < before.unwrap().0 {
            "traj-run-prev"
        } else {
            "traj-run-next"
        };
        click_in(&mut rt, "rollouts", arrow);
        assert_ne!(rt.state.traj.trial, before, "{arrow} moved");
    }
    assert_ne!(live_run, run, "the fixture opens on a finished run");
    assert_eq!(rt.state.runs.run, live_run);
    assert_eq!(rt.state.traj.trial, Some((live_run, live)));
    assert!(rt.state.traj.follow, "a live rollout opens following");
    assert!(shown(&rt, "activity"));
    assert!(
        found(&rt, &format!("rollout-{live}"))
            .iter()
            .any(|e| e.visible[3] > 8.0),
        "the rail scrolls to the open rollout"
    );

    // A finished row in the same rail stops following; the live row starts it again.
    let done = (0..live)
        .rev()
        .find(|&i| {
            found(&rt, &format!("rollout-{i}"))
                .iter()
                .any(|e| e.visible[3] > 8.0)
        })
        .expect("a finished rollout is on screen");
    click_in(&mut rt, "rollouts", &format!("rollout-{done}"));
    assert_eq!(rt.state.traj.trial, Some((live_run, done)));
    assert!(!rt.state.traj.follow && !shown(&rt, "activity"));
    click_in(&mut rt, "rollouts", &format!("rollout-{live}"));
    assert_eq!(rt.state.traj.trial, Some((live_run, live)));
    assert!(rt.state.traj.follow);
}

#[test]
fn the_rail_hides_and_the_header_switcher_steps_and_brings_it_back() {
    let (mut mouse, mut keys) = (at(View::Trajectory), at(View::Trajectory));
    let (run, first) = mouse.state.traj.trial.unwrap();
    click_in(&mut mouse, "rollouts", "rollouts-hide");
    type_keys(&mut keys, "b");
    assert!(mouse.state.traj.rail_hidden && keys.state.traj.rail_hidden);
    assert!(!shown(&mouse, "rollouts") && shown(&mouse, "rollout-switcher"));
    click(&mut mouse, "rollout-switcher/rollout-next");
    type_keys(&mut keys, "]");
    assert_eq!(mouse.state.traj.trial, Some((run, first + 1)));
    assert_eq!(state(&mouse), state(&keys));
    click(&mut mouse, "rollout-switcher/rollout-prev");
    assert_eq!(mouse.state.traj.trial, Some((run, first)));
    click(&mut mouse, "rollout-switcher/rollouts-show");
    assert!(!mouse.state.traj.rail_hidden && shown(&mouse, "rollouts"));
}

#[test]
fn a_paused_snapshot_offers_jump_to_live_only_after_reconnecting() {
    let mut app = App::demo();
    app.view = View::Trajectory;
    let (run, attempt) = live_trial(&app);
    app.traj.open(run, attempt, false);
    app.conn = offline();
    let mut rt = open(app);
    assert!(shown(&rt, "activity"));
    assert!(!shown(&rt, "jump-live"));
    rt.update(|s, _| s.conn = online());
    rt.frame(DT);
    assert!(shown(&rt, "jump-live"));
}

#[test]
fn jump_to_live_resumes_following_as_f_does() {
    let mut app = App::demo();
    let (r, t) = live_trial(&app);
    app.view = View::Trajectory;
    app.traj.open(r, t, true);
    let mut rt = open(app);
    assert!(!shown(&rt, "jump-live"));
    let earlier = earlier_step(&rt);
    click(&mut rt, &format!("step-{earlier}"));
    assert!(!rt.state.traj.follow);
    click(&mut rt, "activity/jump-live");
    assert!(rt.state.traj.follow && !shown(&rt, "jump-live"));
    let n = rt.state.data.runs[r].trials[t].steps.len();
    assert_eq!(rt.state.traj.step.min(n - 1), n - 1);
}

/// A drawn step other than the newest.
fn earlier_step(rt: &Rt) -> usize {
    let (r, t) = rt.state.traj.trial.unwrap();
    let last = rt.state.data.runs[r].trials[t].steps.len() - 1;
    (0..last)
        .rev()
        .find(|i| {
            found(rt, &format!("step-{i}"))
                .iter()
                .any(|e| e.visible[3] > 8.0)
        })
        .expect("an earlier step is on screen")
}

// ---- pareto ----

/// Runs with a point of their own to press: drawn, not highlighted, not under another point.
fn clear_points(rt: &Rt) -> Vec<usize> {
    let before = rt.state.pareto.highlight.clone();
    (0..rt.state.data.runs.len())
        .filter(|&i| {
            let id = &rt.state.data.runs[i].id;
            let dot = format!("dot-{id}");
            before.as_ref() != Some(id)
                && rt.find(&dot).is_some_and(|(x, y)| {
                    rt.elements_at(x, y)
                        .first()
                        .is_some_and(|hit| format!("{hit:?}").contains(&dot))
                })
        })
        .collect()
}

#[test]
fn a_pareto_point_highlights_its_run_and_a_second_click_opens_it() {
    let mut rt = at(View::Pareto);
    rt.settle_all();
    rt.frame(DT);
    // Name the default highlight, so a first click on any other point is a first click.
    type_keys(&mut rt, "h");
    let points = clear_points(&rt);
    assert!(points.len() > 1, "{points:?}");
    for &i in &points {
        let id = rt.state.data.runs[i].id.clone();
        click(&mut rt, &format!("dot-{id}"));
        assert_eq!(rt.state.pareto.highlight.as_deref(), Some(id.as_str()));
        assert_eq!(rt.state.view, View::Pareto);
    }
    let last = *points.last().unwrap();
    let dot = format!("dot-{}", rt.state.data.runs[last].id);

    // From the same highlight, Enter lands where the second click does.
    let mut keys = at(View::Pareto);
    keys.state.pareto.highlight = rt.state.pareto.highlight.clone();
    assert!(press(&mut keys, &key(Key::Enter)));
    click(&mut rt, &dot);
    assert_eq!((rt.state.view, rt.state.runs.run), (View::Runs, last));
    assert_eq!(state(&rt), state(&keys));
}

#[test]
fn pareto_labels_and_small_multiple_names_highlight_their_run() {
    for prefix in ["label", "reliability/name", "latency/name"] {
        let mut rt = at(View::Pareto);
        type_keys(&mut rt, "h");
        let current = rt.state.pareto.highlight.clone();
        let id = rt
            .state
            .data
            .runs
            .iter()
            .map(|r| r.id.clone())
            .find(|id| Some(id) != current.as_ref() && named(&rt, prefix, id).is_some())
            .unwrap_or_else(|| panic!("{prefix}: nothing else to press"));
        let path = named(&rt, prefix, &id).unwrap();
        bring_down(&mut rt, "pareto-scroll", &path);
        click(&mut rt, &path);
        assert_eq!(rt.state.pareto.highlight, Some(id), "{prefix}");
    }
}

/// The full path of a figure's mark for run `id`, where `prefix` is `figure/mark` or `mark`.
fn named(rt: &Rt, prefix: &str, id: &str) -> Option<String> {
    let (figure, mark) = prefix.split_once('/').unwrap_or(("scatter", prefix));
    let end = format!("/{mark}-{id}");
    rt.elements()
        .into_iter()
        .map(|e| e.path)
        .find(|p| p.contains(&format!("/{figure}/")) && p.ends_with(&end))
}

/// Wheels `scroll` down until the element at `path` is in view.
fn bring_down(rt: &mut Rt, scroll: &str, path: &str) {
    let (x, y) = rt.find(scroll).expect("the page scrolls");
    for _ in 0..60 {
        rt.settle_all();
        rt.frame(DT);
        let e = rt.elements().into_iter().find(|e| e.path == path);
        if e.is_some_and(|e| e.visible[3] >= e.rect[3] - 0.5) {
            return;
        }
        rt.wheel(x, y, -60.0);
        rt.frame(DT);
    }
    panic!("{path} never came into view");
}

#[test]
fn the_cost_scale_toggles_by_click_as_s_does() {
    let (mut mouse, mut keys) = (at(View::Pareto), at(View::Pareto));
    for linear in [true, false] {
        click(&mut mouse, "scale");
        type_keys(&mut keys, "s");
        assert_eq!(!mouse.state.pareto.log, linear);
        assert_eq!(state(&mouse), state(&keys));
    }
}

// ---- diff ----

/// Task ids of the drawn flip rows, top to bottom, and whether each is open.
fn flips(rt: &Rt) -> Vec<(String, bool)> {
    rt.elements()
        .into_iter()
        .filter(|e| !e.exiting)
        .filter_map(|e| {
            let task = e.key.as_deref()?.strip_prefix("row-")?.to_owned();
            Some((task, e.expanded?))
        })
        .collect()
}

#[test]
fn a_flip_row_selects_and_opens_its_side_by_side_as_enter_does() {
    let (mut mouse, mut keys) = (at(View::Diff), at(View::Diff));
    let rows = flips(&mouse);
    assert!(rows.len() > 1);
    let (n, (task, open)) = rows.into_iter().enumerate().next_back().unwrap();
    assert!(!open);
    let path = found(&mouse, &format!("row-{task}")).remove(0).path;
    bring_down(&mut mouse, "flips", &path);
    click(&mut mouse, &format!("row-{task}"));
    type_keys(&mut keys, &"j".repeat(n));
    assert!(press(&mut keys, &key(Key::Enter)));
    for rt in [&mouse, &keys] {
        assert!(barred(rt, &format!("row-{task}")));
        let open: Vec<String> = flips(rt)
            .into_iter()
            .filter_map(|(t, open)| open.then_some(t))
            .collect();
        assert_eq!(open, [task.as_str()]);
        assert!(shown(rt, &format!("panel-{task}")));
        assert!(!found(rt, "side-A").is_empty() && !found(rt, "side-B").is_empty());
    }
    // A second press folds it.
    click(&mut mouse, &format!("row-{task}"));
    assert!(flips(&mouse).iter().all(|(_, open)| !open));
    assert!(barred(&mouse, &format!("row-{task}")));
}

#[test]
fn a_flip_opened_at_the_fold_scrolls_into_view() {
    let mut app = App::demo();
    app.view = View::Diff;
    let mut rt = runtime(app, (WINDOW.0, 560.0), true);
    rt.frame(0.0);
    assert!(press(&mut rt, &key(Key::Escape)), "the open flip folds");
    // The unchanged tasks start folded into one row; listed, they run past the fold.
    click(&mut rt, "unchanged");
    let whole = |e: &ElementInfo| e.visible[3] >= e.rect[3] - 0.5;
    let rows = flips(&rt);
    let lowest = rows
        .iter()
        .rposition(|(t, _)| whole(&found(&rt, &format!("row-{t}"))[0]))
        .expect("a row on screen");
    assert!(lowest + 1 < rows.len(), "the list runs past the fold");
    let task = &rows[lowest].0;
    click(&mut rt, &format!("row-{task}"));
    rt.settle_all();
    rt.frame(DT);
    let panel = found(&rt, &format!("panel-{task}")).remove(0);
    assert!(panel.visible[3] > 60.0, "{:?}", panel.visible);
}

#[test]
fn the_pickers_and_swap_change_the_pair_as_their_keys_do() {
    let (mut mouse, mut keys) = (at(View::Diff), at(View::Diff));
    for (target, cap) in [("slot-a", "a"), ("slot-b", "b"), ("swap", "s")] {
        let before = (mouse.state.diff.a, mouse.state.diff.b);
        click(&mut mouse, target);
        type_keys(&mut keys, cap);
        let after = (mouse.state.diff.a, mouse.state.diff.b);
        match target {
            "slot-a" => assert!(after.0 != before.0 && after.1 == before.1),
            "slot-b" => assert!(after.0 == before.0 && after.1 != before.1),
            _ => assert_eq!(after, (before.1, before.0)),
        }
        assert_eq!(state(&mouse), state(&keys));
    }
}

#[test]
fn each_side_of_an_open_flip_opens_its_own_trace() {
    for (side, candidate) in [("side-A", false), ("side-B", true)] {
        let mut rt = at(View::Diff);
        let (task, _) = flips(&rt)
            .into_iter()
            .find(|(_, open)| *open)
            .expect("the first regression opens by itself");
        let run = if candidate {
            rt.state.diff.b
        } else {
            rt.state.diff.a
        };
        let trace = inside(&rt, side, "open-trace");
        click(&mut rt, &trace);
        assert_eq!(rt.state.view, View::Trajectory);
        let (r, t) = rt.state.traj.trial.unwrap();
        assert_eq!(r, run);
        assert_eq!(rt.state.data.runs[r].trials[t].rec.task_id, task);
    }
}

// ---- tasks & mine ----

#[test]
fn the_studio_tabs_switch_as_tab_does() {
    let (mut mouse, mut keys) = (at(View::Tasks), at(View::Tasks));
    for (id, miner) in [("mine", true), ("tasks", false)] {
        click(&mut mouse, &format!("studio-tabs/tab-{id}"));
        assert!(press(&mut keys, &key(Key::Tab)));
        assert_eq!(mouse.state.tasks.miner, miner);
        assert_eq!(state(&mouse), state(&keys));
        assert!(shown(&mouse, &format!("{id}-body")));
    }
}

/// Keys of the drawn rows under `list` that start with `prefix`, top to bottom.
fn rows(rt: &Rt, list: &str, prefix: &str) -> Vec<String> {
    rt.elements()
        .into_iter()
        .filter(|e| !e.exiting && e.path.contains(&format!("/{list}/")) && e.role == "row")
        .filter_map(|e| e.key.filter(|k| k.starts_with(prefix)))
        .collect()
}

#[test]
fn a_task_row_and_a_session_row_select_as_j_does() {
    for (list, prefix, miner) in [
        ("task-rows", "task-", false),
        ("session-rows", "session-", true),
    ] {
        let studio = || {
            let mut rt = at(View::Tasks);
            rt.update(|s, _| s.tasks.miner = miner);
            rt.frame(DT);
            rt
        };
        let (mut mouse, mut keys) = (studio(), studio());
        let listed = rows(&mouse, list, prefix);
        assert!(listed.len() > 2, "{list}: {listed:?}");
        assert!(barred(&mouse, &listed[0]));
        for _ in 0..2 {
            type_keys(&mut keys, "j");
        }
        click(&mut mouse, &listed[2]);
        for rt in [&mouse, &keys] {
            assert!(barred(rt, &listed[2]), "{list}");
            assert!(!barred(rt, &listed[0]), "{list}");
        }
        // The detail pane is about the pressed row.
        let label = found(&mouse, &listed[2]).remove(0).label.unwrap();
        let heading = mouse
            .elements()
            .into_iter()
            .filter(|e| e.role == "heading")
            .any(|e| e.text.as_deref() == Some(label.as_str()));
        assert!(heading, "{label} heads the detail");
    }
}

/// Keys of the drawn buttons that start with `prefix`, in tree order.
fn buttons(rt: &Rt, prefix: &str) -> Vec<String> {
    rt.elements()
        .into_iter()
        .filter(|e| !e.exiting && e.role == "button")
        .filter_map(|e| e.key.filter(|k| k.starts_with(prefix)))
        .collect()
}

#[test]
fn a_result_line_opens_that_runs_attempt() {
    let mut rt = at(View::Tasks);
    let result = buttons(&rt, "result-").remove(0);
    let run = rt
        .state
        .data
        .run_index(result.trim_start_matches("result-"))
        .unwrap();
    click(&mut rt, &result);
    assert_eq!(rt.state.view, View::Trajectory);
    assert_eq!(rt.state.traj.trial.map(|(r, _)| r), Some(run));
}

#[test]
fn draft_task_drafts_the_selected_session_as_enter_does() {
    let mut app = App::demo();
    app.view = View::Tasks;
    app.tasks.show_miner();
    for m in &mut app.data.sessions {
        m.drafted = None;
    }
    let mut rt = open(app);
    click(&mut rt, "draft-task");
    let drafted = |s: &App| {
        s.data
            .sessions
            .iter()
            .filter(|m| m.drafted.is_some())
            .count()
    };
    assert_eq!(drafted(&rt.state), 1);
    assert!(shown(&rt, "copy-draft"));
}

#[test]
fn an_engine_row_selects_as_j_does() {
    let (mut mouse, mut keys) = (at(View::Engines), at(View::Engines));
    for i in 1..mouse.state.data.engines.rows.len() {
        let row = format!("engine-{}", mouse.state.data.engines.rows[i].kind);
        click(&mut mouse, &row);
        type_keys(&mut keys, "j");
        assert!(barred(&mouse, &row) && barred(&keys, &row));
    }
}

// ---- overlays ----

#[test]
fn commands_opens_the_palette_and_a_result_runs() {
    let (mut mouse, mut keys) = (at(View::Runs), at(View::Runs));
    click(&mut mouse, "nav-commands");
    assert!(press(&mut keys, &ctrl('k')));
    assert!(mouse.state.ws.palette.is_open() && keys.state.ws.palette.is_open());
    click(
        &mut mouse,
        &format!("palette-row-go:{}", View::Pareto.key()),
    );
    assert_eq!(mouse.state.view, View::Pareto);
    assert!(!mouse.state.ws.palette.is_open());
}

#[test]
fn palette_escape_pops_the_direction_step_before_closing() {
    let mut rt = at(View::Runs);
    assert!(press(&mut rt, &ctrl('k')));
    rt.update(|s, tx| {
        assert!(s.ws.run_builtin("direction", tx));
    });
    rt.frame(DT);
    assert_eq!(rt.state.ws.palette.breadcrumbs().len(), 1);
    assert!(press(&mut rt, &key(Key::Escape)));
    assert!(rt.state.ws.palette.is_open());
    assert!(rt.state.ws.palette.breadcrumbs().is_empty());
    assert!(press(&mut rt, &key(Key::Escape)));
    assert!(!rt.state.ws.palette.is_open());
    type_keys(&mut rt, ",");
    assert_eq!(rt.state.dialog, Some(Dialog::Settings));
}

#[test]
fn a_press_outside_closes_what_is_open_and_reaches_nothing_under_it() {
    for over in ["palette", "shortcuts", "new-run", "settings"] {
        let mut rt = at(View::Runs);
        rt.settle_all();
        rt.frame(DT);
        let (x, y) = rt.find("nav-engines").unwrap();
        rt.update(|s, tx| match over {
            "palette" => s.ws.palette.open(),
            "settings" => {
                s.open_dialog(Dialog::Settings);
            }
            "shortcuts" => {
                s.open_dialog(Dialog::Shortcuts);
            }
            _ => s.open_new_run(tx),
        });
        rt.frame(DT);
        rt.settle_all();
        rt.frame(DT);
        click_at(&mut rt, x, y);
        assert!(!rt.state.ws.palette.is_open(), "{over}");
        assert_eq!(rt.state.dialog, None, "{over}");
        assert_eq!(rt.state.view, View::Runs, "{over}: the nav was covered");
        // The keyboard is the workspace's again.
        type_keys(&mut rt, "2");
        assert_eq!(rt.state.view, View::Trajectory, "{over}");
    }
}

#[test]
fn a_press_inside_a_sheet_keeps_it_and_its_close_button_closes_it() {
    let mut rt = at(View::Runs);
    click(&mut rt, "nav-keys");
    assert_eq!(rt.state.dialog, Some(Dialog::Shortcuts));
    click(&mut rt, "shortcut-columns");
    assert_eq!(rt.state.dialog, Some(Dialog::Shortcuts));
    let close = inside(&rt, "shortcuts-dialog", "close");
    click(&mut rt, &close);
    assert_eq!(rt.state.dialog, None);
}

#[test]
fn the_new_run_sheet_is_composed_and_launched_by_click() {
    let mut rt = at(View::Runs);
    type_keys(&mut rt, "n");
    click(&mut rt, "harness-2");
    click(&mut rt, "engine-0");
    click(&mut rt, "attempts-2");
    let n = &rt.state.new_run;
    assert_eq!((n.harness, n.engine, n.k.value()), (2, 0, 5.));
    let toasts = rt.state.ws.toasts.len();
    click(&mut rt, "new-run-launch");
    assert_eq!(rt.state.dialog, None);
    assert_eq!(rt.state.ws.toasts.len(), toasts + 1);

    type_keys(&mut rt, "n");
    click(&mut rt, "new-run-cancel");
    assert_eq!(rt.state.dialog, None);
}

// ---- hover, press and dead ground ----

/// One of each kind of hand-built control, and the workspace it is in.
fn controls(app: &App) -> Vec<(View, String)> {
    let runs = &app.data.runs;
    let last = &runs[runs.len() - 1].id;
    let (_, trial) = live_trial(app);
    let live = &runs[live_trial(app).0].id;
    let (trace, studio, pareto) = (at(View::Trajectory), at(View::Tasks), at(View::Pareto));
    let dot = clear_points(&pareto)[0];
    let engine = &app.data.engines.rows[app.data.engines.rows.len() - 1].kind;
    vec![
        (View::Runs, format!("run-{last}")),
        (View::Runs, format!("tick-0-{trial}")),
        (View::Runs, live_pill(app)),
        (View::Runs, format!("live-{live}")),
        (View::Trajectory, "step-1".into()),
        (View::Trajectory, buttons(&trace, "attempt-").remove(0)),
        (View::Pareto, format!("dot-{}", runs[dot].id)),
        (View::Pareto, "scale".into()),
        (View::Diff, "slot-a".into()),
        (View::Diff, "slot-b".into()),
        (View::Diff, "swap".into()),
        (View::Diff, "open-trace".into()),
        (View::Tasks, rows(&studio, "task-rows", "task-").remove(1)),
        (View::Tasks, buttons(&studio, "result-").remove(0)),
        (View::Engines, format!("engine-{engine}")),
    ]
}

#[test]
fn hovering_lights_a_control_and_changes_nothing() {
    for (view, target) in controls(&App::demo()) {
        let mut rt = at(view);
        rt.settle_all();
        rt.frame(DT);
        let before = state(&rt);
        let (x, y) = rt.find(&target).unwrap_or_else(|| panic!("{target}"));
        let resting = look(&rt, &target);
        rt.pointer_move(x, y);
        rt.frame(DT);
        rt.settle_all();
        rt.frame(DT);
        assert_ne!(resting, look(&rt, &target), "{target} looks no different");
        assert_eq!(before, state(&rt), "{target}");
    }
}

#[test]
fn a_held_control_shows_it_and_letting_go_elsewhere_does_nothing() {
    for (view, target) in controls(&App::demo()) {
        let mut rt = at(view);
        rt.settle_all();
        rt.frame(DT);
        let before = state(&rt);
        let (x, y) = rt.find(&target).unwrap_or_else(|| panic!("{target}"));
        rt.pointer_move(x, y);
        rt.frame(DT);
        rt.settle_all();
        rt.frame(DT);
        let hovered = look(&rt, &target);
        rt.pointer_down(x, y);
        rt.frame(DT);
        rt.settle_all();
        rt.frame(DT);
        assert_ne!(hovered, look(&rt, &target), "{target} looks no different");
        // Out of the window's content, onto the hint bar.
        rt.pointer_move(WINDOW.0 / 2.0, WINDOW.1 - 4.0);
        rt.pointer_up(WINDOW.0 / 2.0, WINDOW.1 - 4.0);
        rt.frame(DT);
        assert_eq!(before, state(&rt), "{target}");
    }
}

/// How a control is washed: its own resolved fill, and the row idiom's hover shape in it.
fn look(rt: &Rt, key: &str) -> impl PartialEq + std::fmt::Debug + use<> {
    let wash = found(rt, &format!("{key}/hover-wash"));
    (
        found(rt, key).remove(0).effective_fill,
        wash.first().map(|e| e.opacity),
    )
}

#[test]
fn dead_ground_ignores_the_pointer() {
    for (view, targets) in [
        (
            View::Runs,
            &["run-head", "summary", "matrix-head", "rail-title", "brand"][..],
        ),
        (View::Trajectory, &["traj-head/verdict"]),
        (View::Pareto, &["pareto-head"]),
        (View::Diff, &["diff-header", "diff-head", "finding"]),
        (View::Tasks, &["tasks-header", "task-head"]),
        (View::Engines, &["hints"]),
    ] {
        let mut rt = at(view);
        let before = state(&rt);
        for target in targets {
            click(&mut rt, target);
            assert_eq!(before, state(&rt), "{view:?} {target}");
        }
        // The corners and just past them.
        let (w, h) = WINDOW;
        for (x, y) in [
            (0.0, 0.0),
            (w - 1.0, h - 1.0),
            (w + 40.0, h + 40.0),
            (-5.0, -5.0),
        ] {
            click_at(&mut rt, x, y);
            assert_eq!(before, state(&rt), "{view:?} ({x}, {y})");
        }
    }
}

// ---- nothing to show ----

fn vacant(conn: Conn) -> Rt {
    let mut app = App::with(Launch::default());
    app.conn = conn;
    assert!(app.data.runs.is_empty());
    open(app)
}

fn offline() -> Conn {
    Conn::Offline {
        attempt: 2,
        error: "connection refused".into(),
        retry_secs: 2.0,
    }
}

fn online() -> Conn {
    Conn::Online {
        version: "2.0.0".into(),
    }
}

#[test]
fn an_empty_bench_offers_a_new_run_and_the_fixture() {
    let mut rt = vacant(online());
    click(&mut rt, "empty-new-run");
    assert_eq!(rt.state.dialog, Some(Dialog::NewRun));
    click(&mut rt, "new-run-cancel");
    click(&mut rt, "load-demo");
    assert_eq!(rt.state.conn, Conn::Demo);
    assert!(!rt.state.data.runs.is_empty());
    // The matrix that replaces it answers straight away.
    let pill = live_pill(&rt.state);
    click(&mut rt, &pill);
    assert_eq!(rt.state.view, View::Trajectory);
}

#[test]
fn offline_retries_and_loads_the_fixture_by_click() {
    let mut rt = vacant(offline());
    click(&mut rt, "retry-now");
    assert_eq!(rt.state.ws.toasts.len(), 1);
    assert!(says(&rt, "Reconnecting to tbd"));
    assert_eq!(
        rt.state.conn,
        offline(),
        "only the daemon can bring it back"
    );
    click(&mut rt, "load-demo");
    assert_eq!(rt.state.conn, Conn::Demo);
    assert!(!shown(&rt, "offline-banner"));
}

#[test]
fn offline_with_a_snapshot_still_navigates() {
    let mut app = App::demo();
    app.conn = offline();
    let mut rt = open(app);
    assert!(shown(&rt, "offline-banner"));
    let pill = live_pill(&rt.state);
    click(&mut rt, &pill);
    assert_eq!(rt.state.view, View::Trajectory);
    click(&mut rt, "nav-diff");
    assert_eq!(rt.state.view, View::Diff);
}

#[test]
fn every_empty_workspace_takes_a_click_anywhere() {
    for conn in [online(), offline(), Conn::Connecting { since: 0.0 }] {
        for view in View::ALL {
            let mut app = App::with(Launch::default());
            app.data = Dataset::default();
            app.conn = conn.clone();
            app.view = view;
            let mut rt = open(app);
            for row in 0..9_u8 {
                click_at(&mut rt, WINDOW.0 * 0.95, 50.0 + 100.0 * f32::from(row));
            }
            assert_eq!(rt.state.dialog, None, "{view:?}");
        }
    }
}

#[test]
fn a_toast_closes_by_click() {
    let mut rt = at(View::Runs);
    rt.update(|s, tx| s.toast(Toast::new("Refreshed"), tx));
    rt.frame(DT);
    rt.settle_all();
    rt.frame(DT);
    let close = inside(&rt, "toast-region", "close");
    click(&mut rt, &close);
    assert!(!says(&rt, "Refreshed"));
}

// ---- the new-run sheet ----

/// The sheet, opened with `n` from `view`, settled and with its filter field focused.
fn sheet(view: View) -> Rt {
    let mut rt = at(view);
    type_keys(&mut rt, "n");
    rt.settle_all();
    rt.frame(DT);
    assert_eq!(rt.state.dialog, Some(Dialog::NewRun));
    rt
}

#[test]
fn typed_attempts_reach_the_exact_run_spec_and_preview() {
    for attempts in [2, 8, 16, 64, 999] {
        let mut rt = sheet(View::Runs);
        click(&mut rt, "run-k");
        rt.frame(0.65);
        rt.update(|s, tx| {
            assert!(s.new_run.tick(tx), "the click must wake the editor");
        });
        rt.frame(DT);
        rt.frame(DT);
        assert_eq!(focused(&rt).as_deref(), Some("run-k-input"));
        type_text(&mut rt, &attempts.to_string());
        rt.key(key(Key::Enter));
        rt.frame(DT);
        assert_eq!(rt.state.new_run.spec().k, attempts);
        assert!(
            rt.state
                .new_run
                .command()
                .contains(&format!("-k {attempts} "))
        );
    }
}

fn focused(rt: &Rt) -> Option<String> {
    rt.elements().into_iter().find(|e| e.focused)?.key
}

/// Types into whatever has the keyboard, through the runtime's own key path.
fn type_text(rt: &mut Rt, copy: &str) {
    for c in copy.chars() {
        rt.key(ch(c));
    }
    rt.frame(DT);
    rt.frame(DT);
}

/// The task rows the sheet has drawn, top to bottom.
fn picks(rt: &Rt) -> Vec<String> {
    rt.elements()
        .into_iter()
        .filter(|e| !e.exiting && e.role == "checkbox")
        .filter_map(|e| e.key?.strip_prefix("pick-").map(str::to_owned))
        .collect()
}

fn suite_tasks(rt: &Rt, suite: &str) -> Vec<String> {
    let tasks = rt.state.data.tasks.iter();
    tasks
        .filter(|t| t.suite == suite)
        .map(|t| t.id.clone())
        .collect()
}

#[test]
fn suite_chips_choose_whole_suites_and_all_of_them() {
    let mut rt = sheet(View::Runs);
    let suites: Vec<String> = rt.state.data.suites().into_iter().map(Into::into).collect();
    assert!(suites.len() > 2);
    assert_eq!(rt.state.new_run.suites, [suites[0].clone()]);
    // Every discovered suite has a chip that says how many tasks it holds.
    for suite in &suites {
        let chip = found(&rt, &format!("suite-chip-{suite}")).remove(0);
        let n = suite_tasks(&rt, suite).len();
        assert_eq!(
            chip.label.as_deref(),
            Some(format!("@{suite}, {n}").as_str())
        );
    }
    click(&mut rt, &format!("suite-chip-{}", suites[1]));
    assert_eq!(rt.state.new_run.suites, suites[..2]);
    assert!(says(&rt, &format!("@{}, @{}", suites[0], suites[1])));
    click(&mut rt, &format!("suite-chip-{}", suites[0]));
    assert_eq!(rt.state.new_run.suites, [suites[1].clone()]);
    assert_eq!(
        rt.state.new_run.targets(),
        [format!("@{}", suites[1])],
        "a second press takes the suite back out"
    );

    click(&mut rt, "suite-chip-all");
    assert!(rt.state.new_run.all);
    assert_eq!(rt.state.new_run.targets(), ["@all"]);
    let total = rt.state.data.tasks.len();
    assert!(says(&rt, &format!("{total} of {total}")));
    // From everything, a suite's chip narrows to that suite alone.
    click(&mut rt, &format!("suite-chip-{}", suites[2]));
    assert_eq!(rt.state.new_run.targets(), [format!("@{}", suites[2])]);
    assert_eq!(rt.state.dialog, Some(Dialog::NewRun));
}

#[test]
fn task_rows_tick_one_by_one_and_split_a_suite() {
    let mut rt = sheet(View::Runs);
    let suites: Vec<String> = rt.state.data.suites().into_iter().map(Into::into).collect();
    let (first, second) = (suite_tasks(&rt, &suites[0]), suite_tasks(&rt, &suites[1]));
    // Every task is in the list, and the list shows seven rows of them at a time.
    assert_eq!(picks(&rt).len(), rt.state.data.tasks.len());
    let list = found(&rt, crate::overlays::PICK_ROWS).remove(0);
    let row = found(&rt, &pick(&first[0])).remove(0);
    assert_eq!(list.rect[3], 7.0 * row.rect[3]);
    for id in [&second[0], &second[1]] {
        click(&mut rt, &pick(id));
    }
    assert_eq!(rt.state.new_run.picked, second[..2]);
    assert_eq!(rt.state.new_run.suites, [suites[0].clone()]);
    assert!(says(&rt, &format!("@{} + 2 tasks", suites[0])));
    assert!(says(&rt, &format!("2/{}", second.len())), "the chip counts");
    // The row last pressed is where the keys are.
    assert!(barred(&rt, &pick(&second[1])));

    // Unticking a task of a whole suite leaves the rest of that suite ticked.
    click(&mut rt, &pick(&first[0]));
    assert!(rt.state.new_run.suites.is_empty());
    let n = &rt.state.new_run;
    assert_eq!(n.picked.len(), first.len() - 1 + 2);
    assert!(!n.picked.contains(&first[0]));
    assert!(says(&rt, &format!("{} tasks selected", first.len() + 1)));
    click(&mut rt, &pick(&second[0]));
    assert!(!rt.state.new_run.picked.contains(&second[0]));
    let cmd = rt.state.new_run.command();
    assert!(cmd.contains(&second[1]) && !cmd.contains(&second[0]));
}

/// The command the sheet shows it will run.
fn previews(rt: &Rt) -> String {
    let parts = rt.elements().into_iter().filter(|e| !e.exiting);
    parts
        .filter(|e| e.path.contains("/new-run-command/parts/"))
        .filter_map(|e| e.text)
        .collect::<Vec<_>>()
        .join(" ")
}

fn pick(id: &str) -> String {
    crate::overlays::pick_key(id)
}

#[test]
fn typing_filters_the_list_and_the_keys_tick_what_is_left() {
    let mut rt = sheet(View::Runs);
    assert_eq!(
        focused(&rt).as_deref(),
        Some(crate::overlays::FILTER_INPUT),
        "the sheet opens ready to type"
    );
    let all = rt.state.data.tasks.len();
    // Letters scattered through one task's id.
    let target = rt.state.data.tasks[all - 1].id.clone();
    let loose: String = target.chars().filter(|c| *c != '-').step_by(2).collect();
    type_text(&mut rt, &loose);
    assert_eq!(rt.state.new_run.filter.text, loose);
    let drawn = picks(&rt);
    assert!(drawn.contains(&target), "{loose} finds {target}: {drawn:?}");
    assert!(drawn.len() < all.min(7));
    assert_eq!(
        rt.state.view,
        View::Runs,
        "typing never reaches the workspace"
    );

    // Down and Space, in the field: the second row, if there is one, else the only one.
    rt.key(key(Key::Down));
    rt.key(key(Key::Down));
    rt.key(ch(' '));
    rt.frame(DT);
    let at = (drawn.len() - 1).min(1);
    assert_eq!(rt.state.new_run.picked, [drawn[at].clone()]);
    assert_eq!(
        rt.state.new_run.filter.text, loose,
        "Space ticked, not typed"
    );
    // Enter does the same, and here takes it back out.
    rt.key(key(Key::Enter));
    rt.frame(DT);
    assert!(rt.state.new_run.picked.is_empty());
    assert_eq!(
        rt.state.dialog,
        Some(Dialog::NewRun),
        "Enter alone launches nothing"
    );

    // A click on a filtered row ticks it too.
    click(&mut rt, &pick(&target));
    assert_eq!(rt.state.new_run.picked, std::slice::from_ref(&target));

    // Nothing matches: the list says so, and the selection is untouched.
    rt.update(|s, _| s.new_run.filter = rune::TextEdit::new("zzzz"));
    rt.frame(DT);
    assert!(picks(&rt).is_empty());
    assert!(says(&rt, "No task matches"));
    assert_eq!(rt.state.new_run.picked, [target]);
}

#[test]
fn a_typed_selector_is_a_target_as_it_stands() {
    let mut rt = sheet(View::Runs);
    click(&mut rt, "suite-chip-all");
    click(&mut rt, "suite-chip-all");
    assert!(rt.state.new_run.targets().is_empty());
    click(&mut rt, crate::overlays::FILTER_INPUT);
    type_text(&mut rt, "./benchmarks/mine/new-task");
    assert_eq!(rt.state.new_run.targets(), ["./benchmarks/mine/new-task"]);
    assert!(says(&rt, "runs as typed"));
    assert!(
        rt.state
            .new_run
            .command()
            .starts_with("tb run ./benchmarks/mine/new-task --harness")
    );
    // Enter keeps it as a chip and frees the field for the next one.
    rt.key(key(Key::Enter));
    rt.frame(DT);
    assert_eq!(rt.state.new_run.custom, ["./benchmarks/mine/new-task"]);
    assert!(rt.state.new_run.filter.text.is_empty());
    assert!(shown(&rt, "custom-chip-0"));
    type_text(&mut rt, "tag:perf");
    assert_eq!(
        rt.state.new_run.targets(),
        ["./benchmarks/mine/new-task", "tag:perf"]
    );
    // The chip's press drops the kept selector.
    click(&mut rt, "custom-chip-0");
    assert_eq!(rt.state.new_run.targets(), ["tag:perf"]);
}

#[test]
fn a_model_chip_sets_the_model_in_one_click() {
    let mut rt = sheet(View::Runs);
    let models = crate::picker::NewRun::model_choices(&rt.state.data);
    assert!(
        models.len() > crate::picker::MODELS.len(),
        "runs add theirs"
    );
    assert_eq!(rt.state.new_run.model.text, models[0]);
    for i in [2, models.len() - 1, 0] {
        click(&mut rt, &format!("model-chip-{i}"));
        assert_eq!(rt.state.new_run.model.text, models[i]);
        assert!(
            rt.state
                .new_run
                .command()
                .contains(&format!("--model {} ", models[i]))
        );
        let chip = found(&rt, &format!("model-chip-{i}")).remove(0);
        assert_eq!(chip.label.as_deref(), Some(models[i].as_str()));
    }
    // The field is still free text.
    click(&mut rt, "new-run-model-input");
    assert_eq!(focused(&rt).as_deref(), Some("new-run-model-input"));
    rt.key(key(Key::End));
    type_text(&mut rt, "-x");
    assert_eq!(rt.state.new_run.model.text, format!("{}-x", models[0]));
    // The oracle takes no model and no mods: neither is offered.
    click(&mut rt, "harness-4");
    assert!(!shown(&rt, "model-chip-0") && !shown(&rt, "mod-0"));
}

#[test]
fn the_mod_stack_switches_and_custom_asks_for_its_path() {
    let mut rt = sheet(View::Runs);
    assert!(rt.state.new_run.command().contains(" --mod none "));
    assert!(!shown(&rt, "new-run-mod-input"));
    click(&mut rt, "mod-1");
    assert_eq!(rt.state.new_run.mods, 1);
    assert!(
        rt.state
            .new_run
            .command()
            .contains(" --mod ~/Programming/dotagents ")
    );
    assert!(says(&rt, "--mod ~/Programming/dotagents"), "in the preview");

    click(&mut rt, "mod-2");
    rt.settle_all();
    rt.frame(DT);
    assert!(shown(&rt, "new-run-mod-input"));
    assert_eq!(focused(&rt).as_deref(), Some("new-run-mod-input"));
    // No path yet: the launch is refused in place.
    click(&mut rt, "new-run-launch");
    assert_eq!(rt.state.dialog, Some(Dialog::NewRun));
    assert!(says(&rt, crate::picker::NO_MOD));
    assert_eq!(
        focused(&rt).as_deref(),
        Some("new-run-mod-input"),
        "the keyboard is on the field at fault"
    );
    type_text(&mut rt, "./mods/lean");
    assert_eq!(rt.state.new_run.spec().mods, ["./mods/lean"]);
    assert!(previews(&rt).contains(" --mod ./mods/lean --engine"));
    assert_eq!(previews(&rt), rt.state.new_run.command());

    click(&mut rt, "mod-0");
    assert!(!shown(&rt, "new-run-mod-input"));
    assert_eq!(rt.state.new_run.spec().mods, ["none"]);
    let toasts = rt.state.ws.toasts.len();
    click(&mut rt, "new-run-launch");
    assert_eq!(rt.state.dialog, None);
    assert_eq!(rt.state.ws.toasts.len(), toasts + 1);
}

#[test]
fn run_in_the_task_pane_opens_the_sheet_on_that_task_as_n_does() {
    let (mut mouse, mut keys) = (at(View::Tasks), at(View::Tasks));
    let listed = rows(&mouse, "task-rows", "task-");
    click(&mut mouse, &listed[2]);
    type_keys(&mut keys, "jj");
    let id = listed[2].trim_start_matches("task-").to_owned();
    click(&mut mouse, "task-run");
    type_keys(&mut keys, "n");
    for rt in [&mut mouse, &mut keys] {
        rt.settle_all();
        rt.frame(DT);
        assert_eq!(rt.state.dialog, Some(Dialog::NewRun));
        assert_eq!(rt.state.new_run.targets(), std::slice::from_ref(&id));
        assert!(says(rt, "1 task selected"));
        assert!(previews(rt).starts_with(&format!("tb run {id} --harness")));
        assert!(barred(rt, &pick(&id)), "the list is on that task");
    }
    assert_eq!(state(&mouse), state(&keys));

    // Esc closes it, and the single keys are the workspace's again.
    mouse.key(key(Key::Escape));
    mouse.frame(DT);
    mouse.settle_all();
    mouse.frame(DT);
    assert_eq!(mouse.state.dialog, None);
    assert_eq!(
        focused(&mouse),
        None,
        "nothing is left holding the keyboard"
    );
    type_keys(&mut mouse, "j");
    assert!(barred(&mouse, &listed[3]));
    type_keys(&mut mouse, "1");
    assert_eq!(mouse.state.view, View::Runs);
    // From here the sheet remembers the task it was last opened on.
    type_keys(&mut mouse, "n");
    assert_eq!(mouse.state.new_run.targets(), [id]);
}

#[test]
fn the_sheet_fits_the_window_without_scrolling_its_body() {
    for size in [WINDOW, (960.0, 640.0)] {
        for custom in [false, true] {
            let mut app = App::demo();
            app.view = View::Runs;
            let mut rt = runtime(app, size, true);
            rt.frame(0.0);
            type_keys(&mut rt, "n");
            rt.update(|s, _| s.new_run.mods = if custom { 2 } else { 0 });
            rt.settle_all();
            rt.frame(DT);
            let edge = |key: &str| {
                let e = found(&rt, key).remove(0);
                (e.rect[1], e.rect[1] + e.rect[3])
            };
            let (top, bottom) = edge("new-run-dialog");
            assert!(top >= 0.0 && bottom <= size.1, "{size:?}: {top}..{bottom}");
            // The command and the footer are both on screen, whole.
            let (_, cmd) = edge("new-run-command");
            let (launch, _) = edge("new-run-launch");
            assert!(
                cmd < launch,
                "{size:?} custom={custom}: {cmd} over {launch}"
            );
            let (_, fields) = edge("new-run-fields");
            assert!(
                fields <= launch,
                "{size:?} custom={custom}: the body is cut"
            );
        }
    }
}
