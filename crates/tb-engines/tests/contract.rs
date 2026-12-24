use anyhow::Result;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    time::Duration,
};
use tb_core::{EnvironmentConfig, NetworkMode, TaskSpec};
use tb_engines::{
    EngineRegistry, ExecRequest, MountSpec, NetworkPolicy, SandboxPhase, SandboxRequest,
};

#[test]
fn phase_boundaries_follow_task_without_inheriting_agent_credentials() -> Result<()> {
    let mut task = TaskSpec::default();
    task.config
        .environment
        .env
        .insert("AGENT_ONLY".into(), "agent".into());
    task.config.environment.cpus = Some(1.5);
    task.config.agent.network_mode = Some(NetworkMode::Allowlist);
    task.config.agent.allowed_hosts = Some(vec!["example.org".into()]);
    task.config.agent.timeout_sec = Some(12.5);
    task.config.verifier.environment = Some(EnvironmentConfig {
        memory_mb: Some(512),
        ..Default::default()
    });
    task.config
        .verifier
        .env
        .insert("CHECK".into(), "yes".into());
    let agent = SandboxRequest::new("run", "trial", task.clone(), SandboxPhase::Agent);
    let mut verifier = SandboxRequest::new("run", "trial", task, SandboxPhase::Verifier);
    agent.validate()?;
    verifier.validate()?;
    assert_eq!(agent.resources.cpu, Some(1.5));
    assert_eq!(
        agent.network,
        NetworkPolicy::Allowlist(vec!["example.org".into()])
    );
    assert_eq!(agent.env["AGENT_ONLY"], "agent");
    assert_eq!(verifier.network, NetworkPolicy::None);
    assert_eq!(verifier.resources.memory_mb, Some(512));
    assert_eq!(verifier.env["CHECK"], "yes");
    assert!(!verifier.env.contains_key("AGENT_ONLY"));
    verifier.network = NetworkPolicy::Public;
    assert!(verifier.validate().is_err());

    let mut exec = ExecRequest::new(["true"]);
    exec.timeout_secs = Some(60);
    assert_eq!(exec.timeout(agent.resources), Duration::from_secs(13));
    exec.timeout_secs = Some(2);
    assert_eq!(exec.timeout(agent.resources), Duration::from_secs(2));
    Ok(())
}

#[test]
fn secret_mount_requires_private_regular_files_and_an_agent() -> Result<()> {
    let dir = tempfile::tempdir()?;
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
    let key = dir.path().join("key");
    fs::write(&key, "fixture")?;
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600))?;
    let mut req = SandboxRequest::new("run", "trial", TaskSpec::default(), SandboxPhase::Agent);
    req.mounts.push(MountSpec {
        src: dir.path().into(),
        dst: "/run/secrets".into(),
        read_only: true,
        secret: true,
    });
    req.validate()?;
    req.phase = SandboxPhase::Verifier;
    req.network = NetworkPolicy::None;
    assert!(req.validate().is_err());
    req.phase = SandboxPhase::Agent;
    req.mounts[0].read_only = false;
    assert!(req.validate().is_err());
    req.mounts[0].read_only = true;
    fs::set_permissions(&key, fs::Permissions::from_mode(0o644))?;
    assert!(req.validate().is_err());
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600))?;
    symlink(&key, dir.path().join("alias"))?;
    assert!(req.validate().is_err());
    Ok(())
}

#[tokio::test]
async fn patch_preserves_the_real_index_and_includes_new_files() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let workspace = dir.path().join("environment/workspace");
    fs::create_dir_all(&workspace)?;
    let task = TaskSpec {
        path: dir.path().into(),
        ..Default::default()
    };
    let engine = EngineRegistry::default().get("local-ns")?;
    let handle = engine
        .prepare(SandboxRequest::new(
            "patch",
            "trial",
            task,
            SandboxPhase::Agent,
        ))
        .await?;
    let output = handle
        .exec(ExecRequest::shell(
            r#"set -eu
git init -q
echo original >tracked
git add tracked
git -c user.name=Test -c user.email=test@example.org commit -qm baseline
echo staged >tracked
git add tracked
echo final >tracked
echo new >untracked"#,
        ))
        .await?;
    assert_eq!(
        output.exit_code,
        0,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let patch = handle.git_diff("/workspace").await?;
    assert!(patch.contains("-original\n+final") && patch.contains("+new"));
    let index = handle
        .exec(ExecRequest::shell("git show :tracked; git ls-files"))
        .await?;
    handle.destroy().await?;
    assert_eq!(index.stdout, b"staged\ntracked\n");
    assert!(!workspace.join("tracked").exists());
    Ok(())
}
