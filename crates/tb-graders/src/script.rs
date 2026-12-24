//! Harbor verifier lifecycle, shared by script and command graders.
use crate::{GradeContext, GradeOutcome, Grader, command};
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use std::{
    path::{Component, Path},
    time::{Duration, Instant},
};
use tb_core::{GateResult, GraderSpec, RewardRecord};
use tb_engines::{ExecRequest, NetworkPolicy, SandboxHandle, SandboxPhase, SandboxRequest};

pub struct ScriptGrader;
#[async_trait]
impl Grader for ScriptGrader {
    fn kind(&self) -> &'static str {
        "script"
    }
    fn deterministic(&self) -> bool {
        true
    }
    async fn grade(&self, ctx: &GradeContext<'_>) -> Result<GradeOutcome> {
        verify(ctx, None).await
    }
}

fn public_setting(key: &str) -> bool {
    !key.to_ascii_uppercase().split('_').any(|word| {
        matches!(
            word,
            "KEY"
                | "TOKEN"
                | "AUTH"
                | "AUTHORIZATION"
                | "PASSWORD"
                | "SECRET"
                | "CREDENTIAL"
                | "CREDENTIALS"
                | "APIKEY"
                | "COOKIE"
        )
    })
}

pub(crate) async fn verify(
    ctx: &GradeContext<'_>,
    command: Option<&GraderSpec>,
) -> Result<GradeOutcome> {
    let start = Instant::now();
    ensure!(
        ctx.workspace_dir.symlink_metadata()?.is_dir(),
        "expected a workspace directory"
    );
    let mut req = SandboxRequest::new(
        ctx.run_id,
        ctx.trial_id,
        ctx.task.clone(),
        SandboxPhase::Verifier,
    );
    req.network = NetworkPolicy::None;
    req.env.extend(ctx.extra_env.clone());
    req.env.retain(|k, _| public_setting(k));
    req.env
        .insert("TB_REWARD_DIR".into(), "/logs/verifier".into());
    if let Some(local) = &mut req.task.config.local_ns {
        local.env.retain(|k, _| public_setting(k));
    }
    req.task.config.environment.env.clear();
    req.task.config.verifier.env = req.env.clone();
    let limit = ctx
        .timeout_secs
        .min(req.resources.timeout_secs.unwrap_or(u64::MAX));
    req.resources.timeout_secs = Some(limit);
    req.validate()?;
    let sandbox = ctx.engine.prepare(req).await?;
    let result = staged(ctx, sandbox.as_ref(), command, limit).await;
    sandbox.destroy().await.context("destroy verifier")?;
    let mut outcome = result?;
    outcome.verify_ms = start.elapsed().as_millis() as u64;
    Ok(outcome)
}

async fn staged(
    ctx: &GradeContext<'_>,
    sandbox: &dyn SandboxHandle,
    command: Option<&GraderSpec>,
    limit: u64,
) -> Result<GradeOutcome> {
    let dir = crate::audit::workdir(ctx.engine.kind(), sandbox, ctx.task).await?;
    let path = Path::new(&dir);
    ensure!(
        path.is_absolute()
            && path.file_name().is_some()
            && !path.components().any(|c| c == Component::ParentDir)
            && !path.starts_with("/logs")
            && !path.starts_with("/tests"),
        "invalid verifier workspace"
    );
    let dir = dir.as_str();
    // copy_in merges directories. Remove image seeds first so agent deletions survive.
    let mut reset = ExecRequest::new([
        "sh",
        "-ec",
        r#"
        mkdir -p -- "$1" /logs/verifier
        cd "$1"
        rm -rf -- ./* ./.[!.]* ./..?*
        rm -f /logs/verifier/reward.json /logs/verifier/reward.txt
    "#,
        "reset",
        dir,
    ]);
    reset.workdir = Some("/".into());
    let setup = sandbox.exec(reset).await?;
    ensure!(
        !setup.timed_out && setup.exit_code == 0,
        "could not reset verifier workspace"
    );
    sandbox.copy_in(ctx.workspace_dir, dir).await?;
    let tests = ctx.task.path.join("tests");
    if command.is_none() || tests.is_dir() {
        sandbox.copy_in(&tests, "/tests").await?;
    }
    let mut exec = match command {
        None => ExecRequest::new(["bash", "/tests/test.sh"]),
        Some(spec) => ExecRequest::new([
            "sh",
            "-ec",
            r#"if [ -n "$1" ]; then rm -f -- "$1"; fi; exec sh -c "$2""#,
            "command",
            spec.output.as_deref().unwrap_or(""),
            spec.command.as_deref().unwrap_or("bash /tests/test.sh"),
        ]),
    };
    exec.workdir = Some(dir.into());
    exec.env.insert("TB_WORKSPACE".into(), dir.into());
    exec.timeout_secs = Some(limit);
    let kind = if command.is_some() {
        "command"
    } else {
        "script"
    };
    let mut result = GradeOutcome {
        reward: RewardRecord {
            grader_kind: kind.into(),
            ..Default::default()
        },
        verifier_log: String::new(),
        verify_ms: 0,
        exit_code: 124,
    };
    let run = async {
        let out = sandbox.exec(exec).await?;
        result.verifier_log = String::from_utf8_lossy(&out.stdout).into_owned();
        result
            .verifier_log
            .push_str(&String::from_utf8_lossy(&out.stderr));
        ensure!(!out.timed_out, "verifier timed out");
        result.exit_code = out.exit_code;
        if let Some(spec) = command {
            result.reward = command::verdict(sandbox, dir, spec, &out).await?;
        } else {
            ensure!(
                out.exit_code == 0,
                "test.sh exited with status {}",
                out.exit_code
            );
            let data = read_output(sandbox, dir, None).await?;
            result.reward = parse_harbor(&data)?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let error = match tokio::time::timeout(Duration::from_secs(limit), run).await {
        Ok(Ok(())) => None,
        Ok(Err(err)) => Some(format!("{err:#}")),
        Err(_) => {
            result.exit_code = 124;
            Some("verifier timed out".into())
        }
    };
    if let Some(message) = error {
        result.verifier_log.push_str(&format!("\n{message}\n"));
        result.reward.gates.insert(
            "verifier_error".into(),
            GateResult {
                message: Some(message),
                ..Default::default()
            },
        );
    }
    Ok(result)
}

// Check file types inside the sandbox. Never follow a reward symlink back to
// the submission or interpret a failed JSON read as permission to try text.
pub(crate) async fn read_output(
    sandbox: &dyn SandboxHandle,
    dir: &str,
    path: Option<&str>,
) -> Result<Vec<u8>> {
    let mut read = ExecRequest::new([
        "sh",
        "-ec",
        r#"
        file=$1
        if [ -z "$file" ]; then
            [ ! -L /logs ] && [ ! -L /logs/verifier ] || exit 1
            file=/logs/verifier/reward.json
            if [ ! -e "$file" ] && [ ! -L "$file" ]; then file=/logs/verifier/reward.txt; printf t; else printf j; fi
        fi
        [ -f "$file" ] && [ ! -L "$file" ] || exit 1
        head -c 1048577 < "$file"
    "#,
        "read",
        path.unwrap_or(""),
    ]);
    read.workdir = Some(dir.into());
    let out = sandbox.exec(read).await?;
    ensure!(
        !out.timed_out && out.exit_code == 0,
        "missing or unsafe verifier output (expected {})",
        path.unwrap_or("reward.json or reward.txt")
    );
    ensure!(out.stdout.len() <= 1048576, "verifier output too large");
    Ok(out.stdout)
}

fn parse_harbor(data: &[u8]) -> Result<RewardRecord> {
    match data.split_first() {
        Some((b'j', bytes)) => {
            let mut record = RewardRecord::parse_json(bytes).context("invalid reward.json")?;
            record.grader_kind = "script".into();
            Ok(record)
        }
        Some((b't', bytes)) => {
            let reward = std::str::from_utf8(bytes)?
                .trim()
                .parse::<f64>()
                .context("invalid reward.txt")?;
            ensure!(reward.is_finite(), "non-finite reward.txt");
            Ok(RewardRecord {
                reward,
                passed: reward >= 1.,
                ..Default::default()
            })
        }
        _ => anyhow::bail!("missing verifier reward"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn harbor_records() {
        let r=parse_harbor(br#"j{"reward":1,"gates":{"correct":{"passed":true,"actual":4,"threshold":3}},"metrics":{"ms":1.5}}"#).unwrap();
        assert!(r.passed);
        assert_eq!(r.gates["correct"].value, Some(4.));
        assert_eq!(r.metrics["ms"], 1.5);
        assert!(parse_harbor(b"t1\n").unwrap().passed);
        for data in [
            "j{}",
            "j1",
            "j{\"reward\":NaN}",
            "j{\"reward\":1e999}",
            "tNaN",
            "t-inf",
            "tinf",
        ] {
            assert!(parse_harbor(data.as_bytes()).is_err());
        }
    }
}
