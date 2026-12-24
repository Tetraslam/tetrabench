use crate::{GradeContext, GradeOutcome, Grader, script};
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use std::collections::BTreeMap;
use tb_core::{GateResult, GraderKind, GraderSpec, RewardRecord};
use tb_engines::{ExecOutput, SandboxHandle};

pub struct CommandGrader(GraderSpec);
impl CommandGrader {
    pub fn new(spec: GraderSpec) -> Result<Self> {
        ensure!(
            spec.kind == GraderKind::Command
                && spec
                    .command
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty()),
            "command grader requires a command"
        );
        Ok(Self(spec))
    }
}
#[async_trait]
impl Grader for CommandGrader {
    fn kind(&self) -> &'static str {
        "command"
    }
    fn deterministic(&self) -> bool {
        true
    }
    async fn grade(&self, ctx: &GradeContext<'_>) -> Result<GradeOutcome> {
        run_command(ctx, &self.0).await
    }
}

pub(crate) async fn run_command(ctx: &GradeContext<'_>, spec: &GraderSpec) -> Result<GradeOutcome> {
    script::verify(ctx, Some(spec)).await
}

pub(crate) async fn verdict(
    sandbox: &dyn SandboxHandle,
    dir: &str,
    spec: &GraderSpec,
    out: &ExecOutput,
) -> Result<RewardRecord> {
    let passed = out.exit_code == 0;
    let mut record = RewardRecord {
        reward: f64::from(passed),
        passed,
        grader_kind: "command".into(),
        ..Default::default()
    };
    record.gates.insert(
        "exit_code".into(),
        GateResult {
            passed,
            value: Some(out.exit_code.into()),
            threshold: Some(0.),
            message: Some(format!("command exited with status {}", out.exit_code)),
            ..Default::default()
        },
    );
    if !passed {
        return Ok(record);
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let tagged = stdout
        .lines()
        .rev()
        .find_map(|s| s.trim().strip_prefix("TB_METRICS:"));
    let file;
    let bytes = if let Some(path) = &spec.output {
        file = script::read_output(sandbox, dir, Some(path)).await?;
        &file[..]
    } else if let Some(json) = tagged {
        json.as_bytes()
    } else if spec.kind == GraderKind::Perf {
        &out.stdout[..]
    } else {
        return Ok(record);
    };
    if spec.kind == GraderKind::Perf {
        let object = serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(bytes)
            .context("invalid benchmark output")?;
        if object.contains_key("reward")
            || object.contains_key("score") && object.contains_key("metrics")
        {
            return RewardRecord::parse_json(bytes).context("invalid benchmark reward");
        }
        if let Some(metrics) = object.get("metrics") {
            record.metrics =
                serde_json::from_value(metrics.clone()).context("invalid benchmark metrics")?;
            return Ok(record);
        }
    }
    record.metrics = serde_json::from_slice::<BTreeMap<String, f64>>(bytes)
        .context("invalid TB_METRICS: expected a numeric JSON object")?;
    Ok(record)
}
