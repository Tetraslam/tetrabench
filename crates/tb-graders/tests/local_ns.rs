use std::{fs, sync::Arc};
use tb_core::{TaskConfig, TaskSpec};
use tb_engines::{LocalNsEngine, SandboxEngine};
use tb_graders::{GradeContext, GradeOutcome, GraderRegistry};

async fn run(config: &str, script: Option<&str>, limit: u64) -> GradeOutcome {
    let root = tempfile::tempdir().unwrap();
    let path = root.path();
    let workspace = path.join("submission");
    fs::create_dir_all(workspace.join("logs/verifier")).unwrap();
    for file in ["reward.json", "logs/verifier/reward.json"] {
        fs::write(workspace.join(file), r#"{"reward":1}"#).unwrap();
    }
    fs::write(workspace.join("answer"), "42").unwrap();
    fs::create_dir_all(path.join("environment/workspace")).unwrap();
    fs::write(path.join("environment/workspace/deleted"), "seed").unwrap();
    if let Some(text) = script {
        fs::create_dir(path.join("tests")).unwrap();
        fs::write(path.join("tests/test.sh"), text).unwrap();
    }
    let task = TaskSpec {
        path: path.into(),
        config: TaskConfig::parse(config).unwrap(),
        ..Default::default()
    };
    let grader = GraderRegistry::for_task(&task).unwrap();
    let engine = Arc::new(LocalNsEngine::default());
    let ctx = GradeContext {
        task: &task,
        workspace_dir: &workspace,
        engine: engine.clone(),
        run_id: "test",
        trial_id: "trial",
        diff: "",
        timeout_secs: limit,
        extra_env: [
            ("OPENAI_API_KEY".into(), "never-pass".into()),
            ("FIXTURE".into(), "ok".into()),
        ]
        .into(),
    };
    let result = grader.grade(&ctx).await.unwrap();
    assert_eq!(engine.health().await.unwrap().active, 0);
    assert_eq!(result.reward.grader_kind, grader.kind());
    result
}

#[tokio::test]
async fn fresh_workspace_is_offline_and_credential_free() {
    let out=run("[verifier.env]\nANTHROPIC_API_KEY='not-real'",Some(r#"set -eu
[ -z "${OPENAI_API_KEY-}${ANTHROPIC_API_KEY-}" ]
[ "$FIXTURE" = ok ]
[ ! -e deleted ] && [ "$(cat answer)" = 42 ] || exit 3
[ ! -e /logs/verifier/reward.json ]
[ "$(wc -l < /proc/net/route)" = 1 ]
echo '{"reward":1,"metrics":{"rate":8},"gates":{"correct":{"passed":true}}}' >/logs/verifier/reward.json"#),5).await;
    assert!(out.reward.passed, "{out:?}");
    assert_eq!(out.reward.metrics["rate"], 8.);
    assert!(out.reward.gates["correct"].passed);
}

#[tokio::test]
async fn stale_rewards_crashes_bad_json_and_links_cannot_pass() {
    for script in [
        "true",
        "exit 7",
        r#"echo '{"reward":1}' > /logs/verifier/reward.json; exit 9"#,
        "echo 1 >/logs/verifier/reward.txt; echo bad >/logs/verifier/reward.json",
        "ln -s /workspace/reward.json /logs/verifier/reward.json",
        "echo NaN >/logs/verifier/reward.txt",
    ] {
        let out = run("", Some(script), 5).await;
        assert!(
            !out.reward.passed
                && out.reward.reward == 0.
                && !out.reward.gates["verifier_error"].passed,
            "{script}: {out:?}"
        );
    }
    assert!(
        run("", Some("echo 1 >/logs/verifier/reward.txt"), 5)
            .await
            .reward
            .passed
    );
}

#[tokio::test]
async fn timeout_overrides_reward() {
    let out = run("", Some("echo 1 >/logs/verifier/reward.txt; sleep 30"), 1).await;
    assert!(
        !out.reward.passed && out.reward.reward == 0. && out.exit_code == 124,
        "{out:?}"
    );
    assert!(out.verifier_log.contains("timed out"));
}

#[tokio::test]
async fn inline_argv_and_metrics() {
    let out = run(
        r#"[grader]
kind="command"
command=['printf','%s\n','hello $USER','TB_METRICS:{"ms":2}']"#,
        None,
        5,
    )
    .await;
    assert!(out.reward.passed, "{out:?}");
    assert!(out.verifier_log.contains("hello $USER"));
    assert_eq!(out.reward.metrics["ms"], 2.);
}

#[tokio::test]
async fn perf_output_and_missing_metrics() {
    for (command, passed) in [
        (r#"echo '{"ms":2}' > stats"#, true),
        (r#"echo '{"ms":3}' > stats"#, false),
        ("echo '{}' > stats", false),
    ] {
        let out = run(
            &format!(
                r#"[grader]
kind="perf"
command='''{command}'''
output="stats"
[perf_gates]
ms={{op="lt",threshold=3}}"#
            ),
            None,
            5,
        )
        .await;
        assert_eq!(out.reward.passed, passed, "{out:?}");
        assert_eq!(out.reward.gates["ms"].passed, passed);
    }
}

#[tokio::test]
async fn mandatory_failure_skips_optional_child_and_judge() {
    let out = run(
        r#"[grader]
kind="composite"
[[grader.graders]]
kind="command"
required=false
command="echo SHOULD_NOT_RUN"
[[grader.graders]]
kind="llm-judge"
model="test"
rubric="score correctness"
[[grader.graders]]
name="hard"
kind="command"
command="exit 7""#,
        None,
        5,
    )
    .await;
    assert!(
        !out.reward.passed && out.reward.reward == 0. && out.exit_code == 7,
        "{out:?}"
    );
    assert!(!out.reward.gates["hard"].passed);
    assert!(!out.verifier_log.contains("SHOULD_NOT_RUN"));
}

#[tokio::test]
async fn composite_keeps_weighted_diagnostics_and_enforces_parent_thresholds() {
    let config = r#"[grader]
kind='composite'
[[grader.graders]]
name='correctness'
kind='command'
command='''echo 'TB_METRICS:{"ms":2}' '''
weight=3
[[grader.graders]]
name='style'
kind='command'
command='exit 1'
required=false
weight=1
[perf_gates]
ms={op='lt',threshold=3}"#;
    let out = run(config, None, 5).await;
    assert!(out.reward.passed, "{out:?}");
    assert_eq!(out.reward.reward, 0.75);
    assert_eq!(out.reward.metrics["correctness.ms"], 2.);
    assert!(out.reward.gates["ms"].passed);
    assert!(tb_core::RewardRecord::parse_json(serde_json::to_vec(&out.reward).unwrap()).is_ok());
    let failed = run(&config.replace("threshold=3", "threshold=2"), None, 5).await;
    assert!(!failed.reward.passed && failed.reward.reward == 0.);
}

#[tokio::test]
async fn perf_reads_harbor_reward_or_structured_stdout() {
    let config = "[grader]\nkind='perf'\n[perf_gates]\nrate={op='gte',threshold=15}";
    let out = run(
        config,
        Some(r#"echo '{"reward":1,"metrics":{"rate":15}}' >/logs/verifier/reward.json"#),
        5,
    )
    .await;
    assert!(out.reward.passed, "{out:?}");
    let config = config.replace(
        "kind='perf'",
        r#"kind='perf'
command='''echo '{"metrics":{"rate":20}}' '''"#,
    );
    let out = run(&config, None, 5).await;
    assert!(out.reward.passed, "{out:?}");
}
