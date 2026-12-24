//! Content-addressed images: a Dockerfile and its context hash to one local tag,
//! and `buildx` only runs when that tag is missing.

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use hyper::{Method, StatusCode};
use sha2::{Digest, Sha256};
use tb_core::{EnvironmentConfig, TaskOs};
use tokio::{io::AsyncReadExt, process::Command};
use walkdir::WalkDir;

use super::{
    LABEL_MANAGED,
    api::{Api, has_status},
};
use crate::traits::{SandboxPhase, SandboxRequest};

async fn cache_tag(dir: &Path) -> Result<String> {
    Ok(format!("tb-cache:{}", &digest(dir).await?[..16]))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Source {
    /// A directory with a `Dockerfile`.
    Context(PathBuf),
    /// An image reference, pulled when absent.
    Reference(String),
}

/// The environment settings that apply to this phase.
pub(super) fn environment(req: &SandboxRequest) -> &EnvironmentConfig {
    let config = &req.task.config;
    match req.phase {
        SandboxPhase::Verifier => config
            .verifier
            .environment
            .as_ref()
            .unwrap_or(&config.environment),
        SandboxPhase::Agent => &config.environment,
    }
}

/// Verifiers prefer their own image and fall back to a fresh copy of the task's.
pub(super) fn source(req: &SandboxRequest) -> Result<Source> {
    let config = &req.task.config;
    ensure!(
        environment(req).os == TaskOs::Linux,
        "docker engine only runs linux tasks"
    );
    let mut candidates = Vec::new();
    if req.phase == SandboxPhase::Verifier {
        let image = config
            .verifier
            .environment
            .as_ref()
            .and_then(|e| e.docker_image.clone());
        candidates.push((image, req.task.path.join("tests")));
    }
    candidates.push((
        config.environment.docker_image.clone(),
        req.task.path.join("environment"),
    ));
    for (image, dir) in candidates {
        for name in ["docker-compose.yaml", "docker-compose.yml"] {
            ensure!(
                !dir.join(name).exists(),
                "docker engine does not support compose tasks ({})",
                dir.join(name).display()
            );
        }
        if let Some(image) = image {
            return Ok(Source::Reference(image));
        }
        if dir.join("Dockerfile").is_file() {
            return Ok(Source::Context(dir));
        }
    }
    bail!(
        "task {} has neither docker_image nor environment/Dockerfile",
        req.task.id
    )
}

/// Hashes names, types, permissions and contents of everything in the context.
pub(super) fn context_digest(dir: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(b"tetrabench-docker-context-v1\0");
    let field = |hash: &mut Sha256, bytes: &[u8]| {
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    };
    for entry in WalkDir::new(dir).min_depth(1).sort_by_file_name() {
        let entry = entry?;
        let path = entry.path();
        let meta = entry.metadata()?;
        field(&mut hash, path.strip_prefix(dir)?.as_os_str().as_bytes());
        hash.update((meta.permissions().mode() & 0o7777).to_le_bytes());
        if meta.is_dir() {
            hash.update(b"d");
        } else if meta.is_symlink() {
            hash.update(b"l");
            field(&mut hash, fs::read_link(path)?.as_os_str().as_bytes());
        } else if meta.is_file() {
            hash.update(b"f");
            let mut inner = Sha256::new();
            io::copy(&mut fs::File::open(path)?, &mut inner)
                .with_context(|| format!("hash {}", path.display()))?;
            hash.update(inner.finalize());
        } else {
            bail!("unsupported file in build context: {}", path.display());
        }
    }
    Ok(hex::encode(hash.finalize()))
}

async fn digest(dir: &Path) -> Result<String> {
    let dir = dir.to_owned();
    tokio::task::spawn_blocking(move || context_digest(&dir)).await?
}

pub(super) struct Images {
    api: Api,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Image ID by tag, as last seen in the daemon.
    known: Mutex<HashMap<String, String>>,
}

impl Images {
    pub fn new(api: Api) -> Self {
        Self {
            api,
            locks: Mutex::default(),
            known: Mutex::default(),
        }
    }

    /// Returns the immutable image ID, building or pulling at most once per
    /// digest however many trials ask at the same time.
    pub async fn ensure(&self, source: &Source, timeout: Duration) -> Result<String> {
        let tag = match source {
            Source::Context(dir) => cache_tag(dir).await?,
            Source::Reference(name) => {
                ensure!(
                    !name.is_empty()
                        && !name.starts_with('-')
                        && !name.split('/').any(|part| matches!(part, "" | "." | ".."))
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b".-_/[]:@".contains(&b)),
                    "invalid docker_image {name:?}"
                );
                name.clone()
            }
        };
        // Content-addressed tags never move, and asking the daemon takes ~15 ms.
        if matches!(source, Source::Context(_))
            && let Some(id) = self.known.lock().expect("known images").get(&tag)
        {
            return Ok(id.clone());
        }
        if let Some(id) = self.lookup(&tag).await? {
            return Ok(id);
        }
        let lock = {
            let mut locks = self.locks.lock().expect("image locks");
            locks.retain(|_, lock| Arc::strong_count(lock) > 1);
            locks.entry(tag.clone()).or_default().clone()
        };
        let _building = lock.lock().await;
        if let Some(id) = self.lookup(&tag).await? {
            return Ok(id);
        }
        tokio::time::timeout(timeout, self.materialize(source, &tag))
            .await
            .with_context(|| format!("preparing image {tag} timed out"))??;
        self.lookup(&tag)
            .await?
            .with_context(|| format!("image {tag} is missing after a successful build"))
    }

    /// Drops an image that turned out to be gone, so the next `ensure` rebuilds it.
    pub fn forget(&self, id: &str) {
        let mut known = self.known.lock().expect("known images");
        known.retain(|_, seen| seen != id);
    }

    /// Distinct images seen since the engine started.
    pub fn len(&self) -> usize {
        let known = self.known.lock().expect("known images");
        known.values().collect::<HashSet<_>>().len()
    }

    async fn materialize(&self, source: &Source, tag: &str) -> Result<()> {
        let dir = match source {
            Source::Reference(name) => {
                return self.cli(&["pull", "--quiet", name], None).await;
            }
            Source::Context(dir) => dir,
        };
        // The default builder shares the daemon's image store and BuildKit cache.
        let label = format!("{LABEL_MANAGED}=true");
        let args = [
            "buildx",
            "build",
            "--builder=default",
            "--load",
            "--progress=plain",
            "--provenance=false",
            "--label",
            &label,
            "--tag",
            tag,
            ".",
        ];
        self.cli(&args, Some(dir)).await?;
        // An edit during the build would otherwise poison this digest for good.
        if tag != cache_tag(dir).await? {
            self.api
                .call(Method::DELETE, &format!("/images/{tag}"), None)
                .await?;
            bail!("{} changed while it was being built", dir.display());
        }
        Ok(())
    }

    async fn lookup(&self, tag: &str) -> Result<Option<String>> {
        match self.api.get(&format!("/images/{tag}/json")).await {
            Ok(image) => {
                let id = image["Id"].as_str().context("image has no Id")?.to_owned();
                let mut known = self.known.lock().expect("known images");
                known.insert(tag.to_owned(), id.clone());
                Ok(Some(id))
            }
            Err(e) if has_status(&e, StatusCode::NOT_FOUND) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn cli(&self, args: &[&str], dir: Option<&Path>) -> Result<()> {
        let mut command = Command::new("docker");
        command
            .args(args)
            .env("DOCKER_HOST", self.api.host())
            .env_remove("DOCKER_CONTEXT")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(dir) = dir {
            command.current_dir(dir);
        }
        let mut child = command.spawn().context("run the docker CLI")?;
        let mut stderr = child.stderr.take().context("docker stderr")?;
        let mut tail = Vec::new();
        let mut chunk = [0; 8192];
        loop {
            let read = stderr.read(&mut chunk).await?;
            if read == 0 {
                break;
            }
            tail.extend_from_slice(&chunk[..read]);
            if tail.len() > 64 * 1024 {
                tail.drain(..tail.len() - 8 * 1024);
            }
        }
        let status = child.wait().await?;
        let tail = &tail[tail.len().saturating_sub(8 * 1024)..];
        ensure!(
            status.success(),
            "docker {} failed ({status}):\n{}",
            args[0],
            String::from_utf8_lossy(tail).trim()
        );
        Ok(())
    }
}
