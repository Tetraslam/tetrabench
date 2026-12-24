//! Native Docker engine: Engine API over the Unix socket, content-addressed
//! images, and single-use containers that can be booted ahead of their trial.

mod api;
mod archive;
mod image;
mod pool;
#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::future::join_all;
use http_body_util::BodyExt;
use hyper::{Method, body::Incoming};
use serde_json::{Value, json};
use tb_core::{HealthcheckConfig, PoolStats};
use tokio::sync::{RwLock, mpsc, watch};

use crate::traits::{
    CancelReport, EngineHealth, ExecOutput, ExecRequest, ResourceLimits, SandboxEngine,
    SandboxHandle, SandboxPhase, SandboxRequest, StreamChunk,
};
use api::{Api, Demux, full};
use pool::{Container, Key, WarmPool};

const LABEL_MANAGED: &str = "tetrabench.managed";
const LABEL_RUN: &str = "tetrabench.run_id";
const LABEL_TRIAL: &str = "tetrabench.trial_id";
const LABEL_PHASE: &str = "tetrabench.phase";

const DEFAULT_WARM_CAPACITY: usize = 16;
/// Output kept in memory per exec. More than this is a runaway process.
const MAX_OUTPUT: usize = 256 * 1024 * 1024;
const KILL_GRACE: Duration = Duration::from_secs(5);
const TIMEOUT_EXIT_CODE: i32 = 124;

/// Lets `cancel_run` interrupt preparation and wait out creations in flight.
#[derive(Default)]
struct RunGate {
    cancelled: watch::Sender<bool>,
    boots: RwLock<()>,
}

impl RunGate {
    async fn boot(self: Arc<Self>, api: Api, key: Key) -> Result<Container> {
        // Detached, so a dropped caller cannot orphan a half-created container:
        // the unclaimed result is dropped, which removes it.
        tokio::spawn(async move {
            let _boot = self.boots.read().await;
            ensure!(!*self.cancelled.borrow(), "run cancelled");
            Container::boot(&api, &key).await
        })
        .await?
    }

    async fn until_cancelled<T>(&self, work: impl Future<Output = Result<T>>) -> Result<T> {
        let mut cancelled = self.cancelled.subscribe();
        tokio::select! {
            biased;
            _ = cancelled.wait_for(|c| *c) => bail!("run cancelled"),
            result = work => result,
        }
    }
}

struct Inner {
    api: Api,
    images: image::Images,
    pool: WarmPool,
    runs: Mutex<HashMap<String, Arc<RunGate>>>,
    busy: AtomicU64,
}

impl Inner {
    fn gate(&self, run_id: &str) -> Arc<RunGate> {
        let mut runs = self.runs.lock().expect("run gates");
        runs.retain(|_, gate| Arc::strong_count(gate) > 1);
        runs.entry(run_id.to_owned()).or_default().clone()
    }

    async fn key(&self, req: &SandboxRequest) -> Result<Key> {
        // Reject unsupported requests before paying for an image build.
        Key::new(req, String::new())?;
        let build_timeout = Duration::try_from_secs_f64(image::environment(req).build_timeout_sec)
            .context("invalid build_timeout_sec")?;
        let image = self
            .images
            .ensure(&image::source(req)?, build_timeout)
            .await?;
        Key::new(req, image)
    }

    async fn checkout(&self, gate: &Arc<RunGate>, key: Key) -> Result<Container> {
        if let Some(slot) = self.pool.take(&key) {
            let warm = slot.lock().await.take();
            if let Some(container) = warm {
                if container.is_running().await? {
                    return Ok(container);
                }
                container.remove().await?;
            }
        }
        gate.clone().boot(self.api.clone(), key).await
    }

    async fn remove_all(&self, ids: &[String], report: &mut CancelReport) {
        for result in join_all(ids.iter().map(|id| self.api.remove(id))).await {
            match result {
                Ok(()) => report.cancelled += 1,
                Err(e) => report.errors.push(format!("{e:#}")),
            }
        }
    }

    async fn containers_of(&self, run_id: &str) -> Result<Vec<String>> {
        let filters = json!({"label": [
            format!("{LABEL_MANAGED}=true"),
            format!("{LABEL_RUN}={run_id}"),
        ]})
        .to_string();
        let path = format!(
            "/containers/json?all=1&filters={}",
            urlencoding::encode(&filters)
        );
        let found: Vec<Value> = self.api.json(Method::GET, &path, None).await?;
        Ok(found
            .iter()
            .filter_map(|c| c["Id"].as_str().map(str::to_owned))
            .collect())
    }
}

#[derive(Clone)]
pub struct DockerEngine {
    inner: Arc<Inner>,
}

impl Default for DockerEngine {
    /// Honors a `unix://` `DOCKER_HOST`, otherwise uses `/var/run/docker.sock`.
    fn default() -> Self {
        let socket = std::env::var("DOCKER_HOST")
            .ok()
            .and_then(|host| host.strip_prefix("unix://").map(PathBuf::from))
            .unwrap_or_else(|| "/var/run/docker.sock".into());
        Self::new(socket, DEFAULT_WARM_CAPACITY)
    }
}

impl DockerEngine {
    pub fn new(socket: impl Into<PathBuf>, warm_capacity: usize) -> Self {
        let api = Api::new(socket.into());
        Self {
            inner: Arc::new(Inner {
                images: image::Images::new(api.clone()),
                api,
                pool: WarmPool::new(warm_capacity),
                runs: Mutex::default(),
                busy: AtomicU64::new(0),
            }),
        }
    }

    /// Boots an idle container for exactly this request, so the matching
    /// `prepare` is a checkout. Call it for trials that are queued next.
    ///
    /// Returns `false` when the pool is full or the request is already warm.
    /// Unused containers go away with `cancel_run`, `shutdown`, or the engine.
    pub async fn warm(&self, req: &SandboxRequest) -> Result<bool> {
        req.validate()?;
        let inner = &self.inner;
        let gate = inner.gate(&req.run_id);
        gate.until_cancelled(async {
            let key = inner.key(req).await?;
            let Some(slot) = inner.pool.reserve(&key) else {
                return Ok(false);
            };
            // Undoes the reservation on failure or if this future is dropped.
            let mut reservation = Reservation {
                pool: &inner.pool,
                key: &key,
                slot: &slot,
                filled: false,
            };
            let mut idle = slot.lock().await;
            *idle = Some(gate.clone().boot(inner.api.clone(), key.clone()).await?);
            reservation.filled = true;
            Ok(true)
        })
        .await
    }

    /// Removes every idle container. Checked-out sandboxes are left alone.
    pub async fn shutdown(&self) -> Result<()> {
        let slots = self.inner.pool.drain(|_| true);
        let removals = slots.iter().map(|slot| async {
            match slot.lock().await.take() {
                Some(container) => container.remove().await,
                None => Ok(()),
            }
        });
        join_all(removals).await.into_iter().collect()
    }
}

struct Reservation<'a> {
    pool: &'a WarmPool,
    key: &'a Key,
    slot: &'a Arc<tokio::sync::Mutex<Option<Container>>>,
    filled: bool,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if !self.filled {
            self.pool.release(self.key, self.slot);
        }
    }
}

#[async_trait]
impl SandboxEngine for DockerEngine {
    fn kind(&self) -> &'static str {
        "docker"
    }

    async fn health(&self) -> Result<EngineHealth> {
        let version = self.inner.api.get("/version").await;
        let busy = self.inner.busy.load(Ordering::Relaxed);
        Ok(EngineHealth {
            kind: self.kind().into(),
            available: version.is_ok(),
            error: version.err().map(|e| format!("{e:#}")),
            active: busy,
            pool: Some(PoolStats {
                engine: self.kind().into(),
                idle: self.inner.pool.len() as u64,
                busy,
                capacity: self.inner.pool.capacity as u64,
            }),
            capabilities: [
                "dockerfile",
                "no-network",
                "mounts",
                "warm-pool",
                "gpu",
                "shell",
            ]
            .map(String::from)
            .into(),
        })
    }

    async fn prepare(&self, req: SandboxRequest) -> Result<Box<dyn SandboxHandle>> {
        req.validate()?;
        let inner = &self.inner;
        let gate = inner.gate(&req.run_id);
        let handle = gate
            .until_cancelled(async {
                let key = inner.key(&req).await?;
                let container = inner.checkout(&gate, key).await?;
                inner.busy.fetch_add(1, Ordering::Relaxed);
                let handle = DockerSandbox {
                    engine: inner.clone(),
                    container,
                    released: AtomicBool::new(false),
                    workdir: image::environment(&req).workdir.clone(),
                    env: req.env.clone(),
                    limits: req.resources,
                };
                if req.phase == SandboxPhase::Agent
                    && let Some(check) = &req.task.config.environment.healthcheck
                {
                    handle.wait_healthy(check).await?;
                }
                Ok(handle)
            })
            .await?;
        Ok(Box::new(handle))
    }

    /// Finds containers by label, so sandboxes orphaned by a crashed process go too.
    async fn cancel_run(&self, run_id: &str) -> Result<CancelReport> {
        ensure!(!run_id.trim().is_empty(), "empty run id");
        let inner = &self.inner;
        // Taking the gate out lets a later resume of this run start clean.
        let gate = inner.runs.lock().expect("run gates").remove(run_id);
        if let Some(gate) = &gate {
            gate.cancelled.send_replace(true);
            drop(gate.boots.write().await);
        }
        let mut report = CancelReport::default();
        let found = inner.containers_of(run_id).await?;
        inner.remove_all(&found, &mut report).await;
        inner.pool.drain(|key| key.run_id == run_id);
        for id in inner.containers_of(run_id).await? {
            report
                .errors
                .push(format!("container {id} survived cancel"));
        }
        Ok(report)
    }
}

struct DockerSandbox {
    engine: Arc<Inner>,
    container: Container,
    released: AtomicBool,
    workdir: Option<String>,
    /// Applied per exec: container config would expose it to `docker inspect`.
    env: BTreeMap<String, String>,
    limits: ResourceLimits,
}

impl DockerSandbox {
    fn api(&self) -> &Api {
        &self.engine.api
    }

    fn release(&self) {
        if !self.released.swap(true, Ordering::AcqRel) {
            self.engine.busy.fetch_sub(1, Ordering::Relaxed);
        }
    }

    async fn start_exec(&self, spec: &Value) -> Result<(String, Incoming)> {
        let path = format!("/containers/{}/exec", self.container.id);
        let created: Value = self.api().json(Method::POST, &path, Some(spec)).await?;
        let id = created["Id"].as_str().context("exec has no Id")?.to_owned();
        let start = json!({"Detach": false, "Tty": false}).to_string();
        // Without stdin there is no need to hijack: the reply body is the stream.
        let response = self
            .api()
            .send(
                Method::POST,
                &format!("/exec/{id}/start"),
                "application/json",
                full(start.into_bytes()),
            )
            .await?;
        Ok((id, response.into_body()))
    }

    async fn exit_code(&self, exec: &str) -> Result<i32> {
        for _ in 0..200 {
            let state = self.api().get(&format!("/exec/{exec}/json")).await?;
            if state["Running"] == false
                && let Some(code) = state["ExitCode"].as_i64()
            {
                return Ok(code as i32);
            }
            // Output can close slightly before the exit is recorded.
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        bail!("exec {exec} closed its output but never exited")
    }

    /// Kills every process except PID 1, which keeps the filesystem reachable.
    /// Falls back to stopping the container when it cannot fork any more.
    async fn kill_processes(&self) -> Result<()> {
        let spec = json!({
            "AttachStdout": true,
            "AttachStderr": true,
            "User": "0",
            "Cmd": ["/bin/sh", "-c", "kill -9 -1"],
        });
        let killed = tokio::time::timeout(KILL_GRACE, async {
            let (id, mut body) = self.start_exec(&spec).await?;
            while let Some(frame) = body.frame().await {
                frame?;
            }
            self.exit_code(&id).await
        })
        .await;
        if !matches!(killed, Ok(Ok(0))) {
            let path = format!("/containers/{}/kill", self.container.id);
            self.api().call(Method::POST, &path, None).await?;
        }
        Ok(())
    }

    async fn wait_healthy(&self, check: &HealthcheckConfig) -> Result<()> {
        let started = Instant::now();
        let mut failures = 0;
        loop {
            let mut cmd = ExecRequest::shell(&check.command);
            cmd.timeout_secs = Some(check.timeout_sec.ceil().max(1.0) as u64);
            let out = self.exec(cmd).await?;
            if out.exit_code == 0 {
                return Ok(());
            }
            let starting = started.elapsed().as_secs_f64() < check.start_period_sec;
            if !starting {
                failures += 1;
                ensure!(
                    failures < check.retries.max(1),
                    "environment healthcheck failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            let pause = if starting {
                check.start_interval_sec
            } else {
                check.interval_sec
            };
            tokio::time::sleep(Duration::try_from_secs_f64(pause)?).await;
        }
    }
}

/// Collects demultiplexed output while forwarding it as it arrives.
struct Output {
    demux: Demux,
    result: ExecOutput,
    stream: Option<mpsc::Sender<StreamChunk>>,
}

impl Output {
    async fn pump(&mut self, body: &mut Incoming) -> Result<()> {
        while let Some(frame) = body.frame().await {
            if let Ok(data) = frame?.into_data() {
                self.accept(data).await?;
            }
        }
        Ok(())
    }

    async fn accept(&mut self, data: Bytes) -> Result<()> {
        self.demux.push(&data);
        while let Some((stderr, data)) = self.demux.next()? {
            let kept = self.result.stdout.len() + self.result.stderr.len();
            ensure!(
                kept + data.len() <= MAX_OUTPUT,
                "command wrote more than {MAX_OUTPUT} bytes of output"
            );
            if stderr {
                self.result.stderr.extend_from_slice(&data);
            } else {
                self.result.stdout.extend_from_slice(&data);
            }
            if let Some(stream) = &self.stream {
                let data = data.to_vec();
                if stream.send(StreamChunk { stderr, data }).await.is_err() {
                    self.stream = None;
                }
            }
        }
        Ok(())
    }
}

#[async_trait]
impl SandboxHandle for DockerSandbox {
    fn id(&self) -> &str {
        &self.container.id
    }

    /// On timeout every process in the sandbox is killed, including ones started
    /// by earlier or concurrent execs, so nothing outlives its budget.
    async fn exec(&self, cmd: ExecRequest) -> Result<ExecOutput> {
        ensure!(!cmd.argv.is_empty(), "empty command");
        let started = Instant::now();
        let deadline = tokio::time::Instant::now() + cmd.timeout(self.limits);
        let mut env = self.env.clone();
        env.extend(cmd.env);
        let env: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let mut spec = json!({
            "AttachStdout": true,
            "AttachStderr": true,
            "Cmd": cmd.argv,
            "Env": env,
        });
        if let Some(workdir) = cmd.workdir.as_ref().or(self.workdir.as_ref()) {
            spec["WorkingDir"] = json!(workdir);
        }
        let (id, mut body) = match tokio::time::timeout_at(deadline, self.start_exec(&spec)).await {
            Ok(result) => result?,
            Err(_) => {
                // No stream yet: the daemon might still be starting this exec.
                // Stop PID 1 as well, so it cannot start after the deadline.
                self.api()
                    .call(
                        Method::POST,
                        &format!("/containers/{}/kill", self.id()),
                        None,
                    )
                    .await?;
                return Ok(ExecOutput {
                    exit_code: TIMEOUT_EXIT_CODE,
                    timed_out: true,
                    duration_ms: started.elapsed().as_millis() as u64,
                    ..Default::default()
                });
            }
        };
        let mut output = Output {
            demux: Demux::default(),
            result: ExecOutput::default(),
            stream: cmd.stream,
        };
        let finish = async {
            output.pump(&mut body).await?;
            ensure!(output.demux.is_complete(), "exec output was cut short");
            self.exit_code(&id).await
        };
        match tokio::time::timeout_at(deadline, finish).await {
            Ok(Ok(code)) => output.result.exit_code = code,
            Ok(Err(error)) => {
                self.kill_processes().await?;
                return Err(error);
            }
            Err(_) => {
                self.kill_processes().await?;
                // A stalled listener must not hold up the final drain.
                output.stream = None;
                let _ = tokio::time::timeout(KILL_GRACE, output.pump(&mut body)).await;
                output.result.timed_out = true;
                output.result.exit_code = TIMEOUT_EXIT_CODE;
            }
        }
        output.result.duration_ms = started.elapsed().as_millis() as u64;
        Ok(output.result)
    }

    async fn copy_in(&self, src: &Path, dst_in_sandbox: &str) -> Result<()> {
        archive::copy_in(self.api(), &self.container.id, src, dst_in_sandbox).await
    }

    async fn copy_out(&self, src_in_sandbox: &str, dst: &Path) -> Result<()> {
        archive::copy_out(self.api(), &self.container.id, src_in_sandbox, dst).await
    }

    async fn interactive_shell(&self, workdir: &str) -> Result<i32> {
        let mut command = tokio::process::Command::new("docker");
        command
            .env("DOCKER_HOST", self.api().host())
            .env_remove("DOCKER_CONTEXT")
            .args(["exec", "-it", "-w", workdir]);
        // `-e NAME` reads the value from our environment, keeping it out of argv.
        for (name, value) in &self.env {
            if !name.starts_with("DOCKER_") && name != "PATH" && name != "HOME" {
                command.args(["-e", name]).env(name, value);
            }
        }
        let status = command
            .args([&self.container.id, "/bin/sh"])
            .status()
            .await?;
        Ok(status.code().unwrap_or(-1))
    }

    async fn destroy(&self) -> Result<()> {
        self.container.remove().await?;
        self.release();
        Ok(())
    }
}

impl Drop for DockerSandbox {
    fn drop(&mut self) {
        self.release();
    }
}
