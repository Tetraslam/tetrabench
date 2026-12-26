//! `local-ns`: sandboxes built from Linux namespaces over a reflinked staging tree.
//!
//! `prepare` stages a root directory: the task's workspace (or rootfs) copied with
//! `FICLONE`, plus mount points for the host's read-only system directories. Files
//! persist in it between execs. Each exec gets fresh user, pid, mount, ipc, uts, and
//! optionally network namespaces, so background processes end with the command that
//! started them.
//!
//! Hosts without user namespaces fall back to `direct` mode: a stripped environment and
//! full process cleanup, but no filesystem or network isolation. Requests that depend on
//! isolation (`network = none`, mounts, a rootfs) fail there.

mod child;
mod files;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, DirBuilder, File};
use std::io::{self, IsTerminal, PipeReader, PipeWriter};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail, ensure};
use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{OnceCell, mpsc, oneshot};

use crate::traits::{
    CancelReport, EngineHealth, ExecOutput, ExecRequest, NetworkPolicy, ResourceLimits,
    SandboxEngine, SandboxHandle, SandboxRequest, StreamChunk,
};
use child::{Bind, Namespaces, Plan};
use files::Links;

const KIND: &str = "local-ns";
const DEFAULT_WORKDIR: &str = "/workspace";
const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// Host directories a sandbox sees read-only. `/home`, `/run`, and `/var` stay hidden.
const HOST_DIRS: [&str; 10] = [
    "usr", "etc", "opt", "nix", "bin", "sbin", "lib", "lib32", "lib64", "libx32",
];
/// Same exit code as coreutils `timeout`.
const TIMEOUT_EXIT_CODE: i32 = 124;
/// How long a killed command's remaining output may take to drain.
const DRAIN_GRACE: Duration = Duration::from_secs(2);
const MAX_OUTPUT_BYTES: usize = 256 << 20;
const STALE_AFTER: Duration = Duration::from_secs(60);

type Registry = Arc<Mutex<Vec<Weak<Sandbox>>>>;

pub struct LocalNsEngine {
    base: PathBuf,
    sandboxes: Registry,
    /// Why namespaces are unusable here, or `None` when they work.
    probe: OnceCell<Option<String>>,
}

impl Default for LocalNsEngine {
    /// Stages under `$TB_LOCAL_NS_DIR`, or the user's cache directory. Reflinks need this
    /// on the same filesystem as the tasks; elsewhere files are copied.
    fn default() -> Self {
        let cache = || {
            std::env::var_os("XDG_CACHE_HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .or_else(|| std::env::home_dir().map(|home| home.join(".cache")))
                .unwrap_or_else(std::env::temp_dir)
                .join("tetrabench/local-ns")
        };
        Self::with_base(std::env::var_os("TB_LOCAL_NS_DIR").map_or_else(cache, PathBuf::from))
    }
}

impl LocalNsEngine {
    fn with_base(base: PathBuf) -> Self {
        Self {
            base,
            sandboxes: Registry::default(),
            probe: OnceCell::new(),
        }
    }

    async fn namespace_error(&self) -> Result<Option<String>> {
        let probe = async {
            let base = self.base.clone();
            blocking(move || {
                DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&base)?;
                std::thread::spawn(move || sweep(&base));
                Ok(())
            })
            .await
            .with_context(|| format!("cannot use {}", self.base.display()))?;
            let request = SandboxRequest {
                run_id: "probe".into(),
                network: NetworkPolicy::None,
                ..Default::default()
            };
            let handle = self.stage(request, false).await?;
            let result = handle.exec(ExecRequest::new(["true"])).await;
            handle.destroy().await?;
            let error = match result {
                Ok(output) if output.exit_code == 0 => return Ok(None),
                Ok(output) => format!("probe exited with {}", output.exit_code),
                Err(error) => format!("{error:#}"),
            };
            tracing::warn!(%error, "namespaces unavailable, local-ns runs without isolation");
            Ok(Some(error))
        };
        self.probe.get_or_try_init(|| probe).await.cloned()
    }

    async fn stage(&self, request: SandboxRequest, direct: bool) -> Result<LocalNsHandle> {
        let sandbox = Arc::new(Sandbox::new(&self.base, request, direct)?);
        // Registered before staging so that cancellation can interrupt it.
        {
            let mut sandboxes = lock(&self.sandboxes);
            sandboxes.retain(|sandbox| sandbox.strong_count() > 0);
            sandboxes.push(Arc::downgrade(&sandbox));
        }
        let handle = LocalNsHandle { sandbox };
        let work = handle.sandbox.begin()?;
        if let Err(error) = blocking(move || work.0.build()).await {
            handle.discard().await;
            return Err(error);
        }
        Ok(handle)
    }
}

#[async_trait]
impl SandboxEngine for LocalNsEngine {
    fn kind(&self) -> &'static str {
        KIND
    }

    async fn health(&self) -> Result<EngineHealth> {
        let error = match self.namespace_error().await {
            Ok(error) => error,
            Err(error) => {
                return Ok(EngineHealth {
                    kind: KIND.into(),
                    error: Some(format!("{error:#}")),
                    ..Default::default()
                });
            }
        };
        let capabilities: &[&str] = if error.is_some() {
            &["direct", "reflink", "network-public"]
        } else {
            &[
                "namespaces",
                "reflink",
                "network-public",
                "network-none",
                "mounts",
                "rootfs",
                "interactive",
            ]
        };
        let active = lock(&self.sandboxes)
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|sandbox| !lock(&sandbox.state).closed)
            .count();
        Ok(EngineHealth {
            kind: KIND.into(),
            configured: true,
            available: true,
            error: error.map(|error| format!("running without isolation: {error}")),
            active: active as u64,
            pool: None,
            capabilities: capabilities.iter().map(|name| name.to_string()).collect(),
        })
    }

    async fn prepare(&self, request: SandboxRequest) -> Result<Box<dyn SandboxHandle>> {
        request.validate()?;
        ensure!(
            !matches!(request.network, NetworkPolicy::Allowlist(_)),
            "local-ns cannot enforce a network allowlist; use another engine"
        );
        let spec = request.task.config.local_ns.clone().unwrap_or_default();
        ensure!(spec.enabled, "task disables the local-ns engine");

        let direct = match self.namespace_error().await? {
            None => false,
            Some(error) => {
                ensure!(
                    request.network != NetworkPolicy::None
                        && request.mounts.is_empty()
                        && spec.ro_binds.is_empty()
                        && spec.rootfs.is_none(),
                    "network=none, mounts, and rootfs need namespaces, which failed: {error}"
                );
                true
            }
        };
        let handle = self.stage(request, direct).await?;
        if let Err(error) = handle.run_setup(&spec.requires, &spec.setup).await {
            handle.discard().await;
            return Err(error);
        }
        Ok(Box::new(handle))
    }

    async fn cancel_run(&self, run_id: &str) -> Result<CancelReport> {
        let matching: Vec<_> = lock(&self.sandboxes)
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|sandbox| sandbox.run_id == run_id && !lock(&sandbox.state).closed)
            .collect();
        // Kill everything first; removing the trees can take longer.
        for sandbox in &matching {
            sandbox.close();
        }
        let mut report = CancelReport::default();
        for sandbox in matching {
            let id = sandbox.id.clone();
            match blocking(move || sandbox.teardown()).await {
                Ok(()) => report.cancelled += 1,
                Err(error) => report.errors.push(format!("{id}: {error:#}")),
            }
        }
        Ok(report)
    }
}

struct Sandbox {
    id: String,
    run_id: String,
    direct: bool,
    task: tb_core::TaskSpec,
    dir: PathBuf,
    root: PathBuf,
    workdir: PathBuf,
    env: BTreeMap<String, String>,
    limits: ResourceLimits,
    isolate_network: bool,
    /// Requested mounts, parents before children.
    mounts: Vec<HostBind>,
    /// Set once by `build`: all binds, and the lock that marks the directory as in use.
    built: std::sync::OnceLock<(Vec<HostBind>, File)>,
    state: Mutex<State>,
    idle: Condvar,
    removal: Mutex<()>,
}

#[derive(Clone)]
struct HostBind {
    src: PathBuf,
    dst: PathBuf,
    read_only: bool,
}

#[derive(Default)]
struct State {
    closed: bool,
    /// Commands and copies still touching the tree.
    live: usize,
    next: u64,
    /// Dropping a command's pipe kills it.
    controls: HashMap<u64, PipeWriter>,
}

/// Keeps the tree from being removed while it exists.
struct Work(Arc<Sandbox>);

impl Drop for Work {
    fn drop(&mut self) {
        lock(&self.0.state).live -= 1;
        self.0.idle.notify_all();
    }
}

/// Kills its command when dropped, including when the exec future is.
struct Running {
    sandbox: Arc<Sandbox>,
    id: u64,
}

impl Drop for Running {
    fn drop(&mut self) {
        lock(&self.sandbox.state).controls.remove(&self.id);
    }
}

impl Sandbox {
    fn new(base: &Path, request: SandboxRequest, direct: bool) -> Result<Self> {
        let config = &request.task.config;
        let spec = config.local_ns.clone().unwrap_or_default();
        let workdir = spec
            .workdir
            .as_deref()
            .or(config.environment.workdir.as_deref())
            .unwrap_or(DEFAULT_WORKDIR);
        let workdir = absolute(Path::new(workdir))?;

        let mut mounts = Vec::new();
        for path in &spec.ro_binds {
            mounts.push((PathBuf::from(path), path.as_str(), true));
        }
        for mount in &request.mounts {
            mounts.push((mount.src.clone(), mount.dst.as_str(), mount.read_only));
        }
        let mut mounts = mounts
            .into_iter()
            .map(|(src, dst, read_only)| {
                let src = src
                    .canonicalize()
                    .with_context(|| format!("cannot mount {}", src.display()))?;
                let dst = absolute(Path::new(dst))?;
                ensure!(
                    dst != Path::new("/") && !dst.starts_with("/proc") && !dst.starts_with("/dev"),
                    "cannot mount over {}",
                    dst.display()
                );
                Ok(HostBind {
                    src,
                    dst,
                    read_only,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        mounts.sort_by_key(|mount| mount.dst.components().count());

        let mut env = spec.env.clone();
        env.extend(request.env);
        let id = format!("tb-ns-{}", uuid::Uuid::now_v7().simple());
        let dir = base.canonicalize()?.join(&id);
        Ok(Self {
            id,
            run_id: request.run_id,
            direct,
            root: dir.join("root"),
            dir,
            workdir,
            env,
            limits: ResourceLimits {
                memory_mb: match request.phase {
                    crate::SandboxPhase::Agent => None,
                    crate::SandboxPhase::Verifier => request.resources.memory_mb,
                },
                ..request.resources
            },
            isolate_network: request.network != NetworkPolicy::Public,
            mounts,
            task: request.task,
            built: std::sync::OnceLock::new(),
            state: Mutex::default(),
            idle: Condvar::new(),
            removal: Mutex::default(),
        })
    }

    fn begin(self: &Arc<Self>) -> Result<Work> {
        let mut state = lock(&self.state);
        ensure!(!state.closed, "sandbox is closed");
        state.live += 1;
        Ok(Work(self.clone()))
    }

    fn begin_command(self: &Arc<Self>) -> Result<(Work, Running, PipeReader)> {
        let (reader, writer) = io::pipe()?;
        let work = self.begin()?;
        let mut state = lock(&self.state);
        ensure!(!state.closed, "sandbox is closed");
        let id = state.next;
        state.next += 1;
        state.controls.insert(id, writer);
        let sandbox = self.clone();
        Ok((work, Running { sandbox, id }, reader))
    }

    /// Kills every command and refuses new work.
    fn close(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        state.controls.clear();
    }

    fn is_closed(&self) -> bool {
        lock(&self.state).closed
    }

    fn teardown(&self) -> Result<()> {
        self.close();
        let state = lock(&self.state);
        drop(
            self.idle
                .wait_while(state, |state| state.live > 0)
                .unwrap_or_else(PoisonError::into_inner),
        );
        let _removal = lock(&self.removal);
        files::remove_tree(&self.dir)
            .with_context(|| format!("cannot remove {}", self.dir.display()))
    }

    fn build(&self) -> Result<()> {
        DirBuilder::new().mode(0o700).create(&self.dir)?;
        let in_use = File::create(self.dir.join("lock"))?;
        in_use.try_lock()?;
        DirBuilder::new().mode(0o755).create(&self.root)?;
        let root = files::open_dir(&self.root)?;

        let spec = self.task.config.local_ns.clone().unwrap_or_default();
        let mut binds = Vec::new();
        if let Some(rootfs) = &spec.rootfs {
            let source = self.task_dir(rootfs)?;
            self.copy_tree(&source, &root)?;
        } else if !self.direct {
            self.mirror_host(&mut binds)?;
        }
        for name in [
            "proc", "dev", "run", "var", "home", "root", "tmp", "var/tmp",
        ] {
            files::make_dirs(&root, &Path::new("/").join(name))?;
        }
        for name in ["tmp", "var/tmp"] {
            fs::set_permissions(self.root.join(name), fs::Permissions::from_mode(0o1777))?;
        }
        if !self.direct && !self.isolate_network {
            self.bind_resolver(&root, spec.rootfs.is_some(), &mut binds)?;
        }

        ensure!(
            covering(&binds, &self.workdir).is_none(),
            "workdir {} is read-only on this engine",
            self.workdir.display()
        );
        let workdir = files::make_dirs(&root, &self.workdir)?;
        let workspace = spec.workspace.as_deref().unwrap_or("environment/workspace");
        let has_workspace =
            !self.task.path.as_os_str().is_empty() && self.task.path.join(workspace).exists();
        if spec.workspace.is_some() || has_workspace {
            let source = self.task_dir(workspace)?;
            // Reopened because `make_dirs` hands out `O_PATH` descriptors.
            self.copy_tree(&source, &files::reopen(&workdir)?)?;
        }

        for mount in &self.mounts {
            self.make_mount_point(&root, &binds, mount)?;
            binds.push(mount.clone());
        }
        let _ = self.built.set((binds, in_use));
        Ok(())
    }

    /// A directory named by the task, which must stay inside it.
    fn task_dir(&self, relative: &str) -> Result<PathBuf> {
        let task = self.task.path.canonicalize()?;
        let path = task
            .join(relative)
            .canonicalize()
            .with_context(|| format!("cannot stage {relative}"))?;
        ensure!(
            path.starts_with(&task) && path.is_dir(),
            "{relative} is not a directory inside the task"
        );
        Ok(path)
    }

    fn copy_tree(&self, source: &Path, target: &File) -> Result<()> {
        let source = files::open_dir(source)?;
        files::copy_dir(&source, target, Links::Keep, &|| self.is_closed())
    }

    fn mirror_host(&self, binds: &mut Vec<HostBind>) -> Result<()> {
        for name in HOST_DIRS {
            let (host, inside) = (Path::new("/").join(name), self.root.join(name));
            let Ok(metadata) = host.symlink_metadata() else {
                continue;
            };
            if metadata.is_symlink() {
                symlink(fs::read_link(&host)?, inside)?;
            } else if metadata.is_dir() {
                fs::create_dir(inside)?;
                binds.push(HostBind {
                    src: host.clone(),
                    dst: host,
                    read_only: true,
                });
            }
        }
        Ok(())
    }

    /// `/etc/resolv.conf` is often a symlink into `/run`, which sandboxes don't see.
    fn bind_resolver(&self, root: &File, rootfs: bool, binds: &mut Vec<HostBind>) -> Result<()> {
        let link = Path::new("/etc/resolv.conf");
        let Ok(src) = link.canonicalize() else {
            return Ok(());
        };
        let dst = if rootfs { link.into() } else { src.clone() };
        if covering(binds, &dst).is_none() {
            files::make_file(root, &dst)?;
            binds.push(HostBind {
                src,
                dst,
                read_only: true,
            });
        }
        Ok(())
    }

    fn make_mount_point(&self, root: &File, binds: &[HostBind], mount: &HostBind) -> Result<()> {
        if let Some(outer) = covering(binds, &mount.dst) {
            let host = outer.src.join(mount.dst.strip_prefix(&outer.dst)?);
            ensure!(
                host.exists(),
                "cannot create mount point {} inside the mount at {}",
                mount.dst.display(),
                outer.dst.display()
            );
            Ok(())
        } else if mount.src.is_dir() {
            files::make_dirs(root, &mount.dst).map(drop)
        } else {
            files::make_file(root, &mount.dst)
        }
    }

    fn plan(&self, workdir: &Path, control: &PipeReader, interactive: bool) -> Result<Plan> {
        let (binds, _) = self.built.get().context("sandbox is not ready")?;
        let namespaces = if self.direct {
            None
        } else {
            let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
            Some(Namespaces {
                root: files::cstring(&self.root)?,
                binds: binds
                    .iter()
                    .map(|bind| {
                        Ok(Bind {
                            src: files::cstring(&bind.src)?,
                            dst: files::cstring(&bind.dst)?,
                            read_only: bind.read_only,
                        })
                    })
                    .collect::<Result<_>>()?,
                isolate_network: self.isolate_network,
                uid_map: format!("{uid} {uid} 1").into_bytes(),
                gid_map: format!("{gid} {gid} 1").into_bytes(),
            })
        };
        let workdir = if self.direct {
            let dir = files::resolve(&files::open_dir(&self.root)?, workdir)
                .with_context(|| format!("cannot enter {}", workdir.display()))?;
            self.root
                .join(files::inside_path(&self.root, &dir)?.strip_prefix("/")?)
        } else {
            workdir.into()
        };
        Ok(Plan {
            control: control.as_raw_fd(),
            parent: std::process::id() as libc::pid_t,
            namespaces,
            workdir: files::cstring(&workdir)?,
            interactive,
            cpus: self.limits.cpu.and_then(pick_cpus),
            memory_bytes: self.limits.memory_mb.map(|mb| mb.saturating_mul(1 << 20)),
        })
    }

    fn command(&self, request: &ExecRequest, plan: Plan) -> Result<Command> {
        let (program, args) = request.argv.split_first().context("empty command")?;
        ensure!(!program.is_empty(), "empty command");
        let mut command = Command::new(program);
        command.args(args).env_clear().envs([
            ("PATH", PATH),
            ("LANG", "C.UTF-8"),
            ("USER", "agent"),
        ]);
        let at = |path: &str| {
            if self.direct {
                self.root.join(path)
            } else {
                Path::new("/").join(path)
            }
        };
        command.env("HOME", at("root")).env("TMPDIR", at("tmp"));
        if self.direct {
            command.env("TB_SANDBOX_ROOT", &self.root);
        }
        for (key, value) in self.env.iter().chain(&request.env) {
            ensure!(
                !key.is_empty() && !key.contains(['=', '\0']),
                "invalid environment variable name"
            );
            command.env(key, value);
        }
        // SAFETY: `enter` is async-signal-safe and only reads the prepared plan.
        unsafe { command.pre_exec(move || child::enter(&plan)) };
        Ok(command)
    }

    /// Resolves a path given to a copy. Files under a mount belong to the host.
    fn copy_path(&self, path: &str) -> Result<PathBuf> {
        let path = absolute(&self.workdir.join(path))?;
        self.ensure_unmounted(&path)?;
        Ok(path)
    }

    fn ensure_unmounted(&self, path: &Path) -> Result<()> {
        let (binds, _) = self.built.get().context("sandbox is not ready")?;
        let hidden = !self.direct && (path.starts_with("/proc") || path.starts_with("/dev"));
        ensure!(
            !hidden && covering(binds, path).is_none(),
            "{} is on a mount and cannot be copied",
            path.display()
        );
        Ok(())
    }

    fn copy_in(&self, src: &Path, dst: &str) -> Result<()> {
        let path = self.copy_path(dst)?;
        let root = files::open_dir(&self.root)?;
        let src = src.canonicalize()?;
        let make_dir = |path: &Path| -> Result<File> {
            let dir = files::make_dirs(&root, path)?;
            self.ensure_unmounted(&files::inside_path(&self.root, &dir)?)?;
            Ok(files::reopen(&dir)?)
        };
        if src.is_dir() {
            return self.copy_tree(&src, &make_dir(&path)?);
        }
        let into_dir = dst.ends_with('/')
            || files::resolve(&root, &path)
                .and_then(|file| file.metadata())
                .is_ok_and(|metadata| metadata.is_dir());
        let (parent, name) = if into_dir {
            (path.as_path(), src.file_name())
        } else {
            (path.parent().unwrap_or(&path), path.file_name())
        };
        let name = name.context("destination has no file name")?;
        files::copy_file_into(&File::open(&src)?, &make_dir(parent)?, name)
    }

    fn copy_out(&self, src: &str, dst: &Path) -> Result<()> {
        let path = self.copy_path(src)?;
        let source = files::resolve(&files::open_dir(&self.root)?, &path)?;
        self.ensure_unmounted(&files::inside_path(&self.root, &source)?)?;
        let metadata = source.metadata()?;
        ensure!(
            metadata.is_dir() || metadata.is_file(),
            "not a regular file or directory"
        );
        let source = files::reopen(&source)?;
        if metadata.is_dir() {
            fs::create_dir_all(dst)?;
            let target = File::open(dst)?;
            return files::copy_dir(&source, &target, Links::Contained, &|| self.is_closed());
        }
        let target = if dst.is_dir() {
            dst.join(path.file_name().context("source has no file name")?)
        } else {
            dst.into()
        };
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        files::copy_file(&source, &target)
    }
}

pub struct LocalNsHandle {
    sandbox: Arc<Sandbox>,
}

impl Drop for LocalNsHandle {
    fn drop(&mut self) {
        self.sandbox.close();
        if !self.sandbox.dir.exists() && lock(&self.sandbox.state).live == 0 {
            return;
        }
        let sandbox = self.sandbox.clone();
        std::thread::spawn(move || {
            if let Err(error) = sandbox.teardown() {
                tracing::warn!(id = sandbox.id, "sandbox cleanup failed: {error:#}");
            }
        });
    }
}

impl LocalNsHandle {
    /// Cleans up after an error that matters more than a failed cleanup.
    async fn discard(&self) {
        if let Err(error) = self.destroy().await {
            tracing::warn!(id = self.id(), "sandbox cleanup failed: {error:#}");
        }
    }

    async fn run_setup(&self, requires: &[String], setup: &[String]) -> Result<()> {
        if !requires.is_empty() {
            let script = r#"for p; do command -v -- "$p" >/dev/null || echo "$p"; done"#;
            let argv = ["sh", "-c", script, "sh"].map(String::from);
            let request = ExecRequest::new(argv.into_iter().chain(requires.iter().cloned()));
            let missing = String::from_utf8_lossy(&self.exec(request).await?.stdout)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(", ");
            ensure!(missing.is_empty(), "missing required programs: {missing}");
        }
        for script in setup {
            let output = self.exec(ExecRequest::shell(script)).await?;
            ensure!(
                output.exit_code == 0,
                "setup command failed ({}): {}",
                output.exit_code,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }

    /// Runs a command on its own thread. The parent-death signal follows the forking
    /// thread, so that thread has to outlive the command.
    async fn start(
        &self,
        request: &ExecRequest,
        interactive: bool,
    ) -> Result<(Running, Streams, oneshot::Receiver<io::Result<i32>>)> {
        let sandbox = &self.sandbox;
        let workdir = match &request.workdir {
            Some(path) => absolute(&sandbox.workdir.join(path))?,
            None => sandbox.workdir.clone(),
        };
        let (work, running, control) = sandbox.begin_command()?;
        let plan = sandbox.plan(&workdir, &control, interactive)?;
        let mut command = sandbox.command(request, plan)?;
        if !interactive {
            command
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
        }
        let program = request.argv[0].clone();

        let (started_tx, started) = oneshot::channel();
        let (exit_tx, exit) = oneshot::channel();
        std::thread::Builder::new()
            .name("tb-local-ns".into())
            .spawn(move || {
                let _work = work;
                let spawned = command.spawn();
                drop(control);
                let mut child = match spawned {
                    Ok(child) => child,
                    Err(error) => {
                        let reason = child::describe(&error);
                        let _ = started_tx.send(Err(anyhow!("cannot start `{program}`: {reason}")));
                        return;
                    }
                };
                let _ = started_tx.send(Ok((child.stdout.take(), child.stderr.take())));
                let status = child.wait();
                if interactive {
                    reclaim_terminal();
                }
                let code = status.map(|status| {
                    status
                        .code()
                        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
                });
                let _ = exit_tx.send(code);
            })?;
        let streams = started.await.context("sandbox thread died")??;
        Ok((running, streams, exit))
    }
}

type Streams = (
    Option<std::process::ChildStdout>,
    Option<std::process::ChildStderr>,
);

#[async_trait]
impl SandboxHandle for LocalNsHandle {
    fn id(&self) -> &str {
        &self.sandbox.id
    }

    async fn exec(&self, request: ExecRequest) -> Result<ExecOutput> {
        let begun = Instant::now();
        let limit = request.timeout(self.sandbox.limits);
        let (running, (stdout, stderr), exit) = self.start(&request, false).await?;
        let stdout = tokio::process::ChildStdout::from_std(stdout.context("no stdout")?)?;
        let stderr = tokio::process::ChildStderr::from_std(stderr.context("no stderr")?)?;

        let mut output = ExecOutput::default();
        let finished = {
            let run = async {
                tokio::try_join!(
                    pump(stdout, false, &mut output.stdout, request.stream.clone()),
                    pump(stderr, true, &mut output.stderr, request.stream.clone()),
                )?;
                anyhow::Ok(exit.await.context("sandbox thread died")??)
            };
            tokio::pin!(run);
            tokio::select! {
                result = &mut run => Some(result?),
                () = tokio::time::sleep(limit.saturating_sub(begun.elapsed())) => {
                    drop(running);
                    // A stream receiver that stopped reading must not stall us further.
                    if let Ok(result) = tokio::time::timeout(DRAIN_GRACE, &mut run).await {
                        result?;
                    }
                    None
                }
            }
        };
        ensure!(!self.sandbox.is_closed(), "sandbox was cancelled");
        output.timed_out = finished.is_none();
        output.exit_code = finished.unwrap_or(TIMEOUT_EXIT_CODE);
        output.duration_ms = begun.elapsed().as_millis() as u64;
        Ok(output)
    }

    async fn copy_in(&self, src: &Path, dst_in_sandbox: &str) -> Result<()> {
        let work = self.sandbox.begin()?;
        let (src, dst) = (src.to_owned(), dst_in_sandbox.to_owned());
        blocking(move || {
            work.0
                .copy_in(&src, &dst)
                .with_context(|| format!("cannot copy {} to {dst}", src.display()))
        })
        .await
    }

    async fn copy_out(&self, src_in_sandbox: &str, dst: &Path) -> Result<()> {
        let work = self.sandbox.begin()?;
        let (src, dst) = (src_in_sandbox.to_owned(), dst.to_owned());
        blocking(move || {
            work.0
                .copy_out(&src, &dst)
                .with_context(|| format!("cannot copy {src} out"))
        })
        .await
    }

    async fn interactive_shell(&self, workdir: &str) -> Result<i32> {
        let mut request = ExecRequest::shell("command -v bash >/dev/null && exec bash; exec sh");
        request.workdir = Some(workdir.into());
        if let Ok(term) = std::env::var("TERM") {
            request.env.insert("TERM".into(), term);
        }
        let (_running, _, exit) = self.start(&request, true).await?;
        let code = exit.await.context("sandbox thread died")??;
        ensure!(!self.sandbox.is_closed(), "sandbox was cancelled");
        Ok(code)
    }

    async fn destroy(&self) -> Result<()> {
        let sandbox = self.sandbox.clone();
        blocking(move || sandbox.teardown()).await
    }
}

async fn pump(
    mut source: impl AsyncRead + Unpin,
    stderr: bool,
    output: &mut Vec<u8>,
    mut stream: Option<mpsc::Sender<StreamChunk>>,
) -> Result<()> {
    let mut buffer = vec![0; 16 << 10];
    loop {
        let read = source.read(&mut buffer).await?;
        if read == 0 {
            return Ok(());
        }
        let data = &buffer[..read];
        ensure!(
            output.len() + read <= MAX_OUTPUT_BYTES,
            "command wrote more than {} MiB",
            MAX_OUTPUT_BYTES >> 20
        );
        output.extend_from_slice(data);
        if let Some(sender) = &stream {
            let data = data.to_vec();
            if sender.send(StreamChunk { stderr, data }).await.is_err() {
                stream = None;
            }
        }
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work).await?
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Normalizes an absolute path without touching the filesystem.
fn absolute(path: &Path) -> Result<PathBuf> {
    ensure!(path.is_absolute(), "{} is not absolute", path.display());
    path.components()
        .map(|part| match part {
            Component::ParentDir => bail!("`..` is not allowed in {}", path.display()),
            part => Ok(part),
        })
        .collect()
}

/// The innermost bind that `path` is on.
fn covering<'a>(binds: &'a [HostBind], path: &Path) -> Option<&'a HostBind> {
    binds
        .iter()
        .filter(|bind| path.starts_with(&bind.dst))
        .max_by_key(|bind| bind.dst.components().count())
}

/// Picks enough CPUs for `limit`, starting at a different one each time so that
/// concurrent sandboxes spread out. `None` when the limit is not a restriction.
fn pick_cpus(limit: f64) -> Option<libc::cpu_set_t> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let wanted = limit.ceil().max(1.0) as usize;
    unsafe {
        let mut allowed: libc::cpu_set_t = std::mem::zeroed();
        let size = size_of::<libc::cpu_set_t>();
        if libc::sched_getaffinity(0, size, &mut allowed) != 0 {
            return None;
        }
        let cpus: Vec<_> = (0..libc::CPU_SETSIZE as usize)
            .filter(|&cpu| libc::CPU_ISSET(cpu, &allowed))
            .collect();
        if wanted >= cpus.len() {
            return None;
        }
        let first = NEXT.fetch_add(wanted, Ordering::Relaxed);
        let mut picked: libc::cpu_set_t = std::mem::zeroed();
        for offset in 0..wanted {
            libc::CPU_SET(cpus[first.wrapping_add(offset) % cpus.len()], &mut picked);
        }
        Some(picked)
    }
}

/// Takes the terminal back from the job-control shell that just exited.
fn reclaim_terminal() {
    if !io::stdin().is_terminal() {
        return;
    }
    unsafe {
        // A background process group is stopped by SIGTTOU unless the caller blocks it.
        let mut signals: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut signals);
        libc::sigaddset(&mut signals, libc::SIGTTOU);
        libc::pthread_sigmask(libc::SIG_BLOCK, &signals, std::ptr::null_mut());
        libc::tcsetpgrp(0, libc::getpgrp());
    }
}

/// Removes sandboxes left behind by a process that died. Live ones hold their lock.
fn sweep(base: &Path) {
    for entry in fs::read_dir(base).into_iter().flatten().flatten() {
        let is_sandbox = entry.file_name().to_string_lossy().starts_with("tb-ns-");
        let is_old = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|at| {
                SystemTime::now()
                    .duration_since(at)
                    .is_ok_and(|age| age > STALE_AFTER)
            });
        if !is_sandbox || !is_old {
            continue;
        }
        let in_use = File::open(entry.path().join("lock"))
            .is_ok_and(|lock| matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)));
        if !in_use && let Err(error) = files::remove_tree(&entry.path()) {
            tracing::warn!("cannot remove stale {}: {error}", entry.path().display());
        }
    }
}
