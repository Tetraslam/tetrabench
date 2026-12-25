use super::*;
use opentui::testing::TestApp;
use tb_core::{AtifStep, StepKind};

fn setup() -> (TestApp, Rc<RefCell<Ui>>) {
    let app = TestApp::new(132, 38);
    let mut state = State {
        demo: true,
        ..Default::default()
    };
    state.load_demo();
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
}

/// `cargo test -p tb-tui print_frames -- --nocapture`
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
            ("n", "new-run"),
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
            println!("--- {name} {w}x{h} ---\n{frame}");
            assert_eq!(frame.lines().count(), usize::from(h));
            let label = match name {
                "matrix" => "wal-torn-write",
                "trajectory" => "authority-fencing",
                "analytics" => "claude-opus",
                "diff" => "lease-clock-skew",
                "tasks" => "systems-hard",
                "new-run" => "deepseek",
                "help" => "follow",
                "live" => "thinking…",
                _ => unreachable!(),
            };
            assert!(frame.contains(label), "{name} missing {label}\n{frame}");
            if matches!(name, "new-run" | "help") {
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
        ("1", Matrix, &["1 Matrix", "authority-fencing"][..]),
        ("2", Screen::Trace, &["2 Trace", "failover"]),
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
        ("tab", Matrix, &["1 Matrix"]),
        ("shift+tab", Tasks, &["5 Tasks"]),
        ("escape", Matrix, &["1 Matrix"]),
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
    expect(&app, &["authority-fencing"]);
    let first = snapshot(&app);
    app.press("j");
    assert_ne!(snapshot(&app), first);
    app.press("k");
    assert_eq!(snapshot(&app), first);
    app.press("/");
    app.type_text("epoch");
    expect(&app, &["/epoch", "epoch"]);
    app.press("enter");
    assert!(!ui.borrow().state.searching);
    app.press("escape");
    assert_eq!(snapshot(&app), first);
    app.press("d");
    expect(&app, &["file 1/1", "journal.rs"]);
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
    let start = snapshot(&app);
    app.press("l");
    assert_ne!(snapshot(&app), start);
    app.press("h");
    assert_eq!(snapshot(&app), start);
    app.press("k");
    assert!(!ui.borrow().state.follow);
    app.press("escape");
    expect(&app, &["1 Matrix"]);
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
    expect(&app, &["reconnecting", "authority-fencing"]);
    let mut data = client::demo();
    data.runs.swap(0, 1);
    post(vec![Update::Connected(true), Update::Data(data)]);
    expect(&app, &["live", "authority-fencing"]);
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
    expect(&app, &["new run", &selected, "Demo mode", "Esc cancel"]);
    assert!(!snapshot(&app).contains("Enter launch"));
    app.press("down");
    app.press("right");
    expect(&app, &["Harness     claude-code"]);
    for _ in 0..3 {
        app.press("j");
        app.press("l");
    }
    expect(&app, &["Attempts    3"]);
    app.press("enter");
    expect(&app, &["Demo mode"]);
    app.press("escape");
    assert_eq!(snapshot(&app), before);
    app.press("1");
    app.press("n");
    expect(&app, &["Target      @all"]);
    app.press("right");
    let frame = snapshot(&app);
    assert!(frame.contains("Target      @") && !frame.contains("Target      @all"));
    app.press("escape");
    app.press("?");
    expect(&app, &["new run"]);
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
    expect(&app, &["Model       my/model"]);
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
    expect(&app, &["1 Matrix", "Submitted new-id"]);
    let mut data = client::demo();
    data.runs[2].run_id = "new-id".into();
    data.runs[2].name = "fresh sweep".into();
    {
        let mut ui = ui.borrow_mut();
        ui.state.update(Update::Data(data));
        ui.draw(&app);
        assert_eq!(ui.state.run, 2);
    }
    expect(&app, &["1 Matrix", "fresh sweep"]);
    assert!(!snapshot(&app).contains("Submitting"));
}
