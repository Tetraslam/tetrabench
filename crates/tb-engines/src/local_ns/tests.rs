use super::*;
use crate::traits::{MountSpec, SandboxPhase};
use tb_core::{LocalNsSpec, TaskSpec};
use tempfile::TempDir;

struct Fixture {
    dir: TempDir,
    engine: LocalNsEngine,
}

impl Fixture {
    fn new() -> Self {
        // Beside the sources, so the copies exercise reflinks on btrfs.
        let dir = tempfile::Builder::new()
            .prefix("tb-local-ns-test-")
            .tempdir_in(std::env::var_os("CARGO_TARGET_TMPDIR").map_or_else(
                || std::env::current_exe().unwrap().parent().unwrap().into(),
                PathBuf::from,
            ))
            .unwrap();
        let workspace = dir.path().join("task/environment/workspace");
        fs::create_dir_all(workspace.join("sub")).unwrap();
        fs::write(workspace.join("main.txt"), "original\n").unwrap();
        fs::write(workspace.join("sub/run.sh"), "#!/bin/sh\necho ran\n").unwrap();
        fs::set_permissions(
            workspace.join("sub/run.sh"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        symlink("main.txt", workspace.join("link")).unwrap();
        let engine = LocalNsEngine::with_base(dir.path().join("stage"));
        Self { dir, engine }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn request(&self) -> SandboxRequest {
        let mut task = TaskSpec {
            path: self.path("task"),
            ..Default::default()
        };
        task.config.local_ns = Some(LocalNsSpec::default());
        SandboxRequest::new("run", "trial", task, SandboxPhase::Agent)
    }

    async fn prepare(&self) -> Box<dyn SandboxHandle> {
        self.engine.prepare(self.request()).await.unwrap()
    }

    fn staged(&self) -> usize {
        fs::read_dir(self.path("stage")).unwrap().count()
    }
}

async fn sh(sandbox: &dyn SandboxHandle, script: &str) -> (i32, String) {
    let output = sandbox.exec(ExecRequest::shell(script)).await.unwrap();
    let text = [output.stdout, output.stderr].concat();
    (output.exit_code, String::from_utf8(text).unwrap())
}

/// Processes on the host whose command line contains `marker`.
fn processes(marker: &str) -> usize {
    fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|entry| fs::read(entry.path().join("cmdline")).ok())
        .filter(|line| String::from_utf8_lossy(line).contains(marker))
        .count()
}

async fn eventually(what: &str, check: impl Fn() -> bool) {
    for _ in 0..400 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("never happened: {what}");
}

/// A duration no other process uses, so `sleep` can be found by its argument.
fn marker() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let serial = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("7{:07}{serial:03}", std::process::id())
}

fn detached(marker: &str) -> String {
    format!("setsid sh -c 'setsid sleep {marker} & sleep {marker}' & sleep {marker}")
}

#[tokio::test]
async fn workspace_is_a_private_persistent_copy() {
    let fixture = Fixture::new();
    let sandbox = fixture.prepare().await;
    let sandbox = sandbox.as_ref();
    assert_eq!(
        sh(
            sandbox,
            "pwd; cat link; sub/run.sh; echo changed > main.txt"
        )
        .await,
        (0, "/workspace\noriginal\nran\n".into())
    );
    assert_eq!(sh(sandbox, "cat main.txt").await, (0, "changed\n".into()));
    let source = fixture.path("task/environment/workspace/main.txt");
    assert_eq!(fs::read_to_string(source).unwrap(), "original\n");
    assert_eq!(sh(sandbox, "exit 7").await.0, 7);
    assert_eq!(sh(sandbox, "kill -9 $$").await.0, 137);

    sandbox.destroy().await.unwrap();
    sandbox.destroy().await.unwrap();
    assert_eq!(fixture.staged(), 0);
    assert!(sandbox.exec(ExecRequest::shell("true")).await.is_err());
}

#[tokio::test]
async fn namespaces_hide_the_host() {
    let fixture = Fixture::new();
    let sandbox = fixture.prepare().await;
    let sandbox = sandbox.as_ref();
    let home = std::env::home_dir().unwrap();
    let (code, output) = sh(
        sandbox,
        &format!(
            "set -e; test ! -e {}; test ! -e /run/docker.sock; hostname 2>/dev/null || uname -n; \
             ls /proc | grep -c '^[0-9]'; grep CapEff /proc/self/status; \
             ! touch /usr/x 2>/dev/null; ! umount /usr 2>/dev/null; ! cat /proc/1/environ 2>/dev/null; \
             echo hi > /dev/null; test -w /dev/shm; echo done",
            home.join(".config").display()
        ),
    )
    .await;
    assert_eq!(code, 0, "{output}");
    assert!(output.starts_with("tetrabench\n"), "{output}");
    assert!(output.contains("CapEff:\t0000000000000000"), "{output}");
    let visible: usize = output.lines().nth(1).unwrap().parse().unwrap();
    assert!(visible < 8, "{output}");

    let environment = sh(sandbox, "env").await.1;
    assert!(!environment.contains("CARGO"), "{environment}");
}

#[tokio::test]
async fn network_none_has_only_loopback() {
    let fixture = Fixture::new();
    let mut request = fixture.request();
    request.network = NetworkPolicy::None;
    let sandbox = fixture.engine.prepare(request).await.unwrap();
    let (code, interfaces) = sh(sandbox.as_ref(), "tail -n +3 /proc/net/dev").await;
    assert_eq!(code, 0);
    assert_eq!(interfaces.lines().count(), 1, "{interfaces}");
    assert!(interfaces.trim().starts_with("lo:"));
    let flags = sh(sandbox.as_ref(), "cat /proc/net/fib_trie").await.1;
    assert!(flags.contains("127.0.0.1"), "loopback is down: {flags}");

    let mut request = fixture.request();
    request.network = NetworkPolicy::Allowlist(vec!["example.org".into()]);
    assert!(fixture.engine.prepare(request).await.is_err());
}

#[tokio::test]
async fn mounts_are_applied_and_read_only_holds() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.path("tools")).unwrap();
    fs::write(fixture.path("tools/tool"), "tool\n").unwrap();
    fs::create_dir(fixture.path("shared")).unwrap();
    fs::write(fixture.path("key"), "secret\n").unwrap();
    fs::set_permissions(fixture.path("key"), fs::Permissions::from_mode(0o600)).unwrap();
    let mount = |src: &str, dst: &str, read_only, secret| MountSpec {
        src: fixture.path(src),
        dst: dst.into(),
        read_only,
        secret,
    };
    let mut request = fixture.request();
    request.mounts = vec![
        mount("key", "/run/secrets/key", true, true),
        mount("tools", "/tools", true, false),
        mount("shared", "/shared", false, false),
    ];
    let sandbox = fixture.engine.prepare(request).await.unwrap();
    let (code, output) = sh(
        sandbox.as_ref(),
        "cat /tools/tool /run/secrets/key; ! touch /tools/x 2>/dev/null && echo out > /shared/file",
    )
    .await;
    assert_eq!((code, output.as_str()), (0, "tool\nsecret\n"));
    assert_eq!(fs::read(fixture.path("shared/file")).unwrap(), b"out\n");

    let out = fixture.path("stolen");
    assert!(sandbox.copy_out("/run/secrets/key", &out).await.is_err());
    sandbox.copy_out("/run", &out).await.unwrap();
    assert_eq!(fs::read(out.join("secrets/key")).unwrap(), b"");

    let mut request = fixture.request();
    request.mounts = vec![mount("tools", "/usr/no-such-directory", true, false)];
    assert!(fixture.engine.prepare(request).await.is_err());
}

#[tokio::test]
async fn copies_stay_inside_the_sandbox() {
    let fixture = Fixture::new();
    let sandbox = fixture.prepare().await;
    let outside = fixture.path("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("victim"), "safe").unwrap();
    fs::write(fixture.path("payload"), "payload").unwrap();

    let links = format!(
        "ln -s {0} out; ln -s {0}/victim file; mkdir -p tree/deep; ln -s ../ok tree/deep/ok; \
         ln -s ../../main.txt tree/deep/escape; ln -s /etc/passwd tree/absolute; \
         echo ok > tree/ok; mkfifo tree/fifo",
        outside.display()
    );
    assert_eq!(sh(sandbox.as_ref(), &links).await.0, 0);

    let payload = fixture.path("payload");
    // Absolute links resolve inside the sandbox; the final name is replaced, not followed.
    let _ = sandbox.copy_in(&payload, "/workspace/out/victim").await;
    sandbox.copy_in(&payload, "/workspace/file").await.unwrap();
    assert_eq!(fs::read(outside.join("victim")).unwrap(), b"safe");
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
    assert_eq!(sh(sandbox.as_ref(), "cat file").await.1, "payload");
    for bad in ["../../etc/x", "/usr/x", "/proc/x"] {
        assert!(sandbox.copy_in(&payload, bad).await.is_err(), "{bad}");
    }

    let copy = fixture.path("copy");
    sandbox.copy_out("tree", &copy).await.unwrap();
    assert_eq!(fs::read(copy.join("deep/ok")).unwrap(), b"ok\n");
    for skipped in ["deep/escape", "absolute", "fifo"] {
        assert!(copy.join(skipped).symlink_metadata().is_err(), "{skipped}");
    }
    assert!(
        sandbox
            .copy_out("/workspace/tree/fifo", &copy)
            .await
            .is_err()
    );

    sandbox.copy_in(&copy, "/logs/again").await.unwrap();
    sandbox.copy_in(&payload, "/logs/").await.unwrap();
    assert_eq!(
        sh(sandbox.as_ref(), "cat /logs/again/ok /logs/payload")
            .await
            .1,
        "ok\npayload"
    );
}

#[tokio::test]
async fn streams_output_while_running() {
    let fixture = Fixture::new();
    let sandbox = fixture.prepare().await;
    let (sender, mut receiver) = mpsc::channel(8);
    let mut request =
        ExecRequest::shell("echo one; while [ ! -e go ]; do sleep 0.01; done; echo two >&2");
    request.stream = Some(sender);
    request.timeout_secs = Some(10);
    let release = async {
        let first = receiver.recv().await.unwrap();
        assert_eq!(
            (first.stderr, first.data.as_slice()),
            (false, &b"one\n"[..])
        );
        let go = fixture.path("payload");
        fs::write(&go, "").unwrap();
        sandbox.copy_in(&go, "/workspace/go").await.unwrap();
        let second = receiver.recv().await.unwrap();
        assert_eq!(
            (second.stderr, second.data.as_slice()),
            (true, &b"two\n"[..])
        );
    };
    let (output, ()) = tokio::join!(sandbox.exec(request), release);
    let output = output.unwrap();
    assert_eq!((output.exit_code, output.timed_out), (0, false));
    assert_eq!(
        (output.stdout, output.stderr),
        (b"one\n".into(), b"two\n".into())
    );
}

#[tokio::test]
async fn timeout_kills_detached_processes() {
    let fixture = Fixture::new();
    let sandbox = fixture.prepare().await;
    let marker = marker();
    let mut request = ExecRequest::shell(&format!("echo partial; {}", detached(&marker)));
    request.timeout_secs = Some(1);
    let output = sandbox.exec(request).await.unwrap();
    assert!(output.timed_out);
    assert_eq!(output.exit_code, TIMEOUT_EXIT_CODE);
    assert_eq!(output.stdout, b"partial\n");
    assert!(output.duration_ms < 1500, "{}", output.duration_ms);
    assert_eq!(processes(&marker), 0);
    assert_eq!(sh(sandbox.as_ref(), "echo usable").await.1, "usable\n");
}

#[tokio::test]
async fn background_processes_end_with_the_command() {
    let fixture = Fixture::new();
    let sandbox = fixture.prepare().await;
    let marker = marker();
    let script = format!("setsid sleep {marker} & echo started");
    assert_eq!(sh(sandbox.as_ref(), &script).await, (0, "started\n".into()));
    assert_eq!(processes(&marker), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_run_kills_only_that_run() {
    let fixture = Fixture::new();
    let mut other = fixture.request();
    other.run_id = "other".into();
    let other = fixture.engine.prepare(other).await.unwrap();
    let sandbox: Arc<dyn SandboxHandle> = fixture.prepare().await.into();
    let marker = marker();
    let running = tokio::spawn({
        let (sandbox, script) = (sandbox.clone(), detached(&marker));
        async move { sandbox.exec(ExecRequest::shell(&script)).await }
    });
    eventually("processes start", || processes(&marker) >= 3).await;

    assert_eq!(fixture.engine.health().await.unwrap().active, 2);
    let report = fixture.engine.cancel_run("run").await.unwrap();
    assert_eq!((report.cancelled, report.errors.len()), (1, 0));
    assert_eq!(processes(&marker), 0);
    assert!(running.await.unwrap().is_err());
    assert_eq!(fixture.staged(), 1);
    assert_eq!(sh(other.as_ref(), "echo alive").await.1, "alive\n");
    assert_eq!(fixture.engine.cancel_run("run").await.unwrap().cancelled, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_future_or_handle_kills_everything() {
    let fixture = Fixture::new();
    let sandbox = fixture.prepare().await;
    let marker = marker();
    let script = detached(&marker);
    tokio::select! {
        _ = sandbox.exec(ExecRequest::shell(&script)) => panic!("exec finished"),
        () = eventually("processes start", || processes(&marker) >= 3) => {}
    }
    eventually("dropped exec dies", || processes(&marker) == 0).await;
    assert_eq!(sh(sandbox.as_ref(), "echo usable").await.1, "usable\n");

    sh(sandbox.as_ref(), "mkdir -p a/b; touch a/b/c; chmod 0 a/b a").await;
    drop(sandbox);
    eventually("dropped handle cleans up", || fixture.staged() == 0).await;
}

#[tokio::test]
async fn agent_allows_jit_reservations_but_disables_core_dumps() {
    let fixture = Fixture::new();
    let mut request = fixture.request();
    request.resources.memory_mb = Some(512);
    let sandbox = fixture.engine.prepare(request).await.unwrap();
    assert_eq!(
        sh(sandbox.as_ref(), "ulimit -d; ulimit -c").await.1,
        "unlimited\n0\n"
    );
    sandbox.destroy().await.unwrap();
}

#[tokio::test]
async fn setup_requirements_and_limits_apply() {
    let fixture = Fixture::new();
    let mut request = fixture.request();
    request.phase = SandboxPhase::Verifier;
    request.network = NetworkPolicy::None;
    request.resources.cpu = Some(1.0);
    request.resources.memory_mb = Some(256);
    let spec = request.task.config.local_ns.as_mut().unwrap();
    spec.requires = vec!["sh".into()];
    spec.setup = vec!["echo $GREETING > made".into()];
    spec.env.insert("GREETING".into(), "hello".into());
    let sandbox = fixture.engine.prepare(request.clone()).await.unwrap();
    let limits = "cat made; nproc; ulimit -d";
    assert_eq!(sh(sandbox.as_ref(), limits).await.1, "hello\n1\n262144\n");
    sandbox.destroy().await.unwrap();

    let spec = request.task.config.local_ns.as_mut().unwrap();
    spec.requires = vec!["no-such-program".into()];
    let error = fixture.engine.prepare(request.clone()).await.err().unwrap();
    assert!(error.to_string().contains("no-such-program"), "{error}");
    let spec = request.task.config.local_ns.as_mut().unwrap();
    spec.requires.clear();
    spec.workspace = Some("../..".into());
    assert!(fixture.engine.prepare(request).await.is_err());
    assert_eq!(fixture.staged(), 0);
}

#[tokio::test]
async fn start_failures_name_the_step() {
    let fixture = Fixture::new();
    let sandbox = fixture.prepare().await;
    let missing = sandbox.exec(ExecRequest::new(["no-such-program"])).await;
    let error = missing.unwrap_err().to_string();
    assert!(error.contains("exec: No such file"), "{error}");
    let mut request = ExecRequest::shell("true");
    request.workdir = Some("/missing".into());
    let error = sandbox.exec(request).await.unwrap_err().to_string();
    assert!(error.contains("enter working directory"), "{error}");
}

#[tokio::test]
async fn direct_mode_strips_env_kills_orphans_and_fails_closed() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.path("stage")).unwrap();
    let probe = OnceCell::from(Some("disabled for test".into()));
    let engine = LocalNsEngine {
        probe,
        ..LocalNsEngine::with_base(fixture.path("stage"))
    };
    let health = engine.health().await.unwrap();
    assert!(health.available && health.error.is_some());
    assert!(!health.capabilities.contains(&"network-none".into()));

    let mut request = fixture.request();
    request.network = NetworkPolicy::None;
    assert!(engine.prepare(request).await.is_err());
    let mut request = fixture.request();
    request.mounts.push(MountSpec {
        src: fixture.path("task"),
        dst: "/task".into(),
        read_only: true,
        secret: false,
    });
    assert!(engine.prepare(request).await.is_err());

    let sandbox = engine.prepare(fixture.request()).await.unwrap();
    let (code, output) = sh(sandbox.as_ref(), "cat main.txt; env").await;
    assert_eq!(code, 0);
    assert!(output.starts_with("original\n") && !output.contains("CARGO"));

    let marker = marker();
    let script = format!("setsid sleep {marker} & exit 3");
    assert_eq!(sh(sandbox.as_ref(), &script).await.0, 3);
    assert_eq!(processes(&marker), 0);
    let mut request = ExecRequest::shell(&detached(&marker));
    request.timeout_secs = Some(1);
    assert!(sandbox.exec(request).await.unwrap().timed_out);
    assert_eq!(processes(&marker), 0);
}

#[tokio::test]
async fn sweep_removes_only_abandoned_sandboxes() {
    let fixture = Fixture::new();
    let sandbox = fixture.prepare().await;
    let stage = fixture.path("stage");
    let old = SystemTime::now() - STALE_AFTER * 2;
    let abandoned = stage.join("tb-ns-abandoned");
    fs::create_dir(&abandoned).unwrap();
    fs::write(abandoned.join("lock"), "").unwrap();
    for dir in [&abandoned, &stage.join(sandbox.id())] {
        File::open(dir).unwrap().set_modified(old).unwrap();
    }
    sweep(&stage);
    assert!(!abandoned.exists());
    assert_eq!(sh(sandbox.as_ref(), "echo alive").await.1, "alive\n");
}

#[tokio::test]
async fn spawn_exec_teardown_is_under_35_ms() {
    let fixture = Fixture::new();
    fixture.prepare().await.destroy().await.unwrap();
    let mut samples = Vec::new();
    for _ in 0..21 {
        let begun = Instant::now();
        let sandbox = fixture.prepare().await;
        let output = sandbox.exec(ExecRequest::new(["true"])).await.unwrap();
        assert_eq!(output.exit_code, 0);
        sandbox.destroy().await.unwrap();
        samples.push(begun.elapsed());
    }
    samples.sort();
    eprintln!("median {:?}, max {:?}", samples[10], samples[20]);
    assert!(samples[10] < Duration::from_millis(35), "{samples:?}");
}

/// Needs a terminal: `script -qec '<test binary> --ignored --exact <name>' /dev/null`.
#[tokio::test]
#[ignore = "takes over the terminal"]
async fn interactive_shell_uses_the_terminal() {
    let fixture = Fixture::new();
    let sandbox = fixture.prepare().await;
    assert_eq!(sandbox.interactive_shell("/workspace").await.unwrap(), 5);
}

/// Child process of `daemon_death_kills_detached_processes`.
#[tokio::test]
#[ignore = "runs until killed"]
async fn hold_a_sandbox() {
    let mut fixture = Fixture::new();
    if std::env::var_os("TB_TEST_DIRECT").is_some() {
        fs::create_dir(fixture.path("stage")).unwrap();
        fixture.engine.probe = OnceCell::from(Some("disabled for test".into()));
    }
    let sandbox = fixture.prepare().await;
    let script = detached(&std::env::var("TB_TEST_MARKER").unwrap());
    let _ = sandbox.exec(ExecRequest::shell(&script)).await;
}

#[tokio::test]
async fn daemon_death_kills_detached_processes() {
    for direct in [false, true] {
        let marker = marker();
        let scratch = tempfile::tempdir().unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--ignored", "--exact", "local_ns::tests::hold_a_sandbox"])
            .env("CARGO_TARGET_TMPDIR", scratch.path())
            .env("TB_TEST_MARKER", &marker)
            .stdout(Stdio::null());
        if direct {
            command.env("TB_TEST_DIRECT", "1");
        }
        let mut daemon = command.spawn().unwrap();
        eventually("processes start", || processes(&marker) >= 3).await;
        daemon.kill().unwrap();
        daemon.wait().unwrap();
        eventually("orphans die", || processes(&marker) == 0).await;
    }
}
