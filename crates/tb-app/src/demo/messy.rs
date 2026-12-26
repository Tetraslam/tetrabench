//! Repeated names and sparse history like the local daemon. No captured logs or prompts.
use super::*;
use TrialStatus::*;

pub(super) const LIVE: Cast = Cast {
    id: "20261225-061207-77ba1934",
    name: "all",
    model: "~deepseek/deepseek-flash-latest",
    harness: "opencode",
    harness_version: "2.6.7",
    engine: "docker",
    mod_name: "none",
    tags: &[],
    k: 3,
    age_min: 6,
    sha: "",
    passes: "",
    cost: 0.024,
    wall_s: 120.,
};

fn gates(id: &str) -> &'static str {
    match id {
        "broken-tui-keybind-audit" => {
            "cli filter_reset fullscreen item_prefs list_clamp overlay_esc resize search_focus shelf_origin"
        }
        "eval-self-check-anti-cheat" => {
            "check correct_solutions fail_closed reward_leakage wrong_solutions"
        }
        "zero-slop-cli-and-daemon" => {
            "concurrency crash_recovery idempotency interface jobs shutdown"
        }
        "ci-flaky-and-rebase-recovery" => {
            "ci-green ci-strength compaction encoder encoder-concurrency encoder-failure history key-compaction key-race keys landed ordering probe schedules topics"
        }
        "clean-bisect-and-backport" => {
            "culprit main-behavior main-landed main-scope main-tests open-pulls provenance release-behavior release-landed release-scope release-tests tags"
        }
        "pr-review-adjudication" => {
            "ci journal model original-tests pr regression-tests resolved-order retry-after threads window"
        }
        "fts-keystroke-budget" => {
            "durable exact keystroke_p99_ms max_round_read_s reopen_ms speedup upgrade_s write_p95_ms"
        }
        "lockfree-ring-router" => {
            "backpressure benchmark build close events_per_sec idle idle_cpu_pct matching memory p50_latency_us p99_latency_us rss_growth_mb setup_ms speedup stress"
        }
        "tensor-kernel-fusion" => "correctness max_abs_error speedup",
        "zero-copy-log-compactor" => "correctness peak_rss_mib speedup",
        "authority-fencing-v2" => "contention expiry replay skew takeover",
        "multinode-checkpoint-resume" => {
            "barrier epochs fencing multinode publication replay rollback"
        }
        "wal-mvcc-crash-recovery" => "checkpoint concurrent crashes repair snapshots",
        "work-stealing-dag-scheduler" => {
            "cancellation fanout interrupted races recovery replay retry stealing topology"
        }
        _ => "",
    }
}

pub(super) fn result(task: &str, failures: &str) -> RewardRecord {
    let passed = failures.is_empty();
    let mut rw = RewardRecord {
        passed,
        reward: if passed { 1. } else { 0. },
        grader_kind: "script".into(),
        deterministic: true,
        notes: None,
        gates: BTreeMap::new(),
        metrics: BTreeMap::new(),
    };
    for name in gates(task).split_whitespace() {
        let mut gate = GateResult {
            passed: !failures.split_whitespace().any(|f| f == name),
            ..Default::default()
        };
        if !gate.passed {
            gate.message = Some(match name {
                "shelf_origin" => "shelf_first_card_almost_visible: Wrong: after h: shelf 0: first card at scroll 1",
                "jobs" => "Wrong: killed job reported exit_code 137",
                "check" | "correct_solutions" => "cannot open solve.sh: Permission denied",
                "events_per_sec" => {
                    gate.value = Some(781422.6761020236);
                    gate.threshold = Some(1_000_000.);
                    gate.unit = Some("events/s".into());
                    "events_per_sec is 781423, needs >= 1000000"
                }
                _ => "performance gate missed",
            }.into());
        }
        rw.gates.insert(name.into(), gate);
    }
    rw
}

fn attempt(run: &Run, task: &str, n: u32, status: TrialStatus, failures: &str) -> Trial {
    let def = DEFS.iter().find(|d| d.id == task).unwrap();
    let seed = hash(task, run.started_unix as u64, n.into());
    let live = status == RunningAgent;
    let done = matches!(status, Passed | Failed);
    let reward = done.then(|| result(task, failures));
    let elapsed = match status {
        RunningAgent => 66 - 9 * run.trials.iter().filter(|t| t.live()).count() as u64,
        TimedOut => 240,
        Passed if run.live() => 65 + seed % 80,
        Passed | Failed => 65 + seed % 150,
        Errored => 2,
        _ => 0,
    };
    let start = if live {
        NOW - elapsed as i64
    } else if status == Cancelled {
        run.started_unix + if run.id.ends_with("d743") { 20 } else { 1343 }
    } else if run.live() {
        run.started_unix + run.trials.len() as i64 * 8
    } else {
        run.started_unix + run.trials.len() as i64 * 25
    };
    let steps = if live || done {
        let mut steps = script(
            def,
            &LIVE,
            n - 1,
            if status == Failed {
                Fate::Fail
            } else {
                Fate::Pass
            },
            start,
        );
        if live {
            steps.truncate(3 + seed as usize % 5);
        }
        steps
    } else {
        Vec::new()
    };
    Trial {
        steps,
        steps_loaded: true,
        verifier_log: reward.as_ref().map(verifier_log).unwrap_or_default(),
        diff: if done {
            unified(
                def.file,
                if status == Passed {
                    def.fix
                } else {
                    def.bad_fix
                },
            )
        } else {
            String::new()
        },
        rec: TrialRecord {
            trial_id: format!("{}-{task}-{n}", run.id),
            run_id: run.id.clone(),
            task_id: task.into(),
            model: run.model.clone(),
            harness: run.harness.clone(),
            engine_kind: run.engine.clone(),
            mod_name: run.mod_name.clone(),
            status,
            attempt: n,
            reward,
            started_at: (elapsed > 0).then(|| iso(start)),
            ended_at: status.is_terminal().then(|| iso(start + elapsed as i64)),
            agent_ms: elapsed * 1000,
            verify_ms: if done { 900 + seed % 9000 } else { 0 },
            tokens_in: elapsed * 950,
            tokens_out: elapsed * 51,
            cost_usd: if live || done {
                elapsed as f64 * 0.00017
            } else {
                0.
            },
            exit_code: done.then_some(0),
            error: (status == Errored)
                .then(|| "opencode exited with 1 before doing any work: User not found.".into()),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn run(id: &str, name: &str, age: i64, status: RunStatus, k: u32) -> Run {
    Run {
        id: id.into(),
        name: name.into(),
        model: LIVE.model.into(),
        harness: LIVE.harness.into(),
        mod_name: LIVE.mod_name.into(),
        engine: LIVE.engine.into(),
        k,
        status,
        started_unix: NOW - age * 60,
        ..Default::default()
    }
}

pub fn messy() -> Dataset {
    let mut tasks = tasks();
    tasks.sort_by(|a, b| (&a.suite, &a.id).cmp(&(&b.suite, &b.id)));
    for task in &mut tasks {
        task.gates = gates(&task.id)
            .split_whitespace()
            .map(str::to_owned)
            .collect();
    }
    let mut runs = vec![
        run(
            "20261226-110657-7c2ad743",
            "all",
            60,
            RunStatus::Cancelled,
            3,
        ),
        run(
            "20261225-071243-0ec9554d",
            "all",
            1440,
            RunStatus::Completed,
            3,
        ),
        run(
            "20261225-064516-ec6ec36e",
            "all",
            1470,
            RunStatus::Cancelled,
            3,
        ),
        run(LIVE.id, "all", LIVE.age_min, RunStatus::Running, 3),
    ];
    for (index, r) in runs.iter_mut().enumerate() {
        for task in &tasks {
            for n in 1..=3 {
                let id = task.id.as_str();
                let slot = r.trials.len();
                let (status, failures) = match (index, id, n) {
                    (0, _, _) => (Cancelled, ""),
                    (1 | 3, "broken-tui-keybind-audit", 1) => (Failed, "shelf_origin"),
                    (1, "eval-self-check-anti-cheat", 3) | (2, "eval-self-check-anti-cheat", 1) => {
                        (Failed, "check correct_solutions")
                    }
                    (1 | 3, "zero-slop-cli-and-daemon", 2) => (Failed, "jobs"),
                    (1, "lockfree-ring-router", 3) => (Failed, "events_per_sec"),
                    (2, "silent-sse-proxy-stall", 1 | 3) => (Cancelled, ""),
                    (2, _, _) if slot >= 23 => (Cancelled, ""),
                    (3, _, _) if slot >= 23 => (Queued, ""),
                    (3, _, _) if slot >= 19 => (RunningAgent, ""),
                    _ => (Passed, ""),
                };
                r.trials.push(attempt(r, id, n, status, failures));
            }
        }
    }
    // Four attempts had already incurred costs when the first sweep was cancelled.
    for (t, (ms, usd, input, output)) in runs[0].trials.iter_mut().zip([
        (3817, 0.000450192, 14022, 427),
        (2925, 0.0007323408, 13062, 456),
        (3705, 0.000838496, 13016, 172),
        (12885, 0.0012622332, 23407, 2394),
    ]) {
        t.rec.started_at = Some(iso(NOW - 3600));
        t.rec.agent_ms = ms;
        t.rec.cost_usd = usd;
        t.rec.tokens_in = input;
        t.rec.tokens_out = output;
    }
    for (r, total) in runs[1..3].iter_mut().zip([1.258562568, 0.35535922]) {
        let scale = total / r.stats().cost_usd;
        for t in &mut r.trials {
            t.rec.cost_usd *= scale;
        }
    }
    let kv = "speculative-kv-cache-divergence";
    let smoke = [
        (
            "4179",
            "run-20261225-060432",
            "wal-mvcc-crash-recovery",
            Passed,
        ),
        ("2046", "live-deepseek-flash-docker-offline", kv, Passed),
        ("3bc8", "live-deepseek-flash-docker", kv, Errored),
        ("b3e5", "live-deepseek-flash-smoke", kv, Errored),
        ("1ffe", "live-deepseek-flash-smoke", kv, Errored),
        ("a894", "run-20261224-231216", kv, Errored),
        (
            "bbf0",
            "run-20261224-230914",
            "fts-keystroke-budget",
            Failed,
        ),
        ("9c2c", "run-20261224-230440", kv, TimedOut),
        ("0df7", "run-20261224-230437", kv, Errored),
        ("7df0", "run-20261224-230329", kv, Errored),
    ];
    for (i, (id, name, task, status)) in smoke.into_iter().enumerate() {
        let mut r = run(
            id,
            name,
            1510 + i as i64 * 5,
            if status == Errored {
                RunStatus::Failed
            } else {
                RunStatus::Completed
            },
            1,
        );
        if i >= 3 {
            r.engine = "local-ns".into();
        }
        let failures = if status == Failed {
            "keystroke_p99_ms max_round_read_s speedup"
        } else {
            ""
        };
        r.trials.push(attempt(&r, task, 1, status, failures));
        runs.push(r);
    }
    fixture(runs, tasks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noisy_history_preserves_scored_and_unscored_attempts() {
        let data = messy();
        let runs = &data.runs;
        assert_eq!(runs.len(), 14);
        assert_eq!(data.matrix_tasks().len(), 17);
        for (r, (passed, scored)) in runs.iter().zip([(0, 0), (47, 51), (20, 21), (17, 19)]) {
            let s = r.stats();
            assert_eq!((s.passed, s.scored, s.trials), (passed, scored, 51));
        }
        let signals: Vec<_> = runs[1]
            .trials
            .iter()
            .filter(|t| !t.passed())
            .map(|t| (t.rec.attempt, t.signal(NOW)))
            .collect();
        assert_eq!(
            signals,
            [
                (1, "fail: shelf_origin".into()),
                (3, "fail: check, correct_solutions".into()),
                (2, "fail: jobs".into()),
                (3, "fail: events_per_sec".into()),
            ]
        );
        let active: Vec<_> = runs[3].trials.iter().filter(|t| t.live()).collect();
        assert_eq!(active.len(), 4);
        assert_eq!(NOW - runs[3].started_unix, 360);
        let mut last_start = runs[3].started_unix;
        for t in &runs[3].trials {
            for date in [&t.rec.started_at, &t.rec.ended_at].into_iter().flatten() {
                let at = chrono::DateTime::parse_from_rfc3339(date)
                    .unwrap()
                    .timestamp();
                assert!((last_start..=NOW).contains(&at));
                if t.rec.started_at.as_ref() == Some(date) {
                    last_start = at;
                }
            }
        }
        for t in active {
            assert!(next_live_step(&runs[3], t).is_some());
            assert!(t.signal(NOW).starts_with("step "));
            assert_ne!(t.signal(NOW), t.signal(NOW + 1));
        }
        assert_eq!(runs[0].trials[0].signal(NOW), "cancelled");
        assert!(runs[4..].iter().all(|r| r.trials.len() == 1));
        assert!(runs[6].trials[0].signal(NOW).starts_with("err: opencode"));
        assert_eq!(runs[11].trials[0].signal(NOW), "timeout");
    }
}
