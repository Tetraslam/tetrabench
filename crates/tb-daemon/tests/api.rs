use anyhow::{Context, Result, ensure};
use reqwest::{Client, Response};
use serde::de::DeserializeOwned;
use std::{fs, path::Path, time::Duration};
use tb_core::*;
use tb_daemon::{AppState, Daemon, router};
use tokio::{net::TcpListener, task::JoinHandle, time::timeout};

struct Fixture {
    client: Client,
    base: String,
    state: AppState,
    server: JoinHandle<std::io::Result<()>>,
    _dir: tempfile::TempDir,
}

fn task(root: &Path, name: &str, solve: &str) -> Result<()> {
    let dir = root.join(name);
    for sub in ["tests", "solution", "environment/workspace"] {
        fs::create_dir_all(dir.join(sub))?;
    }
    fs::write(dir.join("task.toml"), "[local_ns]\nenabled = true\n")?;
    fs::write(
        dir.join("instruction.md"),
        "Repair the answer in answer.txt.",
    )?;
    fs::write(dir.join("environment/workspace/answer.txt"), "wrong\n")?;
    fs::write(
        dir.join("solution/solve.sh"),
        format!("#!/bin/bash\nset -eu\necho solving-{name}\n{solve}\necho 42 > answer.txt\n"),
    )?;
    fs::write(
        dir.join("tests/test.sh"),
        r#"#!/bin/bash
set -eu
test "$(wc -l < /proc/net/route)" = 1
test ! -e /solution/solve.sh
echo checking
score=0
if test "$(cat answer.txt)" = 42; then score=1; fi
printf '{"reward":%s,"gates":{"correct":{"passed":true}}}\n' "$score" >/logs/verifier/reward.json
"#,
    )?;
    Ok(())
}

impl Fixture {
    async fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let tasks = dir.path().join("tasks");
        task(&tasks, "alpha", "true")?;
        task(&tasks, "beta", "sleep 1")?;
        task(&tasks, "gamma", "true")?;
        Self::serve(
            dir,
            DiscoverOptions {
                roots: vec![tasks.clone()],
                cwd: Some(tasks),
                ..Default::default()
            },
            vec![],
        )
        .await
    }

    async fn serve(
        dir: tempfile::TempDir,
        discovery: DiscoverOptions,
        task_dirs: Vec<std::path::PathBuf>,
    ) -> Result<Self> {
        let mut config = TbConfig::default();
        config.eventsd_url.clear();
        config.paths.data_dir = dir.path().join("data");
        config.paths.cache_dir = dir.path().join("cache");
        config.paths.task_dirs = task_dirs;
        let state = Daemon::open(config, discovery)?;
        let tcp = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}/api", tcp.local_addr()?);
        let app = router(state.clone());
        let server = tokio::spawn(async move { axum::serve(tcp, app).await });
        Ok(Self {
            client: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(15))
                .build()?,
            base,
            state,
            server,
            _dir: dir,
        })
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        Ok(self
            .client
            .get(format!("{}{path}", self.base))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    async fn create(&self, tasks: &[&str]) -> Result<String> {
        let spec = RunSpec {
            tasks: tasks.iter().map(|id| id.to_string()).collect(),
            name: "fixture".into(),
            tags: vec!["test".into()],
            concurrency: Some(1),
            ..Default::default()
        };
        let res = self
            .client
            .post(format!("{}/runs", self.base))
            .json(&spec)
            .send()
            .await?;
        ensure!(res.status().is_success(), "launch: {}", res.text().await?);
        Ok(res.json::<CreateRunResponse>().await?.run_id)
    }

    async fn action(&self, id: &str, action: &str) -> Result<RunSummary> {
        let res = self
            .client
            .post(format!("{}/runs/{id}/{action}", self.base))
            .send()
            .await?;
        ensure!(res.status().is_success(), "{action}: {}", res.text().await?);
        Ok(res.json().await?)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.state.shutdown.cancel();
        self.server.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configured_benchmarks_list_and_launch_from_empty_cwd() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cwd = dir.path().join("empty");
    fs::create_dir(&cwd)?;
    let root = dir.path().join("benchmarks-external");
    task(&root.join("z"), "third", "true")?;
    task(&root.join("z"), "second", "true")?;
    fs::write(root.join("z/suite.toml"), "name = 'early'\n")?;
    task(&root.join("late"), "first", "true")?;
    let f = Fixture::serve(
        dir,
        DiscoverOptions {
            cwd: Some(cwd),
            ..Default::default()
        },
        vec![root],
    )
    .await?;
    let listed: TasksResponse = f.get("/tasks").await?;
    assert_eq!(listed.suites, ["early", "late"]);
    assert_eq!(
        listed.tasks.iter().map(|t| &t.id).collect::<Vec<_>>(),
        ["second", "third", "first"]
    );
    let mut events = Events::open(&f).await?;
    for (selector, expected) in [
        ("@early", vec!["second", "third"]),
        ("first", vec!["first"]),
    ] {
        let id = f.create(&[selector]).await?;
        events.finish(&id).await?;
        let trials: Vec<TrialRecord> = f.get(&format!("/runs/{id}/trials")).await?;
        let mut ids: Vec<_> = trials.iter().map(|t| t.task_id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, expected);
    }
    Ok(())
}

#[tokio::test]
async fn historical_preamble_is_paginated_without_rewriting_the_file() -> Result<()> {
    let f = Fixture::new().await?;
    let run = RunRecord {
        run_id: "old".into(),
        ..Default::default()
    };
    f.state.db.upsert_run(&run)?;
    let trial = TrialRecord {
        run_id: run.run_id.clone(),
        trial_id: "legacy".into(),
        task_id: "alpha".into(),
        harness: "opencode".into(),
        engine_kind: "local-ns".into(),
        ..Default::default()
    };
    f.state.db.upsert_trial(&trial)?;
    let layout = RunLayout::new(f.state.config.runs_dir(), &run.run_id)?.trial(&trial.trial_id)?;
    layout.write_record(&trial)?;
    layout.write_trajectory(&AtifTrajectory {
        steps: vec![AtifStep::new(17, StepKind::Assistant, "old output")],
        ..Default::default()
    })?;
    let original = fs::read(layout.trajectory_json())?;
    for (i, source) in [StepSource::System, StepSource::User, StepSource::Agent]
        .into_iter()
        .enumerate()
    {
        let page: TrajectoryResponse = f
            .get(&format!("/trials/legacy/trajectory?offset={i}&limit=1"))
            .await?;
        assert_eq!(page.next_offset, (i < 2).then_some(i + 1));
        let step = &page.steps[0];
        assert_eq!(step.source, source);
        assert_eq!(step.step_id, i as u64 + 1);
        if i < 2 {
            assert_eq!(step.fields["inferred_from_task"], true);
        }
        if i == 1 {
            assert_eq!(step.message, "Repair the answer in answer.txt.");
        }
    }
    assert_eq!(original, fs::read(layout.trajectory_json())?);
    Ok(())
}

struct Events {
    response: Response,
    pending: Vec<u8>,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "loopback latency measurement"]
async fn step_broadcast_to_http_chunk() -> Result<()> {
    let fixture = Fixture::new().await?;
    let mut stream = Events::open(&fixture).await?;
    let mut times = Vec::new();
    for seq in 1..=1000 {
        let event = DaemonEvent::TrialStep {
            run_id: "run".into(),
            trial_id: "trial".into(),
            step: Box::new(AtifStep::new(seq, StepKind::Assistant, "a".repeat(1024))),
        };
        let start = std::time::Instant::now();
        fixture.state.emit(event);
        let reply = stream.next().await?;
        times.push(start.elapsed());
        assert!(matches!(reply, DaemonEvent::TrialStep {step, ..} if step.step_id == seq));
    }
    times.sort();
    eprintln!(
        "broadcast through HTTP and JSON decode: n=1000 p50 {:?} p99 {:?} max {:?}",
        times[499], times[989], times[999]
    );
    assert!(times[989] < Duration::from_millis(16));
    Ok(())
}

impl Events {
    async fn open(f: &Fixture) -> Result<Self> {
        let response = f
            .client
            .get(format!("{}/events", f.base))
            .send()
            .await?
            .error_for_status()?;
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        Ok(Self {
            response,
            pending: Vec::new(),
        })
    }

    async fn next(&mut self) -> Result<DaemonEvent> {
        loop {
            if let Some(end) = self.pending.windows(2).position(|pair| pair == b"\n\n") {
                let frame = String::from_utf8(self.pending.drain(..end + 2).collect())?;
                let field = |key| {
                    frame
                        .lines()
                        .find_map(|line| line.strip_prefix(key).map(str::trim))
                };
                if let Some(json) = field("data:") {
                    let event: DaemonEvent = serde_json::from_str(json)?;
                    assert_eq!(field("event:"), Some(event.event_name()));
                    return Ok(event);
                }
            } else {
                self.pending
                    .extend_from_slice(&self.response.chunk().await?.context("early SSE EOF")?);
            }
        }
    }

    async fn finish(&mut self, id: &str) -> Result<RunSummary> {
        loop {
            if let DaemonEvent::RunFinished(summary) = self.next().await? {
                assert_eq!(summary.run_id, id);
                return Ok(summary);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn oracle_sse_artifacts_and_reindex() -> Result<()> {
    let f = Fixture::new().await?;
    let mut events = Events::open(&f).await?;
    let id = f.create(&["alpha"]).await?;
    let mut names = Vec::new();
    loop {
        let event = events.next().await?;
        names.push(event.event_name());
        if let DaemonEvent::RunFinished(summary) = event {
            assert_eq!(summary.run_id, id);
            break;
        }
    }
    let trials: Vec<TrialRecord> = f.get(&format!("/runs/{id}/trials")).await?;
    assert_eq!(trials.len(), 1);
    let trial = &trials[0];
    assert_eq!(trial.status, TrialStatus::Passed, "{trial:?}");
    assert_eq!(trial.reward.as_ref().unwrap().reward, 1.);
    for expected in [
        "run.started",
        "trial.started",
        "trial.log",
        "trial.step",
        "trial.finished",
        "run.finished",
    ] {
        assert!(names.contains(&expected), "{names:?}");
    }
    let detail: RunDetail = f.get(&format!("/runs/{id}")).await?;
    assert_eq!(detail.run.status, RunStatus::Completed);
    assert_eq!(detail.stats.passed, 1);
    let matrix: MatrixResponse = f.get(&format!("/matrix?runs={id}")).await?;
    assert_eq!(matrix.leaderboard.len(), 1);
    assert_eq!(matrix.leaderboard[0].stats.passed, 1);
    let _: DiffResponse = f.get(&format!("/diff?a={id}&b={id}")).await?;
    let failures: FailuresResponse = f.get(&format!("/failures/{id}")).await?;
    assert!(failures.is_empty());
    let rows: Vec<RunSummary> = f.get("/runs?tag=test&status=completed").await?;
    assert_eq!((rows[0].total, rows[0].finished, rows[0].passed), (1, 1, 1));
    let trial_url = format!("/trials/{}", trial.trial_id);
    let step_page: TrajectoryResponse = f.get(&format!("{trial_url}/trajectory?limit=1")).await?;
    assert_eq!(step_page.steps.len(), 1);
    let trial_detail: TrialDetail = f.get(&trial_url).await?;
    assert_eq!(trial_detail.trial, *trial);
    for (suffix, marker) in [
        ("logs?stream=agent&tail=4", "solving-alpha"),
        ("logs?stream=verifier", "checking"),
        ("diff", "answer.txt"),
    ] {
        let text = f
            .client
            .get(format!("{}{trial_url}/{suffix}", f.base))
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        assert!(text.contains(marker), "{suffix}: {text}");
    }
    let layout = RunLayout::new(f.state.config.runs_dir(), &id)?;
    assert_eq!(read_trials_parquet(layout.results_parquet())?, trials);
    assert_eq!(
        fs::read_to_string(layout.metrics_jsonl())?.lines().count(),
        1
    );
    let trajectory: AtifTrajectory = read_json(&layout.trial(&trial.trial_id)?.trajectory_json())?;
    trajectory.validate()?;
    for (term, id_expected) in [("Harness", 1), ("Repair", 2)] {
        let hits: Vec<SearchHit> = f.get(&format!("/search?q={term}&run_id={id}")).await?;
        assert!(hits.iter().any(|hit| hit.step_id == Some(id_expected)));
    }
    let hits: Vec<SearchHit> = f.get(&format!("/search?q=solving&run_id={id}")).await?;
    assert!(
        hits.iter()
            .any(|hit| hit.trial_id.as_ref() == Some(&trial.trial_id))
    );
    let restored = Daemon::open(f.state.config.clone(), f.state.discovery.clone())?;
    assert_eq!(restored.db.summary(&id)?.passed, 1);
    assert_eq!(restored.db.stats()?.steps, trajectory.steps.len() as u64);
    let stamp = restored.db.fingerprint(&id)?.unwrap();
    let log = layout.trial(&trial.trial_id)?.agent_log();
    fs::write(log, "freshlyimported\n")?;
    let imported = Daemon::open(f.state.config.clone(), f.state.discovery.clone())?;
    assert_ne!(imported.db.fingerprint(&id)?.unwrap(), stamp);
    let hits = imported.db.search(&SearchQuery {
        q: "freshlyimported".into(),
        run_id: Some(id.clone()),
        limit: None,
    })?;
    assert_eq!(hits[0].source, "agent.log");
    let sql = imported.db.execute_readonly_sql(
        "SELECT total_trials,completed_trials,passed_trials,failed_trials,total_cost_usd FROM runs",
    )?;
    assert_eq!(sql.rows[0][0..4], [1, 1, 1, 0]);
    let steps = imported.db.execute_readonly_sql(
        "SELECT step_index,tool_name,tool_args,output,reasoning,error FROM steps",
    )?;
    assert_eq!(steps.rows.len(), trajectory.steps.len());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn cancel_active_and_queued_then_resume_without_replaying_passes() -> Result<()> {
    let f = Fixture::new().await?;
    let mut events = Events::open(&f).await?;
    let id = f.create(&["alpha", "beta", "gamma"]).await?;
    loop {
        match events.next().await? {
            DaemonEvent::TrialLog { line, .. } if line.contains("solving-beta") => break,
            DaemonEvent::RunFinished(summary) => {
                anyhow::bail!("missed live agent log: {summary:?}")
            }
            _ => {}
        }
    }
    timeout(Duration::from_secs(5), f.action(&id, "cancel")).await??;
    assert_eq!(events.finish(&id).await?.status, RunStatus::Cancelled);
    let path = format!("/runs/{id}/trials");
    let trials: Vec<TrialRecord> = f.get(&path).await?;
    assert_eq!(trials.len(), 3);
    let passed = trials.iter().find(|t| t.task_id == "alpha").unwrap();
    assert_eq!(passed.status, TrialStatus::Passed);
    assert_eq!(
        trials
            .iter()
            .filter(|t| t.status == TrialStatus::Cancelled)
            .count(),
        2
    );
    f.action(&id, "resume").await?;
    let result = events.finish(&id).await?;
    assert_eq!(
        (result.status, result.passed, result.finished),
        (RunStatus::Completed, 3, 3)
    );
    let retried: Vec<TrialRecord> = f.get(&path).await?;
    assert_eq!(retried.len(), 3);
    assert!(retried.contains(passed));
    Ok(())
}

#[tokio::test]
async fn sql_is_read_only_and_tasks_are_discovered() -> Result<()> {
    let f = Fixture::new().await?;
    for (name, value) in [("Origin", "https://example.org"), ("Host", "example.org")] {
        let res = f
            .client
            .post(format!("{}/runs/foreign/cancel", f.base))
            .header(name, value)
            .send()
            .await?;
        assert_eq!(res.status(), reqwest::StatusCode::FORBIDDEN);
    }
    let tasks: TasksResponse = f.get("/tasks").await?;
    assert_eq!(tasks.tasks.len(), 3);
    let checks: CheckTasksResponse = f
        .client
        .post(format!("{}/tasks/check", f.base))
        .json(&CheckTasksRequest {
            tasks: vec!["alpha".into()],
            oracle: true,
            noop: true,
            engine: Some("local-ns".into()),
        })
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert!(checks[0].validation.valid);
    assert_eq!(checks[0].oracle_reward, Some(1.));
    assert_eq!(checks[0].noop_reward, Some(0.));
    let endpoint = format!("{}/sql", f.base);
    for sql in [
        "DROP TABLE trials",
        "INSERT INTO runs DEFAULT VALUES",
        "ATTACH DATABASE ':memory:' AS other",
    ] {
        let res = f
            .client
            .post(&endpoint)
            .json(&SqlRequest {
                sql: sql.into(),
                limit: None,
            })
            .send()
            .await?;
        assert!(res.status().is_client_error(), "{sql}: {}", res.status());
    }
    let rows: SqlResponse = f
        .client
        .post(endpoint)
        .json(&SqlRequest {
            sql: "SELECT 1 FROM tasks".into(),
            limit: Some(2),
        })
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(rows.rows.len(), 2);
    assert!(rows.truncated);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn engines_report_measured_telemetry() -> Result<()> {
    let f = Fixture::new().await?;
    let before: serde_json::Value = f.get("/engines").await?;
    let empty = &before["telemetry"];
    // Nothing has been measured, which must not read as zero.
    assert!(empty["search_p99_ms"].is_null(), "{empty}");
    assert!(empty["docker"]["oracle_trial_p50_ms"].is_null());
    assert_eq!(empty["latency"], serde_json::json!({}));
    assert_eq!(empty["layers"], serde_json::json!([]));
    for counter in ["hits", "misses", "booting", "images", "reaping"] {
        assert_eq!(empty["docker"][counter], 0, "{counter}");
    }
    assert!(empty["docker"]["hit_rate"].is_null());
    let health: HealthResponse = f.get("/health").await?;
    assert_eq!(health.pools.len(), 1);
    assert_eq!(health.pools[0].engine, "docker");
    assert!(health.pools[0].capacity > 0);
    assert_eq!(empty["storage"]["configured"], false);
    assert_eq!(empty["storage"]["synced_bytes"], 0);

    let mut events = Events::open(&f).await?;
    let id = f.create(&["alpha"]).await?;
    assert_eq!(events.finish(&id).await?.passed, 1);
    let _: Vec<SearchHit> = f.get("/search?q=solving").await?;
    let modal = RunRecord {
        run_id: "remote".into(),
        status: RunStatus::Running,
        spec: RunSpec {
            tasks: vec!["alpha".into()],
            engine: "modal".into(),
            ..Default::default()
        },
        ..Default::default()
    };
    f.state.db.upsert_run(&modal)?;
    let mut trial = modal.spec.expand(&modal.run_id)?.next().unwrap();
    trial.status = TrialStatus::Preparing;
    trial.started_at = Some("2026-01-01T00:00:00Z".into());
    f.state.db.upsert_trial(&trial)?;

    let after: serde_json::Value = f.get("/engines").await?;
    let t = &after["telemetry"];
    let positive = |value: &serde_json::Value| value.as_f64().is_some_and(|v| v > 0.);
    for phase in ["setup", "agent", "verify"] {
        let phase = &t["latency"]["local-ns"][phase];
        assert_eq!(phase["samples"], 1, "{t}");
        assert!(
            positive(&phase["p50_ms"]) && positive(&phase["p99_ms"]),
            "{t}"
        );
    }
    assert_eq!(
        t["setup_p50_ms"]["local-ns"],
        t["latency"]["local-ns"]["setup"]["p50_ms"]
    );
    assert_eq!(t["local_ns"]["namespaces"], true);
    assert!(t["local_ns"]["reflink"].is_boolean());
    assert!(positive(&t["search_p99_ms"]), "{t}");
    assert!(positive(&t["local_ns"]["spawn_p50_ms"]), "{t}");
    assert!(positive(&t["local_ns"]["free_bytes"]), "{t}");
    assert!(t["local_ns"]["filesystem"].is_string());
    // Probed for the first request; the second one came too soon after it.
    assert_eq!(t["local_ns"]["spawns_ms"].as_array().unwrap().len(), 1);
    let remote = &t["modal"]["in_flight"][0];
    assert_eq!(remote["trial_id"], trial.trial_id);
    assert!(positive(&remote["age_secs"]));

    // Clients that only know the frozen contract still parse it.
    let status: EngineStatusResponse = serde_json::from_value(after)?;
    let modal = status.engines.iter().find(|e| e.kind == "modal").unwrap();
    assert_eq!(modal.active, 1);
    let docker = status.engines.iter().find(|e| e.kind == "docker").unwrap();
    // With or without a Docker daemon on this machine.
    assert!(docker.pool.is_some());
    Ok(())
}

#[tokio::test]
async fn probes_run_and_reject_unknown_engines() -> Result<()> {
    let f = Fixture::new().await?;
    let probe = |kind: &str| f.client.post(format!("{}/engines/{kind}/probe", f.base));
    let measured = probe("local-ns")
        .send()
        .await?
        .error_for_status()?
        .json::<EngineProbeResponse>()
        .await?;
    assert!(measured.ok && measured.error.is_none(), "{measured:?}");
    assert_eq!(measured.kind, "local-ns");
    assert_eq!(probe("unknown").send().await?.status(), 404);
    Ok(())
}

#[tokio::test]
async fn catalog_refresh_aggregates_finished_trials_without_query_values() -> Result<()> {
    let f = Fixture::new().await?;
    let old: CatalogResponse = f.get("/catalog").await?;
    assert_eq!(old.defaults.harness, f.state.config.defaults.harness);
    assert!(
        old.harnesses
            .iter()
            .any(|h| h.id == "oracle" && h.available && !h.takes_model)
    );
    let run = RunRecord {
        run_id: "catalog-run".into(),
        ..Default::default()
    };
    f.state.db.upsert_run(&run)?;
    let model = "test/model";
    for (i, status) in [
        TrialStatus::Passed,
        TrialStatus::Failed,
        TrialStatus::Preparing,
    ]
    .into_iter()
    .enumerate()
    {
        f.state.db.upsert_trial(&TrialRecord {
            trial_id: format!("trial-{i}"),
            run_id: run.run_id.clone(),
            model: model.into(),
            status,
            cost_usd: i as f64,
            mod_name: "/tmp/example?set=private-value".into(),
            ..Default::default()
        })?;
    }
    let cached: CatalogResponse = f.get("/catalog").await?;
    assert!(!cached.models.iter().any(|m| m.id == model));
    let fresh: CatalogResponse = f.get("/catalog?refresh=1").await?;
    let row = fresh.models.iter().find(|m| m.id == model).unwrap();
    assert_eq!(
        (row.runs, row.pass_rate, row.avg_cost_usd),
        (1, Some(0.5), Some(0.5))
    );
    assert!(!row.ready);
    assert!(!serde_json::to_string(&fresh)?.contains("private-value"));
    Ok(())
}

#[test]
fn startup_recovers_a_run_without_a_database() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut config = TbConfig::default();
    config.paths.data_dir = dir.path().to_owned();
    let run = RunRecord {
        run_id: "interrupted".into(),
        status: RunStatus::Running,
        spec: RunSpec {
            tasks: vec!["task".into()],
            ..Default::default()
        },
        ..Default::default()
    };
    let writer = RunWriter::create(config.runs_dir(), &run)?;
    let mut trial = run.spec.expand(&run.run_id)?.next().unwrap();
    trial.status = TrialStatus::RunningAgent;
    let layout = writer.layout().trial(&trial.trial_id)?;
    layout.write_record(&trial)?;
    layout.write_trajectory(&AtifTrajectory {
        steps: vec![AtifStep::new(1, StepKind::Assistant, "reconstruction")],
        ..Default::default()
    })?;
    fs::create_dir_all(config.runs_dir().join("broken"))?;
    fs::write(config.runs_dir().join("broken/run.json"), "{")?;
    let discovery = DiscoverOptions {
        roots: vec![dir.path().into()],
        ..Default::default()
    };
    let live = Daemon::open(config.clone(), discovery.clone())?;
    assert_eq!(live.db.summary(&run.run_id)?.status, RunStatus::Running);
    assert_eq!(
        live.db.trial(&trial.trial_id)?.status,
        TrialStatus::RunningAgent
    );
    drop((live, writer));
    let state = Daemon::open(config, discovery)?;
    assert_eq!(state.db.summary(&run.run_id)?.status, RunStatus::Failed);
    assert_eq!(
        state.db.trial(&trial.trial_id)?.status,
        TrialStatus::Errored
    );
    assert_eq!(state.db.stats()?.steps, 1);
    assert_eq!(layout.read_record()?, trial);
    Ok(())
}

#[tokio::test]
async fn diff_reports_a_verdict_at_the_requested_level() -> Result<()> {
    let f = Fixture::new().await?;
    for (run_id, failing) in [("base", 0), ("worse", 9)] {
        f.state.db.upsert_run(&RunRecord {
            run_id: run_id.into(),
            ..Default::default()
        })?;
        for task in 0..12 {
            f.state.db.upsert_trial(&TrialRecord {
                trial_id: format!("{run_id}-{task}"),
                run_id: run_id.into(),
                task_id: format!("task-{task:02}"),
                status: if task < failing {
                    TrialStatus::Failed
                } else {
                    TrialStatus::Passed
                },
                ..Default::default()
            })?;
        }
    }
    let down: DiffResponse = f.get("/diff?a=base&b=worse").await?;
    assert_eq!((down.confidence, down.verdict), (0.95, Verdict::Regressed));
    assert_eq!((down.regressions, down.pass_rate.n_pairs), (9, 12));
    let up: DiffResponse = f.get("/diff?a=worse&b=base&confidence=0.99").await?;
    assert_eq!((up.confidence, up.verdict), (0.99, Verdict::Improved));
    let same: DiffResponse = f.get("/diff?a=base&b=base").await?;
    assert_eq!(same.verdict, Verdict::Inconclusive);
    for level in ["2", "0.1", "nan"] {
        let response = f
            .client
            .get(format!("{}/diff?a=base&b=worse&confidence={level}", f.base))
            .send()
            .await?;
        assert_eq!(
            response.status(),
            reqwest::StatusCode::BAD_REQUEST,
            "{level}"
        );
    }
    Ok(())
}
