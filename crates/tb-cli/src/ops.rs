use crate::{Context, table};
use anyhow::{Context as _, Result, ensure};
use clap::Subcommand;
use serde_json::{Value, json};
use std::{
    env, fs,
    io::IsTerminal,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Stdio},
    time::Duration,
};
use tb_core::{EngineStatus, EngineStatusResponse};
use tokio::{net::TcpStream, time::timeout};

#[derive(Subcommand)]
pub enum Ops {
    /// Launch the terminal cockpit.
    Tui {
        #[arg(long)]
        demo: bool,
    },
    /// Launch the native desktop cockpit.
    Ui {
        #[arg(long)]
        demo: bool,
    },
    /// Check sandbox backends and warm pools.
    Engines,
    /// Diagnose the local evaluation environment.
    Doctor,
    /// Manage the tbd user service.
    #[command(subcommand)]
    Daemon(Service),
}
#[derive(Subcommand)]
pub enum Service {
    Start,
    Stop,
    Status,
}

pub async fn run(cmd: Ops, ctx: &Context) -> Result<Value> {
    match cmd {
        Ops::Tui { demo } => {
            let opts = tb_tui::TuiOptions {
                demo,
                offline: ctx.offline,
                runs_dir: ctx.runs_dir.clone(),
                daemon_url: ctx.url.clone(),
            };
            // Keep terminal escape sequences out of redirected JSON output.
            if ctx.json {
                let mut child = Command::new(env::current_exe()?);
                child
                    .args(["tui", "--daemon", &ctx.url, "--runs-dir"])
                    .arg(&ctx.runs_dir);
                if demo {
                    child.arg("--demo");
                }
                if ctx.offline {
                    child.arg("--offline");
                }
                let tty = fs::File::options()
                    .read(true)
                    .write(true)
                    .open("/dev/tty")
                    .context("tb tui needs a controlling terminal")?;
                ensure!(
                    child
                        .stdin(tty.try_clone()?)
                        .stdout(tty)
                        .status()?
                        .success(),
                    "terminal cockpit failed"
                );
            } else {
                ensure!(std::io::stdout().is_terminal(), "tb tui needs a terminal");
                tb_tui::run_tui(opts).await?;
            }
            Ok(json!({"demo":demo,"offline":ctx.offline,"status":"closed"}))
        }
        Ops::Ui { demo } => {
            let sibling = env::current_exe()?.with_file_name("tb-app");
            let mut app = Command::new(if sibling.is_file() {
                sibling
            } else {
                PathBuf::from("tb-app")
            });
            if demo {
                app.arg("--demo");
            }
            let child = app
                .args(["--daemon", &ctx.url])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .context("could not start tb-app")?;
            Ok(json!({"pid":child.id(),"demo":demo}))
        }
        Ops::Engines => {
            let result = if let Some(d) = ctx.daemon().await {
                d.get("/api/engines").await?
            } else {
                let engines = tb_engines::EngineRegistry::default()
                    .health(Duration::from_secs(2))
                    .await
                    .into_iter()
                    .map(EngineStatus::from)
                    .collect();
                serde_json::to_value(EngineStatusResponse {
                    engines,
                    ..Default::default()
                })?
            };
            if !ctx.json {
                let health: EngineStatusResponse = serde_json::from_value(result.clone())?;
                table(
                    &["ENGINE", "AVAILABLE", "ACTIVE", "IDLE/BUSY/CAP", "DETAIL"],
                    health
                        .engines
                        .into_iter()
                        .map(|e| {
                            vec![
                                e.kind,
                                yes(e.available).into(),
                                e.active.to_string(),
                                e.pool.map_or_else(
                                    || "-".into(),
                                    |p| format!("{}/{}/{}", p.idle, p.busy, p.capacity),
                                ),
                                e.error.unwrap_or_default(),
                            ]
                        })
                        .collect(),
                );
            }
            Ok(result)
        }
        Ops::Doctor => doctor(ctx).await,
        Ops::Daemon(Service::Status) => {
            let daemon = ctx.daemon().await;
            let health = daemon.map(|d| &d.health);
            let endpoint = daemon.map_or(&ctx.url, |d| &d.endpoint);
            if !ctx.json {
                println!(
                    "tbd  {}  {}",
                    if health.is_some() {
                        "online"
                    } else {
                        "unreachable"
                    },
                    endpoint
                );
            }
            Ok(json!({"running":health.is_some(),"health":health,"daemon":endpoint}))
        }
        Ops::Daemon(command) => {
            let action = if matches!(command, Service::Start) {
                "start"
            } else {
                "stop"
            };
            let out = Command::new("systemctl")
                .args(["--user", action, "tbd.service"])
                .output()?;
            ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
            let status = if action == "start" {
                "started"
            } else {
                "stopped"
            };
            if !ctx.json {
                println!("tbd  {status}");
            }
            Ok(json!({"service":"tbd.service","status":status}))
        }
    }
}
fn yes(ok: bool) -> &'static str {
    if ok { "yes" } else { "no" }
}
fn binary(name: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|path| {
            path.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}
async fn doctor(ctx: &Context) -> Result<Value> {
    let mut checks = Vec::new();
    let mut check = |name: &str, ok: bool, detail: String| {
        checks.push(json!({"name":name,"ok":ok,"detail":detail}))
    };
    check("tbd", ctx.daemon().await.is_some(), ctx.url.clone());
    let registry = tb_engines::EngineRegistry::default();
    for engine in ["docker", "local-ns", "modal"] {
        let backend = registry.get(engine)?;
        let label = if engine == "local-ns" {
            "userns"
        } else {
            engine
        };
        match timeout(Duration::from_secs(2), backend.health()).await {
            Ok(Ok(h)) => check(
                label,
                h.available && h.error.is_none(),
                h.error.unwrap_or_else(|| h.capabilities.join(", ")),
            ),
            _ => check(label, false, "health probe failed".into()),
        }
    }
    let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let btrfs = mounts
        .lines()
        .filter(|l| l.contains(" - btrfs "))
        .filter_map(|l| l.split_whitespace().nth(4))
        .collect::<Vec<_>>();
    check("btrfs", !btrfs.is_empty(), btrfs.join(", "));
    let events = ctx
        .config
        .eventsd()
        .and_then(|s| reqwest::Url::parse(s).ok());
    let connected = if let Some(url) = &events
        && let Some(host) = url.host_str()
        && let Some(port) = url.port_or_known_default()
    {
        matches!(
            timeout(Duration::from_millis(150), TcpStream::connect((host, port))).await,
            Ok(Ok(_))
        )
    } else {
        false
    };
    check(
        "eventsd",
        connected,
        ctx.config.eventsd().unwrap_or("disabled").to_owned(),
    );
    for (name, exe) in [("opa", "opa"), ("runs", "runs")]
        .into_iter()
        .chain(tb_harnesses::harnesses().map(|h| (h.name(), h.binary())))
    {
        let path = binary(exe);
        check(
            name,
            path.is_some(),
            path.map(|p| p.display().to_string())
                .unwrap_or_else(|| format!("{exe} missing from PATH")),
        );
    }
    let db = tb_core::BaseDirs::detect()
        .data
        .join("opencode/opencode.db");
    check(
        "opencode.db",
        db.is_file() && fs::File::open(&db).is_ok(),
        db.display().to_string(),
    );
    if !ctx.json {
        table(
            &["CHECK", "OK", "DETAIL"],
            checks
                .iter()
                .map(|r| {
                    vec![
                        r["name"].as_str().unwrap().into(),
                        yes(r["ok"] == true).into(),
                        r["detail"].as_str().unwrap().into(),
                    ]
                })
                .collect(),
        );
    }
    Ok(json!({"checks":checks}))
}
