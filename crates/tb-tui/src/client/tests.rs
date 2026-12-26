use super::*;
use serde_json::json;
use std::{collections::BTreeSet, sync::Arc, time::Duration};
use tb_core::{
    AtifAgent, AtifTrajectory, RunDiff, RunSpec, RunStatus, RunWriter, StepKind, TaskFlip,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
};

fn diff(data: &Data, model: Option<&str>) -> RunDiff {
    let pick = |id: &str| -> Vec<TrialRecord> {
        data.trials[id]
            .iter()
            .filter(|t| model.is_none_or(|m| t.model == m))
            .cloned()
            .collect()
    };
    RunDiff::compute(
        &pick("demo-05-systems-baseline"),
        &pick("demo-06-systems-candidate"),
        500,
        7,
    )
}

#[test]
fn demo_flips_both_ways() {
    let data = demo();
    let all = diff(&data, None);
    assert!(all.regressions >= 1 && all.improvements >= 1, "{all:?}");
    assert!(all.unchanged_pass >= 1 && all.unchanged_fail >= 1);
    assert_eq!(all.tasks[0].flip, TaskFlip::Regression);
    let models: std::collections::BTreeSet<_> = data.trials["demo-06-systems-candidate"]
        .iter()
        .map(|t| t.model.as_str())
        .collect();
    assert_eq!(models.len(), 4);
    for model in models {
        let one = diff(&data, Some(model));
        assert!(one.regressions >= 1 && one.improvements >= 1, "{model}");
    }
}

#[test]
fn demo_summaries_match_trials() {
    let data = demo();
    assert!(data.tasks.iter().all(|t| data.suites.contains_key(t)));
    assert!(
        data.runs
            .windows(2)
            .all(|w| w[0].started_at > w[1].started_at)
    );
    for run in &data.runs {
        let trials = &data.trials[&run.run_id];
        assert_eq!(run.total, trials.len() as u64);
        let finished = trials.iter().filter(|t| t.status.is_terminal()).count();
        assert_eq!(run.finished, finished as u64);
        assert_eq!(run.finished == run.total, run.status.is_terminal());
    }
    let live = &data.trials["demo-07-reviews-live"];
    for status in [
        TrialStatus::Passed,
        TrialStatus::RunningAgent,
        TrialStatus::Queued,
    ] {
        assert!(live.iter().any(|t| t.status == status), "no {status}");
    }
}

#[test]
fn demo_traces_are_valid_atif() {
    for trial in demo().trials.values().flatten() {
        let trace = demo_trace(trial);
        AtifTrajectory {
            session_id: trial.trial_id.clone(),
            agent: AtifAgent {
                name: trial.harness.clone(),
                version: "1".into(),
                ..Default::default()
            },
            steps: trace.steps.clone(),
            ..Default::default()
        }
        .validate()
        .unwrap();
        if trace.steps.is_empty() {
            assert_eq!(trial.agent_ms, 0);
            continue;
        }
        let ms: u64 = trace
            .steps
            .iter()
            .filter_map(|s| s.extra.as_ref()?.duration_ms)
            .sum();
        assert_eq!(ms, trial.agent_ms);
        let cost: f64 = trace
            .steps
            .iter()
            .filter_map(|s| s.metrics.as_ref()?.cost_usd)
            .sum();
        assert!((cost - trial.cost_usd).abs() < 1e-9);
        if trial.status == TrialStatus::Passed {
            let (header, body) = trace.diff.split_once(" @@\n").unwrap();
            let counts: Vec<usize> = header
                .rsplit_once("@@ -")
                .unwrap()
                .1
                .split(" +")
                .map(|part| part.split_once(',').unwrap().1.parse().unwrap())
                .collect();
            let count = |skip: char| body.lines().filter(|l| !l.starts_with(skip)).count();
            assert_eq!(counts, [count('+'), count('-')]);
        }
    }
}

#[test]
fn sse_decoder_handles_any_chunking() {
    let body =
        ": ping\r\n\r\nevent: x\ndata: {\"a\":\ndata: \"é\"}\n\nid: 4\n\ndata:two\r\n\r\ndata: cut";
    for size in 1..body.len() {
        let mut decoder = sse::Decoder::default();
        let mut events = vec![];
        for chunk in body.as_bytes().chunks(size) {
            events.extend(decoder.push(chunk).unwrap());
        }
        assert_eq!(events, ["{\"a\":\n\"é\"}", "two"], "chunk size {size}");
    }
}

#[test]
fn streamed_steps_replace_and_extend() {
    let step = |id, text: &str| AtifStep::new(id, StepKind::Assistant, text);
    let mut steps = vec![step(1, "a"), step(2, "b")];
    merge_steps(&mut steps, vec![step(2, "B"), step(4, "d"), step(3, "c")]);
    let got: Vec<_> = steps
        .iter()
        .map(|s| (s.step_id, s.output().unwrap()))
        .collect();
    assert_eq!(got, [(1, "a"), (2, "B"), (3, "c"), (4, "d")]);
}

/// One run of two tasks, with the first trial finished and traced.
fn write_run(root: &std::path::Path) -> TrialRecord {
    let run = RunRecord {
        run_id: "r1".into(),
        spec: RunSpec {
            name: "disk run".into(),
            tasks: vec!["a".into(), "b".into()],
            ..Default::default()
        },
        status: RunStatus::Running,
        started_at: Some("2026-01-01T00:00:00Z".into()),
        ..Default::default()
    };
    let writer = RunWriter::create(root, &run).unwrap();
    let mut trial = run.spec.expand("r1").unwrap().next().unwrap();
    trial.status = TrialStatus::Passed;
    trial.ended_at = Some("2026-01-01T00:01:00Z".into());
    trial.cost_usd = 0.25;
    writer.finish_trial(&trial).unwrap();
    let layout = writer.layout().trial(&trial.trial_id).unwrap();
    layout
        .write_trajectory(&AtifTrajectory {
            steps: vec![AtifStep::new(1, StepKind::Assistant, "from disk")],
            ..Default::default()
        })
        .unwrap();
    layout.write_diff(b"+line\n").unwrap();
    std::fs::write(
        layout.agent_log(),
        format!("discard\n{}", "kept\n".repeat(200)),
    )
    .unwrap();
    std::fs::write(layout.verifier_log(), "verifier result\n").unwrap();
    trial
}

#[test]
fn disk_reports_broken_runs_and_keeps_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    assert!(disk::load(&dir.path().join("missing")).runs.is_empty());
    let trial = write_run(dir.path());
    std::fs::create_dir(dir.path().join("broken")).unwrap();
    std::fs::write(dir.path().join("broken/run.json"), "{").unwrap();

    let data = disk::load(dir.path());
    assert!(data.tasks.iter().all(|t| data.suites.contains_key(t)));
    assert_eq!(data.runs.len(), 1);
    let run = &data.runs[0];
    assert_eq!((run.total, run.finished, run.passed), (2, 1, 1));
    assert_eq!(run.cost_usd, 0.25);
    assert_eq!(data.trials["r1"], [trial]);
    assert!(data.error.unwrap().contains("1 unreadable run records"));
    assert!(disk::trace(dir.path(), "../r1", "t").is_err());
}

type Updates = UnboundedReceiver<Update>;

fn start(
    runs_dir: PathBuf,
    daemon_url: String,
    offline: bool,
) -> (
    mpsc::UnboundedSender<Command>,
    Updates,
    tokio::task::JoinHandle<()>,
) {
    let (commands, rx) = mpsc::unbounded_channel();
    let (tx, updates) = mpsc::unbounded_channel();
    let opts = crate::TuiOptions {
        demo: false,
        offline,
        runs_dir,
        daemon_url,
    };
    let task = tokio::spawn(worker(opts, rx, move |update| {
        let _ = tx.send(update);
    }));
    (commands, updates, task)
}

/// Skips updates until `pick` accepts one.
async fn wait<T>(updates: &mut Updates, mut pick: impl FnMut(Update) -> Option<T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(found) = pick(updates.recv().await.expect("worker stopped")) {
                return found;
            }
        }
    })
    .await
    .expect("update never arrived")
}

async fn connected(updates: &mut Updates, want: bool) {
    wait(updates, |u| {
        matches!(u, Update::Connected(c) if c == want).then_some(())
    })
    .await;
}

async fn data(updates: &mut Updates) -> Data {
    wait(updates, |u| match u {
        Update::Data(data) => Some(data),
        _ => None,
    })
    .await
}

#[tokio::test]
async fn offline_worker_reads_disk_and_stops() {
    let dir = tempfile::tempdir().unwrap();
    let trial = write_run(dir.path());
    let (commands, mut updates, task) = start(dir.path().into(), String::new(), true);
    connected(&mut updates, false).await;
    assert_eq!(data(&mut updates).await.runs[0].name, "disk run");

    let inspect = |trial_id: &str| Command::Inspect {
        run_id: "r1".into(),
        trial_id: trial_id.into(),
    };
    commands.send(inspect(&trial.trial_id)).unwrap();
    let trace = wait(&mut updates, |u| match u {
        Update::Trace(id, trace) if id == trial.trial_id => Some(trace),
        _ => None,
    })
    .await;
    assert_eq!(trace.steps[0].output(), Some("from disk"));
    assert_eq!(trace.diff, "+line\n");
    assert_eq!(
        trace.agent_log.lines().collect::<Vec<_>>(),
        vec!["kept"; 200]
    );
    assert_eq!(trace.verifier_log.trim(), "verifier result");

    commands.send(inspect("absent")).unwrap();
    wait(&mut updates, |u| {
        matches!(u, Update::Error(_)).then_some(())
    })
    .await;
    commands.send(Command::Refresh).unwrap();
    data(&mut updates).await;

    for command in [
        Command::Check(Default::default()),
        Command::Draft(tb_core::MineDraftRequest {
            session_id: "ses".into(),
            output_dir: dir.path().join("draft"),
            name: None,
        }),
        Command::Mine(Default::default()),
        Command::Resume("r1".into()),
    ] {
        commands.send(command).unwrap();
        let message = wait(&mut updates, |u| match u {
            Update::Action(text) | Update::Sessions(Err(text)) | Update::Resumed(Err(text)) => {
                Some(text)
            }
            _ => None,
        })
        .await;
        assert!(message.starts_with("Offline"));
    }
    assert!(!dir.path().join("draft").exists());

    drop(commands);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("worker kept running")
        .unwrap();
}

#[tokio::test]
async fn unreachable_daemon_falls_back_to_disk() {
    let dir = tempfile::tempdir().unwrap();
    write_run(dir.path());
    // Bind and drop to get a port nobody listens on.
    let port = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let url = format!("http://127.0.0.1:{port}");
    let (_commands, mut updates, _task) = start(dir.path().into(), url, false);
    connected(&mut updates, false).await;
    let data = data(&mut updates).await;
    assert_eq!(data.runs.len(), 1);
    assert!(data.error.unwrap().contains("daemon unavailable"));
}

#[derive(Default)]
struct Server {
    drop_stream: Notify,
    mining: Notify,
    release: Notify,
}

async fn respond(mut socket: TcpStream, server: Arc<Server>) {
    let mut request = vec![];
    while !request.ends_with(b"\r\n\r\n") {
        match socket.read_u8().await {
            Ok(byte) => request.push(byte),
            Err(_) => return,
        }
    }
    let request = String::from_utf8(request).unwrap();
    let path = request.split(' ').nth(1).unwrap();
    if let Some(log) = match path {
        "/api/trials/t1/logs?stream=agent&tail=200" => Some("agent\noutput\n"),
        "/api/trials/t1/logs?stream=verifier&tail=200" => Some("verdict\n"),
        _ => None,
    } {
        let reply = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{log}",
            log.len()
        );
        let _ = socket.write_all(reply.as_bytes()).await;
        return;
    }
    if path == "/api/events" {
        let event = DaemonEvent::RunUpdated(RunSummary {
            run_id: "live".into(),
            ..Default::default()
        });
        let body = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\nevent: future\ndata: {{\"event\":\"future\"}}\n\nevent: run.updated\ndata: {}\n\n",
            serde_json::to_string(&event).unwrap()
        );
        let _ = socket.write_all(body.as_bytes()).await;
        server.drop_stream.notified().await;
        return;
    }
    let step = |id| AtifStep::new(id, StepKind::Assistant, "live");
    let payload = if request.starts_with("POST ") {
        let len = request
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .unwrap_or("0")
            .parse()
            .unwrap();
        let mut body = vec![0; len];
        socket.read_exact(&mut body).await.unwrap();
        body
    } else {
        vec![]
    };
    let body = match path {
        "/api/runs/a%20b/resume" => {
            assert!(request.starts_with("POST ") && payload.is_empty());
            json!(RunSummary {
                run_id: "a b".into(),
                status: tb_core::RunStatus::Running,
                ..Default::default()
            })
        }
        "/api/runs" => {
            let spec: tb_core::CreateRunRequest = serde_json::from_slice(&payload).unwrap();
            assert_eq!(spec.tasks, ["@systems-hard"]);
            assert_eq!(spec.k, 3);
            json!({"run_id":"new-run"})
        }
        "/api/runs?limit=200" => json!([RunSummary {
            run_id: "live".into(),
            ..Default::default()
        }]),
        "/api/runs/live/trials" => json!([TrialRecord {
            trial_id: "t1".into(),
            ..Default::default()
        }]),
        "/api/tasks" => json!({"tasks": [TaskSpec {
            id: "a".into(),
            path: "/bench/systems-hard/a".into(),
            tags: vec!["io".into()],
            ..Default::default()
        }], "suites": []}),
        "/api/tasks/check" => {
            let check: tb_core::CheckTasksRequest = serde_json::from_slice(&payload).unwrap();
            assert_eq!(check.tasks, ["a"]);
            assert!(check.oracle && check.noop);
            assert_eq!(check.engine.as_deref(), Some("docker"));
            json!([{"task_id":"a","validation":{"id":"a","path":"a","valid":true,
                "errors":[],"warnings":[],"supported_engines":[]},
                "oracle_reward":1.0,"noop_reward":0.0,"mutant_rewards":{"bug":0.0}}])
        }
        "/api/mine/draft" => {
            let draft: tb_core::MineDraftRequest = serde_json::from_slice(&payload).unwrap();
            assert_eq!(draft.session_id, "ses_2");
            assert_eq!(draft.output_dir.to_str(), Some("benchmarks/mined"));
            json!({"task_dir":"benchmarks/mined/ses_2","warnings":["review diff"]})
        }
        "/api/mine/sessions?limit=17&min_score=0.25&q=io%26net" => json!([MineSessionSummary {
            session_id: "ses_2".into(),
            ..Default::default()
        }]),
        "/api/mine/sessions?limit=7" => {
            server.mining.notify_one();
            server.release.notified().await;
            json!([])
        }
        "/api/mine/sessions" => json!([MineSessionSummary {
            session_id: "ses_1".into(),
            ..Default::default()
        }]),
        "/api/trials/t1/trajectory?offset=0&limit=1000" => {
            json!({"steps": [step(1)], "next_offset": 1})
        }
        "/api/trials/t1/trajectory?offset=1&limit=1000" => {
            json!({"steps": [step(2)], "next_offset": null})
        }
        "/api/trials/t2/trajectory?offset=0&limit=1000" => {
            json!({"steps": [step(1)], "next_offset": null})
        }
        // Engines and the diff.
        _ => {
            let _ = socket
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                )
                .await;
            return;
        }
    }
    .to_string();
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    let _ = socket.write_all((head + &body).as_bytes()).await;
}

#[tokio::test]
async fn live_worker_loads_traces_and_reconnects() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = Arc::new(Server::default());
    let handler = server.clone();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(respond(socket, handler.clone()));
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let (commands, mut updates, _task) = start(dir.path().into(), url, false);
    connected(&mut updates, true).await;
    let mut seen = BTreeSet::new();
    let mut loaded = None;
    wait(&mut updates, |u| {
        match u {
            Update::Event(event) => {
                seen.insert(event.event_name());
            }
            Update::Sessions(Ok(sessions)) => {
                assert_eq!(sessions[0].session_id, "ses_1");
                seen.insert("sessions");
            }
            Update::Data(data) => loaded = Some(data),
            _ => {}
        }
        (seen.len() == 2 && loaded.is_some()).then_some(())
    })
    .await;
    let loaded = loaded.unwrap();
    assert_eq!(loaded.trials["live"][0].trial_id, "t1");
    assert_eq!(loaded.tasks, ["a"]);
    assert_eq!(loaded.suites["a"], "systems-hard");
    assert_eq!(loaded.task_tags["a"], ["io"]);
    assert_eq!(
        loaded.task_details["a"].path.to_str(),
        Some("/bench/systems-hard/a")
    );
    assert!(loaded.error.unwrap().contains("engines: /api/engines: 404"));
    // Queue a second ranking behind the first. The audit proves the worker read
    // both commands and remained responsive while mining was in flight.
    commands
        .send(Command::Mine(tb_core::MineSessionsQuery {
            limit: Some(7),
            ..Default::default()
        }))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), server.mining.notified())
        .await
        .unwrap();
    commands
        .send(Command::Mine(tb_core::MineSessionsQuery {
            limit: Some(17),
            min_score: Some(0.25),
            q: Some("io&net".into()),
        }))
        .unwrap();
    let action = |u| match u {
        Update::Action(msg) => Some(msg),
        _ => None,
    };
    commands
        .send(Command::Check(tb_core::CheckTasksRequest {
            tasks: vec!["a".into()],
            oracle: true,
            noop: true,
            engine: Some("docker".into()),
        }))
        .unwrap();
    assert_eq!(
        wait(&mut updates, action).await,
        "a · lint OK · oracle 1 · noop 0 · 1/1 mutants rejected"
    );
    server.release.notify_one();
    let sessions = wait(&mut updates, |u| match u {
        Update::Sessions(result) => Some(result.unwrap()),
        _ => None,
    })
    .await;
    assert_eq!(sessions[0].session_id, "ses_2");
    commands
        .send(Command::Draft(tb_core::MineDraftRequest {
            session_id: "ses_2".into(),
            output_dir: "benchmarks/mined".into(),
            name: None,
        }))
        .unwrap();
    assert_eq!(
        wait(&mut updates, action).await,
        "Drafted benchmarks/mined/ses_2 · review diff"
    );
    assert_eq!(data(&mut updates).await.sessions[0].session_id, "ses_2");

    commands
        .send(Command::Inspect {
            run_id: "live".into(),
            trial_id: "t1".into(),
        })
        .unwrap();
    let trace = wait(&mut updates, |u| match u {
        Update::Trace(_, trace) => Some(trace),
        _ => None,
    })
    .await;
    assert_eq!(trace.steps.len(), 2);
    assert_eq!(trace.agent_log, "agent\noutput\n");
    assert_eq!(trace.verifier_log, "verdict\n");
    commands
        .send(Command::Inspect {
            run_id: "live".into(),
            trial_id: "t2".into(),
        })
        .unwrap();
    let trace = wait(&mut updates, |u| match u {
        Update::Trace(_, trace) => Some(trace),
        _ => None,
    })
    .await;
    assert_eq!(trace.steps.len(), 1);
    assert!(trace.agent_log.is_empty() && trace.verifier_log.is_empty());

    commands
        .send(Command::Launch(Box::new(RunSpec {
            tasks: vec!["@systems-hard".into()],
            k: 3,
            ..Default::default()
        })))
        .unwrap();
    let accepted = wait(&mut updates, |u| match u {
        Update::Launched(result) => Some(result),
        _ => None,
    })
    .await;
    assert_eq!(accepted.unwrap(), "new-run");
    data(&mut updates).await;
    let resumed = |u| match u {
        Update::Resumed(result) => Some(result),
        _ => None,
    };
    commands.send(Command::Resume("a b".into())).unwrap();
    let summary = wait(&mut updates, resumed).await.unwrap();
    assert_eq!(summary.status, tb_core::RunStatus::Running);
    assert_eq!(summary.run_id, "a b");
    data(&mut updates).await;
    commands.send(Command::Resume("missing".into())).unwrap();
    assert!(
        wait(&mut updates, resumed)
            .await
            .unwrap_err()
            .contains("404")
    );
    data(&mut updates).await;
    server.drop_stream.notify_one();
    connected(&mut updates, false).await;
    connected(&mut updates, true).await;
    data(&mut updates).await;
}
