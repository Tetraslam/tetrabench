use super::*;
use crate::Daemon;
use tb_core::{
    BaseDirs, DiscoverOptions, RunLayout, RunRecord, TbConfig, TrajectoryResponse, TrialDetail,
    TrialStatus::*,
};

const STREAM: &[u8] = br#"{"type":"step_start","part":{"messageID":"m1"}}
{"type":"text","part":{"messageID":"m1","text":"hello"}}
{"type":"text","part":{"messageID":"m1","text":" world"}}
{"type":"step_finish","part":{"messageID":"m1","cost":0.5,"tokens":{"input":100,"output":20,"reasoning":5,"cache":{"read":1000,"write":10}}}}
{"type":"text","part":{"messageID":"m2","text":"next"}}
"#;

fn setup(root: &Path) -> Result<(AppState, TrialRecord, TrialLayout)> {
    let mut config = TbConfig::for_dirs(&BaseDirs {
        home: root.join("home"),
        config: root.join("config"),
        data: root.join("data"),
        cache: root.join("cache"),
        runtime: None,
    });
    config.eventsd_url.clear();
    let state = Daemon::open(config, DiscoverOptions::default())?;
    let layout = RunLayout::new(state.config.runs_dir(), "r1")?.trial("t1")?;
    layout.create()?;
    state.db.upsert_run(&RunRecord {
        run_id: "r1".into(),
        ..Default::default()
    })?;
    let trial = TrialRecord {
        trial_id: "t1".into(),
        run_id: "r1".into(),
        harness: "opencode".into(),
        status: Preparing,
        ..Default::default()
    };
    state.db.upsert_trial(&trial)?;
    Ok((state, trial, layout))
}

#[tokio::test]
async fn opencode_stream_reaches_subscribers_and_late_http_viewers() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (state, mut trial, layout) = setup(temp.path())?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}/api", listener.local_addr()?);
    let server = tokio::spawn(axum::serve(listener, crate::router(state.clone())).into_future());
    let http = reqwest::Client::builder().no_proxy().build()?;
    let get = async |path: &str| {
        http.get(format!("{base}/{path}"))
            .send()
            .await?
            .error_for_status()
    };
    let mut events = state.events.subscribe();
    let mut live = Live::open(&state, &trial, &layout, Redactor::default()).await?;
    live.phase(&mut trial, RunningAgent).await;
    assert!(
        matches!(events.try_recv()?, DaemonEvent::TrialStarted(t) if t.status == RunningAgent && t.tokens_in == 0)
    );
    live.start(tb_core::ModelContext::default().into_preamble_steps("test prompt\n", None));
    live.started = Some(Instant::now());
    live.push(&mut trial, false, STREAM).await?;
    assert!(!layout.trajectory_json().exists());
    let mut steps = Vec::new();
    let mut updates = Vec::new();
    while let Ok(event) = events.try_recv() {
        match event {
            DaemonEvent::TrialStarted(t) => updates.push(*t),
            DaemonEvent::TrialStep { step, .. } => steps.push(*step),
            _ => {}
        }
    }
    assert!(steps.len() > 2);
    assert_eq!(steps[0].step_id, 1);
    assert_eq!(steps[1].step_id, 2);
    assert!(steps[2..].iter().all(|s| s.step_id >= 3));
    assert_eq!(updates, [trial.clone()]);
    assert_eq!(trial.status, RunningAgent);
    assert!(trial.agent_ms > 0);
    assert_eq!(
        (
            trial.tokens_in,
            trial.tokens_out,
            trial.tokens_cache_read,
            trial.tokens_reasoning
        ),
        (1110, 25, 1000, 5)
    );
    assert_eq!(
        (trial.cost_usd, trial.cost_source.as_str()),
        (0.5, "harness_reported")
    );
    assert_eq!(
        get("trials/t1").await?.json::<TrialDetail>().await?.trial,
        trial
    );
    assert_eq!(
        get("runs/r1/trials")
            .await?
            .json::<Vec<TrialRecord>>()
            .await?,
        [trial.clone()]
    );
    let page = async |offset: usize| {
        get(&format!("trials/t1/trajectory?offset={offset}&limit=1"))
            .await?
            .json::<TrajectoryResponse>()
            .await
    };
    let first = page(0).await?;
    assert_eq!(first.next_offset, Some(1));
    assert_eq!(first.steps.len(), 1);
    assert_eq!(first.steps[0].source, tb_core::StepSource::System);
    let second = page(1).await?;
    assert_eq!(second.next_offset, Some(2));
    assert_eq!(second.steps[0].message, "test prompt\n");
    assert_eq!(page(2).await?.steps[0].message, "hello world");
    let last = page(3).await?;
    assert_eq!(last.next_offset, None);
    assert_eq!(last.steps[0].message, "next");
    assert!(page(usize::MAX).await?.steps.is_empty());
    let final_steps = live.finish(&mut trial, &layout, temp.path()).await?;
    live.phase(&mut trial, Grading).await;
    drop(live);
    assert!(state.live_steps.read().unwrap().is_empty());
    assert!(
        matches!(events.try_recv()?, DaemonEvent::TrialStarted(t) if t.status == Grading && t.cost_usd == 0.5)
    );
    assert_eq!(
        get("trials/t1/trajectory")
            .await?
            .json::<TrajectoryResponse>()
            .await?
            .steps,
        final_steps
    );
    server.abort();
    Ok(())
}

#[tokio::test]
async fn dropped_stream_and_failed_finalization_release_steps() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (state, mut trial, layout) = setup(temp.path())?;
    for fail in [false, true] {
        let mut live = Live::open(&state, &trial, &layout, Redactor::default()).await?;
        live.phase(&mut trial, RunningAgent).await;
        live.started = Some(Instant::now());
        live.push(&mut trial, false, STREAM).await?;
        assert_eq!(state.live_steps.read().unwrap()["t1"].len(), 2);
        if fail {
            std::fs::remove_file(layout.agent_log())?;
            assert!(live.finish(&mut trial, &layout, temp.path()).await.is_err());
        }
        drop(live);
        assert!(state.live_steps.read().unwrap().is_empty());
    }
    Ok(())
}
