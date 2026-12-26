//! SSH engine: private directories on a remote Linux host, driven through the system
//! OpenSSH client with a persistent multiplexed connection.
//!
//! There is no chroot. Sandbox path `/x` lives at `$TB_SANDBOX_ROOT/x`; copies and
//! workdirs are translated, but absolute paths *inside* a command are the remote host's.
//! Anything that would need real isolation (restricted network, writable mounts) is
//! refused.
//!
//! Every remote process carries `TB_SANDBOX_RUN`, `TB_SANDBOX_ID` and `TB_EXEC_ID` in its
//! initial environment. Cleanup finds processes by those markers in `/proc`, because
//! closing an SSH channel does not kill what it started.

use crate::traits::{
    CancelReport, EngineHealth, ExecOutput, ExecRequest, NetworkPolicy, ResourceLimits,
    SandboxEngine, SandboxHandle, SandboxRequest, StreamChunk,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use async_trait::async_trait;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::{self, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Child,
    sync::mpsc,
};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
/// sshd allows 10 sessions per connection by default; the rest is room for detached cleanup.
const SESSIONS_PER_CONNECTION: usize = 8;
/// Shorter than `ControlPersist`, so a connection idle for less than this is still up.
const WARM: Duration = Duration::from_secs(45);
const CHUNK: usize = 64 * 1024;
const RESERVED_ENV: [&str; 4] = [
    "TB_SANDBOX_RUN",
    "TB_SANDBOX_ID",
    "TB_EXEC_ID",
    "TB_SANDBOX_ROOT",
];

/// `sweep MARKER` kills every process started with that environment entry, and the process
/// group it leads, until none are left.
const SWEEP: &str = r#"sweep() {
  n=0
  while [ "$n" -lt 50 ]; do
    n=$((n+1))
    pids=$(grep -lzxF -- "$1" /proc/[0-9]*/environ 2>/dev/null | cut -d/ -f3)
    [ -n "$pids" ] || return 0
    for p in $pids; do
      kill -s KILL -- "-$p" 2>/dev/null
      kill -s KILL "$p" 2>/dev/null
    done
    sleep 0.1 2>/dev/null || sleep 1
  done
  echo "processes marked $1 survived SIGKILL" >&2
  return 1
}
discard() {
  rm -rf -- "$1" 2>/dev/null && return 0
  chmod -R u+rwX -- "$1" 2>/dev/null
  rm -rf -- "$1"
}
"#;

/// Builds the local process that runs `remote` through the remote login shell, over the
/// numbered shared connection.
trait Transport: Send + Sync {
    fn configured(&self) -> bool {
        true
    }
    fn command(&self, remote: &str, tty: bool, connection: usize) -> Result<Command>;
}

struct OpenSsh {
    host: String,
    /// Names this engine's control sockets.
    id: String,
    config: Option<PathBuf>,
}

impl Transport for OpenSsh {
    fn configured(&self) -> bool {
        !self.host.trim().is_empty()
    }
    fn command(&self, remote: &str, tty: bool, connection: usize) -> Result<Command> {
        ensure!(
            !self.host.is_empty()
                && !self.host.starts_with('-')
                && !self
                    .host
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control()),
            "invalid SSH host {:?}",
            self.host
        );
        let mut path = std::ffi::OsString::from("ControlPath=");
        path.push(control_dir()?.join(format!("{}.{connection}", self.id)));
        let mut cmd = Command::new("ssh");
        if let Some(config) = &self.config {
            cmd.arg("-F").arg(config);
        }
        cmd.arg("-o").arg(path);
        for option in [
            "ControlMaster=auto",
            "ControlPersist=60",
            "BatchMode=yes",
            "ConnectTimeout=10",
            "ServerAliveInterval=15",
            "ServerAliveCountMax=3",
            "ForwardAgent=no",
            "ForwardX11=no",
            "ClearAllForwardings=yes",
            "PermitLocalCommand=no",
            "RemoteCommand=none",
            "LogLevel=ERROR",
        ] {
            cmd.args(["-o", option]);
        }
        if tty {
            cmd.arg("-t");
        } else {
            cmd.args(["-T", "-e", "none"]);
        }
        cmd.arg("--").arg(&self.host).arg(remote);
        Ok(cmd)
    }
}

/// A 0700 directory we own, short enough for a Unix socket path.
fn control_dir() -> Result<PathBuf> {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let dir = match std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        Some(base) if base.is_absolute() && base.as_os_str().len() < 32 => base.join("tb-ssh"),
        _ => PathBuf::from(format!("/tmp/tb-ssh-{uid}")),
    };
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
            return Err(e).with_context(|| format!("create {}", dir.display()));
        }
        _ => {}
    }
    let meta = fs::symlink_metadata(&dir)?;
    ensure!(
        meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0,
        "{} is not a private directory",
        dir.display()
    );
    Ok(dir)
}

struct Live {
    id: String,
    run: String,
    /// No further work may start.
    closed: AtomicBool,
    /// The remote directory and processes are gone.
    gone: AtomicBool,
}

impl Live {
    fn dir(&self) -> String {
        format!("\"$HOME\"/.cache/tetrabench/ssh/{}/{}", self.run, self.id)
    }

    fn ensure_open(&self) -> Result<()> {
        ensure!(
            !self.closed.load(Ordering::SeqCst),
            "SSH sandbox {} is cancelled or destroyed",
            self.id
        );
        Ok(())
    }

    fn destroy_script(&self) -> String {
        format!(
            "{SWEEP}box={}\n[ ! -d \"$box\" ] || : > \"$box/dead\"\n\
             sweep TB_SANDBOX_ID={} || exit 1\ndiscard \"$box\" || exit 1\n\
             rmdir \"${{box%/*}}\" 2>/dev/null\nexit 0",
            self.dir(),
            self.id
        )
    }

    fn kill_script(&self, exec: &str) -> String {
        format!(
            "{SWEEP}box={}\n[ ! -d \"$box\" ] || : > \"$box/dead.{exec}\"\nsweep TB_EXEC_ID={exec}",
            self.dir()
        )
    }

    /// Runs `script` with the cleanup markers in the environment of its first process.
    fn marked(&self, exec: &str, shell_args: &str) -> String {
        format!(
            "exec env TB_SANDBOX_RUN={} TB_SANDBOX_ID={} TB_EXEC_ID={exec} sh {shell_args}",
            self.run, self.id
        )
    }
}

#[derive(Default)]
struct Connection {
    users: usize,
    idle_since: Option<Instant>,
}

/// One session on a shared connection.
struct Session<'a> {
    core: &'a Core,
    connection: usize,
    /// Cleared when the connection failed, so the next session logs in again.
    up: bool,
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        let mut connections = self.core.connections();
        let connection = &mut connections[self.connection];
        connection.users -= 1;
        connection.idle_since = self.up.then(Instant::now);
    }
}

struct Core {
    transport: Box<dyn Transport>,
    connections: Mutex<Vec<Connection>>,
    /// Serializes logins: sshd drops bursts of unauthenticated connections.
    connecting: tokio::sync::Mutex<()>,
    active: Mutex<HashMap<String, Arc<Live>>>,
}

impl Core {
    fn active(&self) -> MutexGuard<'_, HashMap<String, Arc<Live>>> {
        self.active.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn connections(&self) -> MutexGuard<'_, Vec<Connection>> {
        self.connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Reserves a session, logging in first if its connection may not be up.
    async fn session(&self) -> Result<Session<'_>> {
        let _one_at_a_time = self.connecting.lock().await;
        let mut session = {
            let mut connections = self.connections();
            let index = connections
                .iter()
                .position(|c| c.users < SESSIONS_PER_CONNECTION)
                .unwrap_or(connections.len());
            if index == connections.len() {
                connections.push(Connection::default());
            }
            let connection = &mut connections[index];
            let warm =
                connection.users > 0 || connection.idle_since.is_some_and(|at| at.elapsed() < WARM);
            connection.users += 1;
            Session {
                core: self,
                connection: index,
                up: warm,
            }
        };
        if !session.up {
            let login = self.spawn("exit 0", &session)?.wait_with_output();
            let out = tokio::time::timeout(CONTROL_TIMEOUT, login)
                .await
                .context("ssh login timed out")??;
            ensure!(
                out.status.success(),
                "ssh login failed: {}",
                tail(&out.stderr)
            );
            session.up = true;
        }
        Ok(session)
    }

    fn spawn(&self, remote: &str, session: &Session<'_>) -> Result<Child> {
        let mut cmd = self.transport.command(remote, false, session.connection)?;
        // Own process group: Ctrl-C must not take ssh down before remote cleanup runs.
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        tokio::process::Command::from(cmd)
            .kill_on_drop(true)
            .spawn()
            .context("start ssh")
    }

    /// Runs a short control script and returns its stdout.
    async fn control(&self, remote: &str, input: &[u8]) -> Result<String> {
        let mut session = self.session().await?;
        let mut child = self.spawn(remote, &session)?;
        let mut stdin = child.stdin.take().context("ssh stdin")?;
        let work = async {
            let feed = async move {
                // A broken pipe is explained by the exit status.
                let _ = stdin.write_all(input).await;
            };
            tokio::join!(feed, child.wait_with_output()).1
        };
        let out = tokio::time::timeout(CONTROL_TIMEOUT, work)
            .await
            .context("ssh control command timed out")??;
        session.up = out.status.code().is_some_and(|code| code != 255);
        ensure!(
            out.status.success(),
            "ssh control command failed ({}): {}",
            out.status,
            tail(&out.stderr)
        );
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Best-effort cleanup that needs no async runtime. The first ssh is spawned before
    /// returning, so it survives our own exit; retries only happen while we live.
    fn detach(self: &Arc<Self>, script: &str) {
        let remote = format!("exec sh -c {}", quote(script));
        let mut child = detached(self, &remote);
        let core = self.clone();
        std::thread::spawn(move || {
            for attempt in 1..=4 {
                match child.and_then(|mut child| Ok(child.wait()?)) {
                    Ok(status) if status.success() => return,
                    _ => std::thread::sleep(Duration::from_secs(attempt)),
                }
                child = detached(&core, &remote);
            }
            tracing::warn!("SSH sandbox cleanup failed; cancel the run to retry it");
        });
    }
}

fn detached(core: &Core, remote: &str) -> Result<std::process::Child> {
    Ok(core
        .transport
        .command(remote, false, 0)?
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?)
}

/// Kills one remote command unless it is known to have finished.
struct ExecGuard<'a> {
    core: &'a Arc<Core>,
    live: &'a Live,
    exec: String,
    armed: bool,
}

impl ExecGuard<'_> {
    async fn kill(&mut self) -> Result<()> {
        let script = self.live.kill_script(&self.exec);
        self.core
            .control(&format!("exec sh -c {}", quote(&script)), b"")
            .await?;
        self.armed = false;
        Ok(())
    }
}

impl Drop for ExecGuard<'_> {
    fn drop(&mut self) {
        if self.armed && !self.live.gone.load(Ordering::SeqCst) {
            self.core.detach(&self.live.kill_script(&self.exec));
        }
    }
}

/// Runs trials on a host reachable with the system `ssh` client and its configuration.
pub struct SshEngine {
    core: Arc<Core>,
}

impl SshEngine {
    /// `host` is any OpenSSH destination: an alias, `user@host`, or `ssh://user@host:port`.
    pub fn new(host: impl Into<String>) -> Self {
        Self::with_transport(Box::new(OpenSsh {
            host: host.into(),
            id: uuid::Uuid::new_v4().simple().to_string()[..16].into(),
            config: None,
        }))
    }

    fn with_transport(transport: Box<dyn Transport>) -> Self {
        Self {
            core: Arc::new(Core {
                transport,
                connections: Mutex::default(),
                connecting: tokio::sync::Mutex::default(),
                active: Mutex::default(),
            }),
        }
    }
}

#[async_trait]
impl SandboxEngine for SshEngine {
    fn kind(&self) -> &'static str {
        "ssh"
    }

    async fn health(&self) -> Result<EngineHealth> {
        if !self.core.transport.configured() {
            return Ok(EngineHealth {
                kind: self.kind().into(),
                configured: false,
                error: Some("Not configured — set TB_SSH_HOST=<user@host>".into()),
                ..Default::default()
            });
        }
        let script = "for t in tar grep cut env; do command -v $t >/dev/null || { echo \"missing $t\" >&2; exit 1; }; done\n\
                      [ -r /proc/self/environ ] || { echo 'remote host has no Linux /proc' >&2; exit 1; }\ntrue";
        let error = self
            .core
            .control(&format!("exec sh -c {}", quote(script)), b"")
            .await
            .err()
            .map(|e| format!("{e:#}"));
        Ok(EngineHealth {
            kind: self.kind().into(),
            configured: true,
            available: error.is_none(),
            error,
            active: self.core.active().len() as u64,
            pool: None,
            capabilities: ["streaming", "interactive", "copy", "network:public"]
                .map(String::from)
                .to_vec(),
        })
    }

    async fn prepare(&self, req: SandboxRequest) -> Result<Box<dyn SandboxHandle>> {
        req.validate()?;
        ensure!(
            req.network == NetworkPolicy::Public,
            "the ssh engine cannot restrict network access"
        );
        for mount in &req.mounts {
            ensure!(
                mount.read_only,
                "the ssh engine copies mounts, so {} must be read-only",
                mount.dst
            );
            components(&mount.dst)?;
        }
        exports(&req.env)?;
        let limits = limit_command(req.resources)?;

        let live = Arc::new(Live {
            id: format!("ssh-{}", uuid::Uuid::new_v4().simple()),
            run: run_key(&req.run_id),
            closed: AtomicBool::new(false),
            gone: AtomicBool::new(false),
        });
        self.core.active().insert(live.id.clone(), live.clone());
        // From here on, dropping the handle cleans up the remote side.
        let handle = SshHandle {
            core: self.core.clone(),
            live,
            env: req.env,
            resources: req.resources,
            limits,
            destroying: tokio::sync::Mutex::new(()),
        };
        handle.setup().await.context("prepare SSH sandbox")?;
        for mount in &req.mounts {
            handle
                .copy_in(&mount.src, &mount.dst)
                .await
                .with_context(|| format!("copy mount {}", mount.dst))?;
        }
        handle.live.ensure_open()?;
        Ok(Box::new(handle))
    }

    /// Also removes sandboxes left behind by an earlier process.
    async fn cancel_run(&self, run_id: &str) -> Result<CancelReport> {
        let run = run_key(run_id);
        let ours: Vec<_> = self
            .core
            .active()
            .values()
            .filter(|live| live.run == run)
            .cloned()
            .collect();
        for live in &ours {
            live.closed.store(true, Ordering::SeqCst);
        }
        let script = format!(
            "{SWEEP}run=\"$HOME\"/.cache/tetrabench/ssh/{run}\nremoved=0; bad=0\n\
             for d in \"$run\"/*; do [ ! -d \"$d\" ] || : > \"$d/dead\"; done\n\
             sweep TB_SANDBOX_RUN={run} || bad=1\n\
             for d in \"$run\"/*; do\n  [ -d \"$d\" ] || continue\n\
             if discard \"$d\"; then removed=$((removed+1)); else bad=1; fi\ndone\n\
             rmdir \"$run\" 2>/dev/null\necho \"tb-cancelled:$removed:$bad\"\nexit 0"
        );
        let mut report = CancelReport::default();
        match self
            .core
            .control(&format!("exec sh -c {}", quote(&script)), b"")
            .await
        {
            Ok(out) => {
                let parsed = out
                    .lines()
                    .rev()
                    .find_map(|line| line.strip_prefix("tb-cancelled:")?.split_once(':'))
                    .and_then(|(n, bad)| Some((n.parse().ok()?, bad == "0")));
                match parsed {
                    Some((n, true)) => {
                        report.cancelled = n;
                        let mut active = self.core.active();
                        for live in ours {
                            live.gone.store(true, Ordering::SeqCst);
                            active.remove(&live.id);
                        }
                    }
                    Some((n, false)) => {
                        report.cancelled = n;
                        report
                            .errors
                            .push("some remote processes or files could not be removed".into());
                    }
                    None => report.errors.push("unexpected ssh cancel output".into()),
                }
            }
            Err(error) => report.errors.push(format!("{error:#}")),
        }
        Ok(report)
    }
}

struct SshHandle {
    core: Arc<Core>,
    live: Arc<Live>,
    env: BTreeMap<String, String>,
    resources: ResourceLimits,
    /// Quoted `systemd-run` prefix, empty when no CPU or memory limit is set.
    limits: String,
    destroying: tokio::sync::Mutex<()>,
}

impl Drop for SshHandle {
    fn drop(&mut self) {
        self.live.closed.store(true, Ordering::SeqCst);
        if !self.live.gone.load(Ordering::SeqCst) {
            self.core.detach(&self.live.destroy_script());
        }
        self.core.active().remove(&self.live.id);
    }
}

impl SshHandle {
    fn guard(&self) -> Result<ExecGuard<'_>> {
        self.live.ensure_open()?;
        Ok(ExecGuard {
            core: &self.core,
            live: &self.live,
            exec: uuid::Uuid::new_v4().simple().to_string(),
            armed: true,
        })
    }

    async fn setup(&self) -> Result<()> {
        let mut script = format!(
            "set -eu\numask 077\n\
             case \"${{HOME:-}}\" in /*) ;; *) echo 'remote HOME is not absolute' >&2; exit 1;; esac\n\
             command -v tar >/dev/null || {{ echo 'remote host has no tar' >&2; exit 1; }}\n\
             grep -qzxF -- TB_SANDBOX_ID={} /proc/self/environ || {{ echo 'remote host cannot track processes through /proc' >&2; exit 1; }}\n\
             box={}\nmkdir -p \"$box/root/root\" \"$box/root/tmp\"\n",
            self.live.id,
            self.live.dir()
        );
        if !self.limits.is_empty() {
            // Prove the controllers are really applied; a scope is created even when they
            // are not delegated to the user.
            let mut probe =
                String::from("c=/sys/fs/cgroup$(grep ^0:: /proc/self/cgroup | cut -d: -f3)\n");
            for (set, file) in [
                (self.resources.cpu.is_some(), "cpu.max"),
                (self.resources.memory_mb.is_some(), "memory.max"),
            ] {
                if set {
                    probe.push_str(&format!(
                        "read -r v _ < \"$c/{file}\" && [ \"$v\" != max ] || exit 1\n"
                    ));
                }
            }
            script.push_str(&format!(
                "{} sh -c {} </dev/null || {{ echo 'remote host cannot enforce CPU or memory limits' >&2; exit 1; }}\n",
                self.limits,
                quote(&probe)
            ));
        }
        let mut guard = self.guard()?;
        let remote = self
            .live
            .marked(&guard.exec, &format!("-c {}", quote(&script)));
        self.core.control(&remote, b"").await?;
        guard.armed = false;
        Ok(())
    }

    /// Shell text that enters `workdir` and runs `argv` with the sandbox environment.
    /// Failures before the command starts exit 255 without leaving an `rc` file.
    fn command_script(
        &self,
        exec: &str,
        workdir: Option<&str>,
        environment: &str,
        command: &str,
    ) -> Result<String> {
        let rel = components(workdir.unwrap_or("/"))?.join("/");
        Ok(format!(
            "main() {{\nbox={}\n\
             if [ -e \"$box/dead\" ] || [ -e \"$box/dead.{exec}\" ]; then echo 'sandbox cancelled' >&2; exit 255; fi\n\
             cd -- \"$box/root/\"{} || exit 255\numask 022\n\
             export TB_SANDBOX_ROOT=\"$box/root\" HOME=\"$box/root/root\" TMPDIR=\"$box/root/tmp\"\n\
             {environment}{} {command}\nrc=$?\n\
             [ \"$rc\" -ne 255 ] || : > \"$box/rc.{exec}\"\nexit \"$rc\"\n}}\nmain\n",
            self.live.dir(),
            quote(&rel),
            if self.limits.is_empty() {
                "env"
            } else {
                &self.limits
            },
        ))
    }

    /// ssh reports its own failures as 255; tell them apart from a command's own 255.
    async fn confirm_255(&self, exec: &str, stderr: &[u8]) -> Result<()> {
        self.live.ensure_open()?;
        let script = format!("[ -e {}/rc.{exec} ]", self.live.dir());
        self.core
            .control(&format!("exec sh -c {}", quote(&script)), b"")
            .await
            .map(drop)
            .map_err(|_| anyhow!("ssh command did not complete: {}", tail(stderr)))
    }

    /// Runs a tar script with `body` driving its stdin and stdout.
    async fn transfer<T, F>(
        &self,
        script: &str,
        body: impl FnOnce(tokio::process::ChildStdin, tokio::process::ChildStdout) -> F,
    ) -> Result<T>
    where
        F: Future<Output = Result<T>>,
    {
        let mut guard = self.guard()?;
        let script = format!(
            "box={}\n[ ! -e \"$box/dead\" ] && [ ! -e \"$box/dead.{}\" ] || exit 1\n{script}",
            self.live.dir(),
            guard.exec
        );
        let remote = self
            .live
            .marked(&guard.exec, &format!("-c {}", quote(&script)));
        let mut session = self.core.session().await?;
        let mut child = self.core.spawn(&remote, &session)?;
        let stdin = child.stdin.take().context("ssh stdin")?;
        let stdout = child.stdout.take().context("ssh stdout")?;
        let stderr = child.stderr.take().context("ssh stderr")?;
        let mut errors = Vec::new();
        let work = async {
            tokio::join!(
                body(stdin, stdout),
                pump(stderr, true, &mut errors, None),
                child.wait()
            )
        };
        let limit = ExecRequest::default().timeout(self.resources);
        let Ok((moved, _, status)) = tokio::time::timeout(limit, work).await else {
            guard.kill().await.context("stop timed-out ssh copy")?;
            bail!("ssh copy timed out after {limit:?}");
        };
        let status = status?;
        // A lost connection (255) may leave tar running, so the guard stays armed.
        guard.armed = status.code().is_none_or(|code| code == 255);
        session.up = !guard.armed;
        drop(session);
        self.live.ensure_open()?;
        // The remote error explains a broken pipe better than the local one.
        ensure!(
            status.success(),
            "remote tar failed ({status}): {}",
            tail(&errors)
        );
        moved
    }
}

#[async_trait]
impl SandboxHandle for SshHandle {
    fn id(&self) -> &str {
        &self.live.id
    }

    async fn exec(&self, cmd: ExecRequest) -> Result<ExecOutput> {
        let started = Instant::now();
        let limit = cmd.timeout(self.resources);
        let argv = quote_argv(&cmd.argv)?;
        let mut guard = self.guard()?;
        // The script travels over stdin so environment secrets never appear in `ps`.
        let script = self.command_script(
            &guard.exec,
            cmd.workdir.as_deref(),
            &(exports(&self.env)? + &exports(&cmd.env)?),
            &format!("{argv} </dev/null"),
        )?;
        let mut session = self.core.session().await?;
        let mut child = self
            .core
            .spawn(&self.live.marked(&guard.exec, "-s"), &session)?;
        let mut stdin = child.stdin.take().context("ssh stdin")?;
        let stdout = child.stdout.take().context("ssh stdout")?;
        let stderr = child.stderr.take().context("ssh stderr")?;
        let mut out = ExecOutput::default();
        let work = async {
            let feed = async move {
                let _ = stdin.write_all(script.as_bytes()).await;
            };
            let (_, a, b, status) = tokio::join!(
                feed,
                pump(stdout, false, &mut out.stdout, cmd.stream.as_ref()),
                pump(stderr, true, &mut out.stderr, cmd.stream.as_ref()),
                child.wait()
            );
            a?;
            b?;
            status
        };
        match tokio::time::timeout(limit, work).await {
            Ok(status) => {
                let code = status?.code().context("local ssh client was killed")?;
                if code == 255 {
                    session.up = false;
                    drop(session);
                    self.confirm_255(&guard.exec, &out.stderr).await?;
                }
                self.live.ensure_open()?;
                guard.armed = false;
                out.exit_code = code;
            }
            Err(_) => {
                guard.kill().await.context("stop timed-out ssh command")?;
                self.live.ensure_open()?;
                out.exit_code = 124;
                out.timed_out = true;
            }
        }
        out.duration_ms = started.elapsed().as_millis() as u64;
        Ok(out)
    }

    /// A directory's contents are merged into `dst`; a file is written at `dst`, or inside
    /// it when `dst` ends in `/`.
    async fn copy_in(&self, src: &Path, dst_in_sandbox: &str) -> Result<()> {
        let mut dst = components(dst_in_sandbox)?;
        let src = src.to_path_buf();
        let meta = tokio::fs::metadata(&src)
            .await
            .with_context(|| format!("read {}", src.display()))?;
        ensure!(
            meta.is_dir() || meta.is_file(),
            "{} is not a file or directory",
            src.display()
        );
        let name = if meta.is_dir() {
            None
        } else if dst_in_sandbox.ends_with('/') || dst.is_empty() {
            Some(PathBuf::from(
                src.file_name().context("source has no name")?,
            ))
        } else {
            dst.pop().map(PathBuf::from)
        };
        let script = format!(
            "set -eu\numask 022\n{}exec tar -xpof - -C \"$p\"",
            walk(&dst, true)
        );
        self.transfer(&script, |mut stdin, stdout| async move {
            let (tx, mut rx) = mpsc::channel::<Vec<u8>>(4);
            let build = tokio::task::spawn_blocking(move || -> Result<()> {
                let mut tar =
                    tar::Builder::new(io::BufWriter::with_capacity(CHUNK, ChannelWriter(tx)));
                tar.follow_symlinks(false);
                match name {
                    None => tar.append_dir_all(".", &src)?,
                    // Resolved above, so a symlinked source file is sent as its target.
                    Some(name) => tar.append_file(name, &mut fs::File::open(&src)?)?,
                }
                tar.into_inner()?.flush()?;
                Ok(())
            });
            while let Some(chunk) = rx.recv().await {
                stdin.write_all(&chunk).await.context("send archive")?;
            }
            // On failure the archive has no end marker and must not look complete.
            build.await?.context("archive local files")?;
            stdin.shutdown().await?;
            drop(stdin);
            drop(stdout);
            Ok(())
        })
        .await
    }

    /// A directory is merged into `dst`; a file is written at `dst`, or inside it when `dst`
    /// is a directory. Nothing reaches `dst` unless the whole archive is safe and complete.
    async fn copy_out(&self, src_in_sandbox: &str, dst: &Path) -> Result<()> {
        let mut src = components(src_in_sandbox)?;
        let mut script = format!("set -eu\n{}", walk(&src, false));
        // The sandbox root is itself the directory `root` inside the box.
        let name = src.pop().unwrap_or("root").to_owned();
        script.push_str(&format!(
            "exec tar -cf - -C \"${{p%/*}}\" {}",
            quote(&format!("./{name}"))
        ));
        let dst = std::path::absolute(dst)?;
        let parent = dst
            .parent()
            .context("destination has no parent")?
            .to_path_buf();
        let staged = self
            .transfer(&script, |stdin, mut stdout| async move {
                drop(stdin);
                let (tx, rx) = mpsc::channel::<Vec<u8>>(4);
                let unpack = tokio::task::spawn_blocking(move || -> Result<tempfile::TempDir> {
                    fs::create_dir_all(&parent)?;
                    let staging = tempfile::Builder::new()
                        .prefix(".tb-ssh-")
                        .tempdir_in(&parent)?;
                    let mut reader = ChannelReader {
                        rx,
                        chunk: Vec::new(),
                        at: 0,
                    };
                    unpack(&mut reader, staging.path())?;
                    // Let the remote tar finish writing its padding.
                    io::copy(&mut reader, &mut io::sink())?;
                    Ok(staging)
                });
                loop {
                    let mut chunk = Vec::with_capacity(CHUNK);
                    if stdout.read_buf(&mut chunk).await? == 0 || tx.send(chunk).await.is_err() {
                        break;
                    }
                }
                drop(tx);
                drop(stdout);
                unpack.await?.context("unpack remote archive")
            })
            .await?;
        tokio::task::spawn_blocking(move || {
            let from = staged.path().join(&name);
            let dst = if !fs::symlink_metadata(&from)?.is_dir() && dst.is_dir() {
                dst.join(&name)
            } else {
                dst
            };
            install(&from, &dst)
        })
        .await?
    }

    async fn interactive_shell(&self, workdir: &str) -> Result<i32> {
        let mut guard = self.guard()?;
        let exec = guard.exec.clone();
        // stdin belongs to the terminal, so the environment goes ahead in a private file.
        let upload = format!("umask 077; exec cat > {}/env.{exec}", self.live.dir());
        self.core
            .control(
                &format!("exec sh -c {}", quote(&upload)),
                exports(&self.env)?.as_bytes(),
            )
            .await?;
        let script = self.command_script(
            &exec,
            Some(workdir),
            &format!(
                "shell=${{SHELL:-/bin/sh}}\n. \"$box/env.{exec}\"\nrm -f \"$box/env.{exec}\"\n"
            ),
            "\"$shell\"",
        )?;
        let remote = self.live.marked(&exec, &format!("-c {}", quote(&script)));
        let session = self.core.session().await?;
        let cmd = self
            .core
            .transport
            .command(&remote, true, session.connection)?;
        let status = tokio::process::Command::from(cmd)
            .kill_on_drop(true)
            .status()
            .await
            .context("start ssh")?;
        let code = status.code().context("local ssh client was killed")?;
        if code == 255 {
            self.confirm_255(&exec, b"connection lost").await?;
        }
        guard.armed = false;
        Ok(code)
    }

    async fn destroy(&self) -> Result<()> {
        self.live.closed.store(true, Ordering::SeqCst);
        let _one_at_a_time = self.destroying.lock().await;
        if self.live.gone.load(Ordering::SeqCst) {
            return Ok(());
        }
        let script = self.live.destroy_script();
        self.core
            .control(&format!("exec sh -c {}", quote(&script)), b"")
            .await
            .context("destroy SSH sandbox")?;
        self.live.gone.store(true, Ordering::SeqCst);
        self.core.active().remove(&self.live.id);
        Ok(())
    }
}

/// Fixed-length and shell-safe, so any run id maps to one remote directory name.
fn run_key(run_id: &str) -> String {
    hex::encode(&Sha256::digest(run_id.as_bytes())[..16])
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn quote_argv(argv: &[String]) -> Result<String> {
    let program = argv.first().context("empty command")?;
    // `env` would read these as an option or an assignment.
    ensure!(
        !program.is_empty() && !program.starts_with('-') && !program.contains('='),
        "invalid program name {program:?}"
    );
    ensure!(
        !argv.iter().any(|arg| arg.contains('\0')),
        "command contains a NUL byte"
    );
    Ok(argv
        .iter()
        .map(|arg| quote(arg))
        .collect::<Vec<_>>()
        .join(" "))
}

fn exports(env: &BTreeMap<String, String>) -> Result<String> {
    let mut script = String::new();
    for (key, value) in env {
        ensure!(
            key.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
            "invalid environment variable name {key:?}"
        );
        ensure!(
            !RESERVED_ENV.contains(&key.as_str()),
            "{key} is reserved by the ssh engine"
        );
        ensure!(!value.contains('\0'), "{key} contains a NUL byte");
        script.push_str(&format!("export {key}={}\n", quote(value)));
    }
    Ok(script)
}

fn limit_command(limits: ResourceLimits) -> Result<String> {
    let mut properties = String::new();
    if let Some(cpu) = limits.cpu {
        ensure!(cpu.is_finite() && cpu >= 0.01, "invalid CPU limit {cpu}");
        properties.push_str(&format!(" -p CPUQuota={}%", (cpu * 100.0).round() as u64));
    }
    if let Some(memory) = limits.memory_mb {
        ensure!(memory > 0, "invalid memory limit");
        properties.push_str(&format!(" -p MemoryMax={memory}M -p MemorySwapMax=0"));
    }
    if properties.is_empty() {
        return Ok(properties);
    }
    Ok(format!(
        "env XDG_RUNTIME_DIR=\"${{XDG_RUNTIME_DIR:-/run/user/$(id -u)}}\" systemd-run --user --scope --quiet --collect{properties} --"
    ))
}

/// Splits a sandbox path into components below the sandbox root.
fn components(path: &str) -> Result<Vec<&str>> {
    ensure!(!path.contains('\0'), "sandbox path contains a NUL byte");
    let parts: Vec<_> = path
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    ensure!(
        !parts.contains(&".."),
        "sandbox path {path:?} contains `..`"
    );
    Ok(parts)
}

/// Shell text that sets `$p` to the path, refusing symlinks that could lead out of the box.
fn walk(parts: &[&str], create: bool) -> String {
    let mut script = String::from("p=\"$box/root\"\n");
    for part in parts {
        script.push_str(&format!(
            "p=\"$p\"/{}\n[ ! -L \"$p\" ] || {{ echo \"refusing symlink $p\" >&2; exit 1; }}\n",
            quote(part)
        ));
        if create {
            script.push_str("[ -d \"$p\" ] || mkdir -- \"$p\"\n");
        }
    }
    script
}

fn tail(bytes: &[u8]) -> String {
    String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(2000)..])
        .trim()
        .to_owned()
}

async fn pump(
    mut from: impl AsyncRead + Unpin,
    stderr: bool,
    into: &mut Vec<u8>,
    stream: Option<&mpsc::Sender<StreamChunk>>,
) -> io::Result<()> {
    loop {
        let start = into.len();
        into.reserve(8 * 1024);
        if from.read_buf(into).await? == 0 {
            return Ok(());
        }
        if let Some(stream) = stream {
            // A receiver that went away only stops the live view.
            let _ = stream
                .send(StreamChunk {
                    stderr,
                    data: into[start..].to_vec(),
                })
                .await;
        }
    }
}

struct ChannelWriter(mpsc::Sender<Vec<u8>>);

impl Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .blocking_send(buf.to_vec())
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct ChannelReader {
    rx: mpsc::Receiver<Vec<u8>>,
    chunk: Vec<u8>,
    at: usize,
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.at == self.chunk.len() {
            match self.rx.blocking_recv() {
                Some(chunk) => (self.chunk, self.at) = (chunk, 0),
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.chunk.len() - self.at);
        buf[..n].copy_from_slice(&self.chunk[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// Unpacks an untrusted archive: files, directories, and links that stay inside `root`.
fn unpack(reader: impl Read, root: &Path) -> Result<()> {
    let mut archive = tar::Archive::new(reader);
    let mut modes = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let mut rel = PathBuf::new();
        for part in path.components() {
            match part {
                Component::Normal(part) => rel.push(part),
                Component::CurDir => {}
                _ => bail!("unsafe archive path {}", path.display()),
            }
        }
        let depth = rel.components().count();
        ensure!(depth > 0, "archive entry has no name");
        let mut at = root.to_path_buf();
        for part in rel.parent().into_iter().flat_map(Path::components) {
            at.push(part);
            match fs::symlink_metadata(&at) {
                Ok(meta) => ensure!(meta.is_dir(), "archive writes through {}", path.display()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir(&at)?,
                Err(e) => return Err(e.into()),
            }
        }
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            let dir = root.join(&rel);
            match fs::symlink_metadata(&dir) {
                Ok(meta) => ensure!(meta.is_dir(), "archive replaces {}", path.display()),
                Err(_) => fs::create_dir(&dir)?,
            }
            modes.push((dir, entry.header().mode()? & 0o777 | 0o700));
            continue;
        }
        if kind.is_symlink() {
            let target = entry
                .link_name()?
                .context("symlink without a target")?
                .into_owned();
            ensure!(
                link_stays_inside(&target, depth - 1),
                "symlink {} points outside the copied tree ({})",
                path.display(),
                target.display()
            );
        } else {
            ensure!(
                kind.is_file() || kind.is_hard_link(),
                "unsupported archive entry {}",
                path.display()
            );
        }
        // tar also checks that hard links resolve inside `root`, and drops setuid bits.
        ensure!(
            entry.unpack_in(root)?,
            "unsafe archive path {}",
            path.display()
        );
    }
    for (dir, mode) in modes {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// `..` is only allowed at the start: after a name it could step out of another symlink's
/// target. `depth` counts the real directories above the link, including the copied one.
fn link_stays_inside(target: &Path, depth: usize) -> bool {
    let mut ups = 0;
    let mut named = false;
    for part in target.components() {
        match part {
            Component::CurDir => {}
            Component::Normal(_) => named = true,
            Component::ParentDir if !named => ups += 1,
            _ => return false,
        }
    }
    // Depth 1 is the copied directory itself, which `..` must not leave.
    ups < depth
}

/// Moves a staged tree into place, merging directories and never following links in `to`
/// below its top level.
fn install(from: &Path, to: &Path) -> Result<()> {
    let from_dir = fs::symlink_metadata(from)?.is_dir();
    if from_dir && to.is_dir() {
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            let target = to.join(entry.file_name());
            if entry.file_type()?.is_dir()
                && fs::symlink_metadata(&target).is_ok_and(|meta| !meta.is_dir())
            {
                fs::remove_file(&target)?;
            }
            install(&entry.path(), &target)?;
        }
        return Ok(());
    }
    fs::rename(from, to).with_context(|| format!("write {}", to.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::MountSpec;

    /// Stands in for sshd: the "remote" command gets its own session and outlives the
    /// local client, exactly the case cleanup has to handle.
    struct Mock {
        home: PathBuf,
        shell: PathBuf,
        fail: Arc<AtomicBool>,
    }

    impl Transport for Mock {
        fn command(&self, remote: &str, _tty: bool, _: usize) -> Result<Command> {
            let mut cmd = Command::new("sh");
            if self.fail.load(Ordering::SeqCst) {
                cmd.args(["-c", "echo 'connection refused' >&2; exit 255"]);
                return Ok(cmd);
            }
            cmd.args([
                "-c",
                "exec 3<&0; setsid sh -c \"$1\" <&3 3<&- & exec 3<&- </dev/null; wait $!",
                "mock",
                remote,
            ])
            .env("HOME", &self.home)
            .env("SHELL", &self.shell);
            Ok(cmd)
        }
    }

    struct Rig {
        engine: SshEngine,
        home: tempfile::TempDir,
        fail: Arc<AtomicBool>,
        run: String,
    }

    fn rig() -> Rig {
        let home = tempfile::tempdir().unwrap();
        let shell = home.path().join("shell");
        fs::write(&shell, "#!/bin/sh\n[ \"$TOKEN\" = \"it's\" ] && exit 7\n").unwrap();
        fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).unwrap();
        let fail = Arc::new(AtomicBool::new(false));
        let engine = SshEngine::with_transport(Box::new(Mock {
            home: home.path().into(),
            shell,
            fail: fail.clone(),
        }));
        Rig {
            engine,
            home,
            fail,
            run: format!("run/../{}", uuid::Uuid::new_v4()),
        }
    }

    /// Cancellation is host-wide per run id, so concurrent tests need different ones.
    fn request(run: &str) -> SandboxRequest {
        SandboxRequest {
            run_id: run.into(),
            trial_id: "trial".into(),
            env: BTreeMap::from([("TOKEN".into(), "it's".into())]),
            ..Default::default()
        }
    }

    impl Rig {
        fn boxes(&self) -> usize {
            let run = self.run_dir();
            fs::read_dir(run).map_or(0, |entries| entries.count())
        }

        fn run_dir(&self) -> PathBuf {
            self.home
                .path()
                .join(".cache/tetrabench/ssh")
                .join(run_key(&self.run))
        }
    }

    fn marked(marker: &str) -> usize {
        fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|entry| fs::read(entry.path().join("environ")).ok())
            .filter(|env| env.split(|b| *b == 0).any(|v| v == marker.as_bytes()))
            .count()
    }

    async fn eventually(what: &str, check: impl Fn() -> bool) {
        for _ in 0..100 {
            if check() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("timed out waiting for {what}");
    }

    async fn round_trip(engine: &SshEngine, run: &str) {
        let sandbox = engine.prepare(request(run)).await.unwrap();
        let (tx, mut rx) = mpsc::channel(64);
        let mut cmd = ExecRequest::shell("printf \"$TOKEN $EXTRA\"; echo err >&2; exit 255");
        cmd.env.insert("EXTRA".into(), "a\n$b `c`".into());
        cmd.stream = Some(tx);
        let out = sandbox.exec(cmd).await.unwrap();
        assert_eq!(out.exit_code, 255);
        assert_eq!(out.stdout, b"it's a\n$b `c`");
        assert_eq!(out.stderr, b"err\n");
        let mut streamed = Vec::new();
        while let Some(chunk) = rx.recv().await {
            if !chunk.stderr {
                streamed.extend(chunk.data);
            }
        }
        assert_eq!(streamed, out.stdout);

        // More than sshd's default sessions per connection and pending logins.
        let many = (0..25).map(|_| sandbox.exec(ExecRequest::shell("sleep 1; echo hi")));
        for out in futures_util::future::join_all(many).await {
            assert_eq!(out.unwrap().stdout, b"hi\n");
        }

        let local = tempfile::tempdir().unwrap();
        let src = local.path().join("src");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("sub/big"), vec![7; 3_000_000]).unwrap();
        fs::write(src.join("key"), "k").unwrap();
        fs::set_permissions(src.join("key"), fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink("sub/big", src.join("link")).unwrap();
        sandbox.copy_in(&src, "/workspace").await.unwrap();
        sandbox
            .copy_in(&src.join("key"), "/workspace/it's/new")
            .await
            .unwrap();
        let mut cmd = ExecRequest::shell("stat -c %a key; cat \"it's/new\"; rm key");
        cmd.workdir = Some("/workspace".into());
        assert_eq!(sandbox.exec(cmd).await.unwrap().stdout, b"600\nk");

        let dst = local.path().join("out/tree");
        sandbox.copy_out("/workspace", &dst).await.unwrap();
        assert_eq!(fs::read(dst.join("link")).unwrap(), vec![7; 3_000_000]);
        assert!(!dst.join("key").exists());
        let file = local.path().join("file");
        sandbox
            .copy_out("/workspace/it's/new", &file)
            .await
            .unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"k");
        // Merging into an existing tree keeps unrelated files.
        fs::write(dst.join("mine"), "m").unwrap();
        sandbox.copy_out("/workspace", &dst).await.unwrap();
        assert!(dst.join("mine").exists() && dst.join("it's/new").exists());

        let mut cmd = ExecRequest::shell("echo partial; sleep 60 & sleep 60");
        cmd.timeout_secs = Some(1);
        let out = sandbox.exec(cmd).await.unwrap();
        assert!(out.timed_out && out.stdout == b"partial\n" && out.exit_code == 124);
        assert!(out.duration_ms < 15_000);

        sandbox.destroy().await.unwrap();
        sandbox.destroy().await.unwrap();
        assert!(sandbox.exec(ExecRequest::shell("true")).await.is_err());
        assert_eq!(engine.health().await.unwrap().active, 0);
    }

    #[tokio::test]
    async fn exec_copy_timeout_destroy() {
        let rig = rig();
        round_trip(&rig.engine, &rig.run).await;
        assert!(!rig.run_dir().exists());
    }

    /// `TB_SSH_TEST_HOST=host [TB_SSH_TEST_CONFIG=ssh_config] cargo test -- --ignored live_ssh`
    #[tokio::test]
    #[ignore = "needs an SSH host"]
    async fn live_ssh() {
        let engine = SshEngine::with_transport(Box::new(OpenSsh {
            host: std::env::var("TB_SSH_TEST_HOST").unwrap(),
            id: format!("test-{}", std::process::id()),
            config: std::env::var_os("TB_SSH_TEST_CONFIG").map(Into::into),
        }));
        let health = engine.health().await.unwrap();
        assert!(health.available, "{:?}", health.error);
        round_trip(&engine, &uuid::Uuid::new_v4().to_string()).await;
    }

    #[tokio::test]
    async fn timeout_and_dropped_exec_kill_remote_processes() {
        let rig = rig();
        let sandbox = rig.engine.prepare(request(&rig.run)).await.unwrap();
        let marker = format!("TB_SANDBOX_ID={}", sandbox.id());
        let script = "setsid sleep 60 & sleep 60";
        let mut cmd = ExecRequest::shell(script);
        cmd.timeout_secs = Some(1);
        assert!(sandbox.exec(cmd).await.unwrap().timed_out);
        assert_eq!(marked(&marker), 0);

        let exec = sandbox.exec(ExecRequest::shell(script));
        assert!(
            tokio::time::timeout(Duration::from_millis(500), exec)
                .await
                .is_err()
        );
        eventually("dropped exec to die", || marked(&marker) == 0).await;
        // The sandbox itself is still usable.
        let out = sandbox.exec(ExecRequest::shell("true")).await.unwrap();
        assert_eq!(out.exit_code, 0);
        sandbox.destroy().await.unwrap();
    }

    #[tokio::test]
    async fn drop_and_cancel_clean_up() {
        let rig = rig();
        let sandbox = rig.engine.prepare(request(&rig.run)).await.unwrap();
        let marker = format!("TB_SANDBOX_ID={}", sandbox.id());
        let background = "sleep 60 >/dev/null 2>&1 &";
        sandbox.exec(ExecRequest::shell(background)).await.unwrap();
        assert_eq!(marked(&marker), 1);
        drop(sandbox);
        eventually("dropped sandbox to vanish", || {
            marked(&marker) == 0 && rig.boxes() == 0
        })
        .await;

        let first = rig.engine.prepare(request(&rig.run)).await.unwrap();
        let _second = rig.engine.prepare(request(&rig.run)).await.unwrap();
        let mut other = request(&rig.run);
        other.run_id.push_str("-other");
        let other = rig.engine.prepare(other).await.unwrap();
        let (report, exec) = tokio::join!(
            async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                rig.engine.cancel_run(&rig.run).await.unwrap()
            },
            first.exec(ExecRequest::shell("sleep 60"))
        );
        assert_eq!((report.cancelled, report.errors.len()), (2, 0));
        assert!(exec.is_err());
        assert_eq!(rig.boxes(), 0);
        let out = other.exec(ExecRequest::shell("true")).await.unwrap();
        assert_eq!(out.exit_code, 0);
        other.destroy().await.unwrap();
    }

    #[tokio::test]
    async fn refuses_what_it_cannot_enforce() {
        let rig = rig();
        for network in [
            NetworkPolicy::None,
            NetworkPolicy::Allowlist(vec!["example.com".into()]),
        ] {
            let mut req = request(&rig.run);
            req.network = network;
            assert!(rig.engine.prepare(req).await.is_err());
        }
        let src = rig.home.path().join("mount");
        fs::write(&src, "m").unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o600)).unwrap();
        let mut mount = MountSpec {
            src,
            dst: "/opt/tool".into(),
            read_only: false,
            secret: false,
        };
        let mut req = request(&rig.run);
        req.mounts = vec![mount.clone()];
        assert!(rig.engine.prepare(req).await.is_err());
        assert!(!rig.run_dir().exists(), "refused before touching the host");

        mount.read_only = true;
        mount.secret = true;
        let mut req = request(&rig.run);
        req.mounts = vec![mount];
        let sandbox = rig.engine.prepare(req).await.unwrap();
        let out = sandbox
            .exec(ExecRequest::shell("cat opt/tool; stat -c %a opt/tool"))
            .await
            .unwrap();
        assert_eq!(out.stdout, b"m600\n");
        sandbox.destroy().await.unwrap();
    }

    #[tokio::test]
    async fn hostile_sandbox_paths_are_refused() {
        let rig = rig();
        let sandbox = rig.engine.prepare(request(&rig.run)).await.unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret"), "s").unwrap();
        let script = format!(
            "mkdir work; ln -s {0} escape; ln -s {0}/secret work/leak",
            outside.path().display()
        );
        sandbox.exec(ExecRequest::shell(&script)).await.unwrap();
        let dst = outside.path().join("dst");
        assert!(sandbox.copy_out("/escape/secret", &dst).await.is_err());
        assert!(sandbox.copy_out("/work", &dst).await.is_err());
        assert!(sandbox.copy_out("/../x", &dst).await.is_err());
        assert!(sandbox.copy_out("/missing", &dst).await.is_err());
        assert!(!dst.exists());
        let src = outside.path().join("secret");
        assert!(sandbox.copy_in(&src, "/escape/planted").await.is_err());
        assert!(!outside.path().join("planted").exists());
        sandbox.destroy().await.unwrap();
    }

    #[tokio::test]
    async fn transport_failures_are_errors() {
        let rig = rig();
        let sandbox = rig.engine.prepare(request(&rig.run)).await.unwrap();
        rig.fail.store(true, Ordering::SeqCst);
        let error = sandbox.exec(ExecRequest::shell("true")).await.unwrap_err();
        assert!(error.to_string().contains("connection refused"));
        assert!(sandbox.destroy().await.is_err());
        let health = rig.engine.health().await.unwrap();
        assert!(!health.available && health.active == 1);
        assert_eq!(
            rig.engine.cancel_run(&rig.run).await.unwrap().errors.len(),
            1
        );
        // A failed destroy can be retried.
        rig.fail.store(false, Ordering::SeqCst);
        sandbox.destroy().await.unwrap();
        assert_eq!(rig.boxes(), 0);
    }

    #[tokio::test]
    async fn interactive_shell_gets_environment_and_exit_code() {
        let rig = rig();
        let sandbox = rig.engine.prepare(request(&rig.run)).await.unwrap();
        assert_eq!(sandbox.interactive_shell("/").await.unwrap(), 7);
        sandbox.destroy().await.unwrap();
    }

    #[test]
    fn unpack_rejects_escapes() {
        assert!(link_stays_inside(Path::new("../a/b"), 2));
        assert!(!link_stays_inside(Path::new("../a"), 1));
        assert!(!link_stays_inside(Path::new("a/../b"), 5));
        assert!(!link_stays_inside(Path::new("/etc/passwd"), 5));

        for kind in [
            tar::EntryType::Symlink,
            tar::EntryType::Link,
            tar::EntryType::Fifo,
        ] {
            let mut tar = tar::Builder::new(Vec::new());
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(kind);
            header.set_size(0);
            header.set_mode(0o644);
            tar.append_link(&mut header, "root/x", "/etc/passwd")
                .unwrap();
            let bytes = tar.into_inner().unwrap();
            let dir = tempfile::tempdir().unwrap();
            assert!(unpack(&bytes[..], dir.path()).is_err(), "{kind:?}");
        }
    }

    #[test]
    fn openssh_arguments() {
        let ssh = |host: &str| OpenSsh {
            host: host.into(),
            id: uuid::Uuid::new_v4().simple().to_string()[..16].into(),
            config: None,
        };
        assert!(
            ssh("-oProxyCommand=evil")
                .command("true", false, 0)
                .is_err()
        );
        assert!(ssh("a b").command("true", false, 0).is_err());
        let cmd = ssh("user@gpu").command("true", false, 0).unwrap();
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy()).collect();
        assert!(args.iter().any(|a| a == "ControlMaster=auto"));
        assert!(args.iter().any(|a| a == "ControlPersist=60"));
        assert_eq!(args[args.len() - 3..], ["--", "user@gpu", "true"]);
    }

    #[test]
    fn rejects_bad_environment_and_programs() {
        let env = |k: &str| BTreeMap::from([(k.to_owned(), String::new())]);
        assert!(exports(&env("A;rm")).is_err());
        assert!(exports(&env("TB_SANDBOX_ID")).is_err());
        assert!(quote_argv(&[]).is_err());
        assert!(quote_argv(&["A=b".into()]).is_err());
    }
}
