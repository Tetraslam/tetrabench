use super::*;
use tb_core::{RunStatus, ToolCall, TrialStatus};

fn live_step() -> AtifStep {
    let mut step = AtifStep::new(14, StepKind::ToolCall, "Run the focused tests");
    step.tool_calls.push(ToolCall {
        tool_call_id: "test".into(),
        function_name: "shell".into(),
        arguments: serde_json::json!({"command":"pytest -q"}),
        ..Default::default()
    });
    step
}

fn capture(app: &TestApp, history: &str, name: &str) {
    let frame = snapshot(app);
    let (w, h) = app.size();
    assert_eq!(frame.lines().count(), usize::from(h), "{name}");
    assert!(!frame.contains("~dee…"), "{name}\n{frame}");
    if let Some(dir) = std::env::var_os("TB_TUI_FRAMES") {
        let dir = std::path::Path::new(&dir).join(history);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{name}-{w}x{h}.txt")), frame).unwrap();
    }
}

/// Opt-in, read-only smoke test for a local history. Skip private traces and logs.
#[tokio::test]
#[ignore = "requires TB_TUI_RUNS pointing to a populated runs directory"]
async fn local_history_frames() {
    let opts = TuiOptions {
        offline: true,
        runs_dir: std::env::var_os("TB_TUI_RUNS").unwrap().into(),
        ..Default::default()
    };
    let source = client::TuiDataSource::new(&opts).unwrap();
    let mut state = State {
        offline: true,
        ..Default::default()
    };
    state.update(Update::Data(source.load().await));
    assert!(!state.trials().is_empty());
    let app = TestApp::new(120, 36);
    let ui = mount(&app, state);
    for key in ["1", "3", "4", "5"] {
        app.press(key);
        for (w, h) in [(120, 36), (96, 28)] {
            app.resize(w, h);
            capture(&app, "disk", key);
        }
    }
    // Exercise real generated patches without exporting any code or logs.
    app.press("1");
    app.press("enter");
    app.press("d");
    let run = {
        let ui = ui.borrow();
        tb_core::RunLayout::new(&opts.runs_dir, &ui.state.data.runs[ui.state.run].run_id).unwrap()
    };
    for trial in run.trials().unwrap() {
        let Ok(patch) = std::fs::read_to_string(trial.diff_patch()) else {
            continue;
        };
        if patch.contains("GIT binary patch") && patch.contains("__pycache__/") {
            let mut ui = ui.borrow_mut();
            ui.state.trace.diff = patch;
            ui.draw(&app);
            let frame = snapshot(&app);
            assert!(frame.contains("generated/binary"));
            assert!(!frame.contains("GIT binary patch"));
        }
    }
}

#[test]
fn cross_run_drilldowns_restore_the_source_run() {
    let app = TestApp::new(96, 28);
    let ui = mount(
        &app,
        State {
            data: messy::data(),
            run: 3,
            connected: true,
            ..Default::default()
        },
    );
    for key in ["shift+c", "l"] {
        app.press(key);
    }
    let before = snapshot(&app);
    let target = matrix::selected_run(&ui.borrow().state);
    assert_ne!(target, 3);
    app.press("enter");
    assert_eq!(ui.borrow().state.run, target);
    app.press("escape");
    assert_eq!(snapshot(&app), before);
    app.press("5");
    app.press("enter");
    assert_eq!(ui.borrow().state.run, 1);
    app.press("escape");
    assert_eq!(ui.borrow().state.run, 3);
}

#[test]
fn messy_screen_walkthrough() {
    for (w, h) in [(120, 36), (96, 28)] {
        for live in [false, true] {
            let history = if live { "live" } else { "history" };
            let mut data = messy::data();
            if !live {
                let active = data.runs.remove(3);
                data.trials.remove(&active.run_id);
            }
            let app = TestApp::new(w, h);
            let (tx, _rx) = mpsc::unbounded_channel();
            let mut state = State {
                connected: true,
                tx: Some(tx),
                ..Default::default()
            };
            state.update(Update::Data(data));
            assert_eq!(
                state.data.runs[state.run].status,
                if live {
                    RunStatus::Running
                } else {
                    RunStatus::Completed
                }
            );
            let events: Vec<_> = state
                .trials()
                .iter()
                .filter(|t| t.status == TrialStatus::RunningAgent)
                .map(|t| DaemonEvent::TrialStep {
                    run_id: t.run_id.clone(),
                    trial_id: t.trial_id.clone(),
                    step: Box::new(live_step()),
                })
                .collect();
            for event in events {
                state.update(Update::Event(event));
            }
            let ui = mount(&app, state);
            let show = |name: &str, keys: &[&str]| {
                for k in keys {
                    app.press(k);
                }
                capture(&app, history, name);
            };
            show("runs", &[]);
            expect(&app, &["deepseek-flash", "shelf_origin", "█"]);
            show("compare", &["shift+c"]);
            app.press("shift+c");
            if live {
                for _ in 0..17 {
                    if matrix::selected(&ui.borrow().state)
                        .is_some_and(|t| t.status == TrialStatus::RunningAgent)
                    {
                        break;
                    }
                    app.press("j");
                }
            }
            app.press("enter");
            {
                let mut ui = ui.borrow_mut();
                let id = ui.state.inspected.clone().unwrap();
                assert_eq!(ui.state.follow, live);
                let trace = Trace {
                    steps: vec![
                        AtifStep::new(1, StepKind::User, "Check keyboard navigation after switching views."),
                        AtifStep::new(2, StepKind::Assistant, "The cursor survives the filter change."),
                        if live { live_step() } else { AtifStep::new(14, StepKind::ToolResult, "8 checks passed") },
                    ],
                    diff: concat!(
                        "diff --git a/__pycache__/view.pyc b/__pycache__/view.pyc\n",
                        "GIT binary patch\nliteral 10\npayload\n",
                        "diff --git a/src/view.rs b/src/view.rs\n--- a/src/view.rs\n+++ b/src/view.rs\n",
                        "@@ -31 +31 @@\n-    cursor += 1;\n+    cursor = 0;\n",
                    ).into(),
                    agent_log: "Building test harness\n8 checks passed".into(),
                    verifier_log: if live { String::new() } else { "shelf_origin: expected 0, observed 1".into() },
                };
                ui.state.update(Update::Trace(id, trace));
                ui.draw(&app);
            }
            show("timeline", &[]);
            expect(&app, &[if live { "pytest" } else { "shelf_origin" }]);
            show("rollouts", &["b"]);
            expect(&app, &["rollouts"]);
            show("patch", &["b", "d"]);
            expect(&app, &["src/view.rs", "+1", "-1", "generated/binary"]);
            assert!(!snapshot(&app).contains("GIT binary patch"));
            show("patch-expanded", &["g"]);
            expect(&app, &["GIT binary patch"]);
            show("verifier", &["d", "shift+v"]);
            show("logs", &["shift+l"]);
            expect(&app, &["agent.log", "8 checks passed"]);
            show("pareto", &["3"]);
            if let Some(dir) = std::env::var_os("TB_TUI_FRAMES") {
                let png = charts::png(&ui.borrow().state, usize::from(w) * 16, usize::from(h) * 12);
                std::fs::write(
                    std::path::Path::new(&dir)
                        .join(history)
                        .join(format!("retina-{w}x{h}.png")),
                    png,
                )
                .unwrap();
            }
            show("power", &["y", "y"]);
            expect(&app, &["pass^k (3)"]);
            app.press("y");
            show("analytics", &["j"; 64]);
            show("diff", &["4"]);
            show("run-a", &["a"]);
            show("run-b", &["escape", "b"]);
            show("tasks", &["escape", "5"]);
            show("instruction", &["i"]);
            show("check", &["escape", "c"]);
            show("new-run", &["escape", "n"]);
            show("target-picker", &["space"]);
            show("advanced", &["escape", "tab"]);
            show("mine", &["escape", "tab"]);
            show("draft", &["d"]);
            show("score-filter", &["escape", "s"]);
            show("limit-filter", &["escape", "l"]);
            show("settings", &["escape", ","]);
            show("help", &["escape", "?"]);
            app.press("escape");
            app.press("1");
            {
                let mut ui = ui.borrow_mut();
                ui.state.offline = true;
                ui.state.connected = false;
                ui.draw(&app);
            }
            show("offline", &[]);
            show("offline-launch", &["n"]);
            app.press("escape");
            {
                let mut ui = ui.borrow_mut();
                ui.state.update(Update::Data(Data::default()));
                ui.draw(&app);
            }
            show("empty", &[]);
            show("empty-trajectory", &["2"]);
            show("empty-pareto", &["3"]);
            show("empty-diff", &["4"]);
            show("empty-mine", &["5"]);
            show("empty-tasks", &["tab"]);
        }
    }
}
