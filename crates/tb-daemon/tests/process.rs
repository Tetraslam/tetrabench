//! Keep the fixture's OPENCODE_DB and signal handlers isolated from other tests.
use anyhow::{Result, ensure};
use std::{fs, process::Stdio, time::Duration};
use tb_core::{MineDraftRequest, MineDraftResponse, MineSessionDetail, MineSessionSummary};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    time::timeout,
};

#[tokio::test]
async fn mine_synthetic_session_and_shutdown_on_sigterm() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    let db = dir.join("fixture.db");
    rusqlite::Connection::open(&db)?.execute_batch(
        "CREATE TABLE session(id TEXT PRIMARY KEY, title TEXT, directory TEXT, time_created INTEGER, time_updated INTEGER);
         INSERT INTO session VALUES('ses_fixture', 'repair parser', '/project', 0, 90000);",
    )?;
    let original = fs::read(&db)?;
    let socket = dir.join("daemon.sock");
    let config = dir.join("config.toml");
    fs::write(&config, "eventsd_url = ''\n")?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_tbd"))
        .env("OPENCODE_DB", &db)
        .env("RUST_LOG", "info")
        .env("TOKIO_WORKER_THREADS", "2")
        .args(["--bind", "127.0.0.1:0", "--socket"])
        .arg(&socket)
        .arg("--config")
        .arg(config)
        .arg("--tasks-dir")
        .arg(dir)
        .arg("--data-dir")
        .arg(dir.join("data"))
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    timeout(Duration::from_secs(10), async {
        while let Some(line) = output.next_line().await? {
            if line.contains("listening") {
                return Ok(());
            }
        }
        anyhow::bail!("daemon exited before listening")
    })
    .await??;
    let client = reqwest::Client::builder()
        .no_proxy()
        .unix_socket(socket.clone())
        .timeout(Duration::from_secs(5))
        .build()?;
    let base = "http://localhost/api/mine";
    let sessions: Vec<MineSessionSummary> = client
        .get(format!("{base}/sessions?q=repair"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(sessions.len(), 1);
    let detail: MineSessionDetail = client
        .get(format!("{base}/sessions/ses_fixture"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(detail.session.session_id, sessions[0].session_id);
    let draft: MineDraftResponse = client
        .post(format!("{base}/draft"))
        .json(&MineDraftRequest {
            session_id: detail.session.session_id,
            name: Some("parser".into()),
            output_dir: dir.join("drafts/parser"),
        })
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert!(draft.task_dir.join("task.toml").is_file());
    assert_eq!(fs::read(db)?, original);
    ensure!(
        Command::new("kill")
            .arg("-TERM")
            .arg(child.id().unwrap().to_string())
            .status()
            .await?
            .success()
    );
    assert!(
        timeout(Duration::from_secs(10), child.wait())
            .await??
            .success()
    );
    assert!(!socket.exists());
    Ok(())
}
