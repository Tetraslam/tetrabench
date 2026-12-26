use super::*;
use opentui::testing::TestApp;
use tb_core::{AtifStep, StepKind};

mod messy;
mod screens;

fn setup() -> (TestApp, Rc<RefCell<Ui>>) {
    let app = TestApp::new(132, 38);
    let mut state = State {
        demo: true,
        ..Default::default()
    };
    state.load_demo();
    // Exercise the full candidate matrix, not the four-task live demo.
    state.shift_run(1, false);
    let ui = mount(&app, state);
    (app, ui)
}

fn snapshot(app: &TestApp) -> String {
    let f = app.render();
    (0..app.size().1)
        .map(|i| f.row(i.into()).trim_end().to_owned())
        .collect::<Vec<_>>()
        .join("\n")
}

fn expect(app: &TestApp, labels: &[&str]) {
    let frame = snapshot(app);
    for label in labels {
        assert!(frame.contains(label), "missing {label:?}\n{frame}");
    }
}

fn make_live(s: &mut State) {
    let id = matrix::selected(s).unwrap().trial_id.clone();
    let run = s.data.runs[s.run].run_id.clone();
    let t = s
        .data
        .trials
        .get_mut(&run)
        .unwrap()
        .iter_mut()
        .find(|t| t.trial_id == id)
        .unwrap();
    t.status = tb_core::TrialStatus::RunningAgent;
    t.reward = None;
    t.ended_at = None;
    // A different failed attempt now has priority. Keep the simulated stream selected.
    let (_, _, attempts) = matrix::shape(s);
    s.attempt = (0..attempts)
        .find(|offset| {
            s.attempt = *offset;
            matrix::selected(s).is_some_and(|trial| trial.trial_id == id)
        })
        .unwrap();
}

/// `TB_TUI_FRAMES=/tmp/opencode/tb-tui-overhaul cargo test -p tb-tui print_frames`
#[test]
fn print_frames() {
    for (w, h) in [(120, 36), (96, 28), (80, 24)] {
        let (app, ui) = setup();
        app.resize(w, h);
        for (key, name) in [
            ("1", "matrix"),
            ("2", "trajectory"),
            ("3", "analytics"),
            ("4", "diff"),
            ("5", "tasks"),
            ("tab", "mine"),
            ("tab", "tasks-return"),
            ("n", "new-run"),
            ("tab", "new-run-advanced"),
            (",", "settings"),
            ("?", "help"),
            ("2", "live"),
        ] {
            if name == "live" {
                app.press("1");
                make_live(&mut ui.borrow_mut().state);
            }
            app.press(key);
            if name == "live" {
                let mut ui = ui.borrow_mut();
                ui.state.last_step = Some(std::time::Instant::now());
                let steps = &mut ui.state.trace.steps;
                steps.push(AtifStep::new(
                    steps.len() as u64 + 1,
                    StepKind::Assistant,
                    "",
                ));
                ui.draw(&app);
            }
            let frame = snapshot(&app);
            if let Some(dir) = std::env::var_os("TB_TUI_FRAMES") {
                std::fs::create_dir_all(&dir).unwrap();
                // Keep demo captures separate from the history fixture's Diff.
                let path = std::path::Path::new(&dir).join(format!("demo-{name}-{w}x{h}.txt"));
                std::fs::write(path, &frame).unwrap();
            }
            println!("--- {name} {w}x{h} ---\n{frame}");
            assert_eq!(frame.lines().count(), usize::from(h));
            let label = match name {
                "matrix" => "wal-torn-write",
                "trajectory" => "cow-snapshot-leak",
                "analytics" => "claude-opus",
                "diff" => "lease-clock-skew",
                "tasks" | "tasks-return" => "systems-hard",
                "mine" => "mine",
                "new-run" => "Harness",
                "new-run-advanced" => "Timeout",
                "settings" => "Theme",
                "help" => "follow",
                "live" => "thinking…",
                _ => unreachable!(),
            };
            assert!(
                frame.to_lowercase().contains(&label.to_lowercase()),
                "{name} missing {label}\n{frame}"
            );
            if matches!(name, "new-run-advanced" | "settings" | "help") {
                app.press("escape");
            }
        }
    }
}

#[test]
fn picker_switches_rollouts_without_switching_runs() {
    let (app, ui) = setup();
    app.press("2");
    let first = snapshot(&app);
    let initial = ui.borrow().state.inspected.clone();
    app.press("]");
    assert_eq!(ui.borrow().state.trial().unwrap().attempt, 2);
    assert_eq!(ui.borrow().state.run, 1);
    app.press("b");
    assert!(ui.borrow().state.picker);
    app.press("k");
    assert_eq!(ui.borrow().state.inspected, initial);
    assert_ne!(snapshot(&app), first);
    app.press("enter");
    assert_eq!(snapshot(&app), first);
    app.press("[");
    assert_ne!(ui.borrow().state.inspected, initial);
    app.press("]");
    assert_eq!(ui.borrow().state.inspected, initial);
}

#[test]
fn follow_stays_paused_across_events_until_resumed() {
    let (app, ui) = setup();
    make_live(&mut ui.borrow_mut().state);
    app.press("2");
    assert!(ui.borrow().state.follow);
    app.press("k");
    let paused = ui.borrow().state.row;
    {
        let mut ui = ui.borrow_mut();
        let s = &mut ui.state;
        let t = s.trial().unwrap();
        let event = DaemonEvent::TrialStep {
            run_id: t.run_id.clone(),
            trial_id: t.trial_id.clone(),
            step: Box::new(AtifStep::new(100, StepKind::Assistant, "")),
        };
        s.update(Update::Event(event));
        ui.draw(&app);
    }
    assert_eq!(ui.borrow().state.row, paused);
    expect(&app, &["paused", "f live"]);
    for key in ["f", "shift+g"] {
        app.press(key);
        let ui = ui.borrow();
        assert!(ui.state.follow);
        assert_eq!(ui.state.row + 1, ui.state.trace.steps.len());
        expect(&app, &["working", "thinking…"]);
    }
}

#[test]
fn live_upserts_ignore_other_runs_and_keep_late_steps_in_order() {
    let (app, ui) = setup();
    make_live(&mut ui.borrow_mut().state);
    app.press("2");
    let mut ui = ui.borrow_mut();
    let s = &mut ui.state;
    let trial = s.trial().unwrap();
    let run = trial.run_id.clone();
    let id = trial.trial_id.clone();
    let n = s.trace.steps.len();
    let event = |run: &str, step, text: &str| {
        Update::Event(DaemonEvent::TrialStep {
            run_id: run.into(),
            trial_id: id.clone(),
            step: Box::new(AtifStep::new(n as u64 + step, StepKind::Assistant, text)),
        })
    };
    s.update(event(&run, 2, "started"));
    s.update(event(&run, 1, "late"));
    s.update(event(&run, 2, "completed"));
    s.update(event("stale", 2, "wrong run"));
    assert_eq!(s.trace.steps.len(), n + 2);
    assert_eq!(s.trace.steps[n].output(), Some("late"));
    assert_eq!(s.trace.steps[n + 1].output(), Some("completed"));
    ui.draw(&app);
    expect(&app, &["completed"]);
}

#[test]
fn collapsed_diff_stops_at_last_flip() {
    let (app, ui) = setup();
    app.press("4");
    let flips = diff::len(&ui.borrow().state);
    assert!(flips > 0 && flips < ui.borrow().state.diff.tasks.len());
    for _ in 0..flips {
        app.press("j");
    }
    assert_eq!(ui.borrow().state.row, flips - 1);
    app.press("u");
    app.press("j");
    assert_eq!(ui.borrow().state.row, flips);
    app.press("u");
    assert_eq!(ui.borrow().state.row, flips - 1);
}

#[test]
fn task_drill_down_preserves_selection() {
    let (app, ui) = setup();
    for screen in ["4", "5"] {
        app.press(screen);
        app.press("j");
        let before = snapshot(&app);
        let selected = {
            let ui = ui.borrow();
            let s = &ui.state;
            if screen == "4" {
                s.diff.tasks[s.row].task_id.clone()
            } else {
                s.data.tasks[s.row].clone()
            }
        };
        app.press("enter");
        expect(&app, &["2 Trace", &selected]);
        app.press("escape");
        assert_eq!(snapshot(&app), before);
    }
}

#[test]
fn five_views_and_focus_capture() {
    let (app, ui) = setup();
    let scroll = ScrollBox::new(&app).height(0);
    app.root().add(&scroll);
    scroll.focus();
    for (key, screen, labels) in [
        ("1", Matrix, &["1 Runs", "authority-fencing"][..]),
        ("2", Screen::Trace, &["2 Trace", "cow-snapshot-leak"]),
        ("3", Charts, &["3 Pareto", "claude-opus"]),
        (
            "4",
            Diff,
            &["4 Diff", "lease-clock-skew", "merge-conflict-semantic"],
        ),
        (
            "5",
            Tasks,
            &["5 Tasks", "local-ns", "docker", "modal", "systems-hard"],
        ),
        ("tab", Tasks, &["Mine"]),
        ("tab", Tasks, &["5 Tasks"]),
        ("1", Matrix, &["1 Runs"]),
        ("shift+tab", Tasks, &["5 Tasks"]),
        ("escape", Matrix, &["1 Runs"]),
    ] {
        app.press(key);
        assert!(ui.borrow().state.screen == screen, "{key}");
        expect(&app, labels);
    }
    assert!(app.focused().is_none());
    let before = snapshot(&app);
    app.press("j");
    app.press("l");
    assert_ne!(snapshot(&app), before);
    app.press("a");
    let id = matrix::selected(&ui.borrow().state)
        .unwrap()
        .trial_id
        .clone();
    app.press("enter");
    assert_eq!(ui.borrow().state.trial().unwrap().trial_id, id);
    app.press("escape");
    app.press("k");
    app.press("h");
    assert_eq!(snapshot(&app), before);
    app.press("d");
    assert!(ui.borrow().state.diff.improvements > 0 && ui.borrow().state.diff.regressions > 0);
    let base = ui.borrow().state.base;
    app.press("l");
    assert_ne!(ui.borrow().state.base, base);
    app.press("h");
    assert_eq!(ui.borrow().state.base, base);
    app.press("[");
    assert_eq!(ui.borrow().state.run, 0);
    app.press("]");
    assert_eq!(ui.borrow().state.run, 1);
}

#[test]
fn inspect_filter_patch_and_live_tail() {
    let (app, ui) = setup();
    app.press("enter");
    expect(&app, &["cow-snapshot-leak"]);
    let first = snapshot(&app);
    app.press("j");
    assert_ne!(snapshot(&app), first);
    app.press("k");
    assert_eq!(snapshot(&app), first);
    app.press("/");
    app.type_text("subvolume");
    expect(&app, &["/subvolume", "pattern: subvolume"]);
    app.press("enter");
    assert!(!ui.borrow().state.searching);
    app.press("escape");
    assert_eq!(snapshot(&app), first);
    app.press("d");
    expect(&app, &["file 1/1", "btrfs.rs"]);
    app.press("escape");
    app.press("shift+g");
    assert!(ui.borrow().state.follow);
    let id = ui.borrow().state.inspected.clone().unwrap();
    let n = ui.borrow().state.trace.steps.len();
    let post = |update| {
        app.proxy()
            .send(Arc::new(Mutex::new(vec![update])))
            .unwrap();
        app.advance(Duration::from_millis(16));
    };
    post(Update::Trace("stale-id".into(), Trace::default()));
    assert_eq!(ui.borrow().state.trace.steps.len(), n);
    for body in ["new observation", "updated observation"] {
        post(Update::Event(DaemonEvent::TrialStep {
            run_id: "demo-06-systems-candidate".into(),
            trial_id: id.clone(),
            step: Box::new(AtifStep::new(n as u64 + 1, StepKind::Assistant, body)),
        }));
        expect(&app, &[body]);
        assert_eq!(ui.borrow().state.trace.steps.len(), n + 1);
    }
    post(Update::Event(DaemonEvent::TrialStep {
        run_id: "demo-06-systems-candidate".into(),
        trial_id: id,
        step: Box::new(AtifStep::new(
            n as u64 + 2,
            StepKind::ToolResult,
            (0..90)
                .map(|i| format!("line {i:02}\n"))
                .collect::<String>(),
        )),
    }));
    expect(&app, &["[Enter: show all 90 lines]"]);
    app.press("enter");
    let start = snapshot(&app);
    app.press("l");
    assert_ne!(snapshot(&app), start);
    app.press("h");
    assert_eq!(snapshot(&app), start);
    app.press("k");
    assert!(!ui.borrow().state.follow);
    app.press("escape");
    expect(&app, &["1 Runs"]);
}

#[test]
fn scroll_to_distributions() {
    let (app, _ui) = setup();
    app.press("3");
    expect(&app, &["systems + critique skill"]);
    for _ in 0..60 {
        app.press("j");
        if snapshot(&app).contains("systems-hard") {
            break;
        }
    }
    expect(
        &app,
        &["pass rate by suite", "latency", "p99", "systems-hard"],
    );
}

#[test]
fn empty_error_help_theme_and_quit() {
    let app = TestApp::new(100, 25);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let ui = mount(
        &app,
        State {
            offline: true,
            tx: Some(tx),
            ..Default::default()
        },
    );
    expect(&app, &["disk", "tb tui --demo"]);
    app.proxy()
        .send(Arc::new(Mutex::new(vec![Update::Error(
            "corrupt run.json".into(),
        )])))
        .unwrap();
    app.advance(Duration::from_millis(15));
    expect(&app, &["r retry", "corrupt run.json"]);
    app.press("r");
    assert!(matches!(rx.try_recv(), Ok(Command::Refresh)));
    app.press("?");
    expect(&app, &["Keys", "follow live steps"]);
    app.press("escape");
    let color = ui.borrow().state.palette().bg;
    app.press("t");
    assert_ne!(ui.borrow().state.palette().bg, color);
    app.press("t");
    assert_eq!(ui.borrow().state.palette().bg, color);
    for k in ["2", "3", "4", "5", "1"] {
        app.press(k);
        expect(&app, &["corrupt run.json"]);
    }
    app.press("q");
    assert!(app.is_quitting());
}

#[test]
fn braille_and_retina_image_survive_resize() {
    let (app, ui) = setup();
    app.press("3");
    assert!(
        snapshot(&app)
            .chars()
            .any(|c| ('\u{2801}'..='\u{28ff}').contains(&c))
    );
    app.press("b");
    expect(&app, &["3 Pareto"]);
    assert!(ui.borrow().state.kitty);
    let dims = ui.borrow().last_image.unwrap();
    assert!(dims.0 > 132 && dims.1 > 38);
    app.resize(94, 27);
    expect(&app, &["3 Pareto"]);
    assert_ne!(ui.borrow().last_image.unwrap(), dims);
    app.press("b");
    assert!(!ui.borrow().state.kitty);
    app.resize(40, 10);
    for key in ["1", "2", "3", "4", "5"] {
        app.press(key);
        assert!(!snapshot(&app).trim().is_empty());
    }
}

#[test]
fn snapshots_preserve_run_identity_through_reconnect() {
    let app = TestApp::new(112, 26);
    let ui = mount(
        &app,
        State {
            loading: true,
            ..Default::default()
        },
    );
    expect(&app, &["reconnecting", "reading runs"]);
    let post = |batch: Vec<Update>| {
        app.proxy().send(Arc::new(Mutex::new(batch))).unwrap();
        app.advance(Duration::from_millis(16));
    };
    post(vec![Update::Connected(true), Update::Data(client::demo())]);
    expect(&app, &["live", "review loops"]);
    let still = snapshot(&app);
    app.advance(Duration::from_millis(550));
    assert_ne!(snapshot(&app), still);
    for key in ["down", "right", "up", "left"] {
        app.press(key);
    }
    assert_eq!((ui.borrow().state.row, ui.borrow().state.col), (0, 0));
    app.press("]");
    app.press("enter");
    let selected = ui.borrow().state.inspected.clone();
    post(vec![Update::Connected(false)]);
    expect(&app, &["reconnecting", "cow-snapshot-leak"]);
    let mut data = client::demo();
    data.runs.swap(0, 1);
    post(vec![Update::Connected(true), Update::Data(data)]);
    expect(&app, &["live", "cow-snapshot-leak"]);
    assert_eq!(ui.borrow().state.run, 0);
    assert_eq!(ui.borrow().state.inspected, selected);
}

#[test]
fn new_run_prefills_task_cycles_fields_and_cancels() {
    let (app, ui) = setup();
    app.press("5");
    app.press("j");
    let selected = ui.borrow().state.data.tasks[1].clone();
    let before = snapshot(&app);
    app.press("n");
    expect(&app, &["new run", &selected, "Demo mode"]);
    assert!(!snapshot(&app).contains("Timeout"));
    for _ in 0..4 {
        app.press("j");
    }
    app.type_text("2");
    app.press("enter");
    expect(&app, &["k=2"]);
    app.press("escape");
    assert_eq!(snapshot(&app), before);
    app.press("1");
    app.press("n");
    expect(&app, &["@all"]);
    app.press("right");
    let frame = snapshot(&app);
    assert!(frame.contains('@') && !frame.contains("@all"));
    app.press("escape");
    app.press("?");
    expect(&app, &["new run"]);
}

#[test]
fn typed_sweep_reaches_the_worker_without_rounding_or_axis_loss() {
    let (app, ui) = setup();
    let (tx, mut rx) = mpsc::unbounded_channel();
    {
        let mut ui = ui.borrow_mut();
        ui.state.demo = false;
        ui.state.tx = Some(tx);
        ui.state.defaults.models = vec!["my/base".into()];
        ui.state.defaults.harness = "opencode".into();
    }
    for key in ["5", "n", "j", "space", "i"] {
        app.press(key);
    }
    app.type_text("my/variant");
    for key in ["enter", "enter", "j", "j", "j"] {
        app.press(key);
    }
    app.type_text("12");
    app.press("enter");
    expect(&app, &["k=12", "24 trials"]);
    app.press("shift+h");
    expect(&app, &["k=7"]);
    app.press("shift+l");
    app.press("a");
    for value in ["17", "1234"] {
        app.press("j");
        app.type_text(value);
        app.press("enter");
    }
    expect(&app, &["17", "1234"]);
    app.press("ctrl+enter");
    let Command::Launch(spec) = rx.try_recv().unwrap() else {
        panic!("expected launch")
    };
    assert_eq!(spec.models, ["my/base", "my/variant"]);
    assert_eq!(spec.k, 12);
    assert_eq!(spec.concurrency, Some(17));
    assert_eq!(spec.timeout_secs, Some(1234));
    assert_eq!(spec.expand("typed").unwrap().len(), 24);
}

#[test]
fn suite_checklist_and_ablations_submit_encoded_alternatives() {
    let (app, ui) = setup();
    let (tx, mut rx) = mpsc::unbounded_channel();
    {
        let mut ui = ui.borrow_mut();
        ui.state.demo = false;
        ui.state.tx = Some(tx);
    }
    app.press("n");
    app.press("space");
    for suite in ["@systems-hard", "@perf-extreme"] {
        app.press("/");
        app.press("ctrl+u");
        app.type_text(suite);
        app.press("enter");
        app.press("space");
    }
    app.press("enter");
    for key in ["j", "j", "space", "j", "space", "enter", "tab"] {
        app.press(key);
    }
    for _ in 0..5 {
        app.press("j");
    }
    app.press("i");
    app.type_text("/mods/a+b?disable=skill:x&set=flag=a+b&strip-missing-secrets=true");
    for key in ["enter", "enter"] {
        app.press(key);
    }
    expect(&app, &["20 trials"]);
    for value in ["study", "alpha, beta", "lab"] {
        app.press("j");
        app.press("enter");
        app.type_text(value);
        app.press("enter");
    }
    app.press("j");
    app.press("space");
    assert!(rx.try_recv().is_err());
    app.press("ctrl+enter");
    let Command::Launch(spec) = rx.try_recv().unwrap() else {
        panic!("expected launch")
    };
    assert_eq!(spec.tasks, ["@systems-hard", "@perf-extreme"]);
    assert_eq!(spec.harnesses, ["opencode", "claude-code"]);
    assert_eq!(
        spec.mods,
        [
            "none",
            "/mods/a%2Bb?disable=skill:x&set=flag=a%2Bb&strip-missing-secrets=true"
        ]
    );
    assert_eq!(spec.name, "study");
    assert_eq!(spec.tags, ["alpha", "beta"]);
    assert_eq!(spec.profile.as_deref(), Some("lab"));
    assert!(spec.notify);
}

#[test]
fn view_shortcuts_change_the_visible_data_and_settings_cancel_cleanly() {
    let (app, ui) = setup();
    for (screen, controls) in [
        ("1", &["m", "s"][..]),
        ("2", &["v", "t", "b", "p"]),
        ("3", &["x", "y", "shift+l", "c", "s"]),
        ("4", &["r", "i", "m", "s"]),
        ("5", &["tab"]),
    ] {
        app.press(screen);
        for key in controls {
            let before = snapshot(&app);
            app.press(key);
            assert_ne!(snapshot(&app), before, "screen {screen}: {key}");
        }
    }
    app.press("1");
    let before = snapshot(&app);
    let metric = ui.borrow().state.grid.metric;
    app.press(",");
    expect(&app, &["Theme"]);
    app.press("l");
    app.press("escape");
    assert_eq!(ui.borrow().state.grid.metric, metric);
    assert_eq!(snapshot(&app), before);
}

#[test]
fn matrix_search_survives_inspection_and_clear_restores_the_grid() {
    let (app, ui) = setup();
    let original = matrix::shape(&ui.borrow().state);
    app.press("/");
    app.type_text("wal-torn");
    app.press("enter");
    assert_eq!(matrix::shape(&ui.borrow().state).0, 1);
    app.press("enter");
    assert_eq!(ui.borrow().state.trial().unwrap().task_id, "wal-torn-write");
    app.press("escape");
    assert_eq!(matrix::shape(&ui.borrow().state).0, 1);
    app.press("escape");
    assert_eq!(matrix::shape(&ui.borrow().state), original);
    app.press("/");
    app.type_text("opus");
    assert_eq!(matrix::shape(&ui.borrow().state).1, 1);
    app.press("escape");
    assert_eq!(matrix::shape(&ui.borrow().state), original);
}

#[test]
fn diff_pickers_confirm_cancel_and_swap() {
    let (app, ui) = setup();
    let pair = || {
        let ui = ui.borrow();
        (ui.state.base, ui.state.run)
    };
    app.press("4");
    let original = pair();
    for key in ["a", "j", "escape"] {
        app.press(key);
    }
    assert_eq!(pair(), original);
    for key in ["a", "j", "enter", "b", "k", "enter"] {
        app.press(key);
    }
    let updated = pair();
    assert_ne!(updated.0, original.0);
    assert_ne!(updated.1, original.1);
    app.press("s");
    assert_eq!(pair(), (updated.1, updated.0));
}

#[test]
fn task_audit_and_draft_need_confirmation_and_keep_the_filtered_target() {
    let (app, ui) = setup();
    let (tx, mut rx) = mpsc::unbounded_channel();
    {
        let mut ui = ui.borrow_mut();
        ui.state.demo = false;
        ui.state.tx = Some(tx);
    }
    for key in ["5", "s", "t", "j"] {
        app.press(key);
    }
    let id = tasks::selected(&ui.borrow().state).unwrap().to_owned();
    app.press("n");
    expect(&app, &[&id]);
    app.press("escape");
    for key in ["c", "o", "escape", "c", "o", "n", "e"] {
        app.press(key);
    }
    assert!(rx.try_recv().is_err());
    app.press("enter");
    let Command::Check(req) = rx.try_recv().unwrap() else {
        panic!("expected check")
    };
    assert_eq!(req.tasks, [id]);
    assert!(req.oracle && req.noop && req.engine.is_some());
    app.press("tab");
    assert!(matches!(rx.try_recv(), Ok(Command::Mine(_))));
    for (key, value) in [("s", "42"), ("shift+l", "17")] {
        app.press(key);
        app.type_text(value);
        app.press("enter");
        let Command::Mine(query) = rx.try_recv().unwrap() else {
            panic!("expected query")
        };
        assert_eq!(query.min_score, Some(42.));
        if key == "shift+l" {
            assert_eq!(query.limit, Some(17));
        }
    }
    for key in ["j", "d", "escape", "d"] {
        app.press(key);
    }
    assert!(rx.try_recv().is_err());
    app.press("enter");
    let Command::Draft(req) = rx.try_recv().unwrap() else {
        panic!("expected draft")
    };
    assert_eq!(req.session_id, "ses_demo02");
    assert!(req.output_dir.starts_with("benchmarks/mined"));
}

#[test]
fn submit_once_then_watch_acknowledged_run_after_stale_snapshot() {
    let (app, ui) = setup();
    let (tx, mut rx) = mpsc::unbounded_channel();
    {
        let mut ui = ui.borrow_mut();
        ui.state.demo = false;
        ui.state.tx = Some(tx);
        ui.state.defaults.models = vec!["my/model".into()];
    }
    app.press("5");
    app.press("n");
    expect(&app, &["my/model"]);
    app.press("enter");
    app.press("enter");
    expect(&app, &["Submitting"]);
    let Command::Launch(spec) = rx.try_recv().unwrap() else {
        panic!("expected launch")
    };
    assert_eq!(spec.tasks, [ui.borrow().state.data.tasks[0].clone()]);
    assert_eq!(spec.models, ["my/model"]);
    assert!(rx.try_recv().is_err());
    {
        let mut ui = ui.borrow_mut();
        ui.state.update(Update::Event(DaemonEvent::RunStarted(
            tb_core::RunSummary {
                run_id: "new-id".into(),
                ..Default::default()
            },
        )));
        ui.state.update(Update::Launched(Ok("new-id".into())));
        ui.state.update(Update::Data(client::demo()));
        ui.draw(&app);
    }
    expect(&app, &["1 Runs", "Submitted new-id"]);
    let mut data = client::demo();
    data.runs[2].run_id = "new-id".into();
    data.runs[2].name = "fresh sweep".into();
    {
        let mut ui = ui.borrow_mut();
        ui.state.update(Update::Data(data));
        ui.draw(&app);
        assert_eq!(ui.state.run, 2);
    }
    expect(&app, &["1 Runs", "fresh sweep"]);
    assert!(!snapshot(&app).contains("Submitting"));
}
