//! Pre-baked harness layers.
//!
//! A layer is a self-contained tree that engines mount read-only at
//! [`LAYER_MOUNT`], plus a deterministic tar of the same tree for engines that
//! cannot bind-mount the host (Docker put-archive, SSH, Modal).
//!
//! ```text
//! <root>/<harness>-<version>-<arch>/
//!   manifest.json     LayerInfo
//!   rootfs/           mount this at /opt/tb-harness
//!     bin/<binary>    launcher
//!   <sha256>.tar      rootfs/ contents, paths relative to /opt/tb-harness
//! ```
//!
//! Layers are built in a staging directory and renamed into place, so a layer
//! directory with a manifest is always complete. Callers hold a shared lock on
//! a layer while its [`HarnessLayer`] is alive, which keeps `prune_layers` from
//! deleting it under a running trial.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufWriter, Read, Write};
use std::os::unix::fs::{FileExt, PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

/// Where engines mount a layer inside the sandbox.
pub const LAYER_MOUNT: &str = "/opt/tb-harness";

const FORMAT: u32 = 1;
const MANIFEST: &str = "manifest.json";
const ROOTFS: &str = "rootfs";
const STAGING: &str = ".staging-";
const LOCKS: &str = ".locks";
/// Newest glibc a copied host binary may require. Vendor builds sit well below
/// this; distro builds do not and would fail inside older task images.
const MAX_NATIVE_GLIBC: GlibcVersion = GlibcVersion(2, 31);
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
const NPM_TIMEOUT: Duration = Duration::from_secs(600);

/// How the harness got into the layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayerSource {
    /// Copied from a matching native install on this host.
    HostNative,
    /// Installed from npm; the entry point is a native binary.
    NpmNative,
    /// Installed from npm; runs on the Node runtime bundled in the layer.
    NpmNode,
}

/// Contents of a layer's `manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerInfo {
    pub format: u32,
    pub harness: String,
    pub version: String,
    pub arch: String,
    pub binary: String,
    pub source: LayerSource,
    /// Hex SHA-256 of the tar, which is also its file name.
    pub digest: String,
    pub tar_bytes: u64,
    /// Oldest glibc the entry binary runs on. `None` means statically linked.
    pub min_glibc: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// An flock released on drop. Closing the file is not enough: a child forked by
/// another thread holds a copy of the descriptor, and so the lock, until it execs.
#[derive(Debug)]
struct LockFile(File);

impl Drop for LockFile {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// A ready layer. Keep it alive for as long as a sandbox uses the files.
#[derive(Debug, Clone)]
pub struct HarnessLayer {
    pub info: LayerInfo,
    dir: PathBuf,
    _lease: Arc<LockFile>,
}

impl HarnessLayer {
    /// Host directory to bind-mount read-only at [`LAYER_MOUNT`].
    pub fn rootfs(&self) -> PathBuf {
        self.dir.join(ROOTFS)
    }

    /// Tar whose entries are relative to [`LAYER_MOUNT`].
    pub fn tar_path(&self) -> PathBuf {
        tar_path(&self.dir, &self.info.digest)
    }

    /// Absolute launcher path inside the sandbox.
    pub fn sandbox_binary(&self) -> String {
        format!("{LAYER_MOUNT}/bin/{}", self.info.binary)
    }

    /// Rehash the tar. `ensure_layer` only checks presence and size.
    pub fn verify(&self) -> Result<()> {
        let mut hasher = Sha256::new();
        io::copy(&mut File::open(self.tar_path())?, &mut hasher)?;
        let actual = hex::encode(hasher.finalize());
        ensure!(
            actual == self.info.digest,
            "layer tar digest mismatch: expected {}, got {actual}",
            self.info.digest
        );
        Ok(())
    }
}

/// One cache entry as seen by [`HarnessLayerCache::inspect_layers`].
#[derive(Debug, Clone, Serialize)]
pub struct LayerStatus {
    pub key: String,
    pub path: PathBuf,
    /// `None` when the entry is incomplete; `ensure_layer` will rebuild it.
    pub info: Option<LayerInfo>,
    pub disk_bytes: u64,
    pub last_used: Option<DateTime<Utc>>,
    pub in_use: bool,
}

#[derive(Debug, Clone, Default)]
pub struct PruneOptions {
    /// Only remove layers unused for at least this long. `None` removes every
    /// layer that is not in use.
    pub unused_for: Option<Duration>,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PruneReport {
    pub removed: Vec<String>,
    pub in_use: Vec<String>,
    pub freed_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct HarnessLayerCache {
    root: PathBuf,
    search_path: OsString,
    max_native_glibc: GlibcVersion,
}

struct LayerSpec<'a> {
    harness: &'a str,
    version: &'a str,
    binary: &'a str,
    package: &'a str,
}

struct Built {
    source: LayerSource,
    min_glibc: Option<GlibcVersion>,
}

impl HarnessLayerCache {
    /// Cache at `$XDG_CACHE_HOME/tetrabench/layers` (`~/.cache` by default).
    pub fn new() -> Result<Self> {
        let cache = dirs::cache_dir().context("cannot determine the user cache directory")?;
        Ok(Self::with_root(cache.join("tetrabench/layers")))
    }

    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            search_path: std::env::var_os("PATH").unwrap_or_default(),
            max_native_glibc: MAX_NATIVE_GLIBC,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Return the layer for `harness`, building it on first use. `version`
    /// defaults to the adapter's pinned version and must be exact.
    pub async fn ensure_layer(&self, harness: &str, version: Option<&str>) -> Result<HarnessLayer> {
        let cache = self.clone();
        let harness = harness.to_owned();
        let version = version.map(str::to_owned);
        tokio::task::spawn_blocking(move || {
            cache.ensure_layer_blocking(&harness, version.as_deref())
        })
        .await
        .context("layer build task failed")?
    }

    pub fn ensure_layer_blocking(
        &self,
        harness: &str,
        version: Option<&str>,
    ) -> Result<HarnessLayer> {
        let adapter = crate::registry::lookup(harness)?;
        let package = adapter
            .package()
            .with_context(|| format!("harness {} does not use a layer", adapter.name()))?;
        let version = version.unwrap_or_else(|| adapter.default_version());
        self.ensure_spec(&LayerSpec {
            harness: adapter.name(),
            version: version.strip_prefix('v').unwrap_or(version),
            binary: adapter.binary(),
            package,
        })
    }

    fn ensure_spec(&self, spec: &LayerSpec<'_>) -> Result<HarnessLayer> {
        validate_component("harness", spec.harness)?;
        validate_component("binary", spec.binary)?;
        validate_component("version", spec.version)?;
        ensure!(
            spec.version.starts_with(|c: char| c.is_ascii_digit()),
            "harness version must be exact, got {:?}",
            spec.version
        );

        let key = layer_key(spec.harness, spec.version);
        let dir = self.root.join(&key);
        fs::create_dir_all(self.root.join(LOCKS))
            .with_context(|| format!("create layer cache {}", self.root.display()))?;

        // Prune needs this lock exclusively, so from here on it leaves us alone.
        let lease = self.lock_file(&key, "use")?;
        lease.0.lock_shared()?;
        lease.0.set_modified(SystemTime::now())?;
        let lease = Arc::new(lease);
        let ready = |info| HarnessLayer {
            info,
            dir: dir.clone(),
            _lease: lease.clone(),
        };

        if let Some(info) = read_layer(&dir) {
            return Ok(ready(info));
        }
        let build_lock = self.lock_file(&key, "build")?;
        build_lock.0.lock()?;
        if let Some(info) = read_layer(&dir) {
            return Ok(ready(info));
        }

        let started = Instant::now();
        let info = self
            .build(spec, &key, &dir)
            .with_context(|| format!("build harness layer {key}"))?;
        tracing::info!(
            layer = %key,
            source = ?info.source,
            digest = %info.digest,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "built harness layer"
        );
        Ok(ready(info))
    }

    fn build(&self, spec: &LayerSpec<'_>, key: &str, dir: &Path) -> Result<LayerInfo> {
        let staging = self.staging_dir(key)?;
        let publish = staging.path().join("publish");
        let rootfs = publish.join(ROOTFS);
        fs::create_dir_all(rootfs.join("bin"))?;

        let built = match self.stage_host_native(spec, &rootfs) {
            Some(built) => built,
            None => self.stage_npm(spec, staging.path(), &rootfs)?,
        };
        normalize_modes(&rootfs)?;
        let (digest, tar_bytes) = write_tar(&rootfs, &publish)?;
        let info = LayerInfo {
            format: FORMAT,
            harness: spec.harness.to_owned(),
            version: spec.version.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            binary: spec.binary.to_owned(),
            source: built.source,
            digest,
            tar_bytes,
            min_glibc: built.min_glibc.map(|v| v.to_string()),
            created_at: Utc::now(),
        };
        let mut manifest = File::create(publish.join(MANIFEST))?;
        manifest.write_all(&serde_json::to_vec_pretty(&info)?)?;
        manifest.sync_all()?;
        for path in [&publish, &rootfs, &rootfs.join("bin")] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        }

        // An entry that failed validation is moved aside and dropped with staging.
        match fs::rename(dir, staging.path().join("stale")) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(error).context("move incomplete layer aside");
            }
            _ => {}
        }
        fs::rename(&publish, dir).context("publish layer")?;
        File::open(&self.root)?.sync_all()?;
        Ok(info)
    }

    /// Copy the first matching native install on `PATH`, if there is one.
    fn stage_host_native(&self, spec: &LayerSpec<'_>, rootfs: &Path) -> Option<Built> {
        for candidate in self.host_binaries(spec.binary) {
            match self.stage_native(spec, &candidate, rootfs, true) {
                Ok(min_glibc) => {
                    return Some(Built {
                        source: LayerSource::HostNative,
                        min_glibc,
                    });
                }
                Err(error) => {
                    tracing::debug!(path = %candidate.display(), "skipping host binary: {error:#}");
                    let _ = fs::remove_dir_all(rootfs.join("pkg"));
                }
            }
        }
        None
    }

    fn stage_native(
        &self,
        spec: &LayerSpec<'_>,
        binary: &Path,
        rootfs: &Path,
        check_version: bool,
    ) -> Result<Option<GlibcVersion>> {
        let elf = ElfInfo::read(binary)?;
        ensure!(elf.is_native_arch(), "built for another architecture");
        let extra: Vec<_> = elf.needed.iter().filter(|l| !is_glibc(l)).collect();
        ensure!(extra.is_empty(), "needs non-glibc libraries {extra:?}");
        ensure!(
            elf.min_glibc <= Some(self.max_native_glibc),
            "needs glibc {:?}",
            elf.min_glibc
        );

        let package_root = package_root(binary, spec.version);
        if check_version && package_root.is_none() {
            let reported = probe_version(binary)?;
            ensure!(
                mentions_version(&reported, spec.version),
                "reports {:?}, want {}",
                reported.trim(),
                spec.version
            );
        }

        let pkg = rootfs.join("pkg");
        let entry = match package_root {
            Some(root) => {
                copy_tree(&root, &pkg)?;
                binary.strip_prefix(&root)?.to_owned()
            }
            None => {
                fs::create_dir_all(&pkg)?;
                fs::copy(binary, pkg.join(spec.binary))?;
                PathBuf::from(spec.binary)
            }
        };
        symlink(
            Path::new("../pkg").join(entry),
            rootfs.join("bin").join(spec.binary),
        )?;
        Ok(elf.min_glibc)
    }

    fn stage_npm(&self, spec: &LayerSpec<'_>, staging: &Path, rootfs: &Path) -> Result<Built> {
        let node = self
            .host_binaries("node")
            .into_iter()
            .find(|path| ElfInfo::read(path).is_ok_and(|elf| elf.is_native_arch()))
            .context("no native `node` on PATH; needed to install npm harnesses")?;
        let npm = self
            .host_binaries("npm")
            .into_iter()
            .next()
            .context("no `npm` on PATH; needed to install npm harnesses")?;

        let prefix = staging.join("npm");
        fs::create_dir(&prefix)?;
        let mut path = node
            .parent()
            .unwrap_or(Path::new("/"))
            .as_os_str()
            .to_owned();
        path.push(":");
        path.push(&self.search_path);
        // Install scripts must not inherit the daemon's API keys or ~/.npmrc.
        let home = tempfile::tempdir()?;
        let mut command = Command::new(npm);
        command
            .args(["install", "--no-audit", "--no-fund", "--omit=dev"])
            .args(["--global=false", "--loglevel=error", "--prefix"])
            .arg(&prefix)
            .arg(format!("{}@{}", spec.package, spec.version))
            .current_dir(&prefix)
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", path)
            .env("MISE_SKIP_RESHIM", "1");
        run(&mut command, &staging.join("npm.log"), NPM_TIMEOUT)
            .with_context(|| format!("npm install {}@{}", spec.package, spec.version))?;

        let entry = prefix.join("node_modules/.bin").join(spec.binary);
        let entry = fs::canonicalize(&entry)
            .with_context(|| format!("{} does not provide `{}`", spec.package, spec.binary))?;
        let prefix = fs::canonicalize(&prefix)?;
        let relative = entry
            .strip_prefix(&prefix)
            .context("npm entry point is outside the install prefix")?;

        if ElfInfo::read(&entry).is_ok() {
            let min_glibc = self.stage_native(spec, &entry, rootfs, false)?;
            return Ok(Built {
                source: LayerSource::NpmNative,
                min_glibc,
            });
        }

        ensure!(
            is_node_script(&entry)?,
            "{} is neither a native binary nor a Node script",
            relative.display()
        );
        fs::rename(&prefix, rootfs.join("npm"))?;
        let min_glibc = stage_node(&node, rootfs)?;
        let entry = relative
            .to_str()
            .filter(|p| !p.contains(['\'', '\n']))
            .context("npm entry point has an unsupported path")?;
        let launcher = rootfs.join("bin").join(spec.binary);
        fs::write(&launcher, node_launcher(entry))?;
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o755))?;
        Ok(Built {
            source: LayerSource::NpmNode,
            min_glibc,
        })
    }

    /// Real files behind `name` on `PATH`, seeing through mise and npm shims.
    fn host_binaries(&self, name: &str) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for dir in std::env::split_paths(&self.search_path).filter(|d| d.is_absolute()) {
            let path = dir.join(name);
            let Ok(mut real) = fs::canonicalize(&path) else {
                continue;
            };
            if real.file_name() == Some(OsStr::new("mise")) {
                let Some(target) = mise_which(&real, name) else {
                    continue;
                };
                real = target;
            }
            if let Some(target) = shell_shim_target(&real) {
                real = target;
            }
            let executable = fs::metadata(&real)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0);
            if executable && !found.contains(&real) {
                found.push(real);
            }
        }
        found
    }

    /// List cache entries, including incomplete ones, sorted by key.
    pub fn inspect_layers(&self) -> Result<Vec<LayerStatus>> {
        let mut layers = Vec::new();
        for name in self.entries()? {
            if name.starts_with('.') {
                continue;
            }
            let path = self.root.join(&name);
            let lock = File::open(self.lock_path(&name, "use")).ok().map(LockFile);
            let last_used = lock
                .as_ref()
                .and_then(|file| file.0.metadata().ok()?.modified().ok())
                .map(DateTime::<Utc>::from);
            let in_use = match lock.as_ref().map(|file| file.0.try_lock()) {
                Some(Err(TryLockError::WouldBlock)) => true,
                Some(Err(TryLockError::Error(error))) => return Err(error.into()),
                Some(Ok(())) | None => false,
            };
            layers.push(LayerStatus {
                info: read_layer(&path),
                disk_bytes: tree_bytes(&path),
                key: name,
                path,
                last_used,
                in_use,
            });
        }
        Ok(layers)
    }

    /// Delete unused layers and staging directories left by killed builds.
    pub fn prune_layers(&self, options: &PruneOptions) -> Result<PruneReport> {
        let mut by_key: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for name in self.entries()? {
            let key = match name.strip_prefix(STAGING) {
                Some(rest) => rest.rsplit_once('.').map_or(rest, |(key, _)| key),
                None if name.starts_with('.') => continue,
                None => &name,
            };
            by_key.entry(key.to_owned()).or_default().push(name.clone());
        }
        if by_key.is_empty() {
            return Ok(PruneReport::default());
        }

        fs::create_dir_all(self.root.join(LOCKS))?;
        let mut report = PruneReport::default();
        for (key, names) in by_key {
            let lock_known = self.lock_path(&key, "use").exists();
            let lock = self.lock_file(&key, "use")?;
            match lock.0.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => {
                    report.in_use.push(key);
                    continue;
                }
                Err(TryLockError::Error(error)) => return Err(error.into()),
            }
            let idle = SystemTime::now()
                .duration_since(lock.0.metadata()?.modified()?)
                .unwrap_or_default();
            let expired = !lock_known || options.unused_for.is_none_or(|limit| idle >= limit);
            for name in names {
                let staging = name.starts_with(STAGING);
                if !staging && !expired {
                    continue;
                }
                let path = self.root.join(&name);
                let bytes = tree_bytes(&path);
                if !options.dry_run {
                    if staging {
                        fs::remove_dir_all(&path)?;
                    } else {
                        // Rename first so a killed prune never leaves half a layer.
                        let trash = self.staging_dir(&key)?;
                        fs::rename(&path, trash.path().join("pruned"))?;
                        trash.close()?;
                    }
                }
                report.freed_bytes += bytes;
                report.removed.push(name);
            }
        }
        Ok(report)
    }

    fn entries(&self) -> Result<Vec<String>> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error).context("read layer cache"),
        };
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && let Ok(name) = entry.file_name().into_string()
            {
                names.push(name);
            }
        }
        names.sort();
        Ok(names)
    }

    fn staging_dir(&self, key: &str) -> Result<tempfile::TempDir> {
        tempfile::Builder::new()
            .prefix(&format!("{STAGING}{key}."))
            .tempdir_in(&self.root)
            .context("create layer staging directory")
    }

    fn lock_path(&self, key: &str, kind: &str) -> PathBuf {
        self.root.join(LOCKS).join(format!("{key}.{kind}"))
    }

    fn lock_file(&self, key: &str, kind: &str) -> Result<LockFile> {
        let path = self.lock_path(key, kind);
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .map(LockFile)
            .with_context(|| format!("open lock {}", path.display()))
    }
}

fn layer_key(harness: &str, version: &str) -> String {
    format!("{harness}-{version}-{}", std::env::consts::ARCH)
}

fn validate_component(what: &str, value: &str) -> Result<()> {
    ensure!(
        value.starts_with(|c: char| c.is_ascii_alphanumeric())
            && value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c)),
        "invalid {what} {value:?}"
    );
    Ok(())
}

fn tar_path(dir: &Path, digest: &str) -> PathBuf {
    dir.join(format!("{digest}.tar"))
}

/// Load a layer if it is complete.
fn read_layer(dir: &Path) -> Option<LayerInfo> {
    let info: LayerInfo = serde_json::from_slice(&fs::read(dir.join(MANIFEST)).ok()?).ok()?;
    let tar = fs::metadata(tar_path(dir, &info.digest)).ok()?;
    let launcher = fs::metadata(dir.join(ROOTFS).join("bin").join(&info.binary)).ok()?;
    (info.format == FORMAT && tar.len() == info.tar_bytes && launcher.is_file()).then_some(info)
}

fn tree_bytes(path: &Path) -> u64 {
    WalkDir::new(path)
        .into_iter()
        .filter_map(|entry| entry.ok()?.metadata().ok())
        .filter(|meta| meta.is_file())
        .map(|meta| meta.len())
        .sum()
}

// --- host discovery ---------------------------------------------------------

fn mise_which(mise: &Path, name: &str) -> Option<PathBuf> {
    let output = Command::new(mise)
        .args(["which", name])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    fs::canonicalize(String::from_utf8(output.stdout).ok()?.trim()).ok()
}

/// Target of a package-manager `.bin` shell shim (`exec "$basedir/..." "$@"`).
fn shell_shim_target(path: &Path) -> Option<PathBuf> {
    if fs::metadata(path).ok()?.len() > 8192 {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    if !text.starts_with("#!") {
        return None;
    }
    let target = text.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("exec \"$basedir/")?;
        rest.strip_suffix("\" \"$@\"")
    })?;
    if target.contains(['"', '$', '`']) {
        return None;
    }
    fs::canonicalize(path.parent()?.join(target)).ok()
}

/// Directory of the package that ships `binary`, so its assets come along.
/// Requires package metadata with the exact version, which keeps a stray
/// `package.json` in a home directory from pulling in the whole home.
fn package_root(binary: &Path, version: &str) -> Option<PathBuf> {
    let dir = binary.parent()?;
    let parent = dir
        .parent()
        .filter(|_| dir.file_name() == Some(OsStr::new("bin")));
    [Some(dir), parent].into_iter().flatten().find_map(|root| {
        let matches = ["package.json", "codex-package.json"].iter().any(|name| {
            fs::read(root.join(name))
                .ok()
                .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
                .is_some_and(|json| json["version"] == version)
        });
        matches.then(|| root.to_owned())
    })
}

fn probe_version(binary: &Path) -> Result<String> {
    let home = tempfile::tempdir()?;
    let log = home.path().join("version.log");
    let mut command = Command::new(binary);
    command
        .arg("--version")
        .current_dir(home.path())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home.path());
    run(&mut command, &log, PROBE_TIMEOUT)?;
    Ok(String::from_utf8_lossy(&fs::read(log)?).into_owned())
}

fn mentions_version(output: &str, version: &str) -> bool {
    output
        .split(|c: char| !(c.is_ascii_alphanumeric() || "._+-".contains(c)))
        .any(|token| token.strip_prefix('v').unwrap_or(token) == version)
}

/// Run to completion with output in `log`, killing the process on timeout.
fn run(command: &mut Command, log: &Path, timeout: Duration) -> Result<()> {
    let output = File::create(log)?;
    command
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(output);
    let deadline = Instant::now() + timeout;
    // A concurrent fork can briefly hold a just-written executable open.
    let mut child = loop {
        match command.spawn() {
            Err(error)
                if error.kind() == io::ErrorKind::ExecutableFileBusy
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => {
                break result
                    .with_context(|| format!("start {}", command.get_program().display()))?;
            }
        }
    };
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("timed out after {}s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    if !status.success() {
        let text = String::from_utf8_lossy(&fs::read(log)?).into_owned();
        let lines: Vec<_> = text.lines().collect();
        let tail = lines[lines.len().saturating_sub(20)..].join("\n");
        bail!("{status}\n{tail}");
    }
    Ok(())
}

// --- staging ----------------------------------------------------------------

/// Copy a package, leaving out nested `node_modules`.
fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    let entries = WalkDir::new(from)
        .into_iter()
        .filter_entry(|entry| entry.file_name() != "node_modules" || entry.depth() == 0);
    for entry in entries {
        let entry = entry?;
        let target = to.join(entry.path().strip_prefix(from)?);
        let kind = entry.file_type();
        if kind.is_dir() {
            fs::create_dir_all(&target)?;
        } else if kind.is_symlink() {
            symlink(fs::read_link(entry.path())?, &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), &target)?;
        } else {
            bail!("unsupported file type at {}", entry.path().display());
        }
    }
    Ok(())
}

fn is_node_script(path: &Path) -> Result<bool> {
    let mut head = Vec::new();
    File::open(path)?.take(256).read_to_end(&mut head)?;
    let head = String::from_utf8_lossy(&head);
    let first = head.lines().next().unwrap_or_default();
    let js = path
        .extension()
        .is_some_and(|ext| ext == "js" || ext == "mjs" || ext == "cjs");
    Ok((first.starts_with("#!") && first.contains("node")) || (!first.starts_with("#!") && js))
}

/// Put Node under `runtime/`, off the sandbox `PATH` so it never shadows the
/// task's own Node. Each non-glibc library gets its own directory, letting the
/// launcher add only those the task image lacks.
fn stage_node(node: &Path, rootfs: &Path) -> Result<Option<GlibcVersion>> {
    let runtime = rootfs.join("runtime");
    fs::create_dir_all(&runtime)?;
    let elf = ElfInfo::read(node)?;
    fs::copy(node, runtime.join("node"))?;

    let mut search = vec![node.with_file_name("../lib")];
    search.extend(library_dirs());
    let min_glibc = elf.min_glibc;
    let mut seen = BTreeSet::new();
    let mut queue = VecDeque::from(elf.needed);
    while let Some(library) = queue.pop_front() {
        if is_glibc(&library) || !seen.insert(library.clone()) {
            continue;
        }
        validate_component("library", &library)?;
        let (path, info) = search
            .iter()
            .map(|dir| dir.join(&library))
            .find_map(|path| {
                let info = ElfInfo::read(&path).ok()?;
                info.is_native_arch().then_some((path, info))
            })
            .with_context(|| format!("library {library} needed by node not found"))?;
        let dir = runtime.join("lib").join(&library);
        fs::create_dir_all(&dir)?;
        fs::copy(path, dir.join(&library))?;
        queue.extend(info.needed);
    }
    Ok(min_glibc)
}

fn library_dirs() -> Vec<PathBuf> {
    let multiarch = format!("{}-linux-gnu", std::env::consts::ARCH);
    ["/usr/lib", "/lib"]
        .iter()
        .flat_map(|base| {
            [
                PathBuf::from(format!("{base}/{multiarch}")),
                PathBuf::from(format!("{base}64")),
                PathBuf::from(base),
            ]
        })
        .collect()
}

fn node_launcher(entry: &str) -> String {
    let dirs = library_dirs()
        .iter()
        .map(|dir| dir.display().to_string())
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        r#"#!/bin/sh
self=$(readlink -f "$0") || exit 127
root=${{self%/bin/*}}
extra=
for bundled in "$root"/runtime/lib/*; do
  [ -d "$bundled" ] || continue
  name=${{bundled##*/}}
  for dir in {dirs}; do
    [ -e "$dir/$name" ] && continue 2
  done
  extra=$extra$bundled:
done
if [ -n "$extra" ]; then
  export LD_LIBRARY_PATH="${{extra%:}}${{LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}}"
fi
exec "$root/runtime/node" "$root/npm/"'{entry}' "$@"
"#
    )
}

/// Make modes independent of the umask and readable by any sandbox user.
fn normalize_modes(root: &Path) -> Result<()> {
    for entry in WalkDir::new(root) {
        let entry = entry?;
        if entry.file_type().is_symlink() {
            continue;
        }
        let mode = entry.metadata()?.permissions().mode();
        let mode = if entry.file_type().is_dir() || mode & 0o111 != 0 {
            0o755
        } else {
            0o644
        };
        fs::set_permissions(entry.path(), fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

// --- tar --------------------------------------------------------------------

struct HashingWriter<W> {
    inner: W,
    hasher: Sha256,
    bytes: u64,
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.hasher.update(&buf[..written]);
        self.bytes += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Write `<out>/<sha256>.tar`. Equal trees give equal bytes: entries are
/// sorted and carry no owner or timestamp.
fn write_tar(rootfs: &Path, out: &Path) -> Result<(String, u64)> {
    let partial = out.join("layer.tar.partial");
    let writer = HashingWriter {
        inner: BufWriter::with_capacity(1 << 20, File::create(&partial)?),
        hasher: Sha256::new(),
        bytes: 0,
    };
    let mut tar = tar::Builder::new(writer);
    for entry in WalkDir::new(rootfs).min_depth(1).sort_by_file_name() {
        let entry = entry?;
        let relative = entry.path().strip_prefix(rootfs)?;
        let meta = entry.metadata()?;
        let mut header = tar::Header::new_gnu();
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_size(0);
        header.set_mode(meta.permissions().mode() & 0o777);
        if meta.is_dir() {
            header.set_entry_type(tar::EntryType::Directory);
            tar.append_data(&mut header, relative, io::empty())?;
        } else if meta.is_symlink() {
            let target = fs::read_link(entry.path())?;
            ensure!(
                stays_inside(relative, &target),
                "symlink {} -> {} leaves the layer",
                relative.display(),
                target.display()
            );
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_mode(0o777);
            tar.append_link(&mut header, relative, &target)?;
        } else {
            header.set_entry_type(tar::EntryType::Regular);
            header.set_size(meta.len());
            tar.append_data(&mut header, relative, File::open(entry.path())?)?;
        }
    }
    let writer = tar.into_inner()?;
    let digest = hex::encode(writer.hasher.finalize());
    let file = writer.inner.into_inner().map_err(|e| anyhow!("{e}"))?;
    file.sync_all()?;
    fs::rename(&partial, tar_path(out, &digest))?;
    Ok((digest, writer.bytes))
}

fn stays_inside(link: &Path, target: &Path) -> bool {
    let mut depth = link.components().count() as i64 - 1;
    for component in target.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => depth -= 1,
            Component::RootDir | Component::Prefix(_) => return false,
        }
        if depth < 0 {
            return false;
        }
    }
    true
}

// --- ELF --------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct GlibcVersion(u32, u32);

impl GlibcVersion {
    fn parse(symbol: &str) -> Option<Self> {
        let mut parts = symbol.strip_prefix("GLIBC_")?.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        Some(Self(major, minor))
    }
}

impl std::fmt::Display for GlibcVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.0, self.1)
    }
}

/// The dynamic-linking facts that decide whether a binary can move hosts.
#[derive(Debug)]
struct ElfInfo {
    machine: u16,
    needed: Vec<String>,
    min_glibc: Option<GlibcVersion>,
}

impl ElfInfo {
    /// Parse a 64-bit little-endian ELF, reading only the tables it needs.
    fn read(path: &Path) -> Result<Self> {
        const PT_LOAD: u32 = 1;
        const PT_DYNAMIC: u32 = 2;
        const DT_NEEDED: u64 = 1;
        const DT_STRTAB: u64 = 5;
        const DT_STRSZ: u64 = 10;
        const DT_VERNEED: u64 = 0x6fff_fffe;
        const DT_VERNEEDNUM: u64 = 0x6fff_ffff;

        let file = File::open(path)?;
        let header = read_at(&file, 0, 64)?;
        ensure!(
            header.starts_with(b"\x7fELF\x02\x01"),
            "not a 64-bit little-endian ELF"
        );
        let machine = u16_at(&header, 18)?;
        let entry_size = usize::from(u16_at(&header, 54)?);
        ensure!(entry_size >= 56, "bad program header size");
        let count = usize::from(u16_at(&header, 56)?);
        let table = read_at(&file, u64_at(&header, 32)?, entry_size * count)?;

        let mut loads = Vec::new();
        let mut dynamic = None;
        for segment in table.chunks_exact(entry_size) {
            let offset = u64_at(segment, 8)?;
            let address = u64_at(segment, 16)?;
            let size = u64_at(segment, 32)?;
            match u32_at(segment, 0)? {
                PT_LOAD => loads.push((address, offset, size)),
                PT_DYNAMIC => dynamic = Some((offset, size)),
                _ => {}
            }
        }
        let mut info = Self {
            machine,
            needed: Vec::new(),
            min_glibc: None,
        };
        let Some((offset, size)) = dynamic else {
            return Ok(info);
        };

        let mut needed = Vec::new();
        let (mut strtab, mut strsz, mut verneed, mut verneed_count) = (None, 0, None, 0);
        let entries = read_at(&file, offset, usize::try_from(size)?)?;
        for entry in entries.as_chunks::<16>().0 {
            let value = u64_at(entry, 8)?;
            match u64_at(entry, 0)? {
                0 => break,
                DT_NEEDED => needed.push(value),
                DT_STRTAB => strtab = Some(value),
                DT_STRSZ => strsz = value,
                DT_VERNEED => verneed = Some(value),
                DT_VERNEEDNUM => verneed_count = value,
                _ => {}
            }
        }
        let file_offset = |address: u64| {
            loads
                .iter()
                .find(|(start, _, size)| address >= *start && address - start < *size)
                .map(|(start, offset, _)| address - start + offset)
                .context("ELF address outside loaded segments")
        };
        let Some(strtab) = strtab else {
            return Ok(info);
        };
        let strings = read_at(&file, file_offset(strtab)?, usize::try_from(strsz)?)?;
        let string = |offset: u64| -> Result<String> {
            let tail = strings
                .get(usize::try_from(offset)?..)
                .context("bad ELF string offset")?;
            let end = tail.iter().position(|b| *b == 0).unwrap_or(tail.len());
            Ok(std::str::from_utf8(&tail[..end])?.to_owned())
        };
        for offset in needed {
            info.needed.push(string(offset)?);
        }

        if let Some(verneed) = verneed {
            let mut record_at = file_offset(verneed)?;
            for _ in 0..verneed_count {
                let record = read_at(&file, record_at, 16)?;
                let mut version_at = record_at + u64::from(u32_at(&record, 8)?);
                for _ in 0..u16_at(&record, 2)? {
                    let version = read_at(&file, version_at, 16)?;
                    let name = string(u64::from(u32_at(&version, 8)?))?;
                    info.min_glibc = info.min_glibc.max(GlibcVersion::parse(&name));
                    version_at += u64::from(u32_at(&version, 12)?);
                }
                record_at += u64::from(u32_at(&record, 12)?);
            }
        }
        Ok(info)
    }

    fn is_native_arch(&self) -> bool {
        match std::env::consts::ARCH {
            "x86_64" => self.machine == 62,
            "aarch64" => self.machine == 183,
            _ => false,
        }
    }
}

fn read_at(file: &File, offset: u64, len: usize) -> Result<Vec<u8>> {
    let end = offset.checked_add(len as u64).context("bad ELF offset")?;
    ensure!(end <= file.metadata()?.len(), "truncated ELF");
    let mut buffer = vec![0; len];
    file.read_exact_at(&mut buffer, offset)?;
    Ok(buffer)
}

fn bytes_at<const N: usize>(data: &[u8], at: usize) -> Result<[u8; N]> {
    let bytes = data.get(at..at + N).context("truncated ELF record")?;
    Ok(bytes.try_into()?)
}

fn u16_at(data: &[u8], at: usize) -> Result<u16> {
    bytes_at(data, at).map(u16::from_le_bytes)
}

fn u32_at(data: &[u8], at: usize) -> Result<u32> {
    bytes_at(data, at).map(u32::from_le_bytes)
}

fn u64_at(data: &[u8], at: usize) -> Result<u64> {
    bytes_at(data, at).map(u64::from_le_bytes)
}

/// Whether glibc itself provides `library`, so every glibc image has it.
fn is_glibc(library: &str) -> bool {
    library.starts_with("ld-linux")
        || [
            "libc.so.6",
            "libm.so.6",
            "libdl.so.2",
            "librt.so.1",
            "libpthread.so.0",
            "libutil.so.1",
            "libresolv.so.2",
        ]
        .contains(&library)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC: LayerSpec<'static> = LayerSpec {
        harness: "demo",
        version: "1.2.3",
        binary: "demo",
        package: "@demo/cli",
    };

    struct Fixture {
        _tmp: tempfile::TempDir,
        cache: HarnessLayerCache,
        tools: PathBuf,
        installs: PathBuf,
    }

    impl Fixture {
        /// A cache whose `npm` writes a fake package and whose `node` is `sh`.
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let tools = tmp.path().join("tools");
            let installs = tmp.path().join("installs");
            fs::create_dir(&tools).unwrap();
            fs::copy(fs::canonicalize("/bin/sh").unwrap(), tools.join("node")).unwrap();
            let npm = format!(
                r#"#!/bin/sh
echo "$*" >> '{}'
while [ "$1" != --prefix ]; do shift; done
pkg="$2/node_modules/@demo/cli"
mkdir -p "$pkg" "$2/node_modules/.bin"
printf '#!/usr/bin/env node\necho "ran $*"\n' > "$pkg/cli.js"
chmod 700 "$pkg/cli.js"
ln -s ../@demo/cli/cli.js "$2/node_modules/.bin/demo"
sleep 0.1
"#,
                installs.display()
            );
            write_executable(&tools.join("npm"), &npm);
            let mut cache = HarnessLayerCache::with_root(tmp.path().join("layers"));
            cache.search_path =
                std::env::join_paths([&tools, Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
            cache.max_native_glibc = GlibcVersion(99, 0);
            Self {
                _tmp: tmp,
                cache,
                tools,
                installs,
            }
        }

        fn install_count(&self) -> usize {
            fs::read_to_string(&self.installs).map_or(0, |text| text.lines().count())
        }

        /// A native package laid out as `pkg/bin/demo` with an asset beside it.
        fn add_native(&self, version: &str) {
            let pkg = self.tools.join("pkg");
            fs::create_dir_all(pkg.join("bin")).unwrap();
            fs::copy("/bin/true", pkg.join("bin/demo")).unwrap();
            fs::write(
                pkg.join("package.json"),
                format!(r#"{{"version":"{version}"}}"#),
            )
            .unwrap();
            fs::write(pkg.join("asset.txt"), "asset").unwrap();
            symlink("pkg/bin/demo", self.tools.join("demo")).unwrap();
        }
    }

    fn write_executable(path: &Path, text: &str) {
        fs::write(path, text).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn launch(rootfs: &Path) -> String {
        let log = tempfile::NamedTempFile::new().unwrap();
        for attempt in 0.. {
            let mut command = Command::new(rootfs.join("bin/demo"));
            command.args(["a", "b"]);
            match run(&mut command, log.path(), PROBE_TIMEOUT) {
                Ok(()) => break,
                // The launcher's own exec can hit the same busy-file race.
                Err(error) if attempt < 20 && format!("{error:#}").contains("busy") => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("{error:#}"),
            }
        }
        fs::read_to_string(log.path()).unwrap()
    }

    #[test]
    fn copies_a_matching_native_package_with_its_assets() {
        let fx = Fixture::new();
        fx.add_native("1.2.3");
        let layer = fx.cache.ensure_spec(&SPEC).unwrap();
        assert_eq!(layer.info.source, LayerSource::HostNative);
        assert_eq!(fx.install_count(), 0);
        assert!(layer.rootfs().join("pkg/asset.txt").is_file());
        assert_eq!(layer.sandbox_binary(), "/opt/tb-harness/bin/demo");
        launch(&layer.rootfs());
        layer.verify().unwrap();
    }

    #[test]
    fn falls_back_to_npm_when_the_host_version_differs() {
        let fx = Fixture::new();
        fx.add_native("1.2.4");
        let layer = fx.cache.ensure_spec(&SPEC).unwrap();
        assert_eq!(layer.info.source, LayerSource::NpmNode);
        assert!(!layer.rootfs().join("pkg").exists());
        assert!(
            fs::read_to_string(&fx.installs)
                .unwrap()
                .contains("@demo/cli@1.2.3")
        );
    }

    #[test]
    fn falls_back_to_npm_when_the_host_binary_needs_a_newer_glibc() {
        let mut fx = Fixture::new();
        fx.add_native("1.2.3");
        fx.cache.max_native_glibc = GlibcVersion(2, 0);
        let layer = fx.cache.ensure_spec(&SPEC).unwrap();
        assert_eq!(layer.info.source, LayerSource::NpmNode);
    }

    #[test]
    fn extracted_tar_runs_without_the_cache() {
        let fx = Fixture::new();
        let layer = fx.cache.ensure_spec(&SPEC).unwrap();
        let out = tempfile::tempdir().unwrap();
        tar::Archive::new(File::open(layer.tar_path()).unwrap())
            .unpack(out.path())
            .unwrap();
        assert_eq!(launch(out.path()), "ran a b\n");
        assert_eq!(launch(&layer.rootfs()), "ran a b\n");
    }

    #[test]
    fn rebuilding_gives_the_same_digest() {
        let fx = Fixture::new();
        let first = fx.cache.ensure_spec(&SPEC).unwrap().info;
        fx.cache.prune_layers(&PruneOptions::default()).unwrap();
        let second = fx.cache.ensure_spec(&SPEC).unwrap().info;
        assert_eq!(fx.install_count(), 2);
        assert_eq!(first.digest, second.digest);
    }

    #[test]
    fn concurrent_callers_build_once() {
        let fx = Fixture::new();
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| fx.cache.ensure_spec(&SPEC).unwrap().info))
                .collect();
            let infos: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            assert!(infos.windows(2).all(|pair| pair[0] == pair[1]));
        });
        assert_eq!(fx.install_count(), 1);
    }

    #[test]
    fn failed_build_publishes_nothing_and_reports_npm_output() {
        let fx = Fixture::new();
        write_executable(
            &fx.tools.join("npm"),
            "#!/bin/sh\necho E404 nope >&2\nexit 1\n",
        );
        let error = format!("{:#}", fx.cache.ensure_spec(&SPEC).unwrap_err());
        assert!(error.contains("E404 nope"), "{error}");
        assert!(fx.cache.inspect_layers().unwrap().is_empty());
        assert_eq!(fx.cache.entries().unwrap(), [LOCKS]);
    }

    #[test]
    fn damaged_layer_is_reported_and_rebuilt() {
        let fx = Fixture::new();
        let layer = fx.cache.ensure_spec(&SPEC).unwrap();
        fs::write(layer.tar_path(), "short").unwrap();
        assert!(layer.verify().is_err());
        assert!(fx.cache.inspect_layers().unwrap()[0].info.is_none());
        fx.cache.ensure_spec(&SPEC).unwrap().verify().unwrap();
        assert_eq!(fx.install_count(), 2);
    }

    #[test]
    fn prune_respects_leases_age_and_dry_run() {
        let fx = Fixture::new();
        let key = layer_key("demo", "1.2.3");
        let orphan = fx.cache.root.join(format!("{STAGING}{key}.abc123"));
        let layer = fx.cache.ensure_spec(&SPEC).unwrap();
        fs::create_dir(&orphan).unwrap();

        let report = fx.cache.prune_layers(&PruneOptions::default()).unwrap();
        assert_eq!(report.in_use, [key.as_str()]);
        assert!(fx.cache.inspect_layers().unwrap()[0].in_use);
        assert!(orphan.exists());

        drop(layer);
        let recent = PruneOptions {
            unused_for: Some(Duration::from_secs(3600)),
            dry_run: false,
        };
        fx.cache.prune_layers(&recent).unwrap();
        assert!(!orphan.exists());
        assert_eq!(fx.cache.inspect_layers().unwrap().len(), 1);

        let dry = PruneOptions {
            dry_run: true,
            ..Default::default()
        };
        let report = fx.cache.prune_layers(&dry).unwrap();
        assert_eq!(report.removed, [key.as_str()]);
        assert!(report.freed_bytes > 0);
        assert_eq!(fx.cache.inspect_layers().unwrap().len(), 1);

        let report = fx.cache.prune_layers(&PruneOptions::default()).unwrap();
        assert_eq!(report.removed, [key]);
        assert_eq!(fx.cache.entries().unwrap(), [LOCKS]);
    }

    #[test]
    fn rejects_unsafe_and_floating_versions() {
        let fx = Fixture::new();
        for version in ["latest", "../1", "", "1/2", "-1"] {
            let spec = LayerSpec { version, ..SPEC };
            assert!(fx.cache.ensure_spec(&spec).is_err(), "{version:?}");
        }
        assert!(!fx.cache.root.exists());
    }

    #[test]
    fn symlinks_may_not_leave_the_layer() {
        assert!(stays_inside(Path::new("bin/x"), Path::new("../pkg/x")));
        assert!(!stays_inside(
            Path::new("bin/x"),
            Path::new("../../etc/passwd")
        ));
        assert!(!stays_inside(Path::new("bin/x"), Path::new("/usr/bin/x")));
    }

    #[test]
    fn matches_whole_versions_only() {
        assert!(mentions_version("opencode v2.6.7", "2.6.7"));
        assert!(mentions_version("2.1.358 (Claude Code)", "2.1.358"));
        assert!(!mentions_version("codex-cli 0.180.01", "0.180.0"));
    }

    #[test]
    fn unwraps_package_manager_shims() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        fs::write(&real, "x").unwrap();
        fs::create_dir(tmp.path().join("bin")).unwrap();
        let shim = tmp.path().join("bin/shim");
        fs::write(&shim, "#!/bin/sh\nexec \"$basedir/../real\" \"$@\"\n").unwrap();
        assert_eq!(
            shell_shim_target(&shim),
            Some(fs::canonicalize(&real).unwrap())
        );
        assert_eq!(shell_shim_target(&real), None);
    }

    #[test]
    fn reads_dynamic_linking_facts() {
        let elf = ElfInfo::read(&std::env::current_exe().unwrap()).unwrap();
        assert!(elf.is_native_arch());
        assert!(elf.needed.iter().any(|lib| lib == "libc.so.6"));
        assert!(elf.min_glibc > Some(GlibcVersion(2, 0)));
        assert!(ElfInfo::read(Path::new("/etc/passwd")).is_err());
    }
}
