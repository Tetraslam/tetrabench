use super::*;

fn write(root: &Path, name: &str, text: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn task(dir: &Path, config: &str) -> TaskSpec {
    write(dir, "task.toml", config);
    write(dir, "instruction.md", "use token=abc and don't stop");
    write(dir, "environment/workspace/a.py", "print(1)\n");
    write(dir, "tests/test.sh", "true\n");
    write(dir, "solution/solve.sh", "touch ok\n");
    TaskSpec::load(dir).unwrap()
}

fn trial(harness: &str, model: &str) -> TrialRecord {
    TrialRecord {
        trial_id: "t1".into(),
        harness: harness.into(),
        model: model.into(),
        attempt: 1,
        ..Default::default()
    }
}

fn built(task: &TaskSpec, trial: &TrialRecord) -> Result<ModalTrial> {
    let (built, preamble) = build(&TbConfig::default(), &RunSpec::default(), trial, task, None)?;
    assert_eq!(preamble[1].message, task.instruction);
    if trial.harness == "codex" {
        let argv = preamble[0].fields["model_context"]["argv"]
            .as_array()
            .unwrap();
        assert!(argv.iter().any(|a| a == "<instruction.md>"));
        assert!(!argv.iter().any(|a| a == &task.instruction));
    }
    ModalBatch {
        run_id: "r".into(),
        trials: vec![built.clone()],
    }
    .validate()?;
    Ok(built)
}

#[test]
fn oracle_gets_the_solution_and_agents_do_not() {
    let dir = tempfile::tempdir().unwrap();
    let task = task(dir.path(), "");
    let oracle = built(&task, &trial("oracle", "")).unwrap();
    assert!(oracle.overlay.contains_key(".tb/solution/solve.sh"));
    assert!(oracle.overlay[SCRIPT].contains("'/home/trial/.tb/solution/solve.sh'"));
    assert!(oracle.secret_keys.is_empty());

    let codex = built(&task, &trial("codex", "openai/gpt-x")).unwrap();
    assert!(!codex.overlay.keys().any(|name| name.contains("solution")));
    assert_eq!(codex.secret_keys, ["OPENAI_API_KEY"]);
    let script = &codex.overlay[SCRIPT];
    assert!(script.contains("export CODEX_API_KEY=\"$OPENAI_API_KEY\"\n"));
    assert!(script.contains(r"don'\''t stop"));
    assert_eq!(codex.workspace["a.py"], "print(1)\n");
}

#[test]
fn unfaithful_tasks_are_refused() {
    for (config, expected) in [
        ("[environment]\nnetwork_mode = \"no-network\"", "network"),
        ("[environment]\nworkdir = \"/app\"", "/workspace"),
        ("[environment]\ngpus = 1", "accelerators"),
        ("[environment]\ndocker_image = \"x\"", "own image"),
        ("[local_ns]\nrequires = [\"gcc\"]", "gcc"),
        ("[local_ns]\nsetup = [\"make\"]", "setup"),
        ("[grader]\nkind = \"command\"\ncommand = \"true\"", "script"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let task = task(dir.path(), config);
        let error = built(&task, &trial("opencode", "openrouter/x")).unwrap_err();
        assert!(format!("{error:#}").contains(expected), "{error:#}");
    }
    let dir = tempfile::tempdir().unwrap();
    let task = task(dir.path(), "");
    assert!(built(&task, &trial("opencode", "llama/qwen")).is_err());
    fs::write(dir.path().join("environment/workspace/bin"), [0xff]).unwrap();
    assert!(built(&task, &trial("oracle", "")).is_err());
}

#[test]
fn verdicts_follow_the_local_grader() {
    let dir = tempfile::tempdir().unwrap();
    let task = task(
        dir.path(),
        "[[perf_gates]]\nmetric = \"ms\"\nop = \"<=\"\nthreshold = 10",
    );
    let verdict = |ms: f64, exit: i32, verifier: i32, status: &str| {
        let mut raw = serde_json::to_value(TrialRecord {
            exit_code: Some(exit),
            ..trial("oracle", "")
        })
        .unwrap();
        raw["status"] = status.into();
        raw["verifier_exit"] = verifier.into();
        raw["reward"] = serde_json::json!({"reward": 1, "passed": true, "metrics": {"ms": ms}});
        let mut out = trial("oracle", "");
        apply_verdict(&mut out, &task, raw).unwrap();
        (out.status, out.reward.map(|reward| reward.passed))
    };
    let passed = (TrialStatus::Passed, Some(true));
    assert_eq!(verdict(5., 0, 0, "passed"), passed);
    // An agent stopped by the clock can still have solved the task.
    assert_eq!(verdict(5., 124, 0, "passed"), passed);
    let failed = (TrialStatus::Failed, Some(false));
    assert_eq!(verdict(50., 0, 0, "passed"), failed);
    assert_eq!(verdict(5., 0, 1, "passed"), failed);
    let timed_out = (TrialStatus::TimedOut, Some(false));
    assert_eq!(verdict(50., 124, 0, "passed"), timed_out);
    assert_eq!(verdict(5., 0, 0, "errored"), (TrialStatus::Errored, None));
}

#[test]
fn only_remote_gateways_are_reachable() {
    for url in [
        "http://127.0.0.1:4000/v1",
        "http://localhost",
        "http://[::1]/",
        "nope",
    ] {
        assert!(is_loopback(url), "{url}");
    }
    assert!(!is_loopback("https://proxy.example.com/v1"));
}

// ---------------------------------------------------------------------------
// Batch lifecycle against a fake worker
// ---------------------------------------------------------------------------

use crate::{AppState, Daemon};
use std::{collections::HashSet, ffi::OsString, pin::Pin};
use tb_core::{DiscoverOptions, RunStatus};
use tb_engines::modal::{ModalReply, ModalTransport};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Worker {
    batches: HashMap<String, ModalBatch>,
    cancelled: HashSet<String>,
    submissions: usize,
    /// Never finish on their own.
    hang: bool,
    /// Reject submissions with this error.
    down: Option<&'static str>,
    build_failed: bool,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<Worker>>);

type Reply<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

impl Fake {
    fn answer(&self, args: &[OsString], stdin: &[u8]) -> Value {
        let mut worker = locked(&self.0);
        let arg = |index: usize| args[index].to_str().unwrap().to_owned();
        if arg(0) == "submit" {
            worker.submissions += 1;
            if let Some(error) = worker.down {
                return serde_json::json!({"error": error});
            }
            let batch: ModalBatch = serde_json::from_slice(stdin).unwrap();
            let id = batch.run_id.clone();
            assert!(worker.batches.insert(id.clone(), batch).is_none());
            return serde_json::json!({"run_id": id, "call_id": "fc"});
        }
        let id = arg(1);
        if arg(0) == "cancel" {
            worker.cancelled.insert(id.clone());
        }
        let total = worker
            .batches
            .get(&id)
            .map_or(0, |batch| batch.trials.len());
        if arg(0) == "pull" {
            let root = Path::new(&args[2]).join(&id);
            if !worker.hang
                && !worker.build_failed
                && let Some(batch) = worker.batches.get(&id)
            {
                for trial in &batch.trials {
                    upload(&root, &id, trial);
                }
            }
            return serde_json::json!({"run_id": id, "path": root, "files": total});
        }
        if worker.build_failed {
            return serde_json::json!({
                "run_id": id, "status": "failed", "total": total, "error": "ImageBuildError"
            });
        }
        let status = if worker.cancelled.contains(&id) {
            "cancelled"
        } else if total == 0 {
            "unknown"
        } else if worker.hang {
            "running"
        } else {
            "completed"
        };
        serde_json::json!({"run_id": id, "status": status, "total": total})
    }
}

/// The files `run_trial` in `modal_worker/worker.py` leaves behind.
fn upload(root: &Path, run: &str, trial: &ModalTrial) {
    let dir = format!("trials/{}", trial.trial_id);
    for name in ["agent.log", "verifier.log", "diff.patch"] {
        write(root, &format!("{dir}/{name}"), "text\n");
    }
    let record = serde_json::json!({
        "run_id": run, "trial_id": trial.trial_id, "task_id": trial.task_id,
        "started_at": "2026-01-01T00:00:00Z", "ended_at": "2026-01-01T00:01:00Z",
        "harness": trial.harness, "model": trial.model, "mod_name": trial.mod_name,
        "mod_digest": trial.mod_digest, "attempt": trial.attempt, "engine_kind": "modal",
        "setup_ms": 0, "agent_ms": 5, "verify_ms": 5, "tokens_in": 0, "tokens_out": 0,
        "tokens_cache_read": 0, "tokens_reasoning": 0, "cost_usd": 0, "cost_source": "unknown",
        "exit_code": 0, "verifier_exit": 0, "status": "passed",
        "reward": {"reward": 1, "passed": true, "grader_kind": "script", "gates": {},
                   "metrics": {}, "deterministic": true},
    });
    write(root, &format!("{dir}/trial.json"), &record.to_string());
}

impl ModalTransport for Fake {
    fn check<'a, 'b>(&'a self) -> Reply<'b, ()>
    where
        'a: 'b,
        Self: 'b,
    {
        Box::pin(async { Ok(()) })
    }

    fn call<'a, 'b>(
        &'a self,
        args: Vec<OsString>,
        stdin: Vec<u8>,
        _: Duration,
    ) -> Reply<'b, ModalReply>
    where
        'a: 'b,
        Self: 'b,
    {
        Box::pin(async move {
            let value = self.answer(&args, &stdin);
            Ok(ModalReply {
                success: value.get("error").is_none(),
                stdout: value.to_string().into_bytes(),
            })
        })
    }
}

fn open(dir: &Path) -> (AppState, Arc<Job>, Vec<Pending>) {
    task(&dir.join("suite/demo"), "");
    let mut config = TbConfig::default();
    config.paths.data_dir = dir.join("data");
    config.paths.cache_dir = dir.join("cache");
    config.eventsd_url.clear();
    let discovery = DiscoverOptions {
        cwd: Some(dir.into()),
        roots: vec!["suite".into()],
        ..Default::default()
    };
    let state = Daemon::open(config, discovery).unwrap();
    let spec = RunSpec {
        tasks: vec!["demo".into()],
        engine: "modal".into(),
        k: 3,
        ..Default::default()
    };
    let token = CancellationToken::new();
    let (job, pending) = Job::create(state.clone(), "r1".into(), spec, token).unwrap();
    (state, job, pending)
}

fn ledger(job: &Job) -> Ledger {
    read_json(&job.writer.layout().dir().join(LEDGER_FILE)).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_batch_is_imported_and_settled() {
    let dir = tempfile::tempdir().unwrap();
    let (state, job, pending) = open(dir.path());
    let layout = job
        .writer
        .layout()
        .trial(&pending[0].trial.trial_id)
        .unwrap();
    let fake = Fake::default();
    let engine = ModalEngine::new(fake.clone());
    assert!(drive(&job, &engine, pending).await.unwrap() == Outcome::Settled);
    let trajectory: tb_core::AtifTrajectory = read_json(&layout.trajectory_json()).unwrap();
    trajectory.validate().unwrap();
    let context = &trajectory.steps[0].fields["model_context"];
    assert_eq!(context["engine"], "modal");
    assert_eq!(context["workspace_files"], serde_json::json!(["a.py"]));
    assert_eq!(trajectory.steps[1].message, "use token=abc and don't stop");
    assert!(!layout.dir().join(PREAMBLE).exists());
    assert_eq!(job.close().unwrap().status, RunStatus::Completed);
    let summary = state.db.summary("r1").unwrap();
    assert_eq!((summary.finished, summary.passed), (3, 3));
    assert_eq!(locked(&fake.0).submissions, 1);
    assert!(ledger(&job).batches.iter().all(|batch| batch.settled));
    assert!(!dir.path().join("cache/modal/r1-m1").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_detaches_and_the_next_daemon_does_not_resubmit() {
    let dir = tempfile::tempdir().unwrap();
    let (state, job, pending) = open(dir.path());
    let fake = Fake::default();
    let engine = ModalEngine::new(fake.clone());
    locked(&fake.0).hang = true;
    let stop = state.shutdown.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        stop.cancel();
    });
    assert!(drive(&job, &engine, pending).await.unwrap() == Outcome::Detached);
    let run = job.writer.layout().read_run().unwrap();
    assert_eq!(run.status, RunStatus::Running);
    drop((job, state));

    locked(&fake.0).hang = false;
    let config = {
        let mut config = TbConfig::default();
        config.paths.data_dir = dir.path().join("data");
        config.paths.cache_dir = dir.path().join("cache");
        config.eventsd_url.clear();
        config
    };
    let state = Daemon::open(config, DiscoverOptions::default()).unwrap();
    let token = CancellationToken::new();
    let (job, pending) = Job::reopen(state, run, token, super::super::is_open).unwrap();
    assert_eq!(pending.len(), 3);
    assert!(drive(&job, &engine, pending).await.unwrap() == Outcome::Settled);
    assert_eq!(job.close().unwrap().status, RunStatus::Completed);
    assert_eq!(locked(&fake.0).submissions, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_reaches_the_worker() {
    let dir = tempfile::tempdir().unwrap();
    let (_state, job, pending) = open(dir.path());
    let fake = Fake::default();
    let engine = ModalEngine::new(fake.clone());
    locked(&fake.0).hang = true;
    let token = job.token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        token.cancel();
    });
    assert!(drive(&job, &engine, pending).await.unwrap() == Outcome::Settled);
    assert_eq!(job.close().unwrap().status, RunStatus::Cancelled);
    assert!(locked(&fake.0).cancelled.contains("r1-m1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_build_reaches_trials_without_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let (state, job, pending) = open(dir.path());
    let fake = Fake::default();
    locked(&fake.0).build_failed = true;
    let engine = ModalEngine::new(fake);
    assert!(drive(&job, &engine, pending).await.unwrap() == Outcome::Settled);
    assert_eq!(job.close().unwrap().status, RunStatus::Failed);
    let trials = state.db.trials("r1", &Default::default()).unwrap();
    assert_eq!(trials.len(), 3);
    for trial in trials {
        assert_eq!(trial.status, TrialStatus::Errored);
        assert!(trial.error.unwrap().contains("ImageBuildError"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_submission_fails_the_trials_and_poisons_the_batch() {
    let dir = tempfile::tempdir().unwrap();
    let (state, job, pending) = open(dir.path());
    let fake = Fake::default();
    let engine = ModalEngine::new(fake.clone());
    locked(&fake.0).down = Some("ConnectionError");
    assert!(drive(&job, &engine, pending).await.unwrap() == Outcome::Settled);
    assert_eq!(job.close().unwrap().status, RunStatus::Failed);
    // A late start would spend money on results nobody reads.
    assert!(locked(&fake.0).cancelled.contains("r1-m1"));
    let trials = state.db.trials("r1", &Default::default()).unwrap();
    assert!(trials.iter().all(|trial| {
        trial.status == TrialStatus::Errored
            && trial.error.as_ref().unwrap().contains("ConnectionError")
    }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_app_fails_at_once_and_leaves_nothing_to_resume() {
    let dir = tempfile::tempdir().unwrap();
    let (state, job, pending) = open(dir.path());
    let fake = Fake::default();
    let engine = ModalEngine::new(fake.clone());
    locked(&fake.0).down = Some("NotFoundError");
    assert!(drive(&job, &engine, pending).await.unwrap() == Outcome::Settled);
    assert_eq!(job.close().unwrap().status, RunStatus::Failed);
    assert_eq!(locked(&fake.0).submissions, 1);
    assert!(locked(&fake.0).cancelled.is_empty());
    assert!(ledger(&job).batches.iter().all(|batch| batch.settled));
    let trials = state.db.trials("r1", &Default::default()).unwrap();
    assert!(trials.iter().all(|trial| {
        trial.status == TrialStatus::Errored
            && trial
                .error
                .as_ref()
                .unwrap()
                .contains("modal_worker.cli deploy")
    }));
}
