//! Fixture data for `--demo`: IDs and outcomes are fixed, times are relative to now.
use super::{Data, Trace, summarize};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fmt::Write};
use tb_core::{
    AtifStep, EngineStatus, GateResult, MineSessionSummary, ModelContext, Observation,
    ObservationResult, PoolStats, RewardRecord, RunRecord, RunSpec, RunStatus, StepKind,
    StepMetrics, ToolCall, TrialRecord, TrialStatus,
};

/// A bug to fix: where it is, the right fix, and a plausible fix the verifier rejects.
struct Story {
    task: &'static str,
    suite: &'static str,
    agent_secs: u64,
    prompt: &'static str,
    file: &'static str,
    /// First line of `before` in the file.
    line: usize,
    search: &'static str,
    before: &'static str,
    old: &'static str,
    after: &'static str,
    fix: &'static str,
    wrong: &'static str,
    diagnosis: &'static str,
    test_cmd: &'static str,
    /// The hidden check that `wrong` fails.
    gate: &'static str,
    failure: &'static str,
    /// Threshold, unit, passing value and failing value, for measured gates.
    perf: Option<(f64, &'static str, f64, f64)>,
}

const STORIES: [Story; 10] = [
    Story {
        task: "authority-fencing",
        suite: "systems-hard",
        agent_secs: 210,
        prompt: "A deposed leader can still commit after its lease expires. Make the journal reject writes from stale leaders. Keep the public API unchanged.",
        file: "src/journal.rs",
        line: 88,
        search: "epoch",
        before: "    pub fn append(&mut self, epoch: u64, entry: Entry) -> Result<Offset> {",
        old: "        self.log.push(entry);",
        after: "        Ok(self.log.len() as Offset)\n    }",
        fix: "        if epoch < self.epoch {\n            return Err(Error::Fenced { epoch, current: self.epoch });\n        }\n        self.epoch = epoch;\n        self.log.push(entry);",
        wrong: "        if epoch != self.epoch {\n            return Err(Error::Fenced { epoch, current: self.epoch });\n        }\n        self.log.push(entry);",
        diagnosis: "`append` receives the epoch but never compares it. The check has to happen in the journal, because a paused leader cannot know that its lease expired.",
        test_cmd: "cargo test -q --test fencing",
        gate: "failover",
        failure: "new leader at epoch 8 was fenced: journal epoch stayed at 7",
        perf: None,
    },
    Story {
        task: "wal-torn-write",
        suite: "systems-hard",
        agent_secs: 185,
        prompt: "Recovery aborts when the process dies midway through a WAL append. Recover every complete record and discard the torn tail.",
        file: "src/wal/recover.rs",
        line: 41,
        search: "read_record",
        before: "    while let Some(header) = reader.read_header()? {",
        old: "        let record = reader.read_record(&header)?;",
        after: "        records.push(record);\n    }",
        fix: "        let record = match reader.read_record(&header) {\n            Ok(record) => record,\n            Err(Error::UnexpectedEof) if reader.at_tail() => break,\n            Err(e) => return Err(e),\n        };",
        wrong: "        let Ok(record) = reader.read_record(&header) else {\n            break;\n        };",
        diagnosis: "A short read at the tail is expected after a crash, but `?` turns it into a fatal error.",
        test_cmd: "cargo test -q --test recovery",
        gate: "corruption",
        failure: "bad checksum in record 12 of 40 was silently dropped, expected Error::Corrupt",
        perf: None,
    },
    Story {
        task: "sse-backpressure",
        suite: "systems-hard",
        agent_secs: 240,
        prompt: "One slow SSE subscriber makes the daemon's memory grow without bound. Bound it without stalling other subscribers.",
        file: "src/events.rs",
        line: 27,
        search: "channel",
        before: "    pub fn subscribe(&self) -> Subscription {",
        old: "        let (tx, rx) = mpsc::unbounded_channel();",
        after: "        self.subscribers.lock().push(tx);\n        Subscription { rx }\n    }",
        fix: "        // `publish` drops subscribers whose queue is full; they reconnect.\n        let (tx, rx) = mpsc::channel(1024);",
        wrong: "        let (tx, rx) = mpsc::channel(1_000_000);",
        diagnosis: "Each subscriber owns an unbounded queue. A bounded queue plus `try_send` limits memory and never blocks the publisher.",
        test_cmd: "cargo test -q --test slow_subscriber",
        gate: "rss",
        failure: "peak RSS 412 MiB exceeds 64 MiB with one stalled subscriber",
        perf: Some((64.0, "MiB", 31.4, 412.0)),
    },
    Story {
        task: "lease-clock-skew",
        suite: "debug-nightmare",
        agent_secs: 265,
        prompt: "Leases sometimes expire early after an NTP correction. Make expiry immune to wall-clock changes.",
        file: "src/lease.rs",
        line: 53,
        search: "SystemTime",
        before: "    pub fn expired(&self) -> bool {",
        old: "        SystemTime::now() >= self.expires_at",
        after: "    }",
        fix: "        self.acquired.elapsed() >= self.ttl",
        wrong: "        SystemTime::now() >= self.expires_at + MAX_SKEW",
        diagnosis: "Expiry compares wall-clock times, so a forward step of the clock ends the lease. `Instant` is monotonic.",
        test_cmd: "cargo test -q --test lease",
        gate: "clock_step",
        failure: "lease expired after a +90 s clock step with 28 s of its TTL left",
        perf: None,
    },
    Story {
        task: "fts-search-latency",
        suite: "perf-extreme",
        agent_secs: 230,
        prompt: "Trajectory search takes over 200 ms on 100k steps. Get p99 under 5 ms without changing the results.",
        file: "src/search.rs",
        line: 112,
        search: "steps_fts",
        before: "const SEARCH: &str = \"",
        old: "    SELECT s.* FROM steps s WHERE s.body LIKE '%' || ?1 || '%'",
        after: "    LIMIT ?2\";",
        fix: "    SELECT s.* FROM steps_fts f JOIN steps s ON s.id = f.rowid\n    WHERE steps_fts MATCH ?1 ORDER BY f.rank",
        wrong: "    SELECT s.* FROM steps s\n    WHERE s.id IN (SELECT rowid FROM steps_fts WHERE steps_fts MATCH ?1)\n    ORDER BY length(s.body)",
        diagnosis: "The FTS index exists but the query scans `steps` with LIKE. Matching through `steps_fts` avoids reading every body.",
        test_cmd: "cargo bench --bench search -- --quick",
        gate: "p99",
        failure: "p99 38.2 ms exceeds 5 ms at 100k steps",
        perf: Some((5.0, "ms", 3.1, 38.2)),
    },
    Story {
        task: "parquet-row-groups",
        suite: "perf-extreme",
        agent_secs: 320,
        prompt: "Exporting 2M rows peaks at 3 GiB. Stream the export in under 256 MiB while keeping at least 500k rows/s.",
        file: "src/export.rs",
        line: 64,
        search: "ArrowWriter",
        before: "    let mut writer = ArrowWriter::try_new(file, schema, Some(props))?;",
        old: "    let batch = to_batch(&rows.collect::<Vec<_>>())?;\n    writer.write(&batch)?;",
        after: "    writer.close()?;",
        fix: "    for chunk in &rows.chunks(65_536) {\n        writer.write(&to_batch(chunk)?)?;\n        if writer.in_progress_size() > MAX_GROUP_BYTES {\n            writer.flush()?;\n        }\n    }",
        wrong: "    for chunk in &rows.chunks(256) {\n        writer.write(&to_batch(chunk)?)?;\n        writer.flush()?;\n    }",
        diagnosis: "All rows are collected before the first write. Chunks bound the input, and flushing by size bounds the open row group.",
        test_cmd: "cargo run --release --example export_bench",
        gate: "memory",
        failure: "peak RSS 604 MiB exceeds 256 MiB",
        perf: Some((256.0, "MiB", 142.0, 604.0)),
    },
    Story {
        task: "flaky-port-race",
        suite: "debug-nightmare",
        agent_secs: 120,
        prompt: "test_restart fails about once in thirty CI runs with EADDRINUSE. Fix the cause. Do not add retries or sleeps.",
        file: "tests/conftest.py",
        line: 18,
        search: "free_port",
        before: "@pytest.fixture\ndef server():",
        old: "    port = free_port()\n    proc = start_server(port=port)",
        after: "    yield Client(port)\n    proc.terminate()",
        fix: "    proc = start_server(port=0)\n    port = proc.wait_for_port()",
        wrong: "    port = random.randint(20_000, 60_000)\n    proc = start_server(port=port)",
        diagnosis: "`free_port` closes its probe socket before the server binds, so another worker can take the port. Binding port 0 removes the gap.",
        test_cmd: "pytest -q -n 8 --count 50 tests/test_restart.py",
        gate: "stress",
        failure: "3 of 2000 restarts failed: [Errno 98] Address already in use",
        perf: None,
    },
    Story {
        task: "review-loop",
        suite: "git-review-loop",
        agent_secs: 410,
        prompt: "Open a pull request that adds pagination to /api/items. Address the review comments until CI is green and every thread is resolved.",
        file: "src/api/items.ts",
        line: 33,
        search: "listItems",
        before: "export async function listItems(req: Request) {",
        old: "  const rows = await db.items.all()\n  return json(rows)",
        after: "}",
        fix: "  const { cursor, limit } = parsePage(req)\n  const rows = await db.items.after(cursor, limit + 1)\n  const next = rows.length > limit ? rows[limit - 1].id : null\n  return json({ items: rows.slice(0, limit), next })",
        wrong: "  const { offset, limit } = parsePage(req)\n  const rows = await db.items.slice(offset, limit)\n  return json({ items: rows, next: offset + limit })",
        diagnosis: "Rows are inserted while clients page, so offsets would skip or repeat items. Paging by the last seen ID stays stable.",
        test_cmd: "bun test src/api/items.test.ts",
        gate: "threads_resolved",
        failure: "1 of 3 review threads is unresolved: \"offset paging repeats rows under concurrent inserts\"",
        perf: None,
    },
    Story {
        task: "merge-conflict-semantic",
        suite: "git-review-loop",
        agent_secs: 290,
        prompt: "Rebase feature/retry onto main and resolve the conflicts. Both branches' behavior must survive.",
        file: "src/client/request.ts",
        line: 71,
        search: "fetchWithTimeout",
        before: "  for (let attempt = 0; attempt <= retries; attempt++) {",
        old: "    const res = await fetch(url, init)",
        after: "    if (res.ok || !retryable(res.status)) return res\n  }",
        fix: "    const signal = AbortSignal.timeout(timeoutMs)\n    const res = await fetch(url, { ...init, signal })",
        wrong: "    const res = await fetchWithTimeout(url, init)",
        diagnosis: "main added a timeout and the feature branch added retries. The timeout must be created per attempt, or retries share one deadline.",
        test_cmd: "bun test src/client",
        gate: "both_behaviors",
        failure: "second attempt aborted immediately: the timeout signal was already spent",
        perf: None,
    },
    Story {
        task: "cow-snapshot-leak",
        suite: "debug-nightmare",
        agent_secs: 540,
        prompt: "Disk usage grows after every sandbox run even though workspaces are deleted. Find the leak and fix it, including after a crash.",
        file: "src/sandbox/btrfs.rs",
        line: 140,
        search: "subvolume",
        before: "    fn teardown(&self) -> Result<()> {",
        old: "        fs::remove_dir_all(&self.root)?;",
        after: "        Ok(())\n    }",
        fix: "        for nested in self.nested_subvolumes()?.into_iter().rev() {\n            subvolume_delete(&nested)?;\n        }\n        subvolume_delete(&self.root)?;",
        wrong: "        subvolume_delete(&self.root)?;",
        diagnosis: "Nested subvolumes block deletion of their parent, so teardown leaves them behind. They have to be deleted children first.",
        test_cmd: "cargo test -q --test teardown",
        gate: "leak",
        failure: "3 subvolumes remained after 50 runs with nested snapshots",
        perf: None,
    },
];

/// Model, relative speed, and dollars per million input and output tokens.
const MODELS: [(&str, f64, f64, f64); 4] = [
    ("anthropic/claude-opus-5-6", 1.0, 5.0, 25.0),
    ("anthropic/claude-sonnet-5-6", 0.8, 3.0, 15.0),
    ("anthropic/claude-haiku-5-5", 0.45, 1.0, 5.0),
    ("openai/gpt-5.4", 0.95, 2.5, 15.0),
];

/// Passes out of 3 attempts, one row per model and one digit per task.
const BASELINE: [&str; 4] = ["3323323310", "3312313200", "2202102100", "3322213100"];
const CANDIDATE: [&str; 4] = ["3331333130", "3331323020", "3210213000", "3321323110"];

const TIMEOUT_SECS: u64 = 900;

struct Fixture {
    run_id: &'static str,
    name: &'static str,
    tags: &'static [&'static str],
    status: RunStatus,
    age: Duration,
    harness: &'static str,
    mod_name: &'static str,
    engine: &'static str,
    models: usize,
    tasks: std::ops::Range<usize>,
    k: u32,
    lanes: usize,
    outcomes: Outcomes,
}

enum Outcomes {
    Grid(&'static [&'static str; 4]),
    AllPass,
    EngineError(&'static str),
}

pub(crate) fn demo() -> Data {
    let now = Utc::now();
    let error = "docker: connect /var/run/docker.sock: permission denied";
    let mut data = Data::default();
    for fixture in [
        Fixture {
            run_id: "demo-07-reviews-live",
            name: "review loops",
            tags: &["reviews", "live"],
            status: RunStatus::Running,
            age: Duration::minutes(14),
            harness: "claude-code",
            mod_name: "dotagents",
            engine: "docker",
            models: 3,
            tasks: 6..10,
            k: 3,
            lanes: 6,
            outcomes: Outcomes::Grid(&CANDIDATE),
        },
        Fixture {
            run_id: "demo-06-systems-candidate",
            name: "systems + critique skill",
            tags: &["systems"],
            status: RunStatus::Completed,
            age: Duration::hours(3),
            harness: "opencode",
            mod_name: "dotagents",
            engine: "local-ns",
            models: 4,
            tasks: 0..10,
            k: 3,
            lanes: 8,
            outcomes: Outcomes::Grid(&CANDIDATE),
        },
        Fixture {
            run_id: "demo-05-systems-baseline",
            name: "systems baseline",
            tags: &["systems"],
            status: RunStatus::Completed,
            age: Duration::hours(27),
            harness: "opencode",
            mod_name: "",
            engine: "local-ns",
            models: 4,
            tasks: 0..10,
            k: 3,
            lanes: 8,
            outcomes: Outcomes::Grid(&BASELINE),
        },
        Fixture {
            run_id: "demo-04-codex-cancelled",
            name: "codex perf sweep",
            tags: &["perf"],
            status: RunStatus::Cancelled,
            age: Duration::hours(50),
            harness: "codex",
            mod_name: "",
            engine: "modal",
            models: 4,
            tasks: 2..6,
            k: 3,
            lanes: 8,
            outcomes: Outcomes::Grid(&BASELINE),
        },
        Fixture {
            run_id: "demo-03-docker-failed",
            name: "docker smoke",
            tags: &["smoke"],
            status: RunStatus::Failed,
            age: Duration::hours(52),
            harness: "opencode",
            mod_name: "",
            engine: "docker",
            models: 1,
            tasks: 0..4,
            k: 1,
            lanes: 4,
            outcomes: Outcomes::EngineError(error),
        },
        Fixture {
            run_id: "demo-01-oracle",
            name: "oracle check",
            tags: &["oracle"],
            status: RunStatus::Completed,
            age: Duration::hours(75),
            harness: "oracle",
            mod_name: "",
            engine: "local-ns",
            models: 0,
            tasks: 0..10,
            k: 1,
            lanes: 8,
            outcomes: Outcomes::AllPass,
        },
    ] {
        let (run, trials) = fixture.build(now);
        data.runs.push(summarize(&run, &trials));
        data.trials.insert(run.run_id, trials);
    }
    data.tasks = STORIES.iter().map(|story| story.task.into()).collect();
    data.task_tags = STORIES
        .iter()
        .map(|story| {
            let tag = if story.perf.is_some() {
                "performance"
            } else {
                "correctness"
            };
            (story.task.into(), vec![tag.into()])
        })
        .collect();
    data.suites = STORIES
        .iter()
        .map(|story| (story.task.into(), story.suite.into()))
        .collect();
    data.engines = engines();
    data.sessions = sessions(now);
    data
}

impl Fixture {
    fn build(&self, now: DateTime<Utc>) -> (RunRecord, Vec<TrialRecord>) {
        let started = now - self.age;
        let mods: Vec<String> = Some(self.mod_name.to_owned())
            .filter(|name| !name.is_empty())
            .into_iter()
            .collect();
        let spec = RunSpec {
            name: self.name.into(),
            tags: self.tags.iter().map(|&tag| tag.into()).collect(),
            tasks: STORIES[self.tasks.clone()]
                .iter()
                .map(|story| story.task.into())
                .collect(),
            models: MODELS[..self.models].iter().map(|m| m.0.into()).collect(),
            harnesses: vec![self.harness.into()],
            mod_digests: mods
                .iter()
                .map(|name| (name.clone(), "9f2c61d8a4e07b35".into()))
                .collect(),
            mods,
            engine: self.engine.into(),
            k: self.k,
            concurrency: Some(self.lanes as u32),
            timeout_secs: Some(TIMEOUT_SECS),
            ..Default::default()
        };
        // Runs stop at this point; whatever had not finished stays that way.
        let cutoff = match self.status {
            RunStatus::Running => now,
            RunStatus::Cancelled => started + Duration::minutes(12),
            _ => DateTime::<Utc>::MAX_UTC,
        };
        let mut lanes = vec![started; self.lanes];
        let mut trials: Vec<TrialRecord> = spec
            .expand(self.run_id)
            .expect("fixture specs are valid")
            .collect();
        for trial in &mut trials {
            self.outcome(trial);
            // Each trial takes the lane that frees up first, as the scheduler does.
            let lane = lanes.iter_mut().min().expect("fixtures have lanes");
            let start = *lane;
            let end = start + millis(trial.setup_ms + trial.agent_ms + trial.verify_ms);
            *lane = end;
            if end <= cutoff {
                trial.started_at = Some(rfc3339(start));
                trial.ended_at = Some(rfc3339(end));
            } else {
                self.interrupt(trial, start, cutoff);
            }
        }
        let last = lanes.into_iter().max().unwrap_or(started);
        let run = RunRecord {
            run_id: self.run_id.into(),
            spec,
            status: self.status,
            started_at: Some(rfc3339(started)),
            ended_at: (self.status != RunStatus::Running).then(|| rfc3339(last.min(cutoff))),
            git_sha: Some("348f23d".into()),
            host: "demo".into(),
        };
        (run, trials)
    }

    /// Fills in the finished trial.
    fn outcome(&self, trial: &mut TrialRecord) {
        let task = story_index(&trial.task_id);
        let story = &STORIES[task];
        let jitter = jitter(trial);
        let model = MODELS.iter().position(|m| m.0 == trial.model);
        trial.setup_ms = match self.engine {
            "docker" => 180 + jitter % 90,
            "modal" => 2_400 + jitter % 1_900,
            _ => 19 + jitter % 14,
        };
        trial.cost_source = "demo".into();

        if let Outcomes::EngineError(error) = self.outcomes {
            trial.status = TrialStatus::Errored;
            trial.setup_ms = 12 + jitter % 9;
            trial.error = Some(error.into());
            return;
        }
        let passed = match self.outcomes {
            Outcomes::Grid(grid) => {
                let row = model.expect("grid runs use demo models");
                let passes = u32::from(grid[row].as_bytes()[task] - b'0');
                // Rotate which attempts pass, so failures are not always the last ones.
                (trial.attempt as usize + task + row) as u32 % self.k < passes
            }
            _ => true,
        };
        trial.exit_code = Some(0);
        trial.verify_ms = 2_100 + jitter % 6_300;
        let Some(model) = model else {
            trial.agent_ms = 340 + jitter % 900;
            trial.status = TrialStatus::Passed;
            trial.reward = Some(reward(story, true));
            return;
        };
        let (_, speed, input, output) = MODELS[model];
        let effort = speed * (0.75 + (jitter % 1000) as f64 / 2000.0);
        trial.agent_ms = (story.agent_secs as f64 * 1000.0 * effort) as u64;
        trial.status = match jitter % 9 {
            _ if passed => TrialStatus::Passed,
            0 => TrialStatus::TimedOut,
            1 => TrialStatus::Errored,
            _ => TrialStatus::Failed,
        };
        match trial.status {
            TrialStatus::TimedOut => {
                trial.agent_ms = TIMEOUT_SECS * 1000;
                trial.exit_code = None;
                trial.error = Some(format!("agent timed out after {TIMEOUT_SECS} s"));
            }
            TrialStatus::Errored => {
                trial.exit_code = Some(1);
                trial.error = Some("provider returned HTTP 529: overloaded".into());
            }
            _ => trial.reward = Some(reward(story, passed)),
        }
        if trial.reward.is_none() {
            trial.verify_ms = 0;
        }
        trial.tokens_in = trial.agent_ms / 9 + jitter % 4_000;
        trial.tokens_out = trial.agent_ms / 34 + jitter % 900;
        trial.tokens_reasoning = trial.tokens_out / 3;
        trial.tokens_cache_read = trial.tokens_in * 7;
        trial.cost_usd = (trial.tokens_in as f64 * input
            + trial.tokens_cache_read as f64 * input * 0.1
            + trial.tokens_out as f64 * output)
            / 1e6;
    }

    /// Rewinds a trial to its state at `cutoff`, before its end.
    fn interrupt(&self, trial: &mut TrialRecord, start: DateTime<Utc>, cutoff: DateTime<Utc>) {
        let elapsed = (cutoff - start).num_milliseconds();
        let (setup, agent) = (trial.setup_ms, trial.agent_ms);
        trial.reward = None;
        trial.error = None;
        trial.exit_code = None;
        trial.verify_ms = 0;
        trial.status = if elapsed < 0 {
            TrialStatus::Queued
        } else if elapsed < setup as i64 {
            TrialStatus::Preparing
        } else if elapsed < (setup + agent) as i64 {
            TrialStatus::RunningAgent
        } else {
            TrialStatus::Grading
        };
        if elapsed >= 0 {
            trial.started_at = Some(rfc3339(start));
        }
        let elapsed = elapsed.max(0) as u64;
        trial.setup_ms = setup.min(elapsed);
        trial.agent_ms = agent.min(elapsed.saturating_sub(setup));
        let share = trial.agent_ms as f64 / agent.max(1) as f64;
        for tokens in [
            &mut trial.tokens_in,
            &mut trial.tokens_out,
            &mut trial.tokens_reasoning,
            &mut trial.tokens_cache_read,
        ] {
            *tokens = (*tokens as f64 * share) as u64;
        }
        trial.cost_usd *= share;
        if self.status == RunStatus::Cancelled {
            trial.status = TrialStatus::Cancelled;
            trial.ended_at = Some(rfc3339(cutoff));
        }
    }
}

fn story_index(task: &str) -> usize {
    STORIES.iter().position(|s| s.task == task).unwrap_or(0)
}

/// Stable per-trial noise. Trial IDs are hashes.
fn jitter(trial: &TrialRecord) -> u64 {
    let prefix = trial.trial_id.get(..8).unwrap_or_default();
    u64::from_str_radix(prefix, 16).unwrap_or(0)
}

fn millis(ms: u64) -> Duration {
    Duration::milliseconds(ms as i64)
}

fn rfc3339(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn reward(story: &Story, passed: bool) -> RewardRecord {
    let mut gates = BTreeMap::from([(
        "tests".to_owned(),
        GateResult {
            passed: true,
            message: Some("visible tests passed".into()),
            ..Default::default()
        },
    )]);
    let mut metrics = BTreeMap::new();
    let mut gate = GateResult {
        passed,
        message: (!passed).then(|| story.failure.into()),
        ..Default::default()
    };
    if let Some((threshold, unit, good, bad)) = story.perf {
        let value = if passed { good } else { bad };
        gate.value = Some(value);
        gate.threshold = Some(threshold);
        gate.unit = Some(unit.into());
        metrics.insert(story.gate.to_owned(), value);
    }
    gates.insert(story.gate.to_owned(), gate);
    RewardRecord {
        reward: f64::from(u8::from(passed)),
        passed,
        gates,
        metrics,
        grader_kind: if story.perf.is_some() {
            "perf"
        } else {
            "script"
        }
        .into(),
        ..Default::default()
    }
}

/// The trace behind a demo trial, consistent with its status, timing and cost.
pub(crate) fn demo_trace(t: &TrialRecord) -> Trace {
    let story = &STORIES[story_index(&t.task_id)];
    if t.agent_ms == 0 {
        return Trace::default();
    }
    let mut context = ModelContext {
        harness: t.harness.clone(),
        harness_version: "1.0-demo".into(),
        model: t.model.clone(),
        engine: t.engine_kind.clone(),
        workdir: "/workspace".into(),
        network: "disabled".into(),
        timeout_secs: Some(TIMEOUT_SECS),
        argv: vec![t.harness.clone(), "--model".into(), t.model.clone()],
        workspace_files: vec!["README.md".into(), story.file.into()],
        ..Default::default()
    };
    if !t.mod_name.is_empty() {
        context.mod_spec = Some(t.mod_name.clone());
        context.mod_digest = Some(t.mod_digest.clone());
        context.plugins.push("review".into());
        context.mcp_servers.push("docs".into());
        context.skills.push("critique".into());
        context.agents.push("reviewer".into());
        context.instructions_overlay =
            Some("Keep changes focused.\nRun the relevant tests before reporting success.".into());
    }
    let mut steps = context.into_preamble_steps(story.prompt, None);
    if t.harness == "oracle" {
        steps.push(call(
            "running the reference solution",
            "bash",
            json!({"command": "bash /solution/solve.sh"}),
            format!("patching file {}", story.file),
        ));
        finish(&mut steps, t);
        return Trace {
            steps,
            diff: diff(story, story.fix),
            ..Default::default()
        };
    }

    let numbered = |body: &str| {
        let mut out = String::new();
        for (i, line) in body.lines().enumerate() {
            let _ = writeln!(out, "{:>4}  {line}", story.line + i);
        }
        out
    };
    let edit = |message: &str, old: &str, new: &str| {
        call(
            message,
            "edit",
            json!({"path": story.file, "oldString": old, "newString": new}),
            format!("Edited {}", story.file),
        )
    };
    let test = |message: &str, output: String| {
        call(message, "bash", json!({"command": story.test_cmd}), output)
    };
    let original = [story.before, story.old, story.after].join("\n");
    steps.extend([
        AtifStep::new(
            0,
            StepKind::Thinking,
            format!(
                "I should find where `{}` is used before changing anything.",
                story.search
            ),
        ),
        call(
            "",
            "grep",
            json!({"pattern": story.search, "path": "."}),
            format!(
                "{}:{}: {}",
                story.file,
                story.line + story.before.lines().count(),
                story.old.lines().next().unwrap_or_default().trim()
            ),
        ),
        call(
            "",
            "read",
            json!({"path": story.file, "offset": story.line, "limit": original.lines().count()}),
            numbered(&original),
        ),
        AtifStep::new(0, StepKind::Thinking, story.diagnosis),
    ]);
    let mut patch = story.fix;
    match t.status {
        TrialStatus::Passed | TrialStatus::Grading if jitter(t) % 2 == 1 => {
            steps.push(edit("", story.old, story.wrong));
            steps.push(test(
                "Checking the first version.",
                format!("FAILED {}\n{}\nexit code 1", story.gate, story.failure),
            ));
            steps.push(AtifStep::new(
                0,
                StepKind::Thinking,
                format!("That was incomplete: {}.", story.failure),
            ));
            steps.push(edit("Replacing it.", story.wrong, story.fix));
        }
        TrialStatus::Passed | TrialStatus::Grading => {
            steps.push(edit("", story.old, story.fix));
        }
        // Still working: the trace ends at the latest edit.
        TrialStatus::RunningAgent => {
            patch = story.wrong;
            steps.push(edit("", story.old, story.wrong));
        }
        TrialStatus::Errored | TrialStatus::Cancelled => {
            patch = "";
            if let Some(error) = &t.error {
                steps.push(AtifStep::new(0, StepKind::Error, error));
            }
        }
        _ => {
            patch = story.wrong;
            steps.push(edit("", story.old, story.wrong));
        }
    }
    match t.status {
        TrialStatus::Passed | TrialStatus::Grading | TrialStatus::Failed => {
            steps.push(test(
                "Running the tests.",
                "all visible tests passed\nexit code 0".into(),
            ));
            steps.push(call(
                "",
                "bash",
                json!({"command": "git diff --stat"}),
                format!(" {} | 1 file changed", story.file),
            ));
            steps.push(AtifStep::new(
                0,
                StepKind::Assistant,
                format!(
                    "Fixed in `{}`. {} `{}` passes.",
                    story.file, story.diagnosis, story.test_cmd
                ),
            ));
        }
        TrialStatus::TimedOut => {
            steps.push(test(
                "Running the tests.",
                "(no output, killed by the trial timeout)".into(),
            ));
            let error = t.error.as_deref().unwrap_or("agent timed out");
            steps.push(AtifStep::new(0, StepKind::Error, error));
        }
        _ => {}
    }
    finish(&mut steps, t);
    Trace {
        steps,
        diff: if patch.is_empty() {
            String::new()
        } else {
            diff(story, patch)
        },
        ..Default::default()
    }
}

fn call(message: &str, name: &str, arguments: Value, output: String) -> AtifStep {
    let mut step = AtifStep::new(0, StepKind::ToolCall, message);
    step.tool_calls = vec![ToolCall {
        function_name: name.into(),
        arguments,
        ..Default::default()
    }];
    step.observation = Some(Observation {
        results: vec![ObservationResult {
            content: output.into(),
            ..Default::default()
        }],
        ..Default::default()
    });
    step
}

/// Numbers the steps and splits the trial's time, tokens and cost between them.
fn finish(steps: &mut [AtifStep], t: &TrialRecord) {
    let start = t
        .started_at
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|s| s.with_timezone(&Utc) + millis(t.setup_ms));
    // Commands dominate wall time; the prompt takes none.
    let weights: Vec<u64> = steps
        .iter()
        .map(|step| match step.kind() {
            StepKind::System | StepKind::User => 0,
            StepKind::Thinking => 4,
            StepKind::ToolCall if step.tool_name() == Some("bash") => 7,
            StepKind::ToolCall => 2,
            _ => 1,
        })
        .collect();
    let total = weights.iter().sum::<u64>().max(1);
    let mut before = 0;
    for (i, (step, weight)) in steps.iter_mut().zip(weights).enumerate() {
        // Differences of cumulative shares always add up to the whole.
        let share = |amount: u64| amount * (before + weight) / total - amount * before / total;
        step.step_id = i as u64 + 1;
        step.timestamp = start.map(|start| rfc3339(start + millis(t.agent_ms * before / total)));
        if weight > 0 {
            step.extra.get_or_insert_default().duration_ms = Some(share(t.agent_ms));
            if t.tokens_in > 0 {
                step.metrics = Some(StepMetrics {
                    prompt_tokens: Some(share(t.tokens_in)),
                    completion_tokens: Some(share(t.tokens_out)),
                    cached_tokens: Some(share(t.tokens_cache_read)),
                    cost_usd: Some(t.cost_usd * weight as f64 / total as f64),
                    ..Default::default()
                });
            }
        }
        for tool in &mut step.tool_calls {
            tool.tool_call_id = format!("call_{}", i + 1);
        }
        for result in step.observation.iter_mut().flat_map(|o| &mut o.results) {
            result.source_call_id = Some(format!("call_{}", i + 1));
        }
        before += weight;
    }
}

/// A unified diff replacing the story's `old` lines with `new`.
fn diff(story: &Story, new: &str) -> String {
    let count = |s: &str| s.lines().count();
    let context = count(story.before) + count(story.after);
    let mut out = format!(
        "diff --git a/{0} b/{0}\n--- a/{0}\n+++ b/{0}\n@@ -{1},{2} +{1},{3} @@\n",
        story.file,
        story.line,
        context + count(story.old),
        context + count(new),
    );
    for (prefix, body) in [
        (' ', story.before),
        ('-', story.old),
        ('+', new),
        (' ', story.after),
    ] {
        for line in body.lines() {
            let _ = writeln!(out, "{prefix}{line}");
        }
    }
    out
}

fn engines() -> Vec<EngineStatus> {
    let pool = |engine: &str, idle, busy, capacity| {
        Some(PoolStats {
            engine: engine.into(),
            idle,
            busy,
            capacity,
        })
    };
    vec![
        EngineStatus {
            kind: "local-ns".into(),
            available: true,
            ..Default::default()
        },
        EngineStatus {
            kind: "docker".into(),
            available: true,
            active: 6,
            pool: pool("docker", 2, 6, 8),
            ..Default::default()
        },
        EngineStatus {
            kind: "modal".into(),
            available: true,
            pool: pool("modal", 0, 0, 100),
            ..Default::default()
        },
        EngineStatus {
            kind: "ssh".into(),
            error: Some("no hosts configured".into()),
            ..Default::default()
        },
    ]
}

fn sessions(now: DateTime<Utc>) -> Vec<MineSessionSummary> {
    [
        (
            "ses_demo01",
            "daemon leaks sandboxes after SIGKILL",
            "sandboxd",
            94.,
            "debugging,systems",
            9,
            31,
            212,
        ),
        (
            "ses_demo02",
            "search p99 regressed after the schema change",
            "searchd",
            89.,
            "perf,sqlite",
            26,
            22,
            164,
        ),
        (
            "ses_demo03",
            "address review comments on cursor paging",
            "webapp",
            83.,
            "reviews",
            49,
            17,
            138,
        ),
        (
            "ses_demo04",
            "GRPO loss goes NaN at step 1200",
            "trainer",
            78.,
            "ml,debugging",
            73,
            14,
            97,
        ),
        (
            "ses_demo05",
            "rename config keys",
            "webapp",
            21.,
            "refactor",
            121,
            0,
            12,
        ),
    ]
    .map(
        |(id, title, dir, score, tags, hours, retries, tool_calls)| MineSessionSummary {
            session_id: id.into(),
            title: title.into(),
            directory: format!("/demo/{dir}").into(),
            score,
            tags: tags.split(',').map(Into::into).collect(),
            started_at: Some(rfc3339(now - Duration::hours(hours))),
            duration_ms: tool_calls * 21_000,
            retries,
            tool_calls,
        },
    )
    .into()
}
