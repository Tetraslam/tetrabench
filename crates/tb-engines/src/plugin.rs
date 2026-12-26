//! Sandbox engine backed by an external program speaking JSON-RPC 2.0, one
//! message per line, over a persistent stdin/stdout pair.
//!
//! Requests (host to plugin), all answered with a result object:
//!
//! | method       | params                                                              | result |
//! |--------------|---------------------------------------------------------------------|--------|
//! | `health`     | `{}`                                                                | [`EngineHealth`] |
//! | `prepare`    | `sandbox_id run_id trial_id task phase network mounts env resources` | any |
//! | `exec`       | `sandbox_id argv workdir env timeout_ms`                            | `exit_code timed_out duration_ms` |
//! | `copy_in`    | `sandbox_id src dst`                                                | any |
//! | `copy_out`   | `sandbox_id src dst`                                                | any |
//! | `destroy`    | `sandbox_id`                                                        | any |
//! | `cancel_run` | `run_id`                                                            | [`CancelReport`] |
//!
//! Notifications: the plugin sends `exec.output {request_id, stream, data}` with
//! base64 `data` and `stream` of `stdout` or `stderr`, always before the matching
//! `exec` response. The host sends `cancel {request_id}` when it abandons a request.
//!
//! Plugins must serve requests concurrently, enforce `timeout_ms`, treat `destroy`
//! of an unknown or half-prepared sandbox as success, copy a file or directory to
//! exactly `dst`, and on stdin EOF destroy every sandbox and exit. Only protocol
//! messages may go to stdout. Stderr is discarded because it may hold credentials;
//! set `TB_PLUGIN_STDERR=1` to inherit it while debugging.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{Notify, mpsc, oneshot, watch},
    time::timeout,
};

use crate::traits::{
    CancelReport, EngineHealth, ExecOutput, ExecRequest, ResourceLimits, SandboxEngine,
    SandboxHandle, SandboxRequest, StreamChunk,
};

/// Source of the bundled Harbor bridge, for installs without a source checkout.
/// Write it to a file and pass `uv` with `["run", "--script", <file>]` to
/// [`PluginEngine::harbor`].
pub const HARBOR_BRIDGE: &str = include_str!("plugin/harbor_bridge.py");

const MAX_LINE: usize = 64 * 1024 * 1024;
const MAX_EXEC_OUTPUT: usize = 256 * 1024 * 1024;
/// Generous because a first `uv run --script` resolves and installs packages.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(120);
const COPY_TIMEOUT: Duration = Duration::from_secs(600);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(60);
const EXEC_GRACE: Duration = Duration::from_secs(5);
const CANCEL_GRACE: Duration = Duration::from_secs(2);
const EXIT_GRACE: Duration = Duration::from_secs(30);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Active {
    run_id: String,
    cancel: Arc<watch::Sender<bool>>,
}

type Registry = Arc<Mutex<HashMap<String, Active>>>;

/// Runs sandboxes through an external plugin, started on first use and restarted
/// on the next `health` or `prepare` if it exits.
pub struct PluginEngine {
    program: PathBuf,
    fallback: bool,
    args: Vec<String>,
    harbor: bool,
    connection: tokio::sync::Mutex<Option<Arc<Connection>>>,
    active: Registry,
}

impl PluginEngine {
    pub fn new(program: impl Into<PathBuf>, args: Vec<String>) -> Self {
        let program = program.into();
        let fallback = program.as_os_str().is_empty();
        Self {
            program: if fallback {
                "tb-engine-plugin".into()
            } else {
                program
            },
            fallback,
            args,
            harbor: false,
            connection: tokio::sync::Mutex::new(None),
            active: Registry::default(),
        }
    }

    /// Uses a Harbor bridge: a plugin whose `health` reports the `harbor`
    /// capability. The upstream `harbor` binary is not one, since its CLI only runs
    /// whole trials; see [`HARBOR_BRIDGE`] for the adapter over its Python API.
    pub fn harbor(program: impl Into<PathBuf>, args: Vec<String>) -> Self {
        Self {
            harbor: true,
            ..Self::new(program, args)
        }
    }

    /// Returns the live connection, or starts the plugin and checks its health.
    async fn connect(&self) -> Result<Arc<Connection>> {
        let mut slot = self.connection.lock().await;
        if let Some(connection) = slot.as_ref().filter(|connection| connection.is_open()) {
            return Ok(connection.clone());
        }
        *slot = None;
        let connection = Arc::new(Connection::spawn(&self.program, &self.args)?);
        let health = self.query_health(&connection).await?;
        ensure!(
            health.available,
            "plugin is unavailable: {}",
            health.error.as_deref().unwrap_or("no reason given")
        );
        *slot = Some(connection.clone());
        Ok(connection)
    }

    async fn query_health(&self, connection: &Connection) -> Result<EngineHealth> {
        let value = connection
            .call("health", json!({}), HEALTH_TIMEOUT)
            .await
            .with_context(|| {
                format!("plugin {} failed its health check", self.program.display())
            })?;
        let mut health: EngineHealth =
            serde_json::from_value(value).context("plugin returned an invalid health result")?;
        ensure!(
            !self.harbor || health.capabilities.iter().any(|name| name == "harbor"),
            "{} is not a Harbor bridge: its health result lacks the `harbor` capability",
            self.program.display()
        );
        health.kind = self.kind().into();
        Ok(health)
    }
}

#[async_trait]
impl SandboxEngine for PluginEngine {
    fn kind(&self) -> &'static str {
        if self.harbor { "harbor" } else { "plugin" }
    }

    async fn health(&self) -> Result<EngineHealth> {
        let health = async {
            let connection = self.connect().await?;
            self.query_health(&connection).await
        };
        Ok(health.await.unwrap_or_else(|error| {
            let missing = self.fallback
                && !self.harbor
                && error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound);
            EngineHealth {
                kind: self.kind().into(),
                configured: !missing,
                available: false,
                error: Some(if missing {
                    "Not configured — set TB_ENGINE_PLUGIN=<path>".into()
                } else {
                    format!("{error:#}")
                }),
                active: lock(&self.active).len() as u64,
                ..EngineHealth::default()
            }
        }))
    }

    async fn prepare(&self, req: SandboxRequest) -> Result<Box<dyn SandboxHandle>> {
        req.validate()?;
        let build_secs = req.task.config.environment.build_timeout_sec;
        let limit = Duration::try_from_secs_f64(build_secs)
            .context("invalid environment build timeout")?
            + EXEC_GRACE;
        let id = format!("tb-{}", uuid::Uuid::now_v7().simple());
        let params = json!({
            "sandbox_id": id,
            "run_id": req.run_id,
            "trial_id": req.trial_id,
            "task": req.task,
            "phase": req.phase,
            "network": req.network,
            "mounts": req.mounts,
            "env": req.env,
            "resources": req.resources,
        });

        // Registered before connecting so cancel_run also reaches a slow startup.
        let cancel = Arc::new(watch::Sender::new(false));
        let registration = Registration {
            id: id.clone(),
            active: self.active.clone(),
        };
        lock(&self.active).insert(
            id.clone(),
            Active {
                run_id: req.run_id,
                cancel: cancel.clone(),
            },
        );
        let connection = or_cancelled(&cancel, self.connect()).await?;

        // From here on, dropping the handle destroys whatever the plugin started.
        let handle = PluginHandle {
            registration,
            connection,
            cancel,
            limits: req.resources,
            secrets: req.env.into_values().collect(),
            destroyed: AtomicBool::new(false),
            stuck: AtomicBool::new(false),
        };
        or_cancelled(
            &handle.cancel,
            handle.connection.call("prepare", params, limit),
        )
        .await
        .map_err(|error| redact(error, &handle.secrets))
        .context("plugin could not prepare the sandbox")?;
        Ok(Box::new(handle))
    }

    async fn cancel_run(&self, run_id: &str) -> Result<CancelReport> {
        let ids: Vec<String> = lock(&self.active)
            .iter()
            .filter(|(_, active)| active.run_id == run_id)
            .map(|(id, active)| {
                active.cancel.send_replace(true);
                id.clone()
            })
            .collect();
        // Never wait on `connect`, which may itself be blocked on a slow startup. A
        // sandbox can only exist once that has finished.
        let connection = match self.connection.try_lock() {
            Ok(slot) => slot.clone().filter(|connection| connection.is_open()),
            Err(_) => None,
        };
        let Some(connection) = connection else {
            return Ok(CancelReport {
                cancelled: ids.len() as u64,
                errors: Vec::new(),
            });
        };
        let report = connection
            .call("cancel_run", json!({ "run_id": run_id }), CLEANUP_TIMEOUT)
            .await
            .and_then(|value| Ok(serde_json::from_value::<CancelReport>(value)?));
        match report {
            Ok(mut report) => {
                report.cancelled = report.cancelled.max(ids.len() as u64);
                Ok(report)
            }
            Err(error) => {
                for id in &ids {
                    connection.send_destroy(id);
                }
                Ok(CancelReport {
                    cancelled: 0,
                    errors: vec![format!("{error:#}")],
                })
            }
        }
    }
}

async fn or_cancelled<T>(
    cancel: &watch::Sender<bool>,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    let mut cancelled = cancel.subscribe();
    tokio::select! {
        biased;
        _ = cancelled.wait_for(|cancelled| *cancelled) => bail!("run was cancelled"),
        result = work => result,
    }
}

/// Plugins may quote a failing command, so hide the env values we sent them.
fn redact(error: anyhow::Error, secrets: &[String]) -> anyhow::Error {
    let mut text = format!("{error:#}");
    for secret in secrets.iter().filter(|secret| secret.len() >= 4) {
        text = text.replace(secret.as_str(), "[redacted]");
    }
    anyhow!(text)
}

/// Removes a sandbox from the registry when its handle or prepare call ends.
struct Registration {
    id: String,
    active: Registry,
}

impl Drop for Registration {
    fn drop(&mut self) {
        lock(&self.active).remove(&self.id);
    }
}

struct PluginHandle {
    registration: Registration,
    connection: Arc<Connection>,
    cancel: Arc<watch::Sender<bool>>,
    limits: ResourceLimits,
    secrets: Vec<String>,
    destroyed: AtomicBool,
    /// A command ignored both its timeout and a cancel, so it may still be running.
    stuck: AtomicBool,
}

#[derive(Deserialize)]
struct ExecResult {
    exit_code: i32,
    #[serde(default)]
    timed_out: bool,
    duration_ms: Option<u64>,
}

impl PluginHandle {
    fn ensure_usable(&self) -> Result<()> {
        ensure!(
            !self.destroyed.load(Ordering::Acquire),
            "sandbox was destroyed"
        );
        Ok(())
    }

    async fn copy(&self, method: &str, src: &str, dst: &str) -> Result<()> {
        self.ensure_usable()?;
        let params = json!({ "sandbox_id": self.id(), "src": src, "dst": dst });
        or_cancelled(
            &self.cancel,
            self.connection.call(method, params, COPY_TIMEOUT),
        )
        .await
        .with_context(|| format!("plugin {method} from {src} to {dst} failed"))?;
        Ok(())
    }

    async fn run(&self, cmd: ExecRequest) -> Result<ExecOutput> {
        let limit = cmd.timeout(self.limits);
        let params = json!({
            "sandbox_id": self.id(),
            "argv": cmd.argv,
            "workdir": cmd.workdir,
            "env": cmd.env,
            "timeout_ms": u64::try_from(limit.as_millis()).unwrap_or(u64::MAX),
        });
        let started = Instant::now();
        let (sender, mut chunks) = mpsc::unbounded_channel();
        let mut call = self.connection.start("exec", params, Some(sender))?;
        let mut output = ExecOutput::default();
        let finished = timeout(limit.saturating_add(EXEC_GRACE), async {
            // The channel closes once the response arrives or the plugin exits.
            while let Some(chunk) = chunks.recv().await {
                let chunk: StreamChunk = chunk;
                if chunk.stderr {
                    output.stderr.extend_from_slice(&chunk.data);
                } else {
                    output.stdout.extend_from_slice(&chunk.data);
                }
                if let Some(stream) = &cmd.stream {
                    // A caller that stopped listening still gets the full output.
                    let _ = stream.send(chunk).await;
                }
            }
            call.wait().await
        })
        .await;
        let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match finished {
            Ok(value) => {
                let result: ExecResult = serde_json::from_value(value?)
                    .context("plugin returned an invalid exec result")?;
                output.exit_code = result.exit_code;
                output.timed_out = result.timed_out;
                output.duration_ms = result.duration_ms.unwrap_or(elapsed);
            }
            Err(_) => {
                call.cancel();
                if timeout(CANCEL_GRACE, call.wait()).await.is_err() {
                    self.stuck.store(true, Ordering::Release);
                }
                output.exit_code = 124;
                output.timed_out = true;
                output.duration_ms = elapsed;
            }
        }
        Ok(output)
    }
}

#[async_trait]
impl SandboxHandle for PluginHandle {
    fn id(&self) -> &str {
        &self.registration.id
    }

    async fn exec(&self, cmd: ExecRequest) -> Result<ExecOutput> {
        self.ensure_usable()?;
        ensure!(!cmd.argv.is_empty(), "exec needs a command");
        ensure!(
            !self.stuck.load(Ordering::Acquire),
            "an earlier command ignored its timeout and may still be running"
        );
        let mut secrets = self.secrets.clone();
        secrets.extend(cmd.env.values().cloned());
        or_cancelled(&self.cancel, self.run(cmd))
            .await
            .map_err(|error| redact(error, &secrets))
            .context("plugin exec failed")
    }

    async fn copy_in(&self, src: &Path, dst_in_sandbox: &str) -> Result<()> {
        self.copy("copy_in", &host_path(src)?, dst_in_sandbox).await
    }

    async fn copy_out(&self, src_in_sandbox: &str, dst: &Path) -> Result<()> {
        self.copy("copy_out", src_in_sandbox, &host_path(dst)?)
            .await
    }

    async fn destroy(&self) -> Result<()> {
        if self.destroyed.load(Ordering::Acquire) {
            return Ok(());
        }
        let params = json!({ "sandbox_id": self.id() });
        self.connection
            .call("destroy", params, CLEANUP_TIMEOUT)
            .await
            .context("plugin could not destroy the sandbox")?;
        self.destroyed.store(true, Ordering::Release);
        Ok(())
    }
}

impl Drop for PluginHandle {
    fn drop(&mut self) {
        if !self.destroyed.load(Ordering::Acquire) {
            self.connection.send_destroy(&self.registration.id);
        }
    }
}

/// The plugin has its own working directory, so it needs absolute paths.
fn host_path(path: &Path) -> Result<String> {
    std::path::absolute(path)?
        .into_os_string()
        .into_string()
        .map_err(|path| anyhow!("plugin paths must be UTF-8: {}", path.display()))
}

struct Pending {
    reply: oneshot::Sender<Result<Value>>,
    chunks: Option<mpsc::UnboundedSender<StreamChunk>>,
    received: usize,
}

#[derive(Default)]
struct Calls {
    pending: HashMap<u64, Pending>,
    closed: Option<String>,
}

#[derive(Default)]
struct Shared {
    calls: Mutex<Calls>,
    shutdown: Notify,
}

impl Shared {
    /// Fails every request in flight and all later ones.
    fn close(&self, reason: String) {
        let pending = {
            let mut calls = lock(&self.calls);
            calls.closed.get_or_insert_with(|| reason.clone());
            std::mem::take(&mut calls.pending)
        };
        for call in pending.into_values() {
            let _ = call.reply.send(Err(anyhow!(reason.clone())));
        }
        self.shutdown.notify_one();
    }
}

/// One plugin process. Dropping it closes stdin, which tells the plugin to clean
/// up and exit; its process group is killed if it does not.
struct Connection {
    outgoing: mpsc::UnboundedSender<Vec<u8>>,
    shared: Arc<Shared>,
    next_id: AtomicU64,
}

impl Connection {
    fn spawn(program: &Path, args: &[String]) -> Result<Self> {
        let inherit_stderr = std::env::var_os("TB_PLUGIN_STDERR").is_some_and(|value| value == "1");
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if inherit_stderr {
                Stdio::inherit()
            } else {
                Stdio::null()
            })
            .process_group(0)
            .spawn()
            .with_context(|| format!("could not start plugin {}", program.display()))?;
        let stdin = child.stdin.take().context("plugin stdin is missing")?;
        let stdout = child.stdout.take().context("plugin stdout is missing")?;
        let group = ProcessGroup::new(&child);
        let shared = Arc::new(Shared::default());
        let (outgoing, messages) = mpsc::unbounded_channel();
        tokio::spawn(write_messages(stdin, messages));
        tokio::spawn(read_messages(stdout, shared.clone(), outgoing.downgrade()));
        tokio::spawn(supervise(child, group, shared.clone()));
        Ok(Self {
            outgoing,
            shared,
            next_id: AtomicU64::new(1),
        })
    }

    fn is_open(&self) -> bool {
        lock(&self.shared.calls).closed.is_none()
    }

    fn start(
        &self,
        method: &str,
        params: Value,
        chunks: Option<mpsc::UnboundedSender<StreamChunk>>,
    ) -> Result<Call<'_>> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply, receiver) = oneshot::channel();
        {
            let mut calls = lock(&self.shared.calls);
            if let Some(reason) = &calls.closed {
                bail!("{reason}");
            }
            calls.pending.insert(
                id,
                Pending {
                    reply,
                    chunks,
                    received: 0,
                },
            );
        }
        send(
            &self.outgoing,
            &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
        );
        Ok(Call {
            connection: self,
            id,
            receiver,
        })
    }

    async fn call(&self, method: &str, params: Value, limit: Duration) -> Result<Value> {
        let mut call = self.start(method, params, None)?;
        timeout(limit, call.wait())
            .await
            .map_err(|_| anyhow!("plugin {method} timed out after {limit:?}"))?
    }

    /// Queues a destroy without waiting. Usable from `Drop`; the reply is ignored.
    fn send_destroy(&self, sandbox_id: &str) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let params = json!({ "sandbox_id": sandbox_id });
        send(
            &self.outgoing,
            &json!({ "jsonrpc": "2.0", "id": id, "method": "destroy", "params": params }),
        );
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.shared.close("plugin connection was closed".into());
    }
}

fn send(outgoing: &mpsc::UnboundedSender<Vec<u8>>, message: &Value) {
    let mut line = message.to_string().into_bytes();
    line.push(b'\n');
    // Fails only once the writer has stopped, and the reader reports that.
    let _ = outgoing.send(line);
}

fn cancel_message(id: u64) -> Value {
    json!({ "jsonrpc": "2.0", "method": "cancel", "params": { "request_id": id } })
}

/// A request in flight. Dropping it before the reply cancels it in the plugin.
struct Call<'a> {
    connection: &'a Connection,
    id: u64,
    receiver: oneshot::Receiver<Result<Value>>,
}

impl Call<'_> {
    async fn wait(&mut self) -> Result<Value> {
        (&mut self.receiver)
            .await
            .unwrap_or_else(|_| Err(anyhow!("plugin connection was closed")))
    }

    fn cancel(&self) {
        send(&self.connection.outgoing, &cancel_message(self.id));
    }
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        let abandoned = lock(&self.connection.shared.calls)
            .pending
            .remove(&self.id)
            .is_some();
        if abandoned {
            self.cancel();
        }
    }
}

async fn write_messages(mut stdin: ChildStdin, mut messages: mpsc::UnboundedReceiver<Vec<u8>>) {
    while let Some(line) = messages.recv().await {
        if stdin.write_all(&line).await.is_err() {
            return;
        }
    }
}

async fn read_messages(
    stdout: ChildStdout,
    shared: Arc<Shared>,
    outgoing: mpsc::WeakUnboundedSender<Vec<u8>>,
) {
    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    let reason = loop {
        line.clear();
        let mut limited = (&mut reader).take(MAX_LINE as u64 + 1);
        match limited.read_until(b'\n', &mut line).await {
            Ok(0) => break "plugin exited".into(),
            Ok(_) if line.len() > MAX_LINE => break "plugin sent an oversized message".into(),
            Ok(_) => {}
            Err(error) => break format!("could not read from the plugin: {error}"),
        }
        if let Err(error) = receive(&line, &shared, &outgoing) {
            break format!("plugin broke the protocol: {error:#}");
        }
    };
    shared.close(reason);
}

#[derive(Deserialize)]
struct Incoming {
    jsonrpc: String,
    id: Option<u64>,
    method: Option<String>,
    #[serde(default)]
    params: Value,
    #[serde(default)]
    result: Value,
    error: Option<RpcError>,
}

#[derive(Deserialize)]
struct RpcError {
    code: i64,
    message: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum StreamName {
    Stdout,
    Stderr,
}

#[derive(Deserialize)]
struct OutputParams {
    request_id: u64,
    stream: StreamName,
    data: String,
}

fn receive(
    line: &[u8],
    shared: &Shared,
    outgoing: &mpsc::WeakUnboundedSender<Vec<u8>>,
) -> Result<()> {
    // Serde errors can quote the input, which may hold secrets, so report only where.
    let message: Incoming = serde_json::from_slice(line)
        .map_err(|error| anyhow!("invalid JSON-RPC message at column {}", error.column()))?;
    ensure!(message.jsonrpc == "2.0", "expected JSON-RPC 2.0");
    match (message.method.as_deref(), message.id) {
        (Some("exec.output"), None) => {
            let output: OutputParams = serde_json::from_value(message.params)
                .map_err(|_| anyhow!("invalid exec.output params"))?;
            let data = STANDARD
                .decode(output.data)
                .map_err(|_| anyhow!("exec.output data is not base64"))?;
            let mut calls = lock(&shared.calls);
            // Output for an abandoned request is expected while it is cancelled.
            let Some(call) = calls.pending.get_mut(&output.request_id) else {
                return Ok(());
            };
            call.received += data.len();
            if call.received > MAX_EXEC_OUTPUT {
                if let Some(call) = calls.pending.remove(&output.request_id) {
                    let error = anyhow!("command wrote more than {MAX_EXEC_OUTPUT} bytes");
                    let _ = call.reply.send(Err(error));
                }
                if let Some(outgoing) = outgoing.upgrade() {
                    send(&outgoing, &cancel_message(output.request_id));
                }
            } else if let Some(chunks) = &call.chunks {
                let stderr = matches!(output.stream, StreamName::Stderr);
                let _ = chunks.send(StreamChunk { stderr, data });
            }
        }
        // Other notifications are left for later protocol additions.
        (Some(_), None) => {}
        (Some(_), Some(_)) => bail!("plugins cannot send requests"),
        (None, Some(id)) => {
            let call = lock(&shared.calls).pending.remove(&id);
            if let Some(call) = call {
                let _ = call.reply.send(match message.error {
                    Some(error) => Err(anyhow!("{} (code {})", error.message, error.code)),
                    None => Ok(message.result),
                });
            }
        }
        (None, None) => bail!("message has neither an id nor a method"),
    }
    Ok(())
}

/// Reaps the plugin, giving it time to clean up once its connection closes.
async fn supervise(mut child: Child, mut group: ProcessGroup, shared: Arc<Shared>) {
    let exited = tokio::select! {
        _ = child.wait() => true,
        () = shared.shutdown.notified() => timeout(EXIT_GRACE, child.wait()).await.is_ok(),
    };
    // Also after a clean exit: helpers it left behind must not outlive it.
    group.signal(libc::SIGKILL);
    if !exited {
        let _ = child.wait().await;
    }
    group.0 = None;
}

struct ProcessGroup(Option<libc::pid_t>);

impl ProcessGroup {
    fn new(child: &Child) -> Self {
        Self(child.id().and_then(|id| libc::pid_t::try_from(id).ok()))
    }

    fn signal(&mut self, signal: libc::c_int) {
        if let Some(group) = self.0 {
            // SAFETY: killpg takes no pointers. The group was created by our child.
            unsafe { libc::killpg(group, signal) };
        }
    }
}

/// Reached with a live group only if the runtime shuts down before `supervise`
/// finishes. SIGTERM lets the plugin still destroy its sandboxes.
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.signal(libc::SIGTERM);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Runs commands as host processes and records lifecycle calls in a log file.
    const FAKE: &str = r#"
import base64, json, os, shutil, signal, subprocess, sys, threading, time
log_path, mode = sys.argv[1], sys.argv[2]
guard, boxes, procs = threading.Lock(), {}, {}

def send(message):
    with guard:
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", **message}) + "\n")
        sys.stdout.flush()

def log(text):
    with guard, open(log_path, "a") as out:
        out.write(text + "\n")

def stop(proc):
    try: os.killpg(proc.pid, signal.SIGKILL)
    except ProcessLookupError: pass

def run(id, p):
    if p["argv"][0] == "crash": os._exit(3)
    if p["argv"][0] == "garbage":
        with guard: print("not json", flush=True)
        return None
    if p["argv"][0] == "fail": raise ValueError("bad command " + str(p["env"]))
    if p["argv"][0] == "ignore-timeout": time.sleep(3600)
    start, timed_out = time.monotonic(), []
    proc = subprocess.Popen(p["argv"], cwd=p["workdir"], env={**os.environ, **p["env"]},
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)
    procs[id] = (p["sandbox_id"], proc)
    def pump(pipe, name):
        while data := pipe.read1(65536):
            send({"method": "exec.output", "params": {"request_id": id, "stream": name,
                "data": base64.b64encode(data).decode()}})
    pumps = [threading.Thread(target=pump, args=a) for a in ((proc.stdout, "stdout"), (proc.stderr, "stderr"))]
    timer = threading.Timer(p["timeout_ms"] / 1000, lambda: (timed_out.append(1), stop(proc)))
    timer.start()
    for t in pumps: t.start()
    for t in pumps: t.join()
    code = proc.wait()
    timer.cancel()
    return {"exit_code": code, "timed_out": bool(timed_out), "duration_ms": int((time.monotonic() - start) * 1000)}

def copy(p):
    if os.path.isdir(p["src"]): shutil.copytree(p["src"], p["dst"], dirs_exist_ok=True)
    else: shutil.copyfile(p["src"], p["dst"])

def destroy(box):
    boxes.pop(box, None)
    for owner, proc in list(procs.values()):
        if owner == box: stop(proc)
    log("destroy " + box)

def handle(id, method, p):
    try:
        result = {}
        if method == "health":
            result = {"available": mode != "sick", "error": "no daemon" if mode == "sick" else None,
                "capabilities": ["harbor"] if mode == "harbor" else []}
        elif method == "prepare":
            log("prepare " + p["sandbox_id"])
            boxes[p["sandbox_id"]] = p["run_id"]
            if mode == "slow": time.sleep(3600)
        elif method == "exec":
            result = run(id, p)
            if result is None: return
        elif method in ("copy_in", "copy_out"): copy(p)
        elif method == "destroy": destroy(p["sandbox_id"])
        elif method == "cancel_run":
            ids = [b for b, r in boxes.items() if r == p["run_id"]]
            for box in ids: destroy(box)
            result = {"cancelled": len(ids)}
        send({"id": id, "result": result})
    except Exception as e:
        send({"id": id, "error": {"code": -32000, "message": str(e)}})

for line in sys.stdin:
    m = json.loads(line)
    if m["method"] == "cancel":
        log("cancel")
        if m["params"]["request_id"] in procs: stop(procs[m["params"]["request_id"]][1])
    else:
        threading.Thread(target=handle, args=(m["id"], m["method"], m["params"]), daemon=True).start()
time.sleep(0.1)
log("eof")
os._exit(0)
"#;

    struct Fixture {
        dir: tempfile::TempDir,
        engine: PluginEngine,
    }

    impl Fixture {
        fn new(mode: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("fake.py");
            fs::write(&script, FAKE).unwrap();
            let args = vec![
                script.to_str().unwrap().into(),
                dir.path().join("log").to_str().unwrap().into(),
                mode.into(),
            ];
            let engine = if mode == "harbor" {
                PluginEngine::harbor("python3", args)
            } else {
                PluginEngine::new("python3", args)
            };
            Self { dir, engine }
        }

        async fn sandbox(&self, run_id: &str) -> Box<dyn SandboxHandle> {
            self.engine.prepare(request(run_id)).await.unwrap()
        }

        async fn wait_for_log(&self, text: &str) {
            let path = self.dir.path().join("log");
            for _ in 0..500 {
                if fs::read_to_string(&path).is_ok_and(|log| log.contains(text)) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("{text:?} never reached the plugin log");
        }
    }

    fn request(run_id: &str) -> SandboxRequest {
        SandboxRequest {
            run_id: run_id.into(),
            trial_id: "trial".into(),
            env: [("TOKEN".to_owned(), "hunter2-secret".to_owned())].into(),
            ..SandboxRequest::default()
        }
    }

    #[tokio::test]
    async fn exec_streams_and_collects_output() {
        let fixture = Fixture::new("ok");
        let sandbox = fixture.sandbox("run").await;
        let (sender, mut stream) = mpsc::channel(1);
        let mut cmd =
            ExecRequest::shell("printf 'a\\377'; printf err >&2; sleep 0.3; printf b; exit 7");
        cmd.stream = Some(sender);
        let (output, streamed) = tokio::join!(sandbox.exec(cmd), async {
            let mut stdout = Vec::new();
            while let Some(chunk) = stream.recv().await {
                if !chunk.stderr {
                    stdout.push(chunk.data);
                }
            }
            stdout
        });
        let output = output.unwrap();
        assert_eq!((output.exit_code, output.timed_out), (7, false));
        assert_eq!(output.stdout, b"a\xffb");
        assert_eq!(output.stderr, b"err");
        assert_eq!(streamed, [b"a\xff".to_vec(), b"b".to_vec()]);
        sandbox.destroy().await.unwrap();
        sandbox.destroy().await.unwrap();
        assert!(sandbox.exec(ExecRequest::shell("true")).await.is_err());
    }

    #[tokio::test]
    async fn copies_files_both_ways() {
        let fixture = Fixture::new("ok");
        let sandbox = fixture.sandbox("run").await;
        let [src, inside, back] =
            ["src", "inside", "back"].map(|name| fixture.dir.path().join(name));
        fs::write(&src, b"\0data").unwrap();
        sandbox
            .copy_in(&src, inside.to_str().unwrap())
            .await
            .unwrap();
        sandbox
            .copy_out(inside.to_str().unwrap(), &back)
            .await
            .unwrap();
        assert_eq!(fs::read(back).unwrap(), b"\0data");
        assert!(sandbox.copy_out("/nonexistent", &src).await.is_err());
    }

    #[tokio::test]
    async fn plugin_enforces_timeouts() {
        let fixture = Fixture::new("ok");
        let sandbox = fixture.sandbox("run").await;
        let mut cmd = ExecRequest::shell("echo partial; sleep 60");
        cmd.timeout_secs = Some(1);
        let output = sandbox.exec(cmd).await.unwrap();
        assert!(output.timed_out);
        assert_eq!(output.stdout, b"partial\n");
        let next = sandbox.exec(ExecRequest::shell("true")).await.unwrap();
        assert_eq!(next.exit_code, 0);
    }

    #[tokio::test]
    async fn host_times_out_an_unresponsive_plugin() {
        let fixture = Fixture::new("ok");
        let sandbox = fixture.sandbox("run").await;
        let mut cmd = ExecRequest::new(["ignore-timeout"]);
        cmd.timeout_secs = Some(1);
        let output = sandbox.exec(cmd).await.unwrap();
        assert_eq!((output.exit_code, output.timed_out), (124, true));
        fixture.wait_for_log("cancel").await;
        assert!(sandbox.exec(ExecRequest::shell("true")).await.is_err());
    }

    #[tokio::test]
    async fn cancel_run_interrupts_only_that_run() {
        let fixture = Fixture::new("ok");
        let (first, second) = (fixture.sandbox("one").await, fixture.sandbox("two").await);
        let started = Instant::now();
        let (cancelled, survivor, report) = tokio::join!(
            first.exec(ExecRequest::shell("sleep 60")),
            second.exec(ExecRequest::shell("sleep 1; echo ok")),
            async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                fixture.engine.cancel_run("one").await.unwrap()
            }
        );
        assert!(format!("{:#}", cancelled.unwrap_err()).contains("cancelled"));
        assert_eq!(survivor.unwrap().stdout, b"ok\n");
        assert_eq!(report.cancelled, 1);
        assert!(started.elapsed() < Duration::from_secs(10));
        fixture
            .wait_for_log(&format!("destroy {}", first.id()))
            .await;
    }

    #[tokio::test]
    async fn cancel_and_drop_clean_up_a_pending_prepare() {
        let fixture = Fixture::new("slow");
        let (prepared, ()) = tokio::join!(fixture.engine.prepare(request("run")), async {
            fixture.wait_for_log("prepare").await;
            fixture.engine.cancel_run("run").await.unwrap();
        });
        assert!(prepared.is_err());
        fixture.wait_for_log("destroy").await;
        assert!(lock(&fixture.engine.active).is_empty());
    }

    #[tokio::test]
    async fn dropping_exec_handle_and_engine_cleans_up() {
        let fixture = Fixture::new("ok");
        let sandbox = fixture.sandbox("run").await;
        let exec = sandbox.exec(ExecRequest::shell("sleep 60"));
        assert!(timeout(Duration::from_millis(200), exec).await.is_err());
        fixture.wait_for_log("cancel").await;
        let id = sandbox.id().to_owned();
        drop(sandbox);
        fixture.wait_for_log(&format!("destroy {id}")).await;
        fixture.engine.connection.lock().await.take();
        fixture.wait_for_log("eof").await;
    }

    #[tokio::test]
    async fn recovers_after_a_crash_or_bad_output() {
        let fixture = Fixture::new("ok");
        for command in ["crash", "garbage"] {
            let sandbox = fixture.sandbox("run").await;
            assert!(sandbox.exec(ExecRequest::new([command])).await.is_err());
            assert!(sandbox.destroy().await.is_err());
        }
        assert!(fixture.engine.health().await.unwrap().available);
        fixture.sandbox("run").await.destroy().await.unwrap();
    }

    #[tokio::test]
    async fn errors_hide_env_values() {
        let fixture = Fixture::new("ok");
        let sandbox = fixture.sandbox("run").await;
        let mut cmd = ExecRequest::new(["fail"]);
        cmd.env.insert("KEY".into(), "hunter2-secret".into());
        let error = format!("{:#}", sandbox.exec(cmd).await.unwrap_err());
        assert!(
            error.contains("[redacted]") && !error.contains("hunter2"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn health_reports_failures() {
        let missing = PluginEngine::new("/nonexistent/plugin", Vec::new());
        let health = missing.health().await.unwrap();
        assert!(!health.available && health.configured);
        let mut fallback = PluginEngine::new("", Vec::new());
        fallback.program = "/nonexistent/plugin".into();
        let health = fallback.health().await.unwrap();
        assert!(!health.available && !health.configured);
        assert_eq!(
            health.error.as_deref(),
            Some("Not configured — set TB_ENGINE_PLUGIN=<path>")
        );
        let sick = Fixture::new("sick").engine.health().await.unwrap();
        assert!(sick.error.unwrap().contains("no daemon"));

        let mut fixture = Fixture::new("harbor");
        let health = fixture.engine.health().await.unwrap();
        assert!(health.configured);
        assert_eq!((health.kind.as_str(), health.available), ("harbor", true));
        // A plain plugin must not pass as a Harbor bridge.
        *fixture.engine.args.last_mut().unwrap() = "ok".into();
        fixture.engine.connection.lock().await.take();
        assert!(!fixture.engine.health().await.unwrap().available);
    }

    #[tokio::test]
    #[ignore = "needs uv, Docker, and network access to install Harbor"]
    async fn harbor_bridge_runs_a_real_task() {
        let dir = tempfile::tempdir().unwrap();
        let task = dir.path().join("tb-bridge-task");
        fs::create_dir_all(task.join("environment")).unwrap();
        fs::write(
            task.join("task.toml"),
            "[environment]\nworkdir = \"/srv\"\n",
        )
        .unwrap();
        fs::write(task.join("instruction.md"), "test").unwrap();
        fs::write(
            task.join("environment/Dockerfile"),
            "FROM ubuntu:24.04\nWORKDIR /srv\n",
        )
        .unwrap();
        let bridge = dir.path().join("bridge.py");
        fs::write(&bridge, HARBOR_BRIDGE).unwrap();
        let args = ["run", "--script", bridge.to_str().unwrap()].map(String::from);
        let engine = PluginEngine::harbor("uv", args.into());
        let mut req = request("run");
        req.task = tb_core::TaskSpec::load(&task).unwrap();
        let sandbox = engine.prepare(req).await.unwrap();

        let output = sandbox
            .exec(ExecRequest::shell("echo \"$TOKEN\"; pwd; exit 3"))
            .await
            .unwrap();
        assert_eq!(output.exit_code, 3);
        assert_eq!(output.stdout, b"hunter2-secret\n/srv\n");

        let back = dir.path().join("back");
        sandbox.copy_in(&task, "/opt/task").await.unwrap();
        sandbox.copy_in(&bridge, "/new/dir/file").await.unwrap();
        sandbox.copy_out("/new/dir/file", &back).await.unwrap();
        assert_eq!(fs::read_to_string(&back).unwrap(), HARBOR_BRIDGE);
        sandbox
            .copy_out("/opt/task", &dir.path().join("tree"))
            .await
            .unwrap();
        assert!(dir.path().join("tree/environment/Dockerfile").is_file());

        let mut cmd = ExecRequest::shell("echo partial; sleep 4242");
        cmd.timeout_secs = Some(2);
        let output = sandbox.exec(cmd).await.unwrap();
        assert!(output.timed_out);
        assert_eq!(output.stdout, b"partial\n");
        let ps = "cat /proc/[0-9]*/cmdline | tr '\\0' ' ' | grep -c 'sleep 424[2]'";
        let left = sandbox.exec(ExecRequest::shell(ps)).await.unwrap();
        assert_eq!(left.stdout, b"0\n");

        let (exec, report) = tokio::join!(sandbox.exec(ExecRequest::shell("sleep 60")), async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            engine.cancel_run("run").await.unwrap()
        });
        assert!(exec.is_err());
        assert_eq!((report.cancelled, report.errors.len()), (1, 0));
        let filter = format!("name={}", sandbox.id());
        let containers = std::process::Command::new("docker")
            .args(["ps", "-aq", "--filter", &filter])
            .output()
            .unwrap();
        assert!(containers.stdout.is_empty());
    }
}
