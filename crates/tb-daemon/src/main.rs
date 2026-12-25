use anyhow::{Context, Result, ensure};
use axum::serve::ListenerExt;
use clap::Parser;
use std::{
    fs::{self, DirBuilder, File, Permissions},
    io::ErrorKind,
    net::SocketAddr,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tb_core::{BaseDirs, DiscoverOptions, TbConfig};
use tb_daemon::{AppState, Daemon, router, scheduler};
use tokio::{
    net::{TcpListener, UnixListener, UnixStream},
    signal::unix::{SignalKind, signal},
};

#[derive(Parser)]
#[command(version, about = "Run the local Tetrabench evaluation daemon")]
struct Args {
    /// Loopback address for the HTTP API.
    #[arg(long)]
    bind: Option<SocketAddr>,
    #[arg(long)]
    socket: Option<PathBuf>,
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// Repeat to discover tasks in multiple roots.
    #[arg(long)]
    tasks_dir: Vec<PathBuf>,
    #[arg(long)]
    config: Option<PathBuf>,
}

impl Args {
    fn settings(self) -> Result<(TbConfig, DiscoverOptions)> {
        let mut config = match self.config {
            Some(path) => {
                ensure!(path.is_file(), "missing config: {}", path.display());
                TbConfig::load_from(&BaseDirs::detect(), &path, None)?
            }
            None => TbConfig::load(None)?,
        };
        if let Some(bind) = self.bind {
            config.daemon.bind = bind;
        }
        ensure!(
            config.daemon.bind.ip().is_loopback(),
            "tbd requires a loopback address"
        );
        if let Some(path) = self.socket {
            config.daemon.socket = std::path::absolute(path)?;
        }
        if let Some(path) = self.data_dir {
            config.paths.data_dir = std::path::absolute(path)?;
        }
        config.validate()?;
        let discovery = if self.tasks_dir.is_empty() {
            DiscoverOptions::from_config(&config, None)
        } else {
            let mut seen = std::collections::HashSet::new();
            let roots = self
                .tasks_dir
                .into_iter()
                .chain(
                    config
                        .paths
                        .task_dirs
                        .iter()
                        .filter(|p| p.is_dir())
                        .cloned(),
                )
                .filter(|root| seen.insert(root.canonicalize().unwrap_or_else(|_| root.clone())))
                .collect();
            DiscoverOptions {
                roots,
                ..Default::default()
            }
        };
        Ok((config, discovery))
    }
}

struct SocketGuard {
    path: PathBuf,
    inode: u64,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        if self
            .path
            .symlink_metadata()
            .is_ok_and(|m| m.ino() == self.inode && m.file_type().is_socket())
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

async fn bind_socket(path: &Path) -> Result<(UnixListener, SocketGuard)> {
    if let Some(parent) = path.parent() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    if let Ok(metadata) = path.symlink_metadata() {
        ensure!(
            metadata.file_type().is_socket(),
            "socket path occupied by a non-socket"
        );
        match UnixStream::connect(path).await {
            Ok(_) => anyhow::bail!("tbd socket already active"),
            Err(e) if e.kind() == ErrorKind::ConnectionRefused => {
                ensure!(
                    path.symlink_metadata()?.ino() == metadata.ino(),
                    "socket replaced"
                );
                fs::remove_file(path)?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    let listener = UnixListener::bind(path)?;
    let guard = SocketGuard {
        path: path.into(),
        inode: path.symlink_metadata()?.ino(),
    };
    fs::set_permissions(path, Permissions::from_mode(0o600))?;
    Ok((listener, guard))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let (config, discovery) = Args::parse().settings()?;
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&config.paths.data_dir)?;
    let lock = File::options()
        .create(true)
        .append(true)
        .open(config.paths.data_dir.join("tbd.lock"))?;
    lock.try_lock().context("data directory already in use")?;
    let tcp = TcpListener::bind(config.daemon.bind).await?;
    let (unix, _guard) = bind_socket(&config.daemon.socket).await?;
    let state = tokio::task::spawn_blocking(move || Daemon::open(config, discovery)).await??;
    tokio::spawn(scheduler::recover(state.clone()));
    serve(state, tcp, unix, async {
        tokio::select! {
            _ = term.recv() => (),
            _ = interrupt.recv() => (),
        }
    })
    .await
}

async fn serve(
    state: AppState,
    tcp: TcpListener,
    unix: UnixListener,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    let app = router(state.clone());
    tracing::info!(bind = %tcp.local_addr()?, socket = %state.config.daemon.socket.display(), "listening");
    // Concurrent SSE streams should not wait for delayed TCP acknowledgments.
    let tcp = tcp.tap_io(|stream| {
        if let Err(error) = stream.set_nodelay(true) {
            tracing::debug!(%error, "cannot disable Nagle's algorithm");
        }
    });
    let stop = state.shutdown.clone();
    let tcp = axum::serve(tcp, app.clone()).with_graceful_shutdown(stop.clone().cancelled_owned());
    let unix = axum::serve(unix, app).with_graceful_shutdown(stop.clone().cancelled_owned());
    let servers = async { tokio::try_join!(tcp, unix) };
    tokio::pin!(servers);
    let early = tokio::select! {
        result = &mut servers => Some(result),
        () = shutdown => None,
        () = stop.cancelled() => None,
    };
    stop.cancel();
    let transports = async {
        match early {
            Some(result) => result.context("serve transports"),
            None => tokio::time::timeout(Duration::from_secs(180), servers)
                .await
                .context("shutdown timed out")?
                .context("serve transports"),
        }
    };
    // A stuck client must not cancel the scheduler's Docker cleanup barrier.
    let (result, ()) = tokio::join!(transports, scheduler::shutdown(state.clone()));
    // HTTP task audits can outlive the scheduler. Never abandon their queued
    // removals when the runtime drops, even if an unrelated upload timed out.
    state.engines.docker().drain_cleanup().await?;
    if tokio::time::timeout(Duration::from_secs(15), state.drain())
        .await
        .is_err()
    {
        tracing::warn!("timed out draining uploads and notifications");
    }
    result.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_override_trusted_config_but_never_expose_the_daemon() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "eventsd_url = ''\n[daemon]\nbind = '127.0.0.1:4999'\n",
        )?;
        let args = |bind: &str| {
            Args::try_parse_from([
                "tbd",
                "--config",
                path.to_str().unwrap(),
                "--bind",
                bind,
                "--tasks-dir",
                "one",
                "--tasks-dir",
                "two",
                "--data-dir",
                "data",
                "--socket",
                "test.sock",
            ])
        };
        let (config, discovery) = args("[::1]:4741")?.settings()?;
        assert_eq!(config.daemon.bind, "[::1]:4741".parse()?);
        assert_eq!(config.eventsd(), None);
        assert_eq!(config.paths.data_dir, std::path::absolute("data")?);
        assert_eq!(config.daemon.socket, std::path::absolute("test.sock")?);
        assert_eq!(
            discovery.roots,
            [PathBuf::from("one"), PathBuf::from("two")]
        );
        assert!(args("0.0.0.0:4741")?.settings().is_err());
        Ok(())
    }

    #[test]
    fn explicit_task_dirs_precede_configured_roots_without_duplicates() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[paths]\ntask_dirs = ['extra', 'preferred', 'extra']\n",
        )?;
        let preferred = dir.path().join("preferred");
        let extra = dir.path().join("extra");
        fs::create_dir(&preferred)?;
        fs::create_dir(&extra)?;
        let mut args = Args::try_parse_from(["tbd", "--config", path.to_str().unwrap()])?;
        args.tasks_dir = vec![preferred.clone(), preferred.clone()];
        assert_eq!(args.settings()?.1.roots, [preferred, extra]);
        Ok(())
    }

    #[tokio::test]
    async fn both_transports_share_state_and_drain_open_sse() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("tbd.sock");
        let mut config = TbConfig::default();
        config.paths.data_dir = dir.path().join("data");
        config.daemon.socket = path.clone();
        config.eventsd_url.clear();
        let state = Daemon::open(
            config,
            DiscoverOptions {
                roots: vec![dir.path().into()],
                ..Default::default()
            },
        )?;
        let (unix, _guard) = bind_socket(&path).await?;
        let tcp = TcpListener::bind("127.0.0.1:0").await?;
        let addr = tcp.local_addr()?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve(state, tcp, unix, async move {
            let _ = rx.await;
        }));
        let stream = reqwest::Client::builder()
            .no_proxy()
            .build()?
            .get(format!("http://{addr}/api/events"))
            .send()
            .await?
            .error_for_status()?;
        let health: tb_core::HealthResponse = reqwest::Client::builder()
            .no_proxy()
            .unix_socket(path)
            .build()?
            .get("http://localhost/api/health")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(health.active_runs, 0);
        assert_eq!(health.version, env!("CARGO_PKG_VERSION"));
        tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), server).await???;
        drop(stream);
        Ok(())
    }

    #[tokio::test]
    async fn only_stale_sockets_are_replaced() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("daemon.sock");
        fs::write(&path, "keep")?;
        assert!(bind_socket(&path).await.is_err());
        assert_eq!(fs::read_to_string(&path)?, "keep");
        fs::remove_file(&path)?;
        drop(UnixListener::bind(&path)?);
        let (listener, guard) = bind_socket(&path).await?;
        assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
        assert!(bind_socket(&path).await.is_err());
        drop((listener, guard));
        assert!(!path.exists());
        Ok(())
    }
}
