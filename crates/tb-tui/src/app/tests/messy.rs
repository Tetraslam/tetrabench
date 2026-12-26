use super::*;
use chrono::{Duration, Utc};
use tb_core::{GateResult, RewardRecord, RunSpec, RunStatus, RunSummary, TrialStatus};

const TASKS: [&str; 17] = [
    "broken-tui-keybind-audit",
    "eval-self-check-anti-cheat",
    "zero-slop-cli-and-daemon",
    "daemon-fd-and-zombie-leak",
    "silent-sse-proxy-stall",
    "speculative-kv-cache-divergence",
    "ci-flaky-and-rebase-recovery",
    "clean-bisect-and-backport",
    "pr-review-adjudication",
    "fts-keystroke-budget",
    "lockfree-ring-router",
    "tensor-kernel-fusion",
    "zero-copy-log-compactor",
    "authority-fencing-v2",
    "multinode-checkpoint-resume",
    "wal-mvcc-crash-recovery",
    "work-stealing-dag-scheduler",
];

fn score(t: &mut TrialRecord, run: usize) {
    let failures: &[(&str, &str)] = match (run, t.task_id.as_str(), t.attempt) {
        (1 | 3, "broken-tui-keybind-audit", 1) => {
            &[("shelf_origin", "after h: first card at scroll 1")]
        }
        (1, "eval-self-check-anti-cheat", 3) | (2, "eval-self-check-anti-cheat", 1) => &[
            ("check", "--check exited 1, expected 0"),
            ("correct_solutions", "reference solution scored 0"),
        ],
        (1 | 3, "zero-slop-cli-and-daemon", 2) => &[("jobs", "unexpected exit code 137")],
        (1, "lockfree-ring-router", 3) => &[("events_per_sec", "below throughput floor")],
        _ => &[],
    };
    let passed = failures.is_empty();
    t.status = if passed {
        TrialStatus::Passed
    } else {
        TrialStatus::Failed
    };
    let mut reward = RewardRecord {
        passed,
        reward: f64::from(u8::from(passed)),
        grader_kind: "script".into(),
        ..Default::default()
    };
    for &(name, message) in failures {
        let mut gate = GateResult {
            passed: false,
            message: Some(message.into()),
            ..Default::default()
        };
        if name == "events_per_sec" {
            gate.value = Some(781_423.);
            gate.threshold = Some(1_000_000.);
            gate.unit = Some("events/s".into());
        }
        reward.gates.insert(name.into(), gate);
    }
    t.reward = Some(reward);
}

pub(super) fn data() -> Data {
    use RunStatus::{Cancelled, Completed, Running};
    let demo = client::demo();
    let mut data = Data {
        sessions: demo.sessions,
        engines: demo.engines,
        ..Default::default()
    };
    for (i, &task) in TASKS.iter().enumerate() {
        let suite = match i {
            0..3 => "agent-craft",
            3..6 => "debug-nightmare",
            6..9 => "git-review-loop",
            9..13 => "perf-extreme",
            _ => "systems-hard",
        };
        let path = format!("benchmarks/{suite}/{task}");
        let mut spec =
            tb_core::TaskSpec::load(format!("{}/../../{path}", env!("CARGO_MANIFEST_DIR")))
                .unwrap();
        spec.path = format!("/workspace/{path}").into();
        data.task_tags.insert(task.into(), spec.tags.clone());
        data.task_details.insert(task.into(), spec);
        if data.suite_names.last().is_none_or(|s| s != suite) {
            data.suite_names.push(suite.into());
        }
        data.suites.insert(task.into(), suite.into());
        data.tasks.push(task.into());
    }
    let now = Utc::now();
    for run in 0..14 {
        let (status, scored) = match run {
            0 => (Cancelled, 0),
            1 => (Completed, 51),
            2 => (Cancelled, 21), // 20 passed, one failed before cancellation.
            3 => (Running, 19),
            _ => (Completed, 1),
        };
        let start = now - Duration::minutes(3 + run as i64 * 35);
        let stamp = start.format("%Y%m%d-%H%M%S");
        let run_id = format!("{stamp}-{:08x}", 0xcafe000 + run);
        let spec = RunSpec {
            tasks: if run < 4 {
                data.tasks.clone()
            } else {
                vec![TASKS[5].into()]
            },
            models: vec!["~deepseek/deepseek-flash-latest".into()],
            harnesses: vec!["opencode".into()],
            engine: "docker".into(),
            k: if run < 4 { 3 } else { 1 },
            ..Default::default()
        };
        let mut trials: Vec<_> = spec.expand(&run_id).unwrap().collect();
        for (i, t) in trials.iter_mut().enumerate() {
            if i < scored {
                score(t, run);
                t.agent_ms = 61_000 + i as u64 * 2_300;
                t.tokens_in = 21_750 + i as u64 * 159;
                t.tokens_out = 3_202;
                t.cost_usd = t.tokens_in as f64 * 0.000001;
            } else if status == Cancelled {
                t.status = TrialStatus::Cancelled;
            } else if i < scored + 4 {
                t.status = TrialStatus::RunningAgent;
                t.agent_ms = 32_000;
            } else {
                t.status = TrialStatus::Queued;
            }
        }
        if run >= 4 {
            trials[0].status = match run % 4 {
                0 => TrialStatus::Passed,
                1 => TrialStatus::TimedOut,
                2 => TrialStatus::Failed,
                _ => TrialStatus::Errored,
            };
            if trials[0].status != TrialStatus::Passed {
                trials[0].reward = None;
            }
        }
        data.runs.push(RunSummary {
            name: match run {
                0..4 => "all".into(),
                4..7 => format!("run-{stamp}"),
                7..10 => "live-deepseek-flash-docker-offline".into(),
                _ => "live-deepseek-flash-smoke".into(),
            },
            run_id: run_id.clone(),
            started_at: Some(start.to_rfc3339()),
            ended_at: (status != Running).then(|| {
                (start
                    + Duration::minutes(if run == 1 {
                        32
                    } else if run == 2 {
                        14
                    } else {
                        1
                    }))
                .to_rfc3339()
            }),
            status,
            tags: vec![],
            total: trials.len() as u64,
            finished: trials.iter().filter(|t| t.status.is_terminal()).count() as u64,
            passed: trials
                .iter()
                .filter(|t| t.status == TrialStatus::Passed)
                .count() as u64,
            cost_usd: trials.iter().map(|t| t.cost_usd).sum(),
        });
        data.trials.insert(run_id, trials);
    }
    data
}

fn capture(app: &TestApp, name: &str, labels: &[&str]) {
    let frame = snapshot(app);
    let (w, h) = app.size();
    if let Some(dir) = std::env::var_os("TB_TUI_FRAMES") {
        std::fs::create_dir_all(&dir).unwrap();
        let path = std::path::Path::new(&dir).join(format!("{name}-{w}x{h}.txt"));
        std::fs::write(path, &frame).unwrap();
    }
    for label in labels {
        assert!(frame.contains(label), "{name} missing {label:?}\n{frame}");
    }
}

#[test]
fn messy_history_frames() {
    for (w, h) in [(120, 36), (96, 28)] {
        let app = TestApp::new(w, h);
        let ui = mount(
            &app,
            State {
                data: data(),
                connected: true,
                ..Default::default()
            },
        );
        capture(&app, "cancelled", &["0/51 scored", "51 cancelled", "⊘"]);
        app.press("]");
        capture(
            &app,
            "completed",
            &[
                "deepseek-flash",
                "47/51 passed",
                "4 failed",
                "shelf_origin",
                "events_per_sec",
            ],
        );
        for key in ["/", "r", "o", "u", "t", "e", "r", "enter"] {
            app.press(key);
        }
        let selected_attempt = || matrix::selected(&ui.borrow().state).unwrap().attempt;
        assert_eq!(selected_attempt(), 3);
        app.press("a");
        assert_eq!(selected_attempt(), 1);
        app.press("escape");
        app.press("]");
        capture(
            &app,
            "partial",
            &["21/51 scored", "20/21 passed", "30 cancelled"],
        );
        app.press("]");
        capture(
            &app,
            "running",
            &[
                "19/51 done",
                "17 pass",
                "2 fail",
                "4 active",
                "28 queued",
                "ETA",
            ],
        );
        app.press("[");
        app.press("[");
        app.press("/");
        for key in ["b", "r", "o", "k", "e", "n", "enter", "enter"] {
            app.press(key);
        }
        {
            let mut ui = ui.borrow_mut();
            let id = ui.state.inspected.clone().unwrap();
            let trace = Trace {
                steps: vec![
                    AtifStep::new(1, StepKind::User, "Audit the documented TUI keybindings."),
                    AtifStep::new(
                        2,
                        StepKind::Assistant,
                        "I reset the list cursor on filter changes.",
                    ),
                    AtifStep::new(3, StepKind::ToolResult, "8 smoke tests passed"),
                ],
                ..Default::default()
            };
            ui.state.update(Update::Trace(id, trace));
            ui.draw(&app);
        }
        capture(
            &app,
            "failed-trajectory",
            &[
                "shelf_origin",
                "broken-tui-keybind-audit",
                "after h: first card",
            ],
        );
        app.press("3");
        capture(&app, "pareto", &["deepseek-flash", "pass@1", "92%"]);
        app.press("4");
        capture(&app, "diff", &["7 shared tasks", "95% bootstrap CI"]);
        assert_eq!((ui.borrow().state.base, ui.borrow().state.run), (2, 1));
        app.press("1");
        app.press("escape");
        app.press("shift+c");
        capture(
            &app,
            "compare",
            &["C exit compare", "broken-tui-keybind-audit"],
        );
        assert_eq!(matrix::shape(&ui.borrow().state).1, 3);
    }
}
