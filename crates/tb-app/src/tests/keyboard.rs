//! Start at the demo launch screen. Every interaction, including typing and dismissal,
//! goes through Rune so focused widgets can consume keys before the workspace does.

use super::{App, Dialog, Key, KeyEvent, Pane, Runtime, View, WINDOW, app, ch, ctrl, key, runtime};
use crate::views::trajectory::Tab;

type Rt = Runtime<App>;

fn start(app: App) -> Rt {
    let mut rt = runtime(app, WINDOW, true);
    rt.on_key = Some(app::on_key);
    rt.poll = Some(app::poll);
    rt.frame(0.);
    rt
}

fn send(rt: &mut Rt, event: KeyEvent) {
    rt.key(event);
    // Apply the event, then draw any deferred focus request against the new tree.
    rt.frame(1. / 60.);
    rt.frame(1. / 60.);
}

fn press(rt: &mut Rt, k: Key) {
    send(rt, key(k));
}

fn type_keys(rt: &mut Rt, text: &str) {
    for c in text.chars() {
        send(rt, ch(c));
    }
}

fn shown(rt: &Rt, suffix: &str) -> bool {
    let end = format!("/{suffix}");
    rt.elements()
        .iter()
        .any(|e| !e.exiting && e.path.ends_with(&end))
}

fn focused(rt: &Rt) -> Option<String> {
    rt.elements()
        .into_iter()
        .find(|e| !e.exiting && e.focused)?
        .key
}

fn says(rt: &Rt, text: &str) -> bool {
    rt.elements()
        .iter()
        .any(|e| !e.exiting && e.text.as_deref().is_some_and(|t| t.contains(text)))
}

#[test]
fn rail_enter_focuses_tasks_and_attempt_enter_opens_the_exact_trial() {
    let mut rt = start(App::demo());
    press(&mut rt, Key::Down);
    assert_eq!(rt.state.runs.run, 1);
    type_keys(&mut rt, "k");
    assert_eq!(rt.state.runs.run, 0);
    type_keys(&mut rt, "ji");
    assert!(shown(&rt, "run-info-sheet"));
    press(&mut rt, Key::Escape);
    assert!(!shown(&rt, "run-info-sheet"));
    assert_eq!(rt.state.runs.pane, Pane::Rail);
    press(&mut rt, Key::Enter);
    assert_eq!(rt.state.view, View::Runs);
    assert_eq!(rt.state.runs.pane, Pane::Matrix);
    let row = rt.state.runs.task;
    type_keys(&mut rt, "j");
    assert_ne!(rt.state.runs.task, row);
    press(&mut rt, Key::Up);
    assert_eq!(rt.state.runs.task, row);
    let task = &rt.state.data.matrix_tasks()[row];
    let mut attempts: Vec<_> = rt.state.data.runs[1]
        .trials
        .iter()
        .enumerate()
        .filter(|(_, t)| &t.rec.task_id == task)
        .map(|(i, t)| (t.rec.attempt, i))
        .collect();
    attempts.sort_unstable();
    let second = attempts[1].1;
    press(&mut rt, Key::Right);
    assert_eq!(rt.state.runs.pane, Pane::Attempt);
    type_keys(&mut rt, "l");
    assert!(shown(&rt, &format!("attempt-1-{second}")));
    assert!(shown(&rt, &format!("tick-1-{second}")));
    press(&mut rt, Key::Enter);
    assert_eq!(rt.state.view, View::Trajectory);
    assert_eq!(rt.state.traj.trial, Some((1, second)));
    for pane in [Pane::Attempt, Pane::Matrix, Pane::Rail] {
        press(&mut rt, Key::Escape);
        assert_eq!(rt.state.view, View::Runs);
        assert_eq!(rt.state.runs.pane, pane);
        assert_eq!((rt.state.runs.run, rt.state.runs.task), (1, row));
    }
    type_keys(&mut rt, "ll");
    assert_eq!(rt.state.runs.pane, Pane::Attempt);
    press(&mut rt, Key::Left);
    assert_eq!(rt.state.runs.pane, Pane::Matrix);
    type_keys(&mut rt, "h");
    assert_eq!(rt.state.runs.pane, Pane::Rail);
}

#[test]
fn shift_h_reveals_an_incomplete_run_and_rehomes_selection_when_hidden() {
    let mut app = App::demo();
    let stopped = &mut app.data.runs[1];
    stopped.trials.clear();
    stopped.status = tb_core::RunStatus::Cancelled;
    let row = format!("run-{}", stopped.id);
    let mut rt = start(app);
    assert!(shown(&rt, "rail-zero"));
    assert!(!shown(&rt, &row));
    type_keys(&mut rt, "j");
    assert_eq!(rt.state.runs.run, 2);
    type_keys(&mut rt, "Hk");
    assert_eq!(rt.state.runs.run, 1);
    assert!(shown(&rt, &format!("{row}/select-bar")));
    type_keys(&mut rt, "R");
    assert!(rt.state.resume.is_armed());
    assert_eq!(rt.state.dialog, None);
    press(&mut rt, Key::Escape);
    assert!(!rt.state.resume.is_armed());
    type_keys(&mut rt, "H");
    assert!(!shown(&rt, &row));
    assert_ne!(rt.state.runs.run, 1);
    let id = &rt.state.data.runs[rt.state.runs.run].id;
    assert!(shown(&rt, &format!("run-{id}/select-bar")));
}

#[test]
fn tab_reaches_advanced_from_the_new_run_filter() {
    let mut rt = start(App::demo());
    type_keys(&mut rt, "n");
    assert_eq!(focused(&rt).as_deref(), Some(crate::overlays::FILTER_INPUT));
    assert!(!rt.state.new_run.advanced && !shown(&rt, "add-variant"));
    for _ in 0..36 {
        press(&mut rt, Key::Tab);
        if focused(&rt).as_deref() == Some("run-mode-0") {
            break;
        }
    }
    assert_eq!(focused(&rt).as_deref(), Some("run-mode-0"));
    press(&mut rt, Key::Right);
    assert!(rt.state.new_run.advanced && shown(&rt, "add-variant"));
    press(&mut rt, Key::Escape);
    assert_eq!(rt.state.dialog, None);
    type_keys(&mut rt, "j");
    assert_eq!(rt.state.runs.run, 1);
}

#[test]
fn options_focus_and_escape_stay_local_to_the_workspace() {
    let mut rt = start(App::demo());
    for (view, controls) in [
        (View::Tasks, "studio-settings"),
        (View::Engines, "engine-controls"),
    ] {
        send(&mut rt, ch(view.digit()));
        assert!(!shown(&rt, controls));
        type_keys(&mut rt, "i");
        assert!(shown(&rt, controls), "{view:?}");
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.focused && e.path.contains(controls)),
            "{view:?}"
        );
        press(&mut rt, Key::Escape);
        assert!(!shown(&rt, controls));
        assert_eq!(rt.state.view, view);
    }
}

#[test]
fn pareto_and_diff_options_edit_the_chosen_control_and_cancel_nested_pickers() {
    let mut rt = start(App::demo());
    type_keys(&mut rt, "3o");
    assert!(shown(&rt, "pareto-controls"));
    let axis = rt.state.pareto.x_axis;
    press(&mut rt, Key::Right);
    assert_ne!(rt.state.pareto.x_axis, axis);
    press(&mut rt, Key::Tab);
    type_keys(&mut rt, "j");
    press(&mut rt, Key::Enter);
    assert!(shown(&rt, "suite-list"));
    press(&mut rt, Key::Escape);
    assert!(!shown(&rt, "suite-list") && shown(&rt, "pareto-controls"));
    press(&mut rt, Key::Escape);
    assert!(!shown(&rt, "pareto-controls"));
    assert_eq!(rt.state.view, View::Pareto);

    type_keys(&mut rt, "4o");
    assert!(shown(&rt, "diff-controls"));
    let pair = (rt.state.diff.a, rt.state.diff.b);
    press(&mut rt, Key::Enter);
    assert!(shown(&rt, "run-list"));
    type_keys(&mut rt, "j");
    press(&mut rt, Key::Escape);
    assert!(!shown(&rt, "run-list") && shown(&rt, "diff-controls"));
    assert_eq!((rt.state.diff.a, rt.state.diff.b), pair);
    press(&mut rt, Key::Tab);
    press(&mut rt, Key::Enter);
    assert_eq!((rt.state.diff.a, rt.state.diff.b), (pair.1, pair.0));
    press(&mut rt, Key::Escape);
    assert!(!shown(&rt, "diff-controls"));
    assert_eq!(rt.state.view, View::Diff);
}

#[test]
fn sheets_block_workspace_keys_and_escape_returns_control() {
    let mut rt = start(App::demo());
    for (shortcut, dialog) in [
        ('n', Dialog::NewRun),
        (',', Dialog::Settings),
        ('?', Dialog::Shortcuts),
    ] {
        send(&mut rt, ch(shortcut));
        assert_eq!(rt.state.dialog, Some(dialog));
        assert!(rt.state.ws.layers.hit("dialog").is_some());
        if dialog == Dialog::NewRun {
            assert_eq!(focused(&rt).as_deref(), Some(crate::overlays::FILTER_INPUT));
        }
        type_keys(&mut rt, "j6");
        if dialog == Dialog::NewRun {
            assert_eq!(rt.state.new_run.filter.text, "j6");
        }
        assert_eq!(rt.state.dialog, Some(dialog));
        assert_eq!(rt.state.view, View::Runs);
        assert_eq!(rt.state.runs.run, 0);
        press(&mut rt, Key::Escape);
        assert_eq!(rt.state.dialog, None);
        assert!(rt.state.ws.layers.hit("dialog").is_none());
        type_keys(&mut rt, "j");
        assert_eq!(rt.state.runs.run, 1);
        press(&mut rt, Key::Up);
        assert_eq!(rt.state.runs.run, 0);
    }
}

#[test]
fn palette_takes_text_then_dismisses_or_executes_the_filtered_command() {
    let mut rt = start(App::demo());
    send(&mut rt, ctrl('k'));
    assert!(rt.state.ws.palette.is_open());
    type_keys(&mut rt, "6j");
    assert_eq!((rt.state.view, rt.state.runs.run), (View::Runs, 0));
    press(&mut rt, Key::Escape);
    assert!(!rt.state.ws.palette.is_open());
    type_keys(&mut rt, "j");
    assert_eq!(rt.state.runs.run, 1);
    send(&mut rt, ctrl('k'));
    type_keys(&mut rt, "pareto");
    assert!(shown(&rt, "palette-row-go:pareto"));
    assert!(!shown(&rt, "palette-row-go:engines"));
    press(&mut rt, Key::Enter);
    assert!(!rt.state.ws.palette.is_open());
    assert_eq!(rt.state.view, View::Pareto);
}

#[test]
fn search_owns_shortcuts_until_escape() {
    let mut rt = start(App::demo());
    for view in [View::Runs, View::Trajectory, View::Tasks] {
        send(&mut rt, ch(view.digit()));
        assert_eq!(rt.state.view, view);
        type_keys(&mut rt, "/");
        assert!(focused(&rt).is_some(), "{view:?}");
        type_keys(&mut rt, "ni6j");
        if view == View::Runs {
            assert!(shown(&rt, "run-search-input") && shown(&rt, "empty-reset"));
        }
        assert_eq!(rt.state.dialog, None);
        assert_eq!(rt.state.view, view);
        if view == View::Trajectory {
            assert_eq!(rt.state.traj.search.query(), "ni6j");
            assert!(!rt.state.traj.details);
        }
        press(&mut rt, Key::Escape);
        assert_eq!(rt.state.view, view);
        assert_eq!(focused(&rt), None);
        type_keys(&mut rt, "6");
        assert_eq!(rt.state.view, View::Engines);
    }
}

#[test]
fn timeline_selection_info_and_prompt_survive_a_tab_cycle() {
    let mut rt = start(App::demo());
    type_keys(&mut rt, "2");
    assert_eq!(rt.state.view, View::Trajectory);
    let (r, t) = rt.state.traj.trial.unwrap();
    let rail = format!("rail-{}", rt.state.data.runs[r].trials[t].rec.trial_id);
    press(&mut rt, Key::Home);
    let first = rt.state.traj.step;
    // The first Enter folds an already open step. Inspect the rendered body,
    // not the flag that tracks whether Enter was pressed on this selection.
    assert!(!says(&rt, "Show full step"));
    press(&mut rt, Key::Enter);
    assert!(says(&rt, "Show full step"));
    press(&mut rt, Key::Enter);
    assert!(!says(&rt, "Show full step"));
    type_keys(&mut rt, "j");
    let next = rt.state.traj.step;
    assert!(next > first);
    press(&mut rt, Key::Enter);
    let selected = format!("/step-{next}/");
    assert!(rt.elements().iter().any(|e| {
        !e.exiting
            && e.path.contains(&selected)
            && e.text
                .as_deref()
                .is_some_and(|t| t.contains("Show full step"))
    }));
    press(&mut rt, Key::Enter);
    press(&mut rt, Key::Up);
    assert_eq!(rt.state.traj.step, first);
    type_keys(&mut rt, "i");
    assert!(rt.state.traj.details && shown(&rt, &rail));
    press(&mut rt, Key::Escape);
    assert!(!rt.state.traj.details && !shown(&rt, &rail));
    for tab in [
        Tab::Prompt,
        Tab::Verifier,
        Tab::Diff,
        Tab::Logs,
        Tab::Timeline,
    ] {
        press(&mut rt, Key::Tab);
        assert_eq!(rt.state.traj.tab, tab);
        if tab == Tab::Prompt {
            assert!(shown(&rt, "prompt-task"));
        }
    }
    assert_eq!(rt.state.traj.step, first);
    assert!(!says(&rt, "Show full step"));
    press(&mut rt, Key::Escape);
    assert_eq!(rt.state.view, View::Runs);
}

#[test]
fn pareto_arrows_and_vi_keys_open_the_highlighted_run() {
    let mut rt = start(App::demo());
    type_keys(&mut rt, "3");
    press(&mut rt, Key::Home);
    let first = rt.state.pareto.highlight.clone().unwrap();
    press(&mut rt, Key::Right);
    let second = rt.state.pareto.highlight.clone().unwrap();
    assert_ne!(first, second);
    type_keys(&mut rt, "h");
    assert_eq!(rt.state.pareto.highlight.as_ref(), Some(&first));
    type_keys(&mut rt, "l");
    assert_eq!(rt.state.pareto.highlight.as_ref(), Some(&second));
    press(&mut rt, Key::Enter);
    assert_eq!(rt.state.view, View::Runs);
    assert_eq!(rt.state.data.runs[rt.state.runs.run].id, second);
    assert!(shown(&rt, &format!("run-{second}/select-bar")));
}

#[test]
fn diff_opens_the_selected_flip_and_escape_folds_before_leaving() {
    let mut rt = start(App::demo());
    type_keys(&mut rt, "4");
    let rows: Vec<_> = rt
        .elements()
        .into_iter()
        .filter(|e| !e.exiting && e.expanded.is_some())
        .filter_map(|e| Some(e.key?.strip_prefix("row-")?.to_owned()))
        .collect();
    let second = &rows[1];
    press(&mut rt, Key::Down);
    assert!(shown(&rt, &format!("row-{second}/select-bar")));
    press(&mut rt, Key::Enter);
    assert!(shown(&rt, &format!("panel-{second}")));
    assert!(shown(&rt, "side-A") && shown(&rt, "side-B"));
    press(&mut rt, Key::Escape);
    assert_eq!(rt.state.view, View::Diff);
    assert!(!shown(&rt, &format!("panel-{second}")));
    press(&mut rt, Key::Escape);
    assert_eq!(rt.state.view, View::Runs);
}

#[test]
fn tasks_and_mine_each_move_their_own_selection() {
    let mut rt = start(App::demo());
    type_keys(&mut rt, "5");
    for (list, miner) in [("task-rows", false), ("session-rows", true)] {
        assert_eq!(rt.state.tasks.miner, miner);
        let rows: Vec<_> = rt
            .elements()
            .into_iter()
            .filter(|e| !e.exiting && e.role == "row" && e.path.contains(&format!("/{list}/")))
            .filter_map(|e| e.key)
            .collect();
        assert!(shown(&rt, &format!("{}/select-bar", rows[0])));
        press(&mut rt, Key::Down);
        assert!(shown(&rt, &format!("{}/select-bar", rows[1])));
        type_keys(&mut rt, "k");
        assert!(shown(&rt, &format!("{}/select-bar", rows[0])));
        press(&mut rt, Key::Tab);
    }
    assert!(!rt.state.tasks.miner && shown(&rt, "tasks-body"));
}

#[test]
fn engines_copy_the_selected_rows_smoke_test() {
    let mut rt = start(App::demo());
    type_keys(&mut rt, "6j");
    let engine = &rt.state.data.engines.rows[1].kind;
    assert!(shown(&rt, &format!("engine-{engine}/select-bar")));
    let flag = format!("--engine {engine}");
    press(&mut rt, Key::Enter);
    assert!(says(&rt, &flag));
    press(&mut rt, Key::Up);
    let first = &rt.state.data.engines.rows[0].kind;
    assert!(shown(&rt, &format!("engine-{first}/select-bar")));
}

#[test]
fn help_pages_and_run_info_keep_the_current_run() {
    let mut rt = start(App::demo());
    type_keys(&mut rt, "j?");
    for page in [1, 2, 0] {
        type_keys(&mut rt, "l");
        assert_eq!(rt.state.keys_page, page);
    }
    type_keys(&mut rt, "h");
    assert_eq!(rt.state.keys_page, 2);
    press(&mut rt, Key::Escape);
    type_keys(&mut rt, "iy");
    assert!(says(&rt, "ID copied"));
    type_keys(&mut rt, "c");
    assert!(says(&rt, "CLI copied"));
    type_keys(&mut rt, "m");
    assert!(shown(&rt, "matrix-toolbar"));
    assert!(!shown(&rt, "run-info-sheet"));
    let metric = rt.state.runs.metric;
    type_keys(&mut rt, "m");
    assert_ne!(rt.state.runs.metric, metric);
    type_keys(&mut rt, "im");
    assert!(!shown(&rt, "matrix-toolbar"));
    assert_eq!(rt.state.runs.run, 1);
}

#[test]
fn diff_brackets_open_the_requested_side_without_changing_theme() {
    for key in ["[", "]"] {
        let mut rt = start(App::demo());
        let theme = rt.state.ws.theme;
        type_keys(&mut rt, "4");
        let expected = if key == "[" {
            rt.state.diff.a
        } else {
            rt.state.diff.b
        };
        type_keys(&mut rt, key);
        assert_eq!(rt.state.ws.theme, theme);
        assert_eq!(rt.state.view, View::Trajectory);
        assert_eq!(rt.state.traj.trial.unwrap().0, expected);
    }
}

fn attempt(rt: &Rt) -> u32 {
    let (r, t) = rt.state.traj.trial.unwrap();
    rt.state.data.runs[r].trials[t].rec.attempt
}

fn task(rt: &Rt) -> String {
    let (r, t) = rt.state.traj.trial.unwrap();
    rt.state.data.runs[r].trials[t].rec.task_id.clone()
}

fn shifted(k: Key) -> KeyEvent {
    KeyEvent {
        key: k,
        mods: rune::Mods {
            shift: true,
            ..rune::Mods::default()
        },
    }
}

#[test]
fn every_attempt_is_one_key_away_from_the_timeline() {
    let mut rt = start(App::demo());
    type_keys(&mut rt, "2");
    let here = task(&rt);
    // The fixture opens on the failing second attempt of three.
    assert_eq!(attempt(&rt), 2);
    type_keys(&mut rt, "-");
    assert_eq!(attempt(&rt), 1);
    type_keys(&mut rt, "-");
    assert_eq!(attempt(&rt), 1, "the first attempt has none before it");
    for to in [2, 3, 3] {
        type_keys(&mut rt, "=");
        assert_eq!(attempt(&rt), to);
    }
    for to in [2, 1] {
        send(&mut rt, shifted(Key::Left));
        assert_eq!(attempt(&rt), to);
    }
    for to in [2, 3] {
        send(&mut rt, shifted(Key::Right));
        assert_eq!(attempt(&rt), to);
    }
    assert_eq!(task(&rt), here);
    assert_eq!(rt.state.view, View::Trajectory);
    // The timeline kept the keyboard throughout, and the tab it was on.
    assert!(!rt.state.traj.rail_focus);
    type_keys(&mut rt, "j");
    assert_eq!(rt.state.traj.step, 1);
    press(&mut rt, Key::Tab);
    type_keys(&mut rt, "-");
    assert_eq!((attempt(&rt), rt.state.traj.tab), (2, Tab::Prompt));
}

#[test]
fn the_rollouts_rail_takes_the_keyboard_and_walks_every_task_and_attempt() {
    let mut rt = start(App::demo());
    type_keys(&mut rt, "2");
    assert!(!shown(&rt, "rail-cursor"));
    type_keys(&mut rt, "h");
    assert!(rt.state.traj.rail_focus && shown(&rt, "rail-cursor"));
    assert!(says(&rt, "pick attempt"));
    let here = task(&rt);
    // Arrows step across the row's attempts.
    press(&mut rt, Key::Left);
    assert_eq!(attempt(&rt), 1);
    for to in [2, 3, 3] {
        press(&mut rt, Key::Right);
        assert_eq!(attempt(&rt), to);
    }
    // A digit picks an attempt outright, and is not a workspace switch while on the rail.
    for (digit, to) in [("1", 1), ("3", 3), ("2", 2)] {
        type_keys(&mut rt, digit);
        assert_eq!((rt.state.view, attempt(&rt)), (View::Trajectory, to));
    }
    for (key, to) in [("-", 1), ("=", 2)] {
        type_keys(&mut rt, key);
        assert_eq!(attempt(&rt), to);
    }
    assert_eq!(task(&rt), here);
    // j and k walk the tasks, keeping the attempt's column.
    type_keys(&mut rt, "j");
    let below = task(&rt);
    assert_ne!(below, here);
    assert_eq!(attempt(&rt), 2);
    assert!(rt.state.traj.rail_focus && shown(&rt, "rail-cursor"));
    press(&mut rt, Key::Down);
    assert_ne!(task(&rt), below);
    type_keys(&mut rt, "kk");
    assert_eq!(task(&rt), here);
    assert_eq!(
        rt.state.traj.step, 0,
        "the rail's keys never move the trace's cursor"
    );
    // l hands the keyboard back: j is a step again and a digit a workspace.
    type_keys(&mut rt, "l");
    assert!(!rt.state.traj.rail_focus && !shown(&rt, "rail-cursor"));
    type_keys(&mut rt, "j");
    assert_eq!((task(&rt), rt.state.traj.step), (here.clone(), 1));
    // Esc leaves the rail first, the workspace second.
    type_keys(&mut rt, "h");
    press(&mut rt, Key::Escape);
    assert!(!rt.state.traj.rail_focus);
    assert_eq!(rt.state.view, View::Trajectory);
    // h brings back a rail that was put away.
    type_keys(&mut rt, "b");
    assert!(rt.state.traj.rail_hidden && !shown(&rt, "rollouts"));
    type_keys(&mut rt, "h");
    assert!(rt.state.traj.rail_focus && shown(&rt, "rollouts"));
    press(&mut rt, Key::Enter);
    assert!(!rt.state.traj.rail_focus);
    type_keys(&mut rt, "3");
    assert_eq!(rt.state.view, View::Pareto);
}

/// Rune's bulk paint scan misjudged the hint bar once a workspace switch had freed node slots
/// and a trial switch then mounted and dropped a screenful of tall turns: a debug assertion in
/// the real app. Every way of changing the open trial is pressed here after such a switch.
#[test]
fn switching_trials_after_a_workspace_switch_keeps_retained_paint_sound() {
    for settle in [0, 40] {
        for keys in [
            "-",
            "=",
            "[",
            "]",
            "<",
            ">",
            "=-=-=-=-=",
            "--===--==",
            "e-e]G[j<k>",
        ] {
            let mut rt = start(App::demo());
            type_keys(&mut rt, "2");
            for _ in 0..settle {
                rt.frame(1. / 60.);
            }
            type_keys(&mut rt, keys);
            assert_eq!(rt.state.view, View::Trajectory);
            assert!(shown(&rt, "paint-guard"), "{keys}");
        }
    }
}
