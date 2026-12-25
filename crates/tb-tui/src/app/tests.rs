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

/// `cargo test -p tb-tui print_frames -- --nocapture`
#[test]
fn print_frames() {
    let (app, _ui) = setup();
    for (w, h) in [(132, 38), (80, 24)] {
        app.resize(w, h);
        for (key, expected) in [
            ("1", "pass@1"),
            ("2", "failover"),
            ("3", "leaderboard"),
            ("4", "Δ pp"),
            ("5", "DISCOVERED TASKS"),
        ] {
            app.press(key);
            let frame = snapshot(&app);
            println!("{frame}");
            assert!(frame.contains(expected));
            if key == "1" {
                assert!(frame.contains("wal-torn-write"));
            }
            assert!(frame.lines().last().unwrap().ends_with("q quit"));
        }
        app.press("t");
    }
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
        expect(&app, &["[2 trajectory]", &selected]);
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
    for (key, labels) in [
        (
            "1",
            &["[1 runs]", "pass@1", "95% CI", "authority-fencing"][..],
        ),
        ("2", &["[2 trajectory]", "timeline", "failover"]),
        ("3", &["[3 charts]", "pass@"]),
        (
            "4",
            &[
                "[4 diff]",
                "REGRESSIONS",
                "IMPROVEMENTS",
                "paired bootstrap",
                "p=",
            ],
        ),
        (
            "5",
            &[
                "[5 tasks]",
                "OPENCODE.DB",
                "local-ns",
                "docker",
                "modal",
                "DISCOVERED TASKS",
            ],
        ),
        ("tab", &["[1 runs]"]),
        ("shift+tab", &["[5 tasks]"]),
        ("escape", &["[1 runs]"]),
    ] {
        app.press(key);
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
    expect(&app, &["timeline", "authority-fencing"]);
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
    expect(&app, &["[1 runs]"]);
}

#[test]
fn scroll_to_distributions() {
    let (app, _ui) = setup();
    app.press("3");
    for _ in 0..26 {
        app.press("j");
    }
    expect(
        &app,
        &[
            "pass rate by suite",
            "wall time per trial",
            "p99",
            "systems-hard",
        ],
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
    expect(&app, &["DISK", "tb tui --demo"]);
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
    expect(&app, &["KEYBOARD", "follow newest step"]);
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
    expect(&app, &["[3 charts]"]);
    assert!(ui.borrow().state.kitty);
    let dims = ui.borrow().last_image.unwrap();
    assert!(dims.0 > 132 && dims.1 > 38);
    app.resize(94, 27);
    expect(&app, &["[3 charts]"]);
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
    expect(&app, &["RECONNECTING", "reading runs"]);
    let post = |batch: Vec<Update>| {
        app.proxy().send(Arc::new(Mutex::new(batch))).unwrap();
        app.advance(Duration::from_millis(16));
    };
    post(vec![Update::Connected(true), Update::Data(client::demo())]);
    expect(&app, &["LIVE", "review loops"]);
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
    expect(&app, &["RECONNECTING", "authority-fencing"]);
    let mut data = client::demo();
    data.runs.swap(0, 1);
    post(vec![Update::Connected(true), Update::Data(data)]);
    expect(&app, &["LIVE", "authority-fencing"]);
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
    expect(
        &app,
        &[
            "NEW RUN",
            &format!("tb run {selected}"),
            "Demo mode",
            "n new run",
        ],
    );
    app.press("down");
    app.press("right");
    expect(&app, &["--harness claude-code"]);
    for _ in 0..3 {
        app.press("j");
        app.press("l");
    }
    expect(&app, &["-k 3"]);
    app.press("enter");
    expect(&app, &["Demo mode"]);
    app.press("escape");
    assert_eq!(snapshot(&app), before);
    app.press("1");
    app.press("n");
    expect(&app, &["tb run @all"]);
    app.press("right");
    let frame = snapshot(&app);
    assert!(frame.contains("tb run @") && !frame.contains("tb run @all"));
    app.press("escape");
    app.press("?");
    expect(&app, &["new run (starts"]);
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
    expect(&app, &["--model my/model"]);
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
    expect(&app, &["[1 runs]", "Submitted new-id"]);
    let mut data = client::demo();
    data.runs[2].run_id = "new-id".into();
    data.runs[2].name = "fresh sweep".into();
    {
        let mut ui = ui.borrow_mut();
        ui.state.update(Update::Data(data));
        ui.draw(&app);
        assert_eq!(ui.state.run, 2);
    }
    expect(&app, &["[1 runs]", "fresh sweep"]);
    assert!(!snapshot(&app).contains("Submitting"));
}
