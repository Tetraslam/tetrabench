use anyhow::{Result, ensure};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::os::unix::fs::MetadataExt;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
use tb_core::NetworkMode;
pub use tb_core::{EngineKind, PoolStats, TaskSpec};
use tokio::sync::mpsc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxPhase {
    #[default]
    Agent,
    Verifier,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkPolicy {
    #[default]
    Public,
    None,
    Allowlist(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MountSpec {
    pub src: PathBuf,
    pub dst: String,
    pub read_only: bool,
    /// A private 0600 file or 0700 directory of 0600 files, agent only.
    pub secret: bool,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct ResourceLimits {
    pub cpu: Option<f64>,
    pub memory_mb: Option<u64>,
    pub timeout_secs: Option<u64>,
}

#[derive(Clone, Default)]
pub struct SandboxRequest {
    pub run_id: String,
    pub trial_id: String,
    pub task: TaskSpec,
    pub phase: SandboxPhase,
    pub network: NetworkPolicy,
    pub mounts: Vec<MountSpec>,
    pub env: BTreeMap<String, String>,
    pub resources: ResourceLimits,
}

impl SandboxRequest {
    /// Build the two phases independently. Never derive a verifier request by
    /// cloning a populated agent request: it contains runtime-only bindings.
    pub fn new(
        run_id: impl Into<String>,
        trial_id: impl Into<String>,
        task: TaskSpec,
        phase: SandboxPhase,
    ) -> Self {
        let config = &task.config;
        let (environment, timeout, network, env) = match phase {
            SandboxPhase::Agent => {
                let agent = &config.agent;
                let env = &config.environment;
                let policy = match agent.network_mode.unwrap_or_else(|| env.network()) {
                    NetworkMode::Public => NetworkPolicy::Public,
                    NetworkMode::NoNetwork => NetworkPolicy::None,
                    NetworkMode::Allowlist => NetworkPolicy::Allowlist(
                        agent
                            .allowed_hosts
                            .as_ref()
                            .or(env.allowed_hosts.as_ref())
                            .cloned()
                            .unwrap_or_default(),
                    ),
                };
                (env, agent.timeout_sec, policy, env.env.clone())
            }
            SandboxPhase::Verifier => (
                config
                    .verifier_environment(None)
                    .unwrap_or(&config.environment),
                Some(config.verifier.timeout_sec),
                NetworkPolicy::None,
                config.verifier.env.clone(),
            ),
        };
        let resources = ResourceLimits {
            cpu: environment.cpus,
            memory_mb: environment.memory_mb,
            timeout_secs: timeout.map(|secs| secs.ceil() as u64),
        };
        Self {
            run_id: run_id.into(),
            trial_id: trial_id.into(),
            task,
            phase,
            network,
            env,
            resources,
            mounts: vec![],
        }
    }

    pub fn validate(&self) -> Result<()> {
        for id in [&self.run_id, &self.trial_id] {
            ensure!(
                !id.trim().is_empty() && !id.contains(char::is_control),
                "invalid run or trial id"
            );
        }
        if self.phase == SandboxPhase::Verifier {
            ensure!(
                self.network == NetworkPolicy::None,
                "verifiers require network=none"
            );
        }
        if let NetworkPolicy::Allowlist(hosts) = &self.network {
            ensure!(
                !hosts.is_empty() && hosts.iter().all(|h| !h.trim().is_empty()),
                "empty network allowlist"
            );
        }
        let limits = self.resources;
        ensure!(
            limits.cpu.is_none_or(|v| v.is_finite() && v > 0.0)
                && limits
                    .memory_mb
                    .is_none_or(|mb| mb > 0 && mb <= (i64::MAX as u64 >> 20))
                && limits.timeout_secs != Some(0),
            "invalid sandbox limits"
        );
        for (index, mount) in self.mounts.iter().enumerate() {
            let dst = Path::new(&mount.dst);
            ensure!(
                dst.is_absolute()
                    && dst.file_name().is_some()
                    && !mount.dst.contains('\0')
                    && !mount.dst.split('/').any(|part| part == ".."),
                "invalid mount destination"
            );
            ensure!(
                !self.mounts[..index]
                    .iter()
                    .any(|m| Path::new(&m.dst) == dst),
                "duplicate mount destination"
            );
            if mount.secret {
                ensure!(
                    self.phase == SandboxPhase::Agent && mount.read_only,
                    "secrets require a read-only agent mount"
                );
                validate_secret(&mount.src)?;
            }
        }
        Ok(())
    }
}

fn validate_secret(path: &Path) -> Result<()> {
    let metadata = path.symlink_metadata()?;
    let mode = metadata.mode() & 0o7777;
    if metadata.is_dir() {
        ensure!(mode == 0o700, "expected a private 0700 secret directory");
        for entry in path.read_dir()? {
            validate_secret(&entry?.path())?;
        }
    } else {
        ensure!(
            metadata.is_file() && mode == 0o600 && metadata.nlink() == 1,
            "expected a private 0600 regular secret file"
        );
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StreamChunk {
    pub stderr: bool,
    pub data: Vec<u8>,
}

#[derive(Clone, Default)]
pub struct ExecRequest {
    pub argv: Vec<String>,
    pub workdir: Option<String>,
    pub env: BTreeMap<String, String>,
    pub timeout_secs: Option<u64>,
    pub stream: Option<mpsc::Sender<StreamChunk>>,
}

impl ExecRequest {
    pub fn new(argv: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            argv: argv.into_iter().map(Into::into).collect(),
            ..Default::default()
        }
    }
    pub fn shell(script: &str) -> Self {
        Self::new(["sh", "-c", script])
    }
    pub fn timeout(&self, limits: ResourceLimits) -> std::time::Duration {
        std::time::Duration::from_secs(
            self.timeout_secs
                .into_iter()
                .chain(limits.timeout_secs)
                .min()
                .unwrap_or(900),
        )
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ExecOutput {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
    pub duration_ms: u64,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineHealth {
    pub kind: String,
    #[serde(default = "default_true")]
    pub configured: bool,
    pub available: bool,
    pub error: Option<String>,
    pub active: u64,
    pub pool: Option<PoolStats>,
    pub capabilities: Vec<String>,
}

impl Default for EngineHealth {
    fn default() -> Self {
        Self {
            kind: String::new(),
            configured: true,
            available: false,
            error: None,
            active: 0,
            pool: None,
            capabilities: vec![],
        }
    }
}

impl From<EngineHealth> for tb_core::EngineStatus {
    fn from(value: EngineHealth) -> Self {
        Self {
            kind: value.kind,
            configured: value.configured,
            available: value.available,
            error: value.error,
            active: value.active,
            pool: value.pool,
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CancelReport {
    pub cancelled: u64,
    pub errors: Vec<String>,
}

#[async_trait]
pub trait SandboxEngine: Send + Sync {
    fn kind(&self) -> &'static str;
    async fn health(&self) -> Result<EngineHealth>;
    async fn prepare(&self, req: SandboxRequest) -> Result<Box<dyn SandboxHandle>>;
    async fn cancel_run(&self, run_id: &str) -> Result<CancelReport>;
}

#[async_trait]
pub trait SandboxHandle: Send + Sync {
    fn id(&self) -> &str;
    async fn exec(&self, cmd: ExecRequest) -> Result<ExecOutput>;
    async fn copy_in(&self, src: &Path, dst_in_sandbox: &str) -> Result<()>;
    async fn copy_out(&self, src_in_sandbox: &str, dst: &Path) -> Result<()>;
    async fn git_diff(&self, workdir: &str) -> Result<String> {
        // Keep both staged and unstaged work (including new files) without
        // changing the agent's index. Empty repositories have no HEAD yet.
        let mut cmd = ExecRequest::shell(
            r#"set -eu
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
export GIT_INDEX_FILE="$tmp/index"
if git rev-parse --verify -q HEAD >/dev/null; then git read-tree HEAD; fi
git add -A -- .
git diff --cached --binary --no-ext-diff --no-textconv -- ."#,
        );
        cmd.workdir = Some(workdir.into());
        let out = self.exec(cmd).await?;
        ensure!(
            out.exit_code == 0 && !out.timed_out,
            "git diff failed ({})",
            out.exit_code
        );
        Ok(String::from_utf8(out.stdout)?)
    }
    async fn interactive_shell(&self, _workdir: &str) -> Result<i32> {
        anyhow::bail!("interactive shell unavailable for this engine")
    }
    async fn destroy(&self) -> Result<()>;
    /// Keep credential leases alive until the sandbox is physically gone.
    async fn destroy_and_wait(&self) -> Result<()> {
        self.destroy().await
    }
}
