//! Agent line to client `trial.step`, through the real `tbd`, a local-ns sandbox and SSE.
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    path::Path,
    process::Stdio,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tb_core::{DaemonEvent, RunSpec, RunStatus};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    time::timeout,
};

/// SPEC: agent line to UI frame.
const BUDGET_MS: f64 = 16.;

/// Every line carries the time it was printed.
fn task(root: &Path, name: &str, solve: &str) -> Result<()> {
    let dir = root.join(name);
    for sub in ["tests", "solution", "environment/workspace"] {
        fs::create_dir_all(dir.join(sub))?;
    }
    fs::write(dir.join("task.toml"), "[local_ns]\nenabled = true\n")?;
    fs::write(dir.join("instruction.md"), "Print the time.")?;
    fs::write(dir.join("solution/solve.sh"), solve)?;
    fs::write(
        dir.join("tests/test.sh"),
        "echo '{\"reward\":1}' >/logs/verifier/reward.json\n",
    )?;
    Ok(())
}

async fn daemon(dir: &Path) -> Result<(Child, String)> {
    let config = dir.join("config.toml");
    fs::write(&config, "eventsd_url = ''\n")?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_tbd"))
        .env("RUST_LOG", "info")
        .env("NO_COLOR", "1")
        .env("XDG_CACHE_HOME", dir.join("cache"))
        .env("TB_LOCAL_NS_DIR", dir.join("stage"))
        .args(["--bind", "127.0.0.1:0", "--socket"])
        .arg(dir.join("tbd.sock"))
        .arg("--config")
        .arg(config)
        .arg("--tasks-dir")
        .arg(dir.join("tasks"))
        .arg("--data-dir")
        .arg(dir.join("data"))
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    let bind = timeout(Duration::from_secs(10), async {
        while let Some(line) = output.next_line().await? {
            if let Some((_, rest)) = line.split_once("bind=") {
                return Ok(rest.split_whitespace().next().unwrap().to_owned());
            }
        }
        anyhow::bail!("daemon exited before listening")
    })
    .await??;
    // Keep the pipe drained.
    tokio::spawn(async move { while let Ok(Some(_)) = output.next_line().await {} });
    Ok((child, format!("http://{bind}/api")))
}

/// Milliseconds from print to receipt, sorted, for every `trial.step` of one run.
async fn measure(base: &str, task: &str, trials: u32) -> Result<Vec<f64>> {
    let client = reqwest::Client::builder().no_proxy().build()?;
    let mut events = client.get(format!("{base}/events")).send().await?;
    let spec = RunSpec {
        tasks: vec![task.into()],
        k: trials,
        concurrency: Some(trials),
        ..Default::default()
    };
    let created = client
        .post(format!("{base}/runs"))
        .json(&spec)
        .send()
        .await?;
    ensure!(created.status().is_success(), "{}", created.text().await?);

    let (mut pending, mut samples) = (Vec::new(), Vec::new());
    loop {
        let chunk = events.chunk().await?.context("early SSE EOF")?;
        let received = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
        pending.extend_from_slice(&chunk);
        while let Some(end) = pending.windows(2).position(|pair| pair == b"\n\n") {
            let frame = String::from_utf8(pending.drain(..end + 2).collect())?;
            let Some(json) = frame.lines().find_map(|line| line.strip_prefix("data:")) else {
                continue;
            };
            match serde_json::from_str(json)? {
                DaemonEvent::TrialStep { step, .. } => {
                    // The step so far is sent again for each line, newest last.
                    let printed = step.output().and_then(|text| text.lines().last());
                    let printed: f64 = printed.context("empty step")?.parse()?;
                    samples.push((received - printed) * 1e3);
                }
                DaemonEvent::RunFinished(run) => {
                    ensure!(run.status == RunStatus::Completed, "{run:?}");
                    samples.sort_by(f64::total_cmp);
                    return Ok(samples);
                }
                _ => {}
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "timing: cargo test --release -p tb-daemon --test sse_latency -- --ignored --nocapture"]
async fn trial_steps_reach_http_clients_within_a_frame() -> Result<()> {
    // On the target's filesystem, like real workspaces.
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let tasks = dir.path().join("tasks");
    task(
        &tasks,
        "paced",
        "for i in {1..300}; do echo $EPOCHREALTIME; sleep 0.01; done\n",
    )?;
    task(
        &tasks,
        "bursts",
        "for i in {1..60}; do for j in {1..5}; do echo $EPOCHREALTIME; done; sleep 0.05; done\n",
    )?;
    let (mut child, base) = daemon(dir.path()).await?;
    let mut slow = Vec::new();
    for (task, trials) in [("paced", 1), ("bursts", 1), ("paced", 8)] {
        let samples = timeout(Duration::from_secs(60), measure(&base, task, trials)).await??;
        assert_eq!(samples.len(), 300 * trials as usize);
        let at = |percent| samples[(samples.len() - 1) * percent / 100];
        let line = format!(
            "{task} x{trials}: p50 {:.2} ms, p95 {:.2} ms, p99 {:.2} ms, max {:.2} ms",
            at(50),
            at(95),
            at(99),
            at(100)
        );
        println!("{line}");
        if at(99) >= BUDGET_MS {
            slow.push(line);
        }
    }
    child.kill().await?;
    assert!(slow.is_empty(), "over {BUDGET_MS} ms: {slow:#?}");
    Ok(())
}
