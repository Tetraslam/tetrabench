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

// Once mounted, the only inputs to these journeys are terminal key events.
fn visit(app: &TestApp, name: &str, keys: &[&str], labels: &[&str]) {
    for key in keys {
        app.press(key);
    }
    expect(app, labels);
    capture(app, "keyboard", name);
}

#[test]
fn keyboard_runs_to_catalog_and_back() {
    for (w, h) in [(120, 36), (96, 28)] {
        let app = TestApp::new(w, h);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut state = State {
            connected: true,
            tx: Some(tx),
            ..Default::default()
        };
        let mut data = messy::data();
        let live = data.runs.remove(3);
        data.trials.remove(&live.run_id);
        state.update(Update::Data(data));
        let _ui = mount(&app, state);
        let go = |name, keys: &[&str], labels: &[&str]| visit(&app, name, keys, labels);
        go("runs", &["1"], &["Show incomplete (8)", "47/51 (92%)"]);
        let first = snapshot(&app);
        assert!(app.render().row(3).contains("broken-tui-keybind-audit"));
        assert_eq!(app.render().row(2).matches(['│', '┃']).count(), 51);
        for text in [
            "█",
            "░",
            "✓",
            "failed",
            "cancelled",
            "passed",
            "pass@1",
            "docker",
        ] {
            assert!(!first.contains(text), "{text}\n{first}");
        }
        go(
            "all",
            &["shift+h", "["],
            &["Hide incomplete (8)", "unscored"],
        );
        go(
            "info",
            &["shift+h", "i"],
            &[
                "Run ID",
                "deepseek-flash-latest",
                "Harness",
                "Engine",
                "Age",
                "pass@1",
                "pass^k",
                "Wilson 95% CI",
                "$/task",
                "Median wall",
                "tb show",
            ],
        );
        go("attempt", &["escape", "j", "k", "l"], &["┃›│"]);
        go(
            "compare",
            &["h", "shift+c", "l"],
            &["C exit compare", "task coverage"],
        );
        go(
            "search",
            &["escape", "/", "r", "o", "u", "t", "e", "r"],
            &["/router", "lockfree-ring-router"],
        );
        go("simple", &["enter", "escape", "n"], &["new run  /  simple"]);
        go(
            "targets",
            &["space", "j", "k", "/", "q"],
            &["Enter finish filter"],
        );
        go(
            "advanced",
            &["escape", "escape", "a"],
            &["advanced", "Timeout"],
        );
        go(
            "settings",
            &["a", "escape", ",", "j", "l", "h", "k"],
            &["Theme", "Pareto scale"],
        );
        go("help", &["escape", "?"], &["Keys", "New run"]);
        go(
            "pareto",
            &["escape", "3", "l", "h", "j", "k", "shift+l"],
            &["linear", "leaderboard"],
        );
        go("diff", &["4"], &["shared tasks", "bootstrap CI"]);
        go("baseline", &["a", "j", "k"], &["Choose run A"]);
        go("candidate", &["enter", "b", "j", "k"], &["Choose run B"]);
        go(
            "diff-trace",
            &["escape", "u", "j", "k", "enter"],
            &["v Timeline"],
        );
        go(
            "tasks",
            &["escape", "5", "j", "k"],
            &["[Tasks]", "Instruction"],
        );
        go(
            "task-search",
            &[
                "/", "r", "o", "u", "t", "e", "r", "enter", "enter", "escape",
            ],
            &["/router", "lockfree-ring-router", "Task (1)"],
        );
        app.press("escape");
        go("reader", &["i", "shift+g", "g"], &["i or Esc back"]);
        go(
            "check",
            &["escape", "c", "o", "n", "e"],
            &["Oracle + mutants", "Enter confirm"],
        );
        go(
            "mine",
            &["escape", "l", "j", "k"],
            &["[Mine]", "ses_demo01"],
        );
        go(
            "mine-search",
            &["/", "p", "9", "9", "enter"],
            &["/p99", "ses_demo02"],
        );
        app.press("escape");
        go("draft", &["enter"], &["Create benchmarks/mined/"]);
        go("score", &["escape", "s"], &["Min score (0–100)"]);
        go("limit", &["escape", "shift+l"], &["Limit (1–1000)"]);
        go(
            "return",
            &["escape", "h", "escape"],
            &["Show incomplete (8)"],
        );
        assert_eq!(snapshot(&app), first);
    }
}

#[test]
fn keyboard_read_full_trace_and_fold_individual_steps() {
    for (w, h) in [(120, 36), (96, 28)] {
        let (app, _ui) = setup();
        app.resize(w, h);
        let go = |name, keys: &[&str], labels: &[&str]| visit(&app, name, keys, labels);
        go(
            "timeline",
            &["2"],
            &[
                "Runtime Context",
                "instruction.md",
                "Disk usage grows",
                "argv:",
            ],
        );
        let initial = snapshot(&app);
        go("trace-info", &["i"], &["Trial", "Harness", "Engine"]);
        go(
            "system-folded",
            &["escape", "enter"],
            &["[Enter: open]", "instruction.md"],
        );
        go(
            "thought",
            &["e", "j", "j"],
            &["Thought for", "│ I should find"],
        );
        go(
            "tool",
            &["j"],
            &["pattern: subvolume", "output", "src/sandbox/btrfs.rs"],
        );
        go("trace-search", &["/", "q"], &["/q"]);
        go("calls", &["escape", "v"], &["filter: calls"]);
        go(
            "prompt",
            &["v", "v", "v", "p", "pagedown", "pageup"],
            &["recorded at launch", "instruction.md"],
        );
        go(
            "verifier",
            &["escape", "shift+v"],
            &["verifier fail", "leak"],
        );
        go("logs", &["shift+l"], &["agent.log"]);
        go("patch", &["d"], &["btrfs.rs", "file 1/1"]);
        go("picker", &["escape", "b", "j", "k"], &["rollouts"]);
        app.press("enter");
        assert_eq!(snapshot(&app), initial);
        go("picker-filter", &["b", "p"], &["p live"]);
        go("after-trace", &["escape", "escape", "i"], &["Run info"]);
    }
}

#[test]
fn keyboard_generated_diff_and_large_output() {
    for (w, h) in [(120, 36), (96, 28)] {
        let app = TestApp::new(w, h);
        let mut state = State {
            demo: true,
            ..Default::default()
        };
        state.load_demo();
        state.shift_run(1, false);
        state.select_screen(Screen::Trace);
        state.trace.diff.push_str(
            "\ndiff --git a/cache.pyc b/cache.pyc\nGIT binary patch\nliteral 10\npayload\n",
        );
        state.trace.steps = vec![
            AtifStep::new(
                1,
                StepKind::ToolResult,
                "ordinary\n".repeat(29) + "thirtieth",
            ),
            AtifStep::new(2, StepKind::ToolResult, "large\n".repeat(30) + "lastneedle"),
            AtifStep::new(
                3,
                StepKind::Assistant,
                "# Answer\n\n- item\n\n```rust\n    let x = 3;\n```\nFinal paragraph.",
            ),
        ];
        let _ui = mount(&app, state);
        let go = |name, keys: &[&str], labels: &[&str]| visit(&app, name, keys, labels);
        go("ordinary", &["pagedown"], &["thirtieth"]);
        go("huge", &["j"], &["[Enter: show all 31 lines]"]);
        go("expanded", &["enter", "pagedown"], &["lastneedle"]);
        go(
            "answer",
            &["e", "j"],
            &["# Answer", "- item", "    let x = 3;", "Final paragraph."],
        );
        go("generated", &["d"], &["generated/binary"]);
        assert!(!snapshot(&app).contains("GIT binary patch"));
        go("generated-open", &["g"], &["GIT binary patch", "payload"]);
        go("generated-closed", &["g", "escape", "i"], &["Trial"]);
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
            expect(&app, &["deepseek-flash", "shelf_origin", "│"]);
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
            show("limit-filter", &["escape", "shift+l"]);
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

#[test]
fn prompt_frames() {
    for (w, h) in [(120, 36), (96, 28)] {
        let (app, ui) = setup();
        app.resize(w, h);
        app.press("enter");
        expect(&app, &["context", "prompt", "p Prompt"]);
        capture(&app, "input", "timeline");
        expect(&app, &["Runtime Context", "argv:", "instruction.md"]);
        app.press("enter");
        expect(&app, &["[Enter: open]"]);
        app.press("e");
        app.press("p");
        expect(
            &app,
            &[
                "recorded at launch",
                "Runtime Context",
                "instruction.md",
                "Harness Mod",
                "MCP servers",
                "Subagents",
                "Run the relevant tests",
            ],
        );
        capture(&app, "input", "recorded");
        app.press("pagedown");
        expect(&app, &["Initial Workspace Files (2)", "btrfs.rs"]);
        capture(&app, "input", "files");
        app.press("pageup");
        {
            let mut ui = ui.borrow_mut();
            let s = &mut ui.state;
            s.trace.steps[0]
                .fields
                .insert("inferred_from_task".into(), true.into());
            ui.draw(&app);
        }
        expect(&app, &["from task definition", "AGENTS.md / CLAUDE.md"]);
        capture(&app, "input", "inferred");
        app.press("/");
        app.type_text("btrfs.rs");
        app.press("enter");
        expect(&app, &["from task definition", "btrfs.rs"]);
        assert!(!snapshot(&app).contains("Runtime Context"));
        app.press("escape");
        {
            let mut ui = ui.borrow_mut();
            let s = &mut ui.state;
            s.offline = true;
            s.trace.steps.drain(..2);
            let id = s.trial().unwrap().task_id.clone();
            s.data.task_details.insert(
                id.clone(),
                tb_core::TaskSpec {
                    id,
                    instruction: format!(
                        "Historical task\n{}lastneedle",
                        "    keep spaces\n".repeat(80)
                    ),
                    ..Default::default()
                },
            );
            ui.draw(&app);
        }
        expect(
            &app,
            &[
                "from task definition",
                "Historical task",
                "    keep spaces",
                "argv: not recorded",
            ],
        );
        capture(&app, "input", "offline");
        let first = snapshot(&app);
        app.press("j");
        assert_ne!(snapshot(&app), first);
        app.press("k");
        assert_eq!(snapshot(&app), first);
        app.press("pagedown");
        assert!(ui.borrow().state.row > 1);
        app.press("pageup");
        assert_eq!(snapshot(&app), first);
        app.press("/");
        app.type_text("LASTNEEDLE");
        expect(&app, &["lastneedle", "from task definition"]);
        capture(&app, "input", "search");
        app.press("enter");
        app.press("escape");
        app.press("v");
        assert!(!snapshot(&app).contains("Historical task"));
    }
}
