//! Run artifact sync to S3-compatible storage (Tigris by default).
//!
//! Objects live under the configured prefix:
//!
//! ```text
//! blobs/sha256/<first 2 hex>/<remaining 62 hex>   immutable file contents
//! runs/<run-id>/manifest.json                     relative path -> digest and size
//! ```
//!
//! The manifest is written last, so a run is visible only once every blob it names is stored.
//! Uploading again is cheap: blobs named by the previous manifest are not even looked up.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Read;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt, stream};
use object_store::aws::AmazonS3Builder;
use object_store::path::Path as Key;
use object_store::{ClientOptions, ObjectStore, ObjectStoreExt, RetryConfig, WriteMultipart};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tb_core::{Digest, RunLayout, RunRecord, RunStatus, SecretRef, StorageConfig, TbConfig};
use tb_harnesses::AuthResolver;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::task::TaskTracker;

const MANIFEST_VERSION: u32 = 1;
/// Files up to this size are held in memory and sent in one request.
const SMALL_FILE: u64 = 4 * 1024 * 1024;
const PART_LEN: usize = 8 * 1024 * 1024;
const PART_CONCURRENCY: usize = 4;
const FILE_CONCURRENCY: usize = 16;

/// Contents of one file in a synced run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BlobRef {
    pub sha256: Digest,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub version: u32,
    pub run_id: String,
    pub status: RunStatus,
    /// Keyed by `/`-separated path relative to the run directory.
    pub files: BTreeMap<String, BlobRef>,
}

/// Uploads runs in the background and reads them back. Clones share state.
#[derive(Clone, Default)]
pub struct SyncService {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    /// Outcome of the last contact with storage by an upload.
    healthy: Mutex<Option<bool>>,
    pending: TaskTracker,
    bytes_synced: AtomicU64,
    /// Runs upload one at a time, so an older upload cannot overwrite a newer manifest.
    turn: tokio::sync::Mutex<()>,
    /// Client for the last used settings, kept for its connection pool.
    client: Mutex<Option<(StorageConfig, Arc<dyn ObjectStore>)>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl SyncService {
    /// Successfully uploaded blob bytes since startup, excluding manifests and cache hits.
    pub fn bytes_synced(&self) -> u64 {
        self.inner.bytes_synced.load(Ordering::Relaxed)
    }

    /// Whether storage was reachable at the last upload (`None` before the first), and how many
    /// runs are queued or uploading.
    pub fn status(&self) -> (Option<bool>, u64) {
        (*lock(&self.inner.healthy), self.inner.pending.len() as u64)
    }

    /// Uploads the run directory in the background. Does nothing unless a bucket is configured.
    ///
    /// Failures are logged and reported by [`status`](Self::status). Calling again resumes.
    pub fn upload(&self, config: &TbConfig, run: &RunRecord) {
        if !config.storage.is_enabled() {
            return;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            tracing::warn!(run_id = %run.run_id, "cannot sync run outside the async runtime");
            return;
        }
        let (service, config, run) = (self.clone(), config.clone(), run.clone());
        self.inner.pending.spawn(async move {
            if let Err(error) = service.upload_now(&config, &run).await {
                tracing::warn!(run_id = %run.run_id, "run sync failed: {error:#}");
            }
        });
    }

    pub(crate) async fn drain(&self) {
        self.inner.pending.close();
        self.inner.pending.wait().await;
    }

    /// Uploads the run directory and returns the manifest now in storage.
    pub async fn upload_now(&self, config: &TbConfig, run: &RunRecord) -> Result<Manifest> {
        let _turn = self.inner.turn.lock().await;
        let layout = RunLayout::new(config.runs_dir(), &run.run_id)?;
        let store = match self.store(&config.storage).await {
            Ok(store) => store,
            Err(error) => {
                *lock(&self.inner.healthy) = Some(false);
                return Err(error);
            }
        };
        let result = push(
            &*store,
            &config.storage.prefix,
            layout.dir(),
            run,
            &self.inner.bytes_synced,
        )
        .await;
        match &result {
            Ok(_) => *lock(&self.inner.healthy) = Some(true),
            Err(error) => {
                // A local read error says nothing about storage.
                if storage_error(error).is_some() {
                    *lock(&self.inner.healthy) = Some(false);
                }
                self.forget_rejected_credentials(error);
            }
        }
        result
    }

    /// The manifest of a synced run, or `None` if storage has no such run.
    pub async fn manifest(&self, config: &TbConfig, run_id: &str) -> Result<Option<Manifest>> {
        RunLayout::new(config.runs_dir(), run_id)?;
        let store = self.store(&config.storage).await?;
        let result = read_manifest(&*store, &config.storage.prefix, run_id).await;
        result.inspect_err(|error| self.forget_rejected_credentials(error))
    }

    /// Reads part of a blob without fetching the rest. A range running past the end is cut
    /// short. The bytes are not verified, since that would take the whole blob.
    pub async fn read_range(
        &self,
        config: &TbConfig,
        digest: &Digest,
        range: Range<u64>,
    ) -> Result<Bytes> {
        if range.is_empty() {
            return Ok(Bytes::new());
        }
        let store = self.store(&config.storage).await?;
        let key = blob_key(&config.storage.prefix, digest);
        store
            .get_range(&key, range)
            .await
            .with_context(|| format!("cannot read blob {digest}"))
            .inspect_err(|error| self.forget_rejected_credentials(error))
    }

    /// Restores a synced run into the local runs directory, verifying every file.
    ///
    /// The run appears in one rename once complete. An existing local run is never modified.
    pub async fn download(&self, config: &TbConfig, run_id: &str) -> Result<PathBuf> {
        let layout = RunLayout::new(config.runs_dir(), run_id)?;
        ensure!(
            fs::symlink_metadata(layout.dir()).is_err(),
            "run {run_id} already exists locally"
        );
        let store = self.store(&config.storage).await?;
        let result = pull(&*store, config, run_id, layout.dir()).await;
        result.inspect_err(|error| self.forget_rejected_credentials(error))?;
        Ok(layout.dir().to_path_buf())
    }

    async fn store(&self, storage: &StorageConfig) -> Result<Arc<dyn ObjectStore>> {
        if let Some((settings, store)) = &*lock(&self.inner.client)
            && settings == storage
        {
            return Ok(store.clone());
        }
        let settings = storage.clone();
        // Resolving a 1Password reference runs a subprocess.
        let store = tokio::task::spawn_blocking(move || connect(&settings)).await??;
        *lock(&self.inner.client) = Some((storage.clone(), store.clone()));
        Ok(store)
    }

    /// Makes the next call resolve credentials again, in case they were rotated.
    fn forget_rejected_credentials(&self, error: &anyhow::Error) {
        if let Some(
            object_store::Error::Unauthenticated { .. }
            | object_store::Error::PermissionDenied { .. },
        ) = storage_error(error)
        {
            *lock(&self.inner.client) = None;
            AuthResolver::default().clear_cache();
        }
    }
}

fn storage_error(error: &anyhow::Error) -> Option<&object_store::Error> {
    error.chain().find_map(|cause| cause.downcast_ref())
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

fn connect(storage: &StorageConfig) -> Result<Arc<dyn ObjectStore>> {
    let bucket = storage
        .bucket
        .as_deref()
        .context("storage.bucket is not set")?;
    let (endpoint, virtual_hosted) = bucket_endpoint(&storage.endpoint, bucket)?;
    let auth = AuthResolver::default();
    let mut builder = AmazonS3Builder::new()
        .with_bucket_name(bucket)
        .with_region(&storage.region)
        .with_endpoint(endpoint)
        .with_virtual_hosted_style_request(virtual_hosted)
        .with_client_options(
            ClientOptions::new()
                .with_allow_http(storage.endpoint.starts_with("http://"))
                .with_connect_timeout(Duration::from_secs(10))
                // Covers a whole request body, so leave room for a slow uplink.
                .with_timeout(Duration::from_secs(300)),
        )
        .with_retry(RetryConfig {
            max_retries: 5,
            retry_timeout: Duration::from_secs(60),
            ..Default::default()
        });

    let env = |name: &str| SecretRef::Env(name.to_owned());
    // Always explicit: without keys the client would go looking for an EC2 metadata server.
    let (id, secret) = match (&storage.access_key_id, &storage.secret_access_key) {
        (Some(id), Some(secret)) => (id.clone(), secret.clone()),
        (None, None) => {
            if let Ok(token) = auth.resolve(&env("AWS_SESSION_TOKEN")) {
                builder = builder.with_token(token.expose());
            }
            (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY"))
        }
        _ => bail!("storage.access_key_id and storage.secret_access_key must be set together"),
    };
    let store = builder
        .with_access_key_id(auth.resolve(&id).context("storage access key")?.expose())
        .with_secret_access_key(
            auth.resolve(&secret)
                .context("storage secret key")?
                .expose(),
        )
        .build()
        .context("cannot create storage client")?;
    Ok(Arc::new(store))
}

/// Tigris serves buckets created since February 2025 only at `<bucket>.<host>`. Other endpoints
/// get path-style requests, which self-hosted servers expect.
fn bucket_endpoint(endpoint: &str, bucket: &str) -> Result<(String, bool)> {
    let mut url = url::Url::parse(endpoint).context("invalid storage.endpoint")?;
    let host = url.host_str().unwrap_or_default().to_owned();
    let tigris = ["storage.dev", "tigris.dev"].iter().any(|domain| {
        host.strip_suffix(domain)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    });
    if tigris && !host.starts_with(&format!("{bucket}.")) {
        url.set_host(Some(&format!("{bucket}.{host}")))
            .context("storage.bucket is not a valid host name")?;
    }
    Ok((url.as_str().trim_end_matches('/').to_owned(), tigris))
}

fn key(prefix: &str, rest: &str) -> Key {
    Key::from(format!("{prefix}/{rest}"))
}

fn blob_key(prefix: &str, digest: &Digest) -> Key {
    let hex = digest.to_string();
    key(prefix, &format!("blobs/sha256/{}/{}", &hex[..2], &hex[2..]))
}

fn manifest_key(prefix: &str, run_id: &str) -> Key {
    key(prefix, &format!("runs/{run_id}/manifest.json"))
}

// ---------------------------------------------------------------------------
// Upload
// ---------------------------------------------------------------------------

struct LocalFile {
    name: String,
    path: PathBuf,
    len: u64,
}

async fn push(
    store: &dyn ObjectStore,
    prefix: &str,
    dir: &Path,
    run: &RunRecord,
    uploaded: &AtomicU64,
) -> Result<Manifest> {
    let root = dir.to_path_buf();
    let (files, generation) = tokio::task::spawn_blocking(move || {
        ensure!(root.symlink_metadata()?.is_dir(), "invalid run directory");
        let generation = meta_digest(&root)?;
        anyhow::Ok((list_files(&root)?, generation))
    })
    .await??;
    if generation.is_some() {
        let current = RunLayout::new(dir.parent().context("missing runs directory")?, &run.run_id)?
            .read_run()?;
        ensure!(&current == run, "run resumed before upload");
    }
    let previous = match read_manifest(store, prefix, &run.run_id).await {
        Ok(previous) => previous,
        Err(error) if storage_error(&error).is_some() => return Err(error),
        Err(error) => {
            tracing::warn!(run_id = %run.run_id, "replacing unreadable manifest: {error:#}");
            None
        }
    };
    let known: HashSet<BlobRef> = previous
        .iter()
        .flat_map(|manifest| manifest.files.values().copied())
        .collect();

    let (small, large): (Vec<_>, Vec<_>) =
        files.into_iter().partition(|file| file.len <= SMALL_FILE);
    let mut stored: BTreeMap<String, BlobRef> = stream::iter(small)
        .map(|file| put_small(store, prefix, &known, file, uploaded))
        .buffer_unordered(FILE_CONCURRENCY)
        .try_collect()
        .await?;
    // One at a time: each already sends several parts at once.
    for file in large {
        let (name, blob) = put_large(store, prefix, &known, file, uploaded).await?;
        stored.insert(name, blob);
    }

    let manifest = Manifest {
        version: MANIFEST_VERSION,
        run_id: run.run_id.clone(),
        status: run.status,
        files: stored,
    };
    if previous.as_ref() != Some(&manifest) {
        // A resume can replace trial files while these blobs are in flight.
        // Orphan blobs are harmless; never publish a mixed-generation manifest.
        ensure!(meta_digest(dir)? == generation, "run resumed during upload");
        store
            .put(
                &manifest_key(prefix, &run.run_id),
                serde_json::to_vec(&manifest)?.into(),
            )
            .await
            .context("cannot upload manifest")?;
    }
    Ok(manifest)
}

fn meta_digest(dir: &Path) -> Result<Option<Digest>> {
    let path = dir.join("meta.json");
    match path.symlink_metadata() {
        Ok(meta) if meta.is_file() => Ok(Some(Digest::of(&fs::read(path)?))),
        Ok(_) => bail!("invalid run metadata"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Regular files below `root`. Symlinks are not followed, so nothing outside the run is uploaded.
fn list_files(root: &Path) -> Result<Vec<LocalFile>> {
    let mut files = Vec::new();
    let mut dirs = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, parent)) = dirs.pop() {
        let entries = fs::read_dir(&dir).with_context(|| format!("cannot list {}", dir.display()));
        for entry in entries? {
            let entry = entry?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .with_context(|| format!("cannot stat {}", path.display()))?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                tracing::warn!("not syncing {}: name is not UTF-8", path.display());
                continue;
            };
            let name = format!("{parent}{name}");
            if meta.is_dir() {
                dirs.push((path, format!("{name}/")));
            } else if meta.is_file() {
                files.push(LocalFile {
                    name,
                    path,
                    len: meta.len(),
                });
            } else {
                tracing::warn!("not syncing {}: not a regular file", path.display());
            }
        }
    }
    Ok(files)
}

async fn put_small(
    store: &dyn ObjectStore,
    prefix: &str,
    known: &HashSet<BlobRef>,
    file: LocalFile,
    uploaded: &AtomicU64,
) -> Result<(String, BlobRef)> {
    let path = file.path;
    // Hash and send the same buffer, so a file being appended to still matches its key.
    let (bytes, blob) = tokio::task::spawn_blocking(move || {
        let bytes = fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
        let blob = BlobRef {
            sha256: Digest::of(&bytes),
            size: bytes.len() as u64,
        };
        anyhow::Ok((bytes, blob))
    })
    .await??;
    let key = blob_key(prefix, &blob.sha256);
    if !known.contains(&blob) && !is_stored(store, &key, blob.size).await? {
        store
            .put(&key, bytes.into())
            .await
            .with_context(|| format!("cannot upload {}", file.name))?;
        uploaded.fetch_add(blob.size, Ordering::Relaxed);
    }
    Ok((file.name, blob))
}

async fn put_large(
    store: &dyn ObjectStore,
    prefix: &str,
    known: &HashSet<BlobRef>,
    file: LocalFile,
    uploaded: &AtomicU64,
) -> Result<(String, BlobRef)> {
    let path = file.path.clone();
    let blob = tokio::task::spawn_blocking(move || {
        hash_file(&path).with_context(|| format!("cannot read {}", path.display()))
    })
    .await??;
    let key = blob_key(prefix, &blob.sha256);
    if known.contains(&blob) || is_stored(store, &key, blob.size).await? {
        return Ok((file.name, blob));
    }

    let upload = store
        .put_multipart(&key)
        .await
        .with_context(|| format!("cannot upload {}", file.name))?;
    let mut writer = WriteMultipart::new_with_chunk_size(upload, PART_LEN);
    if let Err(error) = send_parts(&mut writer, &file.path, &blob).await {
        if let Err(abort) = writer.abort().await {
            tracing::warn!("cannot abort upload of {}: {abort}", file.name);
        }
        return Err(error.context(format!("cannot upload {}", file.name)));
    }
    writer
        .finish()
        .await
        .with_context(|| format!("cannot upload {}", file.name))?;
    uploaded.fetch_add(blob.size, Ordering::Relaxed);
    Ok((file.name, blob))
}

/// Queues the whole file, failing if it no longer matches the digest it is stored under.
async fn send_parts(writer: &mut WriteMultipart, path: &Path, blob: &BlobRef) -> Result<()> {
    // Stops at the hashed length, so a file that is only appended to still uploads.
    let mut source = tokio::fs::File::open(path).await?.take(blob.size);
    let mut hasher = Sha256::new();
    loop {
        let mut part = Vec::with_capacity(PART_LEN);
        (&mut source)
            .take(PART_LEN as u64)
            .read_to_end(&mut part)
            .await?;
        if part.is_empty() {
            break;
        }
        hasher.update(&part);
        writer.wait_for_capacity(PART_CONCURRENCY).await?;
        writer.put(part.into());
    }
    ensure!(
        finish_digest(hasher)? == blob.sha256,
        "file changed while uploading"
    );
    Ok(())
}

fn hash_file(path: &Path) -> Result<BlobRef> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0; 256 * 1024];
    let mut size = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    Ok(BlobRef {
        sha256: finish_digest(hasher)?,
        size,
    })
}

fn finish_digest(hasher: Sha256) -> Result<Digest> {
    Ok(format!("{:x}", hasher.finalize()).parse()?)
}

async fn is_stored(store: &dyn ObjectStore, key: &Key, size: u64) -> Result<bool> {
    match store.head(key).await {
        Ok(meta) => Ok(meta.size == size),
        Err(object_store::Error::NotFound { .. }) => Ok(false),
        Err(error) => Err(error).context("cannot look up blob"),
    }
}

// ---------------------------------------------------------------------------
// Download
// ---------------------------------------------------------------------------

async fn read_manifest(
    store: &dyn ObjectStore,
    prefix: &str,
    run_id: &str,
) -> Result<Option<Manifest>> {
    let bytes = match store.get(&manifest_key(prefix, run_id)).await {
        Ok(object) => object.bytes().await.context("cannot read manifest")?,
        Err(object_store::Error::NotFound { .. }) => return Ok(None),
        Err(error) => return Err(error).context("cannot read manifest"),
    };
    let manifest: Manifest = serde_json::from_slice(&bytes).context("invalid manifest")?;
    ensure!(
        manifest.version == MANIFEST_VERSION,
        "unsupported manifest version {}",
        manifest.version
    );
    ensure!(
        manifest.run_id == run_id,
        "manifest belongs to run {:?}",
        manifest.run_id
    );
    Ok(Some(manifest))
}

async fn pull(store: &dyn ObjectStore, config: &TbConfig, run_id: &str, dest: &Path) -> Result<()> {
    let prefix = &config.storage.prefix;
    let manifest = read_manifest(store, prefix, run_id)
        .await?
        .ok_or_else(|| anyhow!("run {run_id} is not in storage"))?;
    for name in manifest.files.keys() {
        ensure!(is_safe_name(name), "unsafe path in manifest: {name:?}");
    }

    let runs_dir = config.runs_dir();
    tokio::fs::create_dir_all(&runs_dir).await?;
    // Run IDs cannot start with a dot, so a partial download is never mistaken for a run.
    let staging = tempfile::Builder::new()
        .prefix(".download-")
        .tempdir_in(&runs_dir)?;
    // tempdir is 0700; keep the parent private and rename a normal directory out of it.
    let root = staging.path().join("run");
    tokio::fs::create_dir(&root).await?;
    let failed = AtomicBool::new(false);
    let results: Vec<Result<()>> = stream::iter(manifest.files)
        .map(|(name, blob)| {
            let failed = &failed;
            let dest_path = root.join(&name);
            async move {
                if failed.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let result = fetch(store, prefix, dest_path, name, blob).await;
                if result.is_err() {
                    failed.store(true, Ordering::Relaxed);
                }
                result
            }
        })
        .buffer_unordered(FILE_CONCURRENCY)
        .collect()
        .await;
    for result in results {
        result?;
    }
    tokio::fs::rename(&root, dest)
        .await
        .with_context(|| format!("cannot move run into {}", dest.display()))?;
    let _ = staging.close();
    Ok(())
}

fn is_safe_name(name: &str) -> bool {
    !name.contains('\0')
        && name.split('/').all(|part| !part.is_empty() && part != ".")
        && Path::new(name)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

async fn fetch(
    store: &dyn ObjectStore,
    prefix: &str,
    path: PathBuf,
    name: String,
    blob: BlobRef,
) -> Result<()> {
    let object = store
        .get(&blob_key(prefix, &blob.sha256))
        .await
        .with_context(|| format!("cannot download {name}"))?;
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut file = tokio::fs::File::create_new(&path).await?;
    let mut chunks = object.into_stream();
    let mut hasher = Sha256::new();
    while let Some(chunk) = chunks
        .try_next()
        .await
        .with_context(|| format!("cannot download {name}"))?
    {
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
    }
    ensure!(
        finish_digest(hasher)? == blob.sha256,
        "{name} is corrupt in storage"
    );
    file.sync_all().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::extract::{Request, State};
    use axum::http::{HeaderMap, Method, StatusCode, header};
    use axum::response::{IntoResponse, Response};
    use object_store::memory::InMemory;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use tb_core::BaseDirs;
    use tempfile::TempDir;

    struct Fixture {
        root: TempDir,
        config: TbConfig,
        run: RunRecord,
        remote: Arc<InMemory>,
        service: SyncService,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let mut config = TbConfig::for_dirs(&BaseDirs {
                home: root.path().into(),
                config: root.path().join("config"),
                data: root.path().join("data"),
                cache: root.path().join("cache"),
                runtime: None,
            });
            config.storage.bucket = Some("bench".into());
            let run = RunRecord {
                run_id: "r1".into(),
                status: RunStatus::Completed,
                ..Default::default()
            };
            let remote = Arc::new(InMemory::new());
            let service = SyncService::default();
            *lock(&service.inner.client) = Some((config.storage.clone(), remote.clone()));
            let fx = Self {
                root,
                config,
                run,
                remote,
                service,
            };
            fx.write("run.json", b"{}");
            fx.write("trials/t1/agent.log", b"same");
            fx.write("trials/t2/agent.log", b"same");
            fx.write("trials/t2/artifacts/a b%2F#.txt", b"");
            fx
        }

        fn dir(&self) -> PathBuf {
            self.config.runs_dir().join("r1")
        }

        fn write(&self, name: &str, bytes: &[u8]) {
            let path = self.dir().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }

        async fn upload(&self) -> Result<Manifest> {
            self.service.upload_now(&self.config, &self.run).await
        }

        async fn keys(&self) -> Vec<String> {
            let objects: Vec<_> = self.remote.list(None).try_collect().await.unwrap();
            objects.into_iter().map(|o| o.location.into()).collect()
        }

        async fn put_manifest(&self, manifest: &Manifest) {
            let bytes = serde_json::to_vec(manifest).unwrap();
            let key = manifest_key("tetrabench", "r1");
            self.remote.put(&key, bytes.into()).await.unwrap();
        }
    }

    #[tokio::test]
    async fn queued_upload_cannot_publish_a_resumed_run() -> Result<()> {
        let fx = Fixture::new();
        fs::remove_file(fx.dir().join("run.json"))?;
        let writer = tb_core::RunWriter::create(fx.config.runs_dir(), &fx.run)?;
        let previous = fx.upload().await?;
        writer.update_meta(&RunRecord {
            status: RunStatus::Running,
            ..fx.run.clone()
        })?;
        assert!(fx.upload().await.is_err());
        assert_eq!(fx.service.manifest(&fx.config, "r1").await?, Some(previous));
        Ok(())
    }

    #[tokio::test]
    async fn round_trip_dedups_and_restores_every_file() {
        let fx = Fixture::new();
        let big: Vec<u8> = (0..PART_LEN * 2 + 77).map(|i| (i % 251) as u8).collect();
        fx.write("results.parquet", &big);
        let manifest = fx.upload().await.unwrap();
        assert_eq!(manifest.files.len(), 5);
        // Two identical logs share a blob: four blobs and the manifest.
        assert_eq!(fx.keys().await.len(), 5);
        let sent = fx.service.bytes_synced();
        assert!(sent > big.len() as u64);
        fx.upload().await.unwrap();
        assert_eq!(fx.service.bytes_synced(), sent);

        fs::rename(fx.dir(), fx.root.path().join("original")).unwrap();
        let restored = fx.service.download(&fx.config, "r1").await.unwrap();
        assert_eq!(restored, fx.dir());
        for name in manifest.files.keys() {
            assert_eq!(
                fs::read(restored.join(name)).unwrap(),
                fs::read(fx.root.path().join("original").join(name)).unwrap(),
                "{name}"
            );
        }
        // Only the run itself is left behind.
        assert_eq!(fs::read_dir(fx.config.runs_dir()).unwrap().count(), 1);
        let again = fx.service.download(&fx.config, "r1").await.unwrap_err();
        assert!(again.to_string().contains("already exists"));
    }

    #[tokio::test]
    async fn range_reads_fetch_part_of_a_blob() {
        let fx = Fixture::new();
        fx.write("log", b"0123456789");
        let digest = fx.upload().await.unwrap().files["log"].sha256;
        for (range, expected) in [(2..5, "234"), (8..99, "89"), (4..4, "")] {
            let bytes = fx.service.read_range(&fx.config, &digest, range).await;
            assert_eq!(bytes.unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn reupload_publishes_changes_and_repairs_truncated_blobs() {
        let fx = Fixture::new();
        let digest = Digest::of(b"same");
        let key = blob_key("tetrabench", &digest);
        fx.remote.put(&key, "sa".into()).await.unwrap();
        let first = fx.upload().await.unwrap();
        assert_eq!(fx.remote.head(&key).await.unwrap().size, 4);

        fx.write("run.json", b"{\"changed\":1}");
        let second = fx.upload().await.unwrap();
        assert_ne!(first.files["run.json"], second.files["run.json"]);
        let stored = fx.service.manifest(&fx.config, "r1").await.unwrap();
        assert_eq!(stored, Some(second));
        assert_eq!(fx.service.manifest(&fx.config, "r2").await.unwrap(), None);
    }

    #[tokio::test]
    async fn symlinks_are_not_uploaded() {
        let fx = Fixture::new();
        let secret = fx.root.path().join("secret");
        fs::write(&secret, "hunter2").unwrap();
        symlink(&secret, fx.dir().join("link")).unwrap();
        symlink(fx.root.path(), fx.dir().join("dir")).unwrap();
        assert_eq!(fx.upload().await.unwrap().files.len(), 4);
    }

    #[tokio::test]
    async fn large_file_changed_after_hashing_is_not_stored() {
        let fx = Fixture::new();
        fx.write("big", b"new contents");
        let blob = BlobRef {
            sha256: Digest::of(b"old contents"),
            size: 12,
        };
        let key = blob_key("tetrabench", &blob.sha256);
        let upload = fx.remote.put_multipart(&key).await.unwrap();
        let mut writer = WriteMultipart::new(upload);
        let error = send_parts(&mut writer, &fx.dir().join("big"), &blob).await;
        assert!(error.unwrap_err().to_string().contains("changed"));
        writer.abort().await.unwrap();
        assert!(fx.keys().await.is_empty());
    }

    #[tokio::test]
    async fn corrupt_or_hostile_remote_runs_leave_nothing_behind() {
        let fx = Fixture::new();
        let manifest = fx.upload().await.unwrap();
        fs::remove_dir_all(fx.dir()).unwrap();

        let key = blob_key("tetrabench", &Digest::of(b"same"));
        fx.remote.put(&key, "evil".into()).await.unwrap();
        let error = fx.service.download(&fx.config, "r1").await.unwrap_err();
        assert!(error.to_string().contains("corrupt"), "{error:#}");

        for name in ["../x", "/etc/x", "a//b", "a/./b", "", "a/"] {
            let mut bad = manifest.clone();
            bad.files.insert(name.into(), manifest.files["run.json"]);
            fx.put_manifest(&bad).await;
            let error = fx.service.download(&fx.config, "r1").await.unwrap_err();
            assert!(error.to_string().contains("unsafe path"), "{error:#}");
        }
        assert_eq!(fs::read_dir(fx.config.runs_dir()).unwrap().count(), 0);
        assert!(fx.service.download(&fx.config, "../r1").await.is_err());
    }

    #[tokio::test]
    async fn background_upload_reports_status() {
        let mut fx = Fixture::new();
        assert_eq!(fx.service.status(), (None, 0));
        fx.service.upload(&fx.config, &fx.run);
        assert_eq!(fx.service.status(), (None, 1));
        while fx.service.status().1 > 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(fx.service.status(), (Some(true), 0));

        // A missing local run is not a storage problem.
        fx.run.run_id = "missing".into();
        assert!(fx.upload().await.is_err());
        assert_eq!(fx.service.status(), (Some(true), 0));

        fx.config.storage.bucket = None;
        fx.service.upload(&fx.config, &fx.run);
        assert_eq!(fx.service.status().1, 0);
    }

    #[test]
    fn upload_outside_a_runtime_does_not_panic() {
        let fx = Fixture::new();
        fx.service.upload(&fx.config, &fx.run);
        assert_eq!(fx.service.status(), (None, 0));
    }

    #[test]
    fn tigris_buckets_are_addressed_by_host() {
        for (endpoint, expected) in [
            ("https://t3.storage.dev", ("https://b.t3.storage.dev", true)),
            (
                "https://b.t3.storage.dev/",
                ("https://b.t3.storage.dev", true),
            ),
            (
                "https://fly.storage.tigris.dev",
                ("https://b.fly.storage.tigris.dev", true),
            ),
            ("http://127.0.0.1:9000", ("http://127.0.0.1:9000", false)),
            ("https://notstorage.dev", ("https://notstorage.dev", false)),
        ] {
            let (url, hosted) = bucket_endpoint(endpoint, "b").unwrap();
            assert_eq!((url.as_str(), hosted), expected);
        }
    }

    // -- over HTTP ----------------------------------------------------------

    /// Just enough S3 for single-request objects, backed by the in-memory store.
    async fn s3(State(remote): State<Arc<InMemory>>, request: Request) -> Response {
        let signed = |headers: &HeaderMap| {
            headers
                .get(header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.contains("Credential=test-id/"))
        };
        if !signed(request.headers()) {
            return StatusCode::FORBIDDEN.into_response();
        }
        let Some(key) = request.uri().path().strip_prefix("/bench/") else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let key = Key::parse(key).unwrap();
        if request.method() == Method::PUT {
            let bytes = axum::body::to_bytes(request.into_body(), usize::MAX)
                .await
                .unwrap();
            remote.put(&key, bytes.into()).await.unwrap();
            return [(header::ETAG, "\"e\"")].into_response();
        }
        let Ok(object) = remote.get(&key).await else {
            return StatusCode::NOT_FOUND.into_response();
        };
        Response::builder()
            .header(header::ETAG, "\"e\"")
            .header(header::LAST_MODIFIED, "Thu, 01 Jan 2026 00:00:00 GMT")
            .header(header::CONTENT_LENGTH, object.meta.size)
            .body(Body::from(object.bytes().await.unwrap()))
            .unwrap()
    }

    #[tokio::test]
    async fn configured_credentials_sign_requests_and_rejection_is_reported() {
        let mut fx = Fixture::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        fx.config.storage.endpoint = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new()
            .fallback(s3)
            .with_state(fx.remote.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });

        let secret = |name: &str, value: &str| {
            let path = fx.root.path().join(name);
            fs::write(&path, value).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            Some(SecretRef::File(path))
        };
        let (good, bad) = (secret("id", "test-id\n"), secret("bad", "other"));
        let key = secret("key", "hunter2");
        fx.config.storage.secret_access_key = key;

        fx.config.storage.access_key_id = bad;
        let error = fx.upload().await.unwrap_err();
        assert!(!format!("{error:?}").contains("hunter2"));
        assert_eq!(fx.service.status(), (Some(false), 0));
        assert!(lock(&fx.service.inner.client).is_none());

        fx.config.storage.access_key_id = good;
        fx.upload().await.unwrap();
        assert_eq!(fx.service.status(), (Some(true), 0));
        fs::remove_dir_all(fx.dir()).unwrap();
        fx.service.download(&fx.config, "r1").await.unwrap();
        assert_eq!(fs::read(fx.dir().join("run.json")).unwrap(), b"{}");
    }
}
