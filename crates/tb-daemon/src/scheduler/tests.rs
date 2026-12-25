use super::*;
use std::path::PathBuf;
use tempfile::TempDir;

const LIMIT: Duration = Duration::from_secs(60);

fn write_task(root: &Path, id: &str, solve: &str) {
    for (name, text) in [
        ("task.toml", "[local_ns]\n"),
        ("instruction.md", "Create ok."),
        ("environment/workspace/readme", "hi\n"),
        ("solution/solve.sh", solve),
        (
            "tests/test.sh",
            "r=0; [ -e ok ] && r=1\necho \"{\\\"reward\\\": $r}\" > \"${TB_REWARD_DIR:-/logs/verifier}/reward.json\"\n",
        ),
    ] {
        let path = root.join("suite").join(id).join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

fn daemon(dir: &TempDir) -> AppState {
    let mut config = TbConfig::default();
    config.paths.data_dir = dir.path().join("data");
    config.paths.cache_dir = dir.path().join("cache");
    config.eventsd_url.clear();
    let discovery = DiscoverOptions {
        cwd: Some(dir.path().into()),
        roots: vec![PathBuf::from("suite")],
        ..Default::default()
    };
    crate::Daemon::open(config, discovery).unwrap()
}

fn spec(tasks: &[&str]) -> RunSpec {
    RunSpec {
        tasks: tasks.iter().map(|task| task.to_string()).collect(),
        concurrency: Some(1),
        ..Default::default()
    }
}

async fn settled(state: &AppState, id: &str) -> RunSummary {
    if let Some(active) = state.scheduler.get(id) {
        timeout(LIMIT, active.done.cancelled()).await.unwrap();
    }
    summary(state, id).await.unwrap()
}

/// `local-ns` refuses to run agents where user namespaces are unavailable.
async fn isolated(state: &AppState) -> bool {
    let health = state.engines.get("local-ns").unwrap().health().await;
    let available = health.is_ok_and(|h| h.capabilities.iter().any(|c| c == "namespaces"));
    if !available {
        eprintln!("skipped: no namespaces");
    }
    available
}

fn statuses(state: &AppState, id: &str) -> BTreeMap<String, TrialStatus> {
    let layout = RunLayout::new(state.config.runs_dir(), id).unwrap();
    let trials = layout.trials().unwrap();
    trials
        .iter()
        .filter_map(|trial| trial.read_record().ok())
        .map(|trial| (trial.task_id, trial.status))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_completes_and_resumes_only_what_did_not_pass() {
    let dir = TempDir::new().unwrap();
    write_task(dir.path(), "good", "touch ok\n");
    write_task(dir.path(), "bad", "true\n");
    let state = daemon(&dir);
    if !isolated(&state).await {
        return;
    }
    let id = create_run(state.clone(), spec(&["good", "bad"]))
        .await
        .unwrap();
    let done = settled(&state, &id).await;
    let layout = RunLayout::new(state.config.runs_dir(), &id).unwrap();
    let records: Vec<_> = layout
        .trials()
        .unwrap()
        .iter()
        .map(|trial| trial.read_record().unwrap())
        .collect();
    assert_eq!(done.status, RunStatus::Completed, "{records:?}");
    assert_eq!((done.total, done.finished, done.passed), (2, 2, 1));
    assert_eq!(state.scheduler.active(), 0);
    let exported = tb_core::read_trials_parquet(layout.results_parquet()).unwrap();
    assert_eq!(exported.len(), 2);

    let ended = |records: &[TrialRecord], id: &str| {
        let trial = records.iter().find(|trial| trial.task_id == id).unwrap();
        trial.ended_at.clone()
    };
    resume_run(state.clone(), &id).await.unwrap();
    assert_eq!(settled(&state, &id).await.status, RunStatus::Completed);
    let again = tb_core::read_trials_parquet(layout.results_parquet()).unwrap();
    assert_eq!(ended(&again, "good"), ended(&records, "good"));
    assert_ne!(ended(&again, "bad"), ended(&records, "bad"));

    // The run is pinned to the task it was created with.
    write_task(dir.path(), "bad", "touch ok\n");
    let error = resume_run(state.clone(), &id).await.unwrap_err();
    assert!(format!("{error:#}").contains("changed"), "{error:#}");
    assert_eq!(state.scheduler.active(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_stops_running_and_unstarted_trials() {
    let dir = TempDir::new().unwrap();
    write_task(dir.path(), "a", "sleep 300\n");
    write_task(dir.path(), "b", "sleep 300\n");
    let state = daemon(&dir);
    if !isolated(&state).await {
        return;
    }
    let mut events = state.events.subscribe();
    let id = create_run(state.clone(), spec(&["a", "b"])).await.unwrap();
    timeout(LIMIT, async {
        while !matches!(events.recv().await.unwrap(), DaemonEvent::TrialStarted(_)) {}
    })
    .await
    .unwrap();
    assert!(resume_run(state.clone(), &id).await.is_err());
    let stopped = cancel_run(state.clone(), &id).await.unwrap();
    assert_eq!(stopped.status, RunStatus::Cancelled);
    assert_eq!((stopped.total, stopped.finished), (2, 2));
    let all = statuses(&state, &id);
    assert!(
        all.values().all(|s| *s == TrialStatus::Cancelled),
        "{all:?}"
    );
    // Cancelling again changes nothing.
    let again = cancel_run(state.clone(), &id).await.unwrap();
    assert_eq!(again.ended_at, stopped.ended_at);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_run_can_be_cancelled_without_losing_results() {
    let dir = TempDir::new().unwrap();
    write_task(dir.path(), "a", "touch ok\n");
    write_task(dir.path(), "b", "touch ok\n");
    let state = daemon(&dir);
    // A daemon that died after storing one verdict.
    let (job, pending) = {
        let state = state.clone();
        let spec = spec(&["a", "b"]);
        spawn_blocking(move || Job::create(state, "r1".into(), spec, CancellationToken::new()))
            .await
            .unwrap()
            .unwrap()
    };
    let mut graded = pending[0].trial.clone();
    graded.status = TrialStatus::Failed;
    job.finish(graded.clone()).await;
    drop(job);

    let stopped = cancel_run(state.clone(), "r1").await.unwrap();
    assert_eq!(stopped.status, RunStatus::Cancelled);
    let all = statuses(&state, "r1");
    assert_eq!(all[&graded.task_id], TrialStatus::Failed);
    assert_eq!(all[&pending[1].trial.task_id], TrialStatus::Cancelled);

    shutdown(state.clone()).await;
    assert!(create_run(state, spec(&["a"])).await.is_err());
}

#[test]
fn defaults_are_written_into_the_spec() {
    let mut config = TbConfig::default();
    let harness = |model: &str| tb_core::HarnessConfig {
        model: Some(model.into()),
        mods: Some(vec!["/a+b".into(), "/c".into()]),
        ..Default::default()
    };
    config.harnesses.insert("codex".into(), harness("m1"));
    let mut one = RunSpec {
        harnesses: vec!["oracle".into(), "codex".into()],
        ..spec(&["t"])
    };
    normalize(&mut one, &config).unwrap();
    assert_eq!(
        (one.models, one.mods),
        (vec!["m1".into()], vec!["/a%2Bb+/c".into()])
    );

    config.harnesses.insert("pi".into(), harness("m2"));
    let mut two = RunSpec {
        harnesses: vec!["pi".into(), "codex".into()],
        ..spec(&["t"])
    };
    assert!(normalize(&mut two, &config).is_err());
    two.models = vec!["m3".into()];
    two.mods = vec![String::new()];
    normalize(&mut two, &config).unwrap();
    assert_eq!(two.mods, [NO_MODS]);

    let mut oracle = spec(&["t"]);
    normalize(&mut oracle, &config).unwrap();
    assert!(oracle.models.is_empty());
}

#[test]
fn run_status_reports_missing_verdicts() {
    let trials = |statuses: &[TrialStatus]| -> Vec<TrialRecord> {
        let record = |status: &TrialStatus| TrialRecord {
            status: *status,
            ..Default::default()
        };
        statuses.iter().map(record).collect()
    };
    use TrialStatus::{Cancelled, Errored, Failed, Passed, TimedOut};
    for (given, broken, expected) in [
        (&[Passed, Failed, TimedOut][..], false, RunStatus::Completed),
        (&[Passed, Errored], false, RunStatus::Failed),
        (&[Errored, Cancelled], false, RunStatus::Cancelled),
        (&[Passed], true, RunStatus::Failed),
    ] {
        assert_eq!(final_status(&trials(given), broken), expected, "{given:?}");
    }
}

/// Receive one run over loopback, including events split across HTTP chunks.
async fn http_completion(events: &mut reqwest::Response) -> Result<RunSummary> {
    let mut buffer = Vec::new();
    let mut started = Instant::now();
    while let Some(chunk) = events.chunk().await? {
        buffer.extend_from_slice(&chunk);
        while let Some(end) = buffer.iter().position(|b| *b == b'\n') {
            let line: Vec<_> = buffer.drain(..=end).collect();
            let Some(data) = line.strip_prefix(b"data:") else {
                continue;
            };
            match serde_json::from_slice(data)? {
                DaemonEvent::TrialStarted(t) if t.status == TrialStatus::Preparing => {
                    started = Instant::now();
                }
                DaemonEvent::TrialFinished(t) => eprintln!(
                    "{} HTTP trial.started -> trial.finished {:?}",
                    t.task_id,
                    started.elapsed()
                ),
                DaemonEvent::RunFinished(run) => return Ok(run),
                _ => {}
            }
        }
    }
    bail!("SSE closed before run completion")
}

/// Both phases already booted. Include scheduling, artifact writes, SQLite,
/// Parquet export and HTTP delivery of run.finished, separately from cleanup.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Docker daemon"]
async fn docker_warm_oracle() -> Result<()> {
    let dir = TempDir::new()?;
    write_task(dir.path(), "warm", "touch ok\n");
    fs::write(
        dir.path().join("suite/warm/task.toml"),
        "[environment]\ndocker_image = 'ubuntu:24.04'\nworkdir = '/workspace'\n",
    )?;
    let state = daemon(&dir);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/api/events", listener.local_addr()?);
    let server = tokio::spawn(axum::serve(listener, crate::router(state.clone())).into_future());
    let mut events = reqwest::Client::builder()
        .no_proxy()
        .build()?
        .get(endpoint)
        .send()
        .await?
        .error_for_status()?;
    let mut timings = Vec::new();
    for _ in 0..5 {
        let id = new_run_id();
        let registration = Registration::new(&state, &id, "docker")?;
        let spec = RunSpec {
            engine: "docker".into(),
            ..spec(&["warm"])
        };
        let (job, pending) = Job::create(
            state.clone(),
            id.clone(),
            spec,
            registration.active.token.clone(),
        )?;
        let trial = &pending[0].trial;
        let task = &job.tasks[&trial.task_id];
        let agent = crate::trial::agent_request(&job.run, trial, task, None);
        let verifier = SandboxRequest::new(
            &id,
            &trial.trial_id,
            task.as_ref().clone(),
            SandboxPhase::Verifier,
        );
        let docker = state.engines.docker();
        let hits = docker.pool_counters().hits;
        assert_eq!(
            tokio::try_join!(docker.warm(&agent), docker.warm(&verifier))?,
            (true, true)
        );
        let start = Instant::now();
        let ((), received) = timeout(LIMIT, async {
            tokio::join!(
                job.drive(pending, registration),
                http_completion(&mut events)
            )
        })
        .await?;
        let elapsed = start.elapsed();
        assert_eq!(received?.run_id, id);
        assert_eq!(docker.pool_counters().hits - hits, 2);
        let trials = state.db.trials(&id, &Default::default())?;
        let trial = &trials[0];
        eprintln!(
            "warm daemon run {elapsed:?}: setup {} agent {} verify {} ms",
            trial.setup_ms, trial.agent_ms, trial.verify_ms
        );
        let cleanup = Instant::now();
        docker.drain_cleanup().await?;
        eprintln!("background drain {:?}", cleanup.elapsed());
        let left = docker.cancel_run(&id).await?;
        assert_eq!(left.cancelled, 0);
        assert!(left.errors.is_empty());
        assert_eq!(trial.status, TrialStatus::Passed, "{trial:?}");
        timings.push(elapsed);
    }
    shutdown(state.clone()).await;
    server.abort();
    timings.sort();
    eprintln!("warm daemon median {:?}", timings[2]);
    assert!(timings[2] < Duration::from_millis(250));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Docker daemon"]
async fn docker_cancel_and_shutdown_are_cleanup_barriers() -> Result<()> {
    let dir = TempDir::new()?;
    for id in ["first", "second"] {
        write_task(dir.path(), id, "echo started; sleep 300\n");
        fs::write(
            dir.path().join("suite").join(id).join("task.toml"),
            "[environment]\ndocker_image = 'ubuntu:24.04'\nworkdir = '/workspace'\n",
        )?;
    }
    let state = daemon(&dir);
    let docker = state.engines.docker();
    for stop in [false, true] {
        let mut events = state.events.subscribe();
        let id = create_run(
            state.clone(),
            RunSpec {
                engine: "docker".into(),
                ..spec(&["first", "second"])
            },
        )
        .await?;
        timeout(LIMIT, async {
            loop {
                if let DaemonEvent::TrialLog { line, .. } = events.recv().await.unwrap()
                    && line.contains("started")
                {
                    break;
                }
            }
        })
        .await?;
        if stop {
            timeout(LIMIT, shutdown(state.clone())).await?;
        } else {
            timeout(LIMIT, cancel_run(state.clone(), &id)).await??;
        }
        assert_eq!(summary(&state, &id).await?.status, RunStatus::Cancelled);
        assert_eq!(docker.pool_stats().idle, 0);
        assert_eq!(docker.pool_stats().busy, 0);
        assert_eq!(docker.pool_counters().reaping, 0);
        let left = docker.cancel_run(&id).await?;
        assert_eq!(left.cancelled, 0);
        assert!(left.errors.is_empty());
    }
    Ok(())
}

/// `cargo test -p tb-daemon docker_run -- --ignored`
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Docker daemon"]
async fn docker_run_leaves_no_containers() -> Result<()> {
    let dir = TempDir::new().unwrap();
    for id in ["a", "b", "c"] {
        write_task(dir.path(), id, "touch ok\n");
        let environment = dir.path().join("suite").join(id).join("environment");
        fs::write(
            environment.join("Dockerfile"),
            "FROM debian:bookworm-slim\nWORKDIR /workspace\nCOPY workspace/ .\n",
        )
        .unwrap();
    }
    let state = daemon(&dir);
    let spec = RunSpec {
        engine: "docker".into(),
        ..spec(&["a", "b", "c"])
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}/api", listener.local_addr()?);
    let server = tokio::spawn(axum::serve(listener, crate::router(state.clone())).into_future());
    let client = reqwest::Client::builder().no_proxy().build()?;
    let mut events = client
        .get(format!("{base}/events"))
        .send()
        .await?
        .error_for_status()?;
    let id = client
        .post(format!("{base}/runs"))
        .json(&spec)
        .send()
        .await?
        .error_for_status()?
        .json::<tb_core::CreateRunResponse>()
        .await?
        .run_id;
    assert_eq!(
        timeout(LIMIT, http_completion(&mut events)).await??.run_id,
        id
    );
    let done = settled(&state, &id).await;
    let trials = state.db.trials(&id, &Default::default()).unwrap();
    assert_eq!(done.passed, 3, "{trials:#?}");
    for trial in &trials {
        eprintln!("setup {} ms, verify {} ms", trial.setup_ms, trial.verify_ms);
    }
    shutdown(state.clone()).await;
    server.abort();
    let left = state.engines.docker().cancel_run(&id).await.unwrap();
    assert_eq!(left.cancelled, 0);
    assert!(left.errors.is_empty());
    Ok(())
}

/// One slot and two trials over HTTP, so that cancelling hits a running trial and one
/// that has not started.
#[tokio::test(flavor = "multi_thread")]
async fn cancel_and_resume_over_http() {
    let dir = TempDir::new().unwrap();
    for id in ["a", "b"] {
        write_task(dir.path(), id, "sleep 300\n");
    }
    let state = daemon(&dir);
    if !isolated(&state).await {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/api/runs", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, crate::router(state.clone())).into_future());
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let post = async |url: String, body: serde_json::Value| -> serde_json::Value {
        let reply = http.post(url).json(&body).send().await.unwrap();
        assert!(
            reply.status().is_success(),
            "{}",
            reply.text().await.unwrap()
        );
        reply.json().await.unwrap()
    };

    let mut events = state.events.subscribe();
    let mut started = async || {
        timeout(LIMIT, async {
            loop {
                if let DaemonEvent::TrialStarted(trial) = events.recv().await.unwrap()
                    && trial.status == TrialStatus::Preparing
                {
                    break trial.trial_id;
                }
            }
        })
        .await
        .unwrap()
    };
    let body = serde_json::json!({"tasks": ["a", "b"], "concurrency": 1});
    let created = post(base.clone(), body).await;
    let id = created["run_id"].as_str().unwrap().to_owned();
    let first = started().await;
    for _ in 0..2 {
        let run = post(format!("{base}/{id}/cancel"), serde_json::json!({})).await;
        assert_eq!(run["status"], "cancelled", "{run}");
        assert_eq!(
            (run["total"].as_u64(), run["finished"].as_u64()),
            (Some(2), Some(2))
        );
        // The second round proves that a resumed run can be cancelled as well.
        let resumed = post(format!("{base}/{id}/resume"), serde_json::json!({})).await;
        assert_eq!(resumed["status"], "running", "{resumed}");
        assert_eq!(started().await, first);
    }
    let run = post(format!("{base}/{id}/cancel"), serde_json::json!({})).await;
    assert_eq!(run["status"], "cancelled");
    assert_eq!(state.scheduler.active(), 0);
    let text = fs::read_to_string(state.config.runs_dir().join(&id).join("metrics.jsonl")).unwrap();
    let steps: std::collections::BTreeSet<u64> = text
        .lines()
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line).unwrap()["step"]
                .as_u64()
                .unwrap()
        })
        .collect();
    assert_eq!(steps.len(), 2, "a retry must reuse its trial's row");
}

/// A client that resumes as soon as it sees `run.finished` must not be told the run is
/// still active, and the event must describe the attempt that just ended.
#[tokio::test(flavor = "multi_thread")]
async fn resuming_on_the_finished_event_works() {
    let dir = TempDir::new().unwrap();
    write_task(dir.path(), "bad", "true\n");
    let state = daemon(&dir);
    if !isolated(&state).await {
        return;
    }
    let mut events = state.events.subscribe();
    let id = create_run(state.clone(), spec(&["bad"])).await.unwrap();
    for _ in 0..5 {
        let finished = timeout(LIMIT, async {
            loop {
                if let DaemonEvent::RunFinished(run) = events.recv().await.unwrap() {
                    break run;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(finished.status, RunStatus::Completed);
        assert!(finished.ended_at.is_some());
        resume_run(state.clone(), &id).await.unwrap();
    }
    settled(&state, &id).await;
}
