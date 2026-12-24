//! Unit tests, plus end-to-end tests against the real daemon. The latter skip
//! themselves when no daemon is reachable, unless `TB_REQUIRE_DOCKER` is set.

use std::{fs, os::unix::fs::symlink};

use tb_core::TaskSpec;

use super::*;
use crate::traits::{MountSpec, NetworkPolicy};

#[test]
fn demux_emits_partial_frames_and_survives_any_split() {
    let mut wire = vec![1, 0, 0, 0, 0, 0, 0, 5];
    wire.extend(b"hello");
    wire.extend([2, 0, 0, 0, 0, 0, 0, 0]);
    wire.extend([2, 0, 0, 0, 0, 0, 0, 3]);
    wire.extend(b"err");
    for size in 1..=wire.len() {
        let (mut demux, mut out, mut err) = (Demux::default(), Vec::new(), Vec::new());
        for part in wire.chunks(size) {
            demux.push(part);
            while let Some((stderr, data)) = demux.next().unwrap() {
                if stderr { &mut err } else { &mut out }.extend_from_slice(&data);
            }
        }
        assert!(demux.is_complete());
        assert_eq!(
            (out.as_slice(), err.as_slice()),
            (&b"hello"[..], &b"err"[..])
        );
    }
    let mut demux = Demux::default();
    demux.push(&[1, 0, 0, 0, 0, 0, 0, 5, b'h']);
    assert_eq!(demux.next().unwrap().unwrap().1, "h");
    assert!(!demux.is_complete());
}

#[test]
fn context_digest_tracks_content_names_and_modes() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("Dockerfile");
    fs::write(&file, "FROM scratch").unwrap();
    let first = image::context_digest(dir.path()).unwrap();
    assert_eq!(first, image::context_digest(dir.path()).unwrap());
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    let mode = image::context_digest(dir.path()).unwrap();
    fs::write(dir.path().join("extra"), "x").unwrap();
    let extra = image::context_digest(dir.path()).unwrap();
    assert!(first != mode && mode != extra);
}

struct Fixture {
    // All fixtures use the same daemon and build cache. Keep unrelated builds
    // and removals out of the timed oracle path; individual tests still race
    // prepares, builds and cancels deliberately.
    _daemon: tokio::sync::MutexGuard<'static, ()>,
    engine: DockerEngine,
    run_id: String,
    task: TaskSpec,
    dir: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Option<Self> {
        static DAEMON: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let guard = DAEMON.lock().await;
        let engine = DockerEngine::default();
        let health = engine.health().await.unwrap();
        if !health.available {
            assert!(
                std::env::var_os("TB_REQUIRE_DOCKER").is_none(),
                "{:?}",
                health.error
            );
            eprintln!("skipped: {:?}", health.error);
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("environment")).unwrap();
        fs::write(
            dir.path().join("environment/Dockerfile"),
            "FROM python:3.12-slim\nWORKDIR /app\nRUN echo fixture > /fixture\n",
        )
        .unwrap();
        let task = TaskSpec {
            id: "fixture".into(),
            path: dir.path().to_owned(),
            ..Default::default()
        };
        Some(Self {
            _daemon: guard,
            engine,
            run_id: format!("test-{}", uuid::Uuid::new_v4()),
            task,
            dir,
        })
    }

    fn request(&self, trial: &str, phase: SandboxPhase) -> SandboxRequest {
        let mut req = SandboxRequest::new(&self.run_id, trial, self.task.clone(), phase);
        req.network = NetworkPolicy::None;
        req
    }

    async fn leftovers(&self) -> usize {
        let found = self.engine.inner.containers_of(&self.run_id).await;
        found.unwrap().len()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn warm_oracle_trial_with_isolated_verifier() {
    let Some(fx) = Fixture::new().await else {
        return;
    };
    let tests = fx.dir.path().join("tests");
    fs::create_dir(&tests).unwrap();
    fs::write(
        tests.join("test.sh"),
        "test \"$(cat /app/answer)\" = 42 && test -z \"$AGENT_KEY\" \
         && test \"$(ls /sys/class/net)\" = lo && printf '{\"reward\":1}' > /logs/verifier/reward.json",
    )
    .unwrap();
    let answer = fx.dir.path().join("answer");
    let reward = fx.dir.path().join("reward.json");

    let mut timings = Vec::new();
    for round in 0..5 {
        let trial = format!("trial-{round}");
        let mut agent = fx.request(&trial, SandboxPhase::Agent);
        agent.env.insert("AGENT_KEY".into(), "s3cret".into());
        let mut verifier = fx.request(&trial, SandboxPhase::Verifier);
        verifier.mounts.push(MountSpec {
            src: tests.clone(),
            dst: "/tests".into(),
            read_only: true,
            secret: false,
        });
        assert!(fx.engine.warm(&agent).await.unwrap());
        assert!(fx.engine.warm(&verifier).await.unwrap());
        assert!(!fx.engine.warm(&agent).await.unwrap(), "already warm");
        assert_eq!(fx.leftovers().await, 2);

        let started = Instant::now();
        let sandbox = fx.engine.prepare(agent).await.unwrap();
        let checkout = started.elapsed();
        let out = sandbox
            .exec(ExecRequest::shell("printf 42 > answer; echo $AGENT_KEY"))
            .await
            .unwrap();
        assert_eq!((out.exit_code, &out.stdout[..]), (0, &b"s3cret\n"[..]));
        sandbox.copy_out("/app/answer", &answer).await.unwrap();
        let grader = fx.engine.prepare(verifier).await.unwrap();
        assert_ne!(grader.id(), sandbox.id());
        grader.copy_in(&answer, "/app/answer").await.unwrap();
        let out = grader
            .exec(ExecRequest::shell("sh /tests/test.sh"))
            .await
            .unwrap();
        assert_eq!(out.exit_code, 0, "{}", String::from_utf8_lossy(&out.stderr));
        grader
            .copy_out("/logs/verifier/reward.json", &reward)
            .await
            .unwrap();
        let graded = started.elapsed();
        assert_eq!(fx.leftovers().await, 2, "checkout must not boot anything");
        let teardown = Instant::now();
        let (a, b) = tokio::join!(sandbox.destroy(), grader.destroy());
        a.unwrap();
        b.unwrap();
        timings.push((graded, checkout, teardown.elapsed()));
        assert_eq!(fs::read_to_string(&reward).unwrap(), "{\"reward\":1}");
        assert_eq!(fx.leftovers().await, 0);
    }
    timings.sort();
    for (graded, checkout, teardown) in &timings {
        eprintln!("graded {graded:?}, of which checkout {checkout:?}; teardown {teardown:?}");
    }
    let pool = fx.engine.health().await.unwrap().pool.unwrap();
    assert_eq!((pool.idle, pool.busy), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_removes_idle_busy_booting_and_orphaned_containers() {
    let Some(fx) = Fixture::new().await else {
        return;
    };
    let idle = fx.request("idle", SandboxPhase::Agent);
    fx.engine.warm(&idle).await.unwrap();
    let busy = fx
        .engine
        .prepare(fx.request("busy", SandboxPhase::Agent))
        .await
        .unwrap();
    // A crashed process leaves a container this engine has no record of.
    let orphan = DockerEngine::default()
        .prepare(fx.request("orphan", SandboxPhase::Agent))
        .await
        .unwrap();
    std::mem::forget(orphan);
    assert_eq!(fx.leftovers().await, 3);

    let booting = {
        let (engine, req) = (
            fx.engine.clone(),
            fx.request("booting", SandboxPhase::Agent),
        );
        tokio::spawn(async move { engine.prepare(req).await.map(drop) })
    };
    let running = tokio::spawn(async move { busy.exec(ExecRequest::shell("sleep 60")).await });
    tokio::time::sleep(Duration::from_millis(30)).await;

    let started = Instant::now();
    let report = fx.engine.cancel_run(&fx.run_id).await.unwrap();
    eprintln!("cancelled {} in {:?}", report.cancelled, started.elapsed());
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(report.cancelled >= 3);
    assert_eq!(fx.leftovers().await, 0);
    let ended = tokio::time::timeout(Duration::from_secs(10), running).await;
    assert!(
        ended
            .unwrap()
            .unwrap()
            .map_or(true, |out| out.exit_code != 0)
    );
    let _ = booting.await.unwrap();
    assert_eq!(fx.leftovers().await, 0);
    assert_eq!(fx.engine.health().await.unwrap().pool.unwrap().idle, 0);

    // The same run can be resumed afterwards.
    let resumed = fx
        .engine
        .prepare(fx.request("resumed", SandboxPhase::Agent))
        .await
        .unwrap();
    resumed.destroy().await.unwrap();
    assert_eq!(fx.leftovers().await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn exec_streams_live_and_timeout_keeps_files_readable() {
    let Some(fx) = Fixture::new().await else {
        return;
    };
    let sandbox = fx
        .engine
        .prepare(fx.request("exec", SandboxPhase::Agent))
        .await
        .unwrap();
    let (tx, mut rx) = mpsc::channel(8);
    let mut cmd = ExecRequest::shell("echo out; echo err >&2; echo kept > /app/f; sleep 60");
    cmd.timeout_secs = Some(2);
    cmd.stream = Some(tx);
    let started = Instant::now();
    let first = async { (rx.recv().await, started.elapsed(), rx) };
    let (out, (chunk, latency, _rx)) = tokio::join!(sandbox.exec(cmd), first);
    let out = out.unwrap();
    assert!(
        chunk.is_some() && latency < Duration::from_millis(1800),
        "{latency:?}"
    );
    assert!(out.timed_out);
    assert_eq!(
        (&out.stdout[..], &out.stderr[..]),
        (&b"out\n"[..], &b"err\n"[..])
    );

    let survivors = sandbox
        .exec(ExecRequest::shell(
            "cat /proc/[0-9]*/cmdline | tr '\\0' ' '; cat /app/f",
        ))
        .await
        .unwrap();
    let survivors = String::from_utf8_lossy(&survivors.stdout).into_owned();
    assert!(
        !survivors.contains("sleep 60") && survivors.contains("kept"),
        "{survivors}"
    );
    sandbox.destroy().await.unwrap();
    assert_eq!(fx.leftovers().await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn copies_round_trip_and_never_follow_sandbox_links() {
    let Some(fx) = Fixture::new().await else {
        return;
    };
    let sandbox = fx
        .engine
        .prepare(fx.request("copy", SandboxPhase::Agent))
        .await
        .unwrap();
    let src = fx.dir.path().join("src");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("sub/big"), vec![7; 3 << 20]).unwrap();
    symlink("sub/big", src.join("link")).unwrap();
    sandbox.copy_in(&src, "/app/new/deep").await.unwrap();
    sandbox.copy_in(&src, "/tmp").await.unwrap();
    let out = sandbox
        .exec(ExecRequest::shell(
            "stat -c %a /tmp; wc -c < /app/new/deep/link; ln -s /etc/passwd /app/evil",
        ))
        .await
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "1777\n3145728\n");

    let back = fx.dir.path().join("back");
    let outside = fx.dir.path().join("outside");
    fs::create_dir(&back).unwrap();
    fs::create_dir(&outside).unwrap();
    symlink(&outside, back.join("sub")).unwrap();
    sandbox.copy_out("/app/new/deep", &back).await.unwrap();
    assert_eq!(fs::read(back.join("sub/big")).unwrap().len(), 3 << 20);
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    assert!(
        sandbox
            .copy_out("/app/evil", &back.join("evil"))
            .await
            .is_err()
    );
    assert!(sandbox.copy_out("/missing", &back.join("m")).await.is_err());
    drop(sandbox);
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        if fx.leftovers().await == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("dropped sandbox was not removed");
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_misses_build_once_and_unsupported_requests_fail_closed() {
    let Some(fx) = Fixture::new().await else {
        return;
    };
    let dockerfile = fx.dir.path().join("environment/Dockerfile");
    let unique = format!("FROM python:3.12-slim\nRUN echo {} > /id\n", fx.run_id);
    fs::write(dockerfile, unique).unwrap();
    let source = image::source(&fx.request("a", SandboxPhase::Agent)).unwrap();
    let limit = Duration::from_secs(120);
    let images = &fx.engine.inner.images;
    let (a, b) = tokio::join!(images.ensure(&source, limit), images.ensure(&source, limit));
    let id = a.unwrap();
    assert_eq!(id, b.unwrap());
    let path = format!("/images/{id}?force=1");
    fx.engine
        .inner
        .api
        .call(Method::DELETE, &path, None)
        .await
        .unwrap();

    let mut req = fx.request("net", SandboxPhase::Agent);
    req.network = NetworkPolicy::Allowlist(vec!["example.com".into()]);
    assert!(fx.engine.prepare(req).await.is_err());
    assert_eq!(fx.leftovers().await, 0);
}
