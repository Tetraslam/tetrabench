//! Whole trials in real `local-ns` sandboxes. They need user namespaces.

use std::fs;
use std::os::unix::fs::PermissionsExt;

use tb_core::{BaseDirs, DiscoverOptions, HarnessConfig, RunLayout, TbConfig};
use tb_harnesses::{ModResolveOptions, ModStack};

use super::*;
use crate::Daemon;

#[test]
fn pending_opencode_turn_before_auth_error_is_not_progress() -> Result<()> {
    let log = r#"{"type":"step_start","part":{"messageID":"msg_1"}}
{"type":"error","error":{"type":"provider.auth","message":"User not found.","status":401}}"#;
    let dir = tempfile::tempdir()?;
    let (mut trace, usage) = lookup("opencode")?.finalize_trajectory(log, dir.path())?;
    assert_eq!(usage.tokens_out, 0);
    assert_eq!(no_progress(&trace.steps), Some("User not found."));
    trace.steps[0].message = "working".into();
    assert_eq!(no_progress(&trace.steps), None);
    Ok(())
}

const TOKEN: &str = "tok-0123456789abcdef";
const FILE_TOKEN: &str = "file-fedcba9876543210";

struct Fixture {
    temp: tempfile::TempDir,
    config: TbConfig,
    task: TaskSpec,
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("answer");
        for (path, text) in [
            (
                "task.toml",
                "artifacts = [\"report.txt\"]\n[agent]\ntimeout_sec = 20\n\
                 [verifier]\ntimeout_sec = 20\n",
            ),
            ("instruction.md", "Write 42 to answer.txt.\n"),
            ("environment/workspace/answer.txt", "0\n"),
            (
                "solution/solve.sh",
                "set -eu\necho solving\necho 42 >\"$TB_WORKSPACE/answer.txt\"\n",
            ),
            (
                "tests/test.sh",
                r#"cat answer.txt
ls /run /run/tb-secrets 2>&1
env
if [ "$(head -n 1 answer.txt)" = 42 ]; then r=1; else r=0; fi
echo "{\"reward\":$r}" >/logs/verifier/reward.json
"#,
            ),
        ] {
            let path = dir.join(path);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, text)?;
        }
        let secret = temp.path().join("token");
        fs::write(&secret, TOKEN)?;
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o600))?;
        let mut config = TbConfig::for_dirs(&BaseDirs {
            home: temp.path().join("home"),
            config: temp.path().join("config"),
            data: temp.path().join("data"),
            cache: temp.path().join("cache"),
            runtime: None,
        });
        config.eventsd_url.clear();
        Ok(Self {
            task: TaskSpec::load(&dir)?,
            temp,
            config,
        })
    }

    fn custom(&mut self, command: &str) {
        let secret = self.temp.path().join("token");
        let settings = HarnessConfig {
            args: Some(vec![command.into()]),
            secrets: [("MY_TOKEN".to_owned(), tb_core::SecretRef::File(secret))].into(),
            ..Default::default()
        };
        self.config.harnesses.insert("custom".into(), settings);
    }

    async fn run(
        &self,
        harness: &str,
        bundle: Option<&ResolvedModBundle>,
        timeout_secs: Option<u64>,
        token: CancellationToken,
    ) -> Result<(TrialRecord, TrialLayout, Vec<DaemonEvent>)> {
        let state = Daemon::open(self.config.clone(), DiscoverOptions::default())?;
        let mut events = state.events.subscribe();
        let mut run = RunRecord {
            run_id: "r1".into(),
            ..Default::default()
        };
        run.spec.timeout_secs = timeout_secs;
        let mut trial = TrialRecord {
            trial_id: "t1".into(),
            run_id: "r1".into(),
            task_id: self.task.id.clone(),
            harness: harness.into(),
            engine_kind: "local-ns".into(),
            attempt: 1,
            ..Default::default()
        };
        let layout = RunLayout::new(self.config.runs_dir(), "r1")?.trial("t1")?;
        execute(
            state.clone(),
            &run,
            &mut trial,
            &self.task,
            &layout,
            bundle,
            token,
        )
        .await?;
        assert!(state.live_steps.read().unwrap().is_empty());
        assert!(trial.status.is_terminal() && trial.ended_at.is_some());
        let mut seen = Vec::new();
        while let Ok(event) = events.try_recv() {
            seen.push(event);
        }
        Ok((trial, layout, seen))
    }
}

/// Every file of the trial, as text.
fn persisted(dir: &Path) -> Result<String> {
    let mut text = String::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            text.push_str(&persisted(&path)?);
        } else {
            text.push_str(&String::from_utf8_lossy(&fs::read(path)?));
        }
    }
    Ok(text)
}

#[tokio::test(flavor = "multi_thread")]
async fn oracle_passes_and_leaves_a_full_record() -> Result<()> {
    let fixture = Fixture::new()?;
    let (trial, layout, events) = fixture
        .run("oracle", None, None, CancellationToken::new())
        .await?;
    assert_eq!(trial.status, TrialStatus::Passed, "{trial:?}");
    assert_eq!(trial.exit_code, Some(0));
    assert_eq!(trial.reward.as_ref().map(|r| r.reward), Some(1.));
    assert_eq!(fs::read_to_string(layout.agent_log())?, "solving\n");
    assert!(fs::read_to_string(layout.diff_patch())?.contains("+42"));
    let trajectory: tb_core::AtifTrajectory = tb_core::read_json(&layout.trajectory_json())?;
    trajectory.validate()?;
    assert_eq!(trajectory.steps[0].kind(), StepKind::System);
    let ctx = &trajectory.steps[0].fields["model_context"];
    assert_eq!(ctx["workspace_files"], serde_json::json!(["answer.txt"]));
    assert_eq!(ctx["timeout_secs"], 20);
    assert_eq!(trajectory.steps[1].kind(), StepKind::User);
    assert_eq!(trajectory.steps[1].message, "Write 42 to answer.txt.\n");
    assert_eq!(trajectory.steps[2].output(), Some("solving"));
    let streamed: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            DaemonEvent::TrialStep { step, .. } => Some(step.step_id),
            _ => None,
        })
        .collect();
    assert_eq!(streamed, [1, 2, 3]);
    for name in ["trial.step", "trial.log"] {
        assert!(events.iter().any(|event| event.event_name() == name));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn secrets_reach_the_agent_and_nothing_else() -> Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.task.instruction.push_str(FILE_TOKEN);
    // Prints both credentials every way an agent might, and saves them in the workspace.
    fixture.custom(
        r#"set -eu
cat {instruction_file}
[ "$MY_TOKEN" = "$(printf tok-; printf 0123456789abcdef)" ]
file=$(sed -n 's/.*{file:\([^}]*\)}.*/\1/p' /run/tb-config/opencode.json)
[ "$(stat -c %a "$file")" = 600 ]
printf 'half %s' "${MY_TOKEN%def}"; sleep 0.1; echo "def $(cat "$file")"
echo "$MY_TOKEN" >&2
printf '42\n%s\n' "$MY_TOKEN" >answer.txt
cat "$file" >report.txt
touch /run/tb-config/state"#,
    );
    let source = fixture.temp.path().join("mod");
    fs::create_dir(&source)?;
    fs::write(source.join("AGENTS.md"), format!("Read {TOKEN}\n"))?;
    let file = fixture.temp.path().join("file-token");
    fs::write(&file, FILE_TOKEN)?;
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
    fs::write(
        source.join("opencode.json"),
        format!(
            r#"{{"mcp":{{"servers":{{"x":{{"token":"{{file:{}}}"}}}}}}}}"#,
            file.display()
        ),
    )?;
    let bundle = ModStack::parse(&[source.to_str().unwrap()])?
        .resolve("opencode", &ModResolveOptions::default())?;

    let staged = || -> usize {
        let dir = tmpfs().unwrap();
        fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter(|entry| {
                fs::read_dir(entry.path())
                    .into_iter()
                    .flatten()
                    .flatten()
                    .any(|file| fs::read(file.path()).is_ok_and(|b| b == FILE_TOKEN.as_bytes()))
            })
            .count()
    };
    let (trial, layout, events) = fixture
        .run("custom", Some(&bundle), None, CancellationToken::new())
        .await?;
    let text = persisted(layout.dir())?;
    assert_eq!(trial.status, TrialStatus::Passed, "{trial:?}\n{text}");
    assert!(text.contains("half [REDACTED] [REDACTED]"), "{text}");
    let trajectory: tb_core::AtifTrajectory = tb_core::read_json(&layout.trajectory_json())?;
    let context = &trajectory.steps[0].fields["model_context"];
    assert_eq!(context["instructions_overlay"], "Read [REDACTED]\n");
    assert_eq!(
        trajectory.steps[1].message,
        "Write 42 to answer.txt.\n[REDACTED]"
    );
    assert_eq!(context["mcp_servers"], serde_json::json!(["x"]));
    assert!(layout.artifacts_dir().join("report.txt").is_file());
    let events = serde_json::to_string(&events)?;
    let record = serde_json::to_string(&trial)?;
    for secret in [TOKEN, FILE_TOKEN] {
        assert!(!text.contains(secret), "{text}");
        assert!(!events.contains(secret) && !record.contains(secret));
    }
    // The verifier saw neither the mounts nor the variable.
    let log = fs::read_to_string(layout.verifier_log())?;
    assert!(
        !log.contains("MY_TOKEN") && !log.contains("tb-config"),
        "{log}"
    );
    assert_eq!(staged(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_timed_out_agent_is_still_graded() -> Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.custom("echo begun; printf partial; sleep 30");
    let (trial, layout, _) = fixture
        .run("custom", None, Some(1), CancellationToken::new())
        .await?;
    assert_eq!(trial.status, TrialStatus::TimedOut, "{trial:?}");
    assert_eq!(trial.reward.map(|r| r.reward), Some(0.));
    assert_eq!(fs::read_to_string(layout.agent_log())?, "begun\npartial\n");

    fixture.custom("echo 42 >answer.txt; sleep 30");
    let (trial, _, _) = fixture
        .run("custom", None, Some(1), CancellationToken::new())
        .await?;
    assert_eq!(trial.status, TrialStatus::Passed, "{trial:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_keeps_the_partial_trajectory() -> Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.custom("echo begun; sleep 30");
    let token = CancellationToken::new();
    let cancel = token.clone();
    let log = fixture.config.runs_dir().join("r1/trials/t1/agent.log");
    tokio::spawn(async move {
        while !fs::read_to_string(&log).is_ok_and(|text| text.contains("begun")) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        cancel.cancel();
    });
    let started = Instant::now();
    let (trial, layout, _) = fixture.run("custom", None, None, token).await?;
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(trial.status, TrialStatus::Cancelled, "{trial:?}");
    assert!(trial.reward.is_none());
    let trajectory: tb_core::AtifTrajectory = tb_core::read_json(&layout.trajectory_json())?;
    assert_eq!(trajectory.steps.len(), 3);
    assert!(!layout.verifier_log().exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn setup_problems_are_errors_not_failures() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let (trial, _, _) = fixture
        .run("custom", None, None, CancellationToken::new())
        .await?;
    assert_eq!(trial.status, TrialStatus::Errored);
    assert!(trial.error.unwrap().contains("harnesses.custom"));

    // A wrong answer is a failure, and the retry leaves nothing of it behind.
    fixture.custom("echo 41 >answer.txt; exit 3");
    let (trial, layout, _) = fixture
        .run("custom", None, None, CancellationToken::new())
        .await?;
    assert_eq!(trial.status, TrialStatus::Failed);
    assert_eq!(trial.error.as_deref(), Some("agent exited with 3"));
    assert!(layout.diff_patch().exists());
    fixture.config.harnesses.clear();
    let (_, layout, _) = fixture
        .run("custom", None, None, CancellationToken::new())
        .await?;
    assert!(!layout.diff_patch().exists());
    Ok(())
}

#[test]
fn directories_of_dead_processes_are_swept() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let base = temp.path().join("trials");
    let mine = process_dir(&base)?;
    // Above the kernel's largest possible pid.
    let dead = base.join("4194305");
    fs::create_dir(&dead)?;
    fs::write(dead.join("token"), TOKEN)?;
    fs::set_permissions(&dead, fs::Permissions::from_mode(0o500))?;
    assert_eq!(process_dir(&base)?, mine);
    assert!(mine.is_dir() && !dead.exists());
    fs::set_permissions(&base, fs::Permissions::from_mode(0o755))?;
    assert!(process_dir(&base).is_err());
    Ok(())
}
