//! Crash-safe on-disk storage: a SHA-256 content-addressed blob store and the run directory
//! contract from SPEC 3.2, including the `metrics.jsonl` / `config.json` / `meta.json` files
//! read by `runs`.
//!
//! Every whole-file write goes through a synced temporary file in the destination directory
//! followed by a rename, so readers see the old contents or the new contents, never a mix.
//! `metrics.jsonl` is strictly append-only because `runs` tails it by byte offset.
//!
//! All functions block on disk I/O; async callers should use `spawn_blocking`.

use crate::run::{RunRecord, RunStatus, TrialRecord};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

const MAX_ID_LEN: usize = 200;
const COPY_BUF_LEN: usize = 128 * 1024;

type Result<T, E = StoreError> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("{}: {source}", path.display())]
    Json {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error(
        "invalid {kind} {value:?}: expected 1-200 of [A-Za-z0-9._@+=:,-], not starting with '.'"
    )]
    InvalidId { kind: &'static str, value: String },
    #[error("unsafe path {}", .0.display())]
    UnsafePath(PathBuf),
    #[error("invalid sha256 digest {0:?}")]
    InvalidDigest(String),
    #[error("blob {expected} is corrupt: contents hash to {actual}")]
    Corrupt { expected: Digest, actual: Digest },
    #[error("run {0} already exists")]
    RunExists(String),
    #[error("run {0} is already open for writing")]
    RunLocked(String),
    #[error("run {0} was created with a different spec")]
    SpecChanged(String),
    #[error("trial {0} has not reached a terminal status")]
    IncompleteTrial(String),
    #[error("{kind} mismatch: expected {expected:?}, got {actual:?}")]
    IdMismatch {
        kind: &'static str,
        expected: String,
        actual: String,
    },
}

trait IoContext<T> {
    fn at(self, path: &Path) -> Result<T>;
}

impl<T> IoContext<T> for io::Result<T> {
    fn at(self, path: &Path) -> Result<T> {
        self.map_err(|source| StoreError::Io {
            path: path.to_path_buf(),
            source,
        })
    }
}

impl<T> IoContext<T> for serde_json::Result<T> {
    fn at(self, path: &Path) -> Result<T> {
        self.map_err(|source| StoreError::Json {
            path: path.to_path_buf(),
            source,
        })
    }
}

// ---------------------------------------------------------------------------
// Atomic files
// ---------------------------------------------------------------------------

/// A temporary file that is deleted unless it is renamed into place.
struct TempFile {
    file: File,
    path: PathBuf,
    persisted: bool,
}

impl TempFile {
    fn new_in(dir: &Path) -> Result<Self> {
        let path = dir.join(format!(".tmp-{}", uuid::Uuid::new_v4().simple()));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .at(&path)?;
        Ok(Self {
            file,
            path,
            persisted: false,
        })
    }

    /// Sync, rename over `dest`, then sync the directory so the rename survives power loss.
    fn persist(mut self, dest: &Path) -> Result<()> {
        self.file.sync_all().at(&self.path)?;
        fs::rename(&self.path, dest).at(dest)?;
        self.persisted = true;
        sync_dir(parent_of(dest))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if !self.persisted {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn parent_of(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir).and_then(|d| d.sync_all()).at(dir)
}

fn create_dir_durable(dir: &Path) -> Result<()> {
    match fs::create_dir(dir) {
        Ok(()) => sync_dir(parent_of(dir)),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e).at(dir),
    }
}

fn create_dir_all_durable(dir: &Path) -> Result<()> {
    if dir.as_os_str().is_empty() || dir.is_dir() {
        return Ok(());
    }
    create_dir_all_durable(parent_of(dir))?;
    create_dir_durable(dir)
}

/// Create `base/rel` one component at a time, refusing to pass through symlinks below `base`.
fn create_dirs_no_symlinks(base: &Path, rel: &Path) -> Result<PathBuf> {
    let mut dir = base.to_path_buf();
    for part in rel.components() {
        dir.push(part);
        create_dir_durable(&dir)?;
        if !fs::symlink_metadata(&dir).at(&dir)?.is_dir() {
            return Err(StoreError::UnsafePath(dir));
        }
    }
    Ok(dir)
}

/// Atomically replace `path` with whatever `write` produces. If `write` fails, `path` is untouched.
/// The parent directory must exist.
pub fn atomic_write_with(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> Result<()> {
    let mut tmp = TempFile::new_in(parent_of(path))?;
    write(&mut tmp.file).at(path)?;
    tmp.persist(path)
}

/// Atomically replace `path` with `bytes`. The parent directory must exist.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    atomic_write_with(path, |f| f.write_all(bytes))
}

/// Atomically replace `path` with pretty-printed JSON. The parent directory must exist.
pub fn atomic_write_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(value).at(path)?;
    bytes.push(b'\n');
    atomic_write(path, &bytes)
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = fs::read(path).at(path)?;
    serde_json::from_slice(&bytes).at(path)
}

// ---------------------------------------------------------------------------
// Content-addressed store
// ---------------------------------------------------------------------------

/// A SHA-256 digest, written as 64 lowercase hex characters.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub struct Digest([u8; 32]);

impl Digest {
    pub fn of(bytes: &[u8]) -> Self {
        Self(Sha256::digest(bytes).into())
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Digest({self})")
    }
}

impl FromStr for Digest {
    type Err = StoreError;

    /// Accepts bare hex or an OCI-style `sha256:` prefix.
    fn from_str(s: &str) -> Result<Self> {
        let mut out = [0; 32];
        let digits = s.strip_prefix("sha256:").unwrap_or(s);
        hex::decode_to_slice(digits, &mut out)
            .map_err(|_| StoreError::InvalidDigest(s.to_string()))?;
        Ok(Self(out))
    }
}

impl From<Digest> for String {
    fn from(d: Digest) -> Self {
        d.to_string()
    }
}

impl TryFrom<String> for Digest {
    type Error = StoreError;

    fn try_from(s: String) -> Result<Self> {
        s.parse()
    }
}

/// Immutable blobs at `<root>/sha256/<first 2 hex>/<remaining 62 hex>`.
///
/// Safe for concurrent use by several threads and processes: writers of the same content race
/// to rename identical files.
#[derive(Debug, Clone)]
pub struct CasStore {
    root: PathBuf,
}

impl CasStore {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let store = Self { root: root.into() };
        create_dir_all_durable(&store.tmp_dir())?;
        create_dir_all_durable(&store.root.join("sha256"))?;
        Ok(store)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn tmp_dir(&self) -> PathBuf {
        self.root.join("tmp")
    }

    /// Where the blob lives, whether or not it is present.
    pub fn path_for(&self, digest: &Digest) -> PathBuf {
        let hex = digest.to_string();
        self.root.join("sha256").join(&hex[..2]).join(&hex[2..])
    }

    pub fn contains(&self, digest: &Digest) -> bool {
        fs::symlink_metadata(self.path_for(digest)).is_ok_and(|m| m.is_file())
    }

    pub fn put_bytes(&self, bytes: &[u8]) -> Result<Digest> {
        let digest = Digest::of(bytes);
        if !self.has_len(&digest, bytes.len() as u64) {
            let mut tmp = TempFile::new_in(&self.tmp_dir())?;
            tmp.file.write_all(bytes).at(&tmp.path)?;
            self.commit(tmp, &digest)?;
        }
        Ok(digest)
    }

    /// Stream a blob in without holding it in memory. A failed read leaves nothing behind.
    pub fn put_reader(&self, mut reader: impl Read) -> Result<Digest> {
        let mut tmp = TempFile::new_in(&self.tmp_dir())?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0; COPY_BUF_LEN];
        let mut len = 0;
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e).at(&tmp.path),
            };
            hasher.update(&buf[..n]);
            tmp.file.write_all(&buf[..n]).at(&tmp.path)?;
            len += n as u64;
        }
        let digest = Digest(hasher.finalize().into());
        if !self.has_len(&digest, len) {
            self.commit(tmp, &digest)?;
        }
        Ok(digest)
    }

    pub fn put_file(&self, path: &Path) -> Result<Digest> {
        self.put_reader(File::open(path).at(path)?)
    }

    /// Read a blob and verify it against its digest.
    pub fn get(&self, digest: &Digest) -> Result<Vec<u8>> {
        let path = self.path_for(digest);
        let bytes = fs::read(&path).at(&path)?;
        let actual = Digest::of(&bytes);
        if actual != *digest {
            return Err(StoreError::Corrupt {
                expected: *digest,
                actual,
            });
        }
        Ok(bytes)
    }

    /// Open a blob for streaming. The contents are not verified.
    pub fn open_blob(&self, digest: &Digest) -> Result<File> {
        let path = self.path_for(digest);
        File::open(&path).at(&path)
    }

    /// Remove a blob. Returns whether it was present.
    pub fn remove(&self, digest: &Digest) -> Result<bool> {
        let path = self.path_for(digest);
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e).at(&path),
        }
    }

    /// Delete temporary files left by killed writers. `min_age` must exceed the longest
    /// plausible upload, since a live writer's file looks the same as an abandoned one.
    pub fn sweep_temps(&self, min_age: Duration) -> Result<usize> {
        let dir = self.tmp_dir();
        let now = SystemTime::now();
        let mut removed = 0;
        for entry in fs::read_dir(&dir).at(&dir)? {
            let path = entry.at(&dir)?.path();
            // A file that vanishes here was just committed or cleaned up by its writer.
            let Ok(modified) = fs::symlink_metadata(&path).and_then(|m| m.modified()) else {
                continue;
            };
            let age = now.duration_since(modified).unwrap_or_default();
            if age >= min_age && fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Length is enough to trust an existing blob on write; `get` does the full check.
    fn has_len(&self, digest: &Digest, len: u64) -> bool {
        fs::symlink_metadata(self.path_for(digest)).is_ok_and(|m| m.is_file() && m.len() == len)
    }

    fn commit(&self, tmp: TempFile, digest: &Digest) -> Result<()> {
        let dest = self.path_for(digest);
        create_dir_durable(parent_of(&dest))?;
        let mut perms = tmp.file.metadata().at(&tmp.path)?.permissions();
        perms.set_readonly(true);
        tmp.file.set_permissions(perms).at(&tmp.path)?;
        tmp.persist(&dest)
    }
}

// ---------------------------------------------------------------------------
// Run layout
// ---------------------------------------------------------------------------

fn validate_id(kind: &'static str, id: &str) -> Result<()> {
    let ok = (1..=MAX_ID_LEN).contains(&id.len())
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._@+=:,-".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(StoreError::InvalidId {
            kind,
            value: id.to_string(),
        })
    }
}

fn expect_id(kind: &'static str, expected: &str, actual: &str) -> Result<()> {
    if expected == actual {
        Ok(())
    } else {
        Err(StoreError::IdMismatch {
            kind,
            expected: expected.to_string(),
            actual: actual.to_string(),
        })
    }
}

/// Paths inside one run directory. IDs are validated on construction, so no path built from
/// here can leave the runs root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunLayout {
    root: PathBuf,
    run_id: String,
    dir: PathBuf,
}

impl RunLayout {
    pub fn new(runs_root: impl Into<PathBuf>, run_id: &str) -> Result<Self> {
        validate_id("run id", run_id)?;
        let root = runs_root.into();
        Ok(Self {
            dir: root.join(run_id),
            root,
            run_id: run_id.to_string(),
        })
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn run_json(&self) -> PathBuf {
        self.dir.join("run.json")
    }

    pub fn config_json(&self) -> PathBuf {
        self.dir.join("config.json")
    }

    pub fn meta_json(&self) -> PathBuf {
        self.dir.join("meta.json")
    }

    pub fn metrics_jsonl(&self) -> PathBuf {
        self.dir.join("metrics.jsonl")
    }

    pub fn results_parquet(&self) -> PathBuf {
        self.dir.join("results.parquet")
    }

    pub fn trials_dir(&self) -> PathBuf {
        self.dir.join("trials")
    }

    pub fn trial(&self, trial_id: &str) -> Result<TrialLayout> {
        validate_id("trial id", trial_id)?;
        Ok(TrialLayout {
            dir: self.trials_dir().join(trial_id),
            run: self.clone(),
            trial_id: trial_id.to_string(),
        })
    }

    /// Every trial directory on disk, sorted by ID. Entries that are not valid trial
    /// directories (including symlinks) are skipped.
    pub fn trials(&self) -> Result<Vec<TrialLayout>> {
        let dir = self.trials_dir();
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).at(&dir),
        };
        let mut out = Vec::new();
        for entry in entries {
            let entry = entry.at(&dir)?;
            if entry.file_type().at(&entry.path())?.is_dir()
                && let Some(name) = entry.file_name().to_str()
                && let Ok(trial) = self.trial(name)
            {
                out.push(trial);
            }
        }
        out.sort_by(|a, b| a.trial_id.cmp(&b.trial_id));
        Ok(out)
    }

    /// Load the run. `run.json` is written once at creation, so the current status and
    /// timestamps come from `meta.json`.
    pub fn read_run(&self) -> Result<RunRecord> {
        let mut run: RunRecord = read_json(&self.run_json())?;
        let path = self.meta_json();
        // Creation may have been interrupted before meta.json was written.
        if path.exists() {
            let meta: Meta = read_json(&path)?;
            run.status = meta.run_status;
            run.started_at = meta.started_at;
            run.ended_at = meta.ended_at;
        }
        Ok(run)
    }

    fn create_dir(&self) -> Result<()> {
        create_dir_all_durable(&self.root)?;
        create_dirs_no_symlinks(&self.root, Path::new(&self.run_id))?;
        Ok(())
    }
}

/// Paths inside `trials/<trial-id>/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrialLayout {
    run: RunLayout,
    trial_id: String,
    dir: PathBuf,
}

impl TrialLayout {
    pub fn trial_id(&self) -> &str {
        &self.trial_id
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn trial_json(&self) -> PathBuf {
        self.dir.join("trial.json")
    }

    pub fn reward_json(&self) -> PathBuf {
        self.dir.join("reward.json")
    }

    pub fn trajectory_json(&self) -> PathBuf {
        self.dir.join("trajectory.atif.json")
    }

    pub fn agent_log(&self) -> PathBuf {
        self.dir.join("agent.log")
    }

    pub fn verifier_log(&self) -> PathBuf {
        self.dir.join("verifier.log")
    }

    pub fn diff_patch(&self) -> PathBuf {
        self.dir.join("diff.patch")
    }

    pub fn artifacts_dir(&self) -> PathBuf {
        self.dir.join("artifacts")
    }

    /// Resolve a task-declared artifact path. Rejects absolute paths, `..`, and any existing
    /// symlink along the way, since artifact trees are copied out of untrusted sandboxes.
    pub fn artifact(&self, rel: impl AsRef<Path>) -> Result<PathBuf> {
        let rel = rel.as_ref();
        let unsafe_path = || StoreError::UnsafePath(rel.to_path_buf());
        let mut path = self.artifacts_dir();
        let mut parts = 0;
        for part in rel.components() {
            match part {
                Component::Normal(name) => path.push(name),
                Component::CurDir => continue,
                _ => return Err(unsafe_path()),
            }
            parts += 1;
            match fs::symlink_metadata(&path) {
                Ok(m) if m.is_symlink() => return Err(unsafe_path()),
                Ok(_) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) => {}
                Err(e) => return Err(e).at(&path),
            }
        }
        if parts == 0 {
            return Err(unsafe_path());
        }
        Ok(path)
    }

    /// Create the trial directory so logs can be streamed into it.
    pub fn create(&self) -> Result<()> {
        self.run.create_dir()?;
        create_dirs_no_symlinks(&self.run.dir, &Path::new("trials").join(&self.trial_id))?;
        Ok(())
    }

    pub fn write_artifact(&self, rel: impl AsRef<Path>, bytes: &[u8]) -> Result<PathBuf> {
        let path = self.artifact(rel)?;
        self.create()?;
        let parent = parent_of(&path);
        // `artifact` built the path under `dir`, so the prefix always matches.
        let rel_parent = parent
            .strip_prefix(&self.dir)
            .map_err(|_| StoreError::UnsafePath(path.clone()))?;
        create_dirs_no_symlinks(&self.dir, rel_parent)?;
        atomic_write(&path, bytes)?;
        Ok(path)
    }

    pub fn write_trajectory<T: Serialize + ?Sized>(&self, trajectory: &T) -> Result<()> {
        self.create()?;
        atomic_write_json(&self.trajectory_json(), trajectory)
    }

    pub fn write_diff(&self, patch: &[u8]) -> Result<()> {
        self.create()?;
        atomic_write(&self.diff_patch(), patch)
    }

    /// Write `reward.json` then `trial.json`. `trial.json` goes last so that its presence
    /// means the reward beside it is complete.
    pub fn write_record(&self, trial: &TrialRecord) -> Result<()> {
        expect_id("run id", &self.run.run_id, &trial.run_id)?;
        expect_id("trial id", &self.trial_id, &trial.trial_id)?;
        let path = self.trial_json();
        let mut bytes = serde_json::to_vec_pretty(trial).at(&path)?;
        bytes.push(b'\n');
        // serde_json writes NaN and infinity as null, which would make the file unreadable.
        serde_json::from_slice::<TrialRecord>(&bytes).at(&path)?;

        self.create()?;
        let reward_path = self.reward_json();
        match &trial.reward {
            Some(reward) => atomic_write_json(&reward_path, reward)?,
            // A retry that never reached grading must not keep the previous attempt's reward.
            None => match fs::remove_file(&reward_path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e).at(&reward_path),
                _ => {}
            },
        }
        atomic_write(&path, &bytes)
    }

    pub fn read_record(&self) -> Result<TrialRecord> {
        read_json(&self.trial_json())
    }
}

// ---------------------------------------------------------------------------
// Run writer
// ---------------------------------------------------------------------------

/// `meta.json`. `status` uses the vocabulary `runs` parses; `run_status` is the native value.
///
/// There is deliberately no `pid`: `runs stop` sends SIGTERM to it, which would kill the
/// daemon and every other run it is executing.
#[derive(Debug, Serialize, Deserialize)]
struct Meta {
    name: String,
    tags: Vec<String>,
    git_sha: Option<String>,
    host: String,
    started_at: Option<String>,
    ended_at: Option<String>,
    status: String,
    run_status: RunStatus,
}

impl Meta {
    fn new(run: &RunRecord) -> Self {
        Self {
            name: if run.spec.name.is_empty() {
                run.run_id.clone()
            } else {
                run.spec.name.clone()
            },
            tags: run.spec.tags.clone(),
            git_sha: run.git_sha.clone(),
            host: run.host.clone(),
            started_at: run.started_at.clone(),
            ended_at: run.ended_at.clone(),
            status: runs_status(run.status).to_string(),
            run_status: run.status,
        }
    }
}

/// `runs` understands running, stopped/done/completed and failed/crashed/error.
fn runs_status(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Queued | RunStatus::Running => "running",
        RunStatus::Completed => "completed",
        RunStatus::Failed => "failed",
        RunStatus::Cancelled => "stopped",
    }
}

fn flatten(prefix: &str, value: Value, out: &mut Map<String, Value>) {
    match value {
        Value::Object(map) if !map.is_empty() => {
            for (key, child) in map {
                let key = if prefix.is_empty() {
                    key
                } else {
                    format!("{prefix}.{key}")
                };
                flatten(&key, child, out);
            }
        }
        value => {
            out.insert(prefix.to_string(), value);
        }
    }
}

fn metrics_row(step: u64, trial: &TrialRecord) -> Map<String, Value> {
    let mut row = Map::new();
    let mut set = |key: &str, value: Value| row.insert(key.to_string(), value);
    set("step", json!(step));
    set("trial_id", json!(trial.trial_id));
    set("run_id", json!(trial.run_id));
    set("task_id", json!(trial.task_id));
    set("model", json!(trial.model));
    set("harness", json!(trial.harness));
    set("mod_name", json!(trial.mod_name));
    set("mod_digest", json!(trial.mod_digest));
    set("engine_kind", json!(trial.engine_kind));
    set("attempt", json!(trial.attempt));
    set("status", json!(trial.status.as_str()));
    set("started_at", json!(trial.started_at));
    set("ended_at", json!(trial.ended_at));
    set("setup_ms", json!(trial.setup_ms));
    set("agent_ms", json!(trial.agent_ms));
    set("verify_ms", json!(trial.verify_ms));
    set("tokens_in", json!(trial.tokens_in));
    set("tokens_out", json!(trial.tokens_out));
    set("tokens_cache_read", json!(trial.tokens_cache_read));
    set("tokens_reasoning", json!(trial.tokens_reasoning));
    set("cost_usd", json!(trial.cost_usd));
    set("cost_source", json!(trial.cost_source));
    set("exit_code", json!(trial.exit_code));
    set("reward", json!(trial.reward.as_ref().map(|r| r.reward)));
    set("passed", json!(trial.reward.as_ref().map(|r| r.passed)));
    // `runs` only charts numbers, so give it a numeric twin of `passed`.
    set(
        "pass",
        json!(trial.reward.as_ref().map(|r| u8::from(r.passed))),
    );
    if let Some(reward) = &trial.reward {
        for (name, gate) in &reward.gates {
            set(&format!("gates.{name}"), json!(u8::from(gate.passed)));
        }
        for (name, value) in &reward.metrics {
            set(&format!("metrics.{name}"), json!(value));
        }
    }
    row
}

/// The fields of a `metrics.jsonl` line needed to resume appending.
#[derive(Deserialize)]
struct RowKey {
    step: u64,
    trial_id: String,
    ended_at: Option<String>,
}

struct Logged {
    step: u64,
    ended_at: Option<String>,
}

struct Metrics {
    file: File,
    path: PathBuf,
    /// The last line was cut short and needs a newline before the next row.
    torn: bool,
    last_step: u64,
    logged: HashMap<String, Logged>,
}

impl Metrics {
    /// Open and lock the file. The lock is held until the writer is dropped.
    fn open(layout: &RunLayout) -> Result<Self> {
        let path = layout.metrics_jsonl();
        if fs::symlink_metadata(&path).is_ok_and(|m| !m.is_file()) {
            return Err(StoreError::UnsafePath(path));
        }
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(&path)
            .at(&path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(StoreError::RunLocked(layout.run_id.clone()));
            }
            Err(TryLockError::Error(e)) => return Err(e).at(&path),
        }
        sync_dir(layout.dir())?;

        let mut bytes = Vec::new();
        (&file).read_to_end(&mut bytes).at(&path)?;
        let mut metrics = Self {
            file,
            path,
            torn: bytes.last().is_some_and(|&b| b != b'\n'),
            last_step: 0,
            logged: HashMap::new(),
        };
        for line in bytes.split(|&b| b == b'\n') {
            // Lines torn by an earlier crash don't parse; reconciliation rewrites their trials.
            if let Ok(row) = serde_json::from_slice::<RowKey>(line) {
                metrics.note(row.trial_id, row.step, row.ended_at);
            }
        }
        Ok(metrics)
    }

    fn note(&mut self, trial_id: String, step: u64, ended_at: Option<String>) {
        self.last_step = self.last_step.max(step);
        self.logged.insert(trial_id, Logged { step, ended_at });
    }

    fn append(&mut self, trial: &TrialRecord) -> Result<()> {
        // `runs` keeps the last row per step, so a retried trial reuses its step to replace
        // its earlier row.
        let step = match self.logged.get(&trial.trial_id) {
            Some(logged) => logged.step,
            None => self.last_step + 1,
        };
        let row = metrics_row(step, trial);
        let mut line = Vec::with_capacity(1024);
        if self.torn {
            // Terminate the fragment instead of truncating it: `runs` tails by byte offset and
            // may already have read it.
            line.push(b'\n');
        }
        serde_json::to_writer(&mut line, &row).at(&self.path)?;
        line.push(b'\n');

        // Stays set if the write fails partway, so the next row starts on a fresh line.
        self.torn = true;
        self.file.write_all(&line).at(&self.path)?;
        self.torn = false;
        self.note(trial.trial_id.clone(), step, trial.ended_at.clone());
        self.file.sync_data().at(&self.path)
    }
}

/// The single writer for a run directory. Shareable across trial threads.
///
/// Holds an advisory lock on `metrics.jsonl`, so a second writer in any process gets
/// [`StoreError::RunLocked`].
pub struct RunWriter {
    layout: RunLayout,
    metrics: Mutex<Metrics>,
}

impl RunWriter {
    /// Start a new run. Fails if `run.json` already exists.
    pub fn create(runs_root: impl Into<PathBuf>, run: &RunRecord) -> Result<Self> {
        let layout = RunLayout::new(runs_root, &run.run_id)?;
        layout.create_dir()?;
        let metrics = Metrics::open(&layout)?;
        // Checked under the lock so two creators cannot both pass.
        if fs::symlink_metadata(layout.run_json()).is_ok() {
            return Err(StoreError::RunExists(run.run_id.clone()));
        }
        atomic_write_json(&layout.run_json(), run)?;
        let writer = Self {
            layout,
            metrics: Mutex::new(metrics),
        };
        writer.write_config(run)?;
        writer.update_meta(run)?;
        Ok(writer)
    }

    /// Reopen an existing run whose spec is unchanged, repairing whatever a crash left behind:
    /// missing `config.json`/`meta.json`, a torn `metrics.jsonl` line, and finished trials that
    /// never got their metrics row. `run` supplies the new status and timestamps.
    pub fn resume(runs_root: impl Into<PathBuf>, run: &RunRecord) -> Result<Self> {
        let layout = RunLayout::new(runs_root, &run.run_id)?;
        let run_path = layout.run_json();
        let original: RunRecord = read_json(&run_path)?;
        expect_id("run id", &run.run_id, &original.run_id)?;
        if original.spec != run.spec {
            return Err(StoreError::SpecChanged(run.run_id.clone()));
        }

        let mut metrics = Metrics::open(&layout)?;
        for trial in layout.trials()? {
            if !trial.trial_json().exists() {
                continue;
            }
            let record = trial.read_record()?;
            expect_id("trial id", trial.trial_id(), &record.trial_id)?;
            expect_id("run id", &run.run_id, &record.run_id)?;
            let logged = metrics
                .logged
                .get(&record.trial_id)
                .is_some_and(|l| l.ended_at == record.ended_at);
            if record.status.is_terminal() && !logged {
                metrics.append(&record)?;
            }
        }
        let writer = Self {
            layout,
            metrics: Mutex::new(metrics),
        };
        writer.write_config(run)?;
        writer.update_meta(run)?;
        Ok(writer)
    }

    pub fn layout(&self) -> &RunLayout {
        &self.layout
    }

    /// Publish the run's current status and timestamps to `meta.json`.
    pub fn update_meta(&self, run: &RunRecord) -> Result<()> {
        expect_id("run id", &self.layout.run_id, &run.run_id)?;
        let path = self.layout.meta_json();
        atomic_write_json(&path, &Meta::new(run))
    }

    /// Persist a finished trial: `reward.json`, `trial.json`, then its `metrics.jsonl` row.
    /// The status must be terminal and `ended_at` set, or [`RunWriter::resume`] cannot tell
    /// whether this attempt already has its row.
    /// For a trial still in progress, use [`TrialLayout::write_record`].
    pub fn finish_trial(&self, trial: &TrialRecord) -> Result<()> {
        if !trial.status.is_terminal() {
            return Err(StoreError::IncompleteTrial(trial.trial_id.clone()));
        }
        self.layout.trial(&trial.trial_id)?.write_record(trial)?;
        // A panic mid-append leaves `torn` set, so the state is still usable.
        self.metrics
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .append(trial)
    }

    fn write_config(&self, run: &RunRecord) -> Result<()> {
        let path = self.layout.config_json();
        let mut flat = Map::new();
        flatten("", serde_json::to_value(&run.spec).at(&path)?, &mut flat);
        atomic_write_json(&path, &flat)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::{GateResult, RewardRecord, RunSpec, TrialStatus};
    use tempfile::TempDir;

    /// Yields some bytes, then fails like a dropped connection.
    struct BrokenReader(bool);

    impl Read for BrokenReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.0 {
                return Err(io::Error::other("connection lost"));
            }
            self.0 = true;
            buf[..4].copy_from_slice(b"part");
            Ok(4)
        }
    }

    fn run(id: &str) -> RunRecord {
        RunRecord {
            run_id: id.into(),
            spec: RunSpec {
                name: "sweep".into(),
                tags: vec!["nightly".into()],
                k: 3,
                ..Default::default()
            },
            host: "box".into(),
            started_at: Some("2026-01-01T00:00:00Z".into()),
            ..Default::default()
        }
    }

    fn trial(id: &str, reward: f64) -> TrialRecord {
        TrialRecord {
            trial_id: id.into(),
            run_id: "r1".into(),
            task_id: "task".into(),
            cost_usd: 0.25,
            status: TrialStatus::Passed,
            ended_at: Some("2026-01-01T00:01:00Z".into()),
            reward: Some(RewardRecord {
                reward,
                passed: reward >= 1.0,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn rows(layout: &RunLayout) -> Vec<Value> {
        fs::read_to_string(layout.metrics_jsonl())
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    #[test]
    fn cas_round_trips_and_deduplicates() {
        let tmp = TempDir::new().unwrap();
        let cas = CasStore::open(tmp.path().join("a/b/cas")).unwrap();
        let digest = cas.put_bytes(b"abc").unwrap();
        let hex = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(digest.to_string(), hex);
        assert_eq!(cas.put_reader(&b"abc"[..]).unwrap(), digest);
        assert_eq!(cas.get(&digest).unwrap(), b"abc");
        assert!(
            cas.path_for(&digest)
                .ends_with(format!("sha256/ba/{}", &hex[2..]))
        );
        assert!(entries(&cas.tmp_dir()).is_empty());

        assert!(cas.remove(&digest).unwrap());
        assert!(!cas.contains(&digest));
        assert!(!cas.remove(&digest).unwrap());
    }

    #[test]
    fn cas_streams_blobs_larger_than_the_buffer() {
        let tmp = TempDir::new().unwrap();
        let cas = CasStore::open(tmp.path().join("cas")).unwrap();
        let bytes: Vec<u8> = (0..COPY_BUF_LEN * 2 + 7).map(|i| (i % 251) as u8).collect();
        let source = tmp.path().join("source");
        fs::write(&source, &bytes).unwrap();
        let digest = cas.put_file(&source).unwrap();
        assert_eq!(digest, Digest::of(&bytes));
        assert_eq!(cas.get(&digest).unwrap(), bytes);
    }

    #[test]
    fn cas_interrupted_stream_leaves_nothing() {
        let tmp = TempDir::new().unwrap();
        let cas = CasStore::open(tmp.path()).unwrap();
        assert!(cas.put_reader(BrokenReader(false)).is_err());
        assert!(entries(&cas.tmp_dir()).is_empty());
        assert!(entries(&tmp.path().join("sha256")).is_empty());
    }

    #[test]
    fn cas_sweeps_only_old_temps() {
        let tmp = TempDir::new().unwrap();
        let cas = CasStore::open(tmp.path()).unwrap();
        fs::write(cas.tmp_dir().join(".tmp-killed"), b"half").unwrap();
        assert_eq!(cas.sweep_temps(Duration::from_secs(3600)).unwrap(), 0);
        assert_eq!(cas.sweep_temps(Duration::ZERO).unwrap(), 1);
    }

    #[test]
    fn cas_detects_corruption_and_heals_short_blobs() {
        let tmp = TempDir::new().unwrap();
        let cas = CasStore::open(tmp.path()).unwrap();
        let digest = Digest::of(b"hello");
        let path = cas.path_for(&digest);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"hel").unwrap();
        assert!(matches!(cas.get(&digest), Err(StoreError::Corrupt { .. })));
        cas.put_bytes(b"hello").unwrap();
        assert_eq!(cas.get(&digest).unwrap(), b"hello");
    }

    #[test]
    fn cas_concurrent_writers_agree() {
        let tmp = TempDir::new().unwrap();
        let cas = CasStore::open(tmp.path()).unwrap();
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| cas.put_reader(&b"same"[..]).unwrap());
            }
        });
        assert_eq!(cas.get(&Digest::of(b"same")).unwrap(), b"same");
        assert!(entries(&cas.tmp_dir()).is_empty());
    }

    #[test]
    fn digest_parsing_rejects_non_digests() {
        let hex = Digest::of(b"x").to_string();
        assert_eq!(hex.parse::<Digest>().unwrap(), Digest::of(b"x"));
        assert!(format!("sha256:{hex}").parse::<Digest>().is_ok());
        for bad in ["", "../../etc/passwd", &hex[..62], &format!("{hex}00")] {
            assert!(bad.parse::<Digest>().is_err(), "{bad}");
        }
        let encoded = serde_json::to_string(&Digest::of(b"x")).unwrap();
        assert_eq!(encoded, format!("\"{hex}\""));
        assert!(serde_json::from_str::<Digest>("\"../x\"").is_err());
    }

    #[test]
    fn interrupted_atomic_write_keeps_old_contents() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("f.json");
        atomic_write(&path, b"old").unwrap();
        let result = atomic_write_with(&path, |f| {
            f.write_all(b"new but trunc")?;
            Err(io::Error::other("disk full"))
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(entries(tmp.path()), ["f.json"]);
    }

    #[test]
    fn ids_cannot_escape_the_root() {
        let long = "a".repeat(MAX_ID_LEN + 1);
        let bad = [
            "", ".", "..", "../x", "a/b", "/abs", "a\\b", "a\0b", ".hidden", "a b", "é", &long,
        ];
        let layout = RunLayout::new("/runs", "r1").unwrap();
        for id in bad {
            assert!(RunLayout::new("/runs", id).is_err(), "{id:?}");
            assert!(layout.trial(id).is_err(), "{id:?}");
        }
        let trial = layout.trial("task-1.a3").unwrap();
        assert_eq!(
            trial.trial_json(),
            Path::new("/runs/r1/trials/task-1.a3/trial.json")
        );
    }

    #[test]
    fn artifacts_stay_inside_the_trial() {
        let tmp = TempDir::new().unwrap();
        let layout = RunLayout::new(tmp.path(), "r1").unwrap();
        let trial = layout.trial("t1").unwrap();
        for bad in ["", ".", "..", "../x", "a/../../x", "/etc/passwd"] {
            assert!(trial.write_artifact(bad, b"x").is_err(), "{bad:?}");
        }
        let path = trial.write_artifact("./plots/a.png", b"png").unwrap();
        assert_eq!(path, trial.artifacts_dir().join("plots/a.png"));
        assert_eq!(fs::read(path).unwrap(), b"png");
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_not_followed() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let layout = RunLayout::new(tmp.path(), "r1").unwrap();
        let trial = layout.trial("t1").unwrap();
        trial.write_artifact("ok", b"x").unwrap();
        symlink(outside.path(), trial.artifacts_dir().join("link")).unwrap();
        assert!(trial.write_artifact("link/pwned", b"x").is_err());

        symlink(outside.path(), layout.trials_dir().join("t2")).unwrap();
        let linked = layout.trial("t2").unwrap();
        assert!(linked.write_diff(b"x").is_err());
        assert_eq!(layout.trials().unwrap(), [trial]);

        symlink(outside.path(), tmp.path().join("r2")).unwrap();
        assert!(RunWriter::create(tmp.path(), &run("r2")).is_err());
        assert!(entries(outside.path()).is_empty());
    }

    #[test]
    fn writes_runs_compatible_files() {
        let tmp = TempDir::new().unwrap();
        let writer = RunWriter::create(tmp.path(), &run("r1")).unwrap();
        let mut first = trial("t1", 1.0);
        let reward = first.reward.as_mut().unwrap();
        reward.metrics.insert("p99_ms".into(), 4.5);
        let gate = GateResult {
            passed: true,
            ..Default::default()
        };
        reward.gates.insert("latency".into(), gate);
        writer.finish_trial(&first).unwrap();
        writer.finish_trial(&trial("t2", 0.0)).unwrap();
        let layout = writer.layout();

        let config: Value = read_json(&layout.config_json()).unwrap();
        assert_eq!(config["k"], 3);
        let meta: Value = read_json(&layout.meta_json()).unwrap();
        assert_eq!(meta["name"], "sweep");
        assert_eq!(meta["tags"], json!(["nightly"]));
        assert_eq!(meta["host"], "box");
        assert!(meta.get("pid").is_none());

        let rows = rows(layout);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["step"], 1);
        assert_eq!(rows[0]["pass"], 1);
        assert_eq!(rows[0]["passed"], true);
        assert_eq!(rows[0]["cost_usd"], 0.25);
        assert_eq!(rows[0]["gates.latency"], 1);
        assert_eq!(rows[0]["metrics.p99_ms"], 4.5);
        assert_eq!(rows[1]["step"], 2);
        assert_eq!(rows[1]["reward"], 0.0);

        let t1 = layout.trial("t1").unwrap();
        assert_eq!(t1.read_record().unwrap().cost_usd, 0.25);
        assert!(read_json::<RewardRecord>(&t1.reward_json()).unwrap().passed);
    }

    #[test]
    fn run_json_is_immutable_and_meta_carries_progress() {
        let tmp = TempDir::new().unwrap();
        let mut record = run("r1");
        let writer = RunWriter::create(tmp.path(), &record).unwrap();
        let before = fs::read(writer.layout().run_json()).unwrap();
        record.status = RunStatus::Cancelled;
        record.ended_at = Some("2026-01-01T01:00:00Z".into());
        writer.update_meta(&record).unwrap();
        assert_eq!(fs::read(writer.layout().run_json()).unwrap(), before);
        assert_eq!(writer.layout().read_run().unwrap(), record);
        let meta: Value = read_json(&writer.layout().meta_json()).unwrap();
        assert_eq!(meta["status"], "stopped");
        assert!(writer.update_meta(&run("other")).is_err());
    }

    #[test]
    fn create_and_resume_guard_against_misuse() {
        let tmp = TempDir::new().unwrap();
        let record = run("r1");
        assert!(RunWriter::resume(tmp.path(), &record).is_err());
        let writer = RunWriter::create(tmp.path(), &record).unwrap();
        assert!(matches!(
            RunWriter::resume(tmp.path(), &record),
            Err(StoreError::RunLocked(_))
        ));
        drop(writer);
        assert!(matches!(
            RunWriter::create(tmp.path(), &record),
            Err(StoreError::RunExists(_))
        ));
        let mut changed = record.clone();
        changed.spec.k = 9;
        assert!(matches!(
            RunWriter::resume(tmp.path(), &changed),
            Err(StoreError::SpecChanged(_))
        ));
        RunWriter::resume(tmp.path(), &record).unwrap();
    }

    #[test]
    fn resume_repairs_a_torn_metrics_line() {
        let tmp = TempDir::new().unwrap();
        let writer = RunWriter::create(tmp.path(), &run("r1")).unwrap();
        writer.finish_trial(&trial("t1", 1.0)).unwrap();
        writer.finish_trial(&trial("t2", 1.0)).unwrap();
        let layout = writer.layout().clone();
        drop(writer);

        // Crash halfway through t2's row, and before meta.json was ever written.
        let path = layout.metrics_jsonl();
        let full = fs::read(&path).unwrap();
        let torn = &full[..full.len() - 20];
        fs::write(&path, torn).unwrap();
        fs::remove_file(layout.meta_json()).unwrap();

        let writer = RunWriter::resume(tmp.path(), &run("r1")).unwrap();
        writer.finish_trial(&trial("t3", 0.0)).unwrap();
        // Bytes a tailer has already consumed never change.
        assert!(fs::read(&path).unwrap().starts_with(torn));
        assert!(layout.meta_json().exists());
        let seen: Vec<_> = rows(&layout)
            .iter()
            .map(|r| (r["trial_id"].clone(), r["step"].clone()))
            .collect();
        assert_eq!(
            seen,
            [
                (json!("t1"), json!(1)),
                (json!("t2"), json!(2)),
                (json!("t3"), json!(3))
            ]
        );
    }

    #[test]
    fn resume_logs_finished_trials_only() {
        let tmp = TempDir::new().unwrap();
        let writer = RunWriter::create(tmp.path(), &run("r1")).unwrap();
        let layout = writer.layout().clone();
        // Killed between trial.json and the metrics row.
        let t1 = layout.trial("t1").unwrap();
        t1.write_record(&trial("t1", 1.0)).unwrap();
        let mut running = trial("t2", 0.0);
        running.status = TrialStatus::RunningAgent;
        running.ended_at = None;
        running.reward = None;
        layout.trial("t2").unwrap().write_record(&running).unwrap();
        // Killed before trial.json.
        layout.trial("t3").unwrap().create().unwrap();
        drop(writer);

        for _ in 0..2 {
            RunWriter::resume(tmp.path(), &run("r1")).unwrap();
            let rows = rows(&layout);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["trial_id"], "t1");
        }
    }

    #[test]
    fn retried_trial_reuses_its_step_and_drops_its_old_reward() {
        let tmp = TempDir::new().unwrap();
        let writer = RunWriter::create(tmp.path(), &run("r1")).unwrap();
        writer.finish_trial(&trial("t1", 1.0)).unwrap();
        writer.finish_trial(&trial("t2", 1.0)).unwrap();
        let mut retry = trial("t1", 0.0);
        retry.reward = None;
        writer.finish_trial(&retry).unwrap();
        let steps: Vec<_> = rows(writer.layout())
            .iter()
            .map(|r| r["step"].clone())
            .collect();
        assert_eq!(steps, [1, 2, 1]);
        let t1 = writer.layout().trial("t1").unwrap();
        assert!(!t1.reward_json().exists());
    }

    #[test]
    fn rejects_unreadable_or_misfiled_records() {
        let tmp = TempDir::new().unwrap();
        let writer = RunWriter::create(tmp.path(), &run("r1")).unwrap();
        let mut bad = trial("t1", 1.0);
        bad.cost_usd = f64::NAN;
        assert!(writer.finish_trial(&bad).is_err());
        let mut bad = trial("t1", 1.0);
        bad.run_id = "r2".into();
        assert!(writer.finish_trial(&bad).is_err());
        assert!(rows(writer.layout()).is_empty());
        assert!(writer.layout().trials().unwrap().is_empty());
    }

    #[test]
    fn concurrent_trials_get_whole_lines_and_unique_steps() {
        let tmp = TempDir::new().unwrap();
        let writer = RunWriter::create(tmp.path(), &run("r1")).unwrap();
        std::thread::scope(|s| {
            for i in 0..16 {
                let writer = &writer;
                s.spawn(move || writer.finish_trial(&trial(&format!("t{i}"), 1.0)).unwrap());
            }
        });
        let mut steps: Vec<_> = rows(writer.layout())
            .iter()
            .map(|r| r["step"].as_u64().unwrap())
            .collect();
        steps.sort_unstable();
        assert_eq!(steps, (1..=16).collect::<Vec<_>>());
    }
}
