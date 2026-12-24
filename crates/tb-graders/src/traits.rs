use crate::{
    CommandGrader, CompositeGrader, LlmJudgeGrader, PerfGrader, ScriptGrader, perf::apply_gates,
};
use anyhow::{Result, ensure};
use async_trait::async_trait;
use std::{collections::BTreeMap, path::Path, sync::Arc};
use tb_core::{GraderKind, GraderSpec, RewardRecord, TaskSpec};
use tb_engines::SandboxEngine;

#[derive(Clone)]
pub struct GradeContext<'a> {
    pub run_id: &'a str,
    pub trial_id: &'a str,
    pub task: &'a TaskSpec,
    /// Complete, immutable snapshot. Never the agent's live working directory.
    pub workspace_dir: &'a Path,
    pub diff: &'a str,
    pub engine: Arc<dyn SandboxEngine>,
    pub timeout_secs: u64,
    /// Public verifier settings only. Never pass the harness environment here.
    pub extra_env: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct GradeOutcome {
    pub reward: RewardRecord,
    pub verifier_log: String,
    pub verify_ms: u64,
    pub exit_code: i32,
}

#[async_trait]
pub trait Grader: Send + Sync {
    fn kind(&self) -> &'static str;
    fn deterministic(&self) -> bool;
    async fn grade(&self, ctx: &GradeContext<'_>) -> Result<GradeOutcome>;
}

pub struct GraderRegistry;
impl GraderRegistry {
    pub fn for_task(task: &TaskSpec) -> Result<Box<dyn Grader>> {
        Ok(Box::new(Configured::new(task.config.effective_grader())?))
    }
}

pub(crate) struct Configured {
    pub spec: GraderSpec,
    inner: Implementation,
}
enum Implementation {
    Judge(Box<LlmJudgeGrader>),
    Other(Box<dyn Grader>),
}
impl Configured {
    pub fn new(spec: GraderSpec) -> Result<Self> {
        if let Some(limit) = spec.timeout_sec {
            ensure!(limit.is_finite() && limit > 0., "invalid grader timeout");
        }
        let inner = match spec.kind {
            GraderKind::LlmJudge => {
                Implementation::Judge(Box::new(LlmJudgeGrader::new(spec.clone())?))
            }
            GraderKind::Script => Implementation::Other(Box::new(ScriptGrader)),
            GraderKind::Command => {
                Implementation::Other(Box::new(CommandGrader::new(spec.clone())?))
            }
            GraderKind::Perf => Implementation::Other(Box::new(PerfGrader::new(spec.clone())?)),
            GraderKind::Composite => {
                Implementation::Other(Box::new(CompositeGrader::new(spec.clone())?))
            }
        };
        Ok(Self { spec, inner })
    }
    fn grader(&self) -> &dyn Grader {
        match &self.inner {
            Implementation::Judge(j) => j.as_ref(),
            Implementation::Other(g) => g.as_ref(),
        }
    }
    pub async fn run(&self, ctx: &GradeContext<'_>, log: &str) -> Result<GradeOutcome> {
        let mut ctx = ctx.clone();
        if let Some(limit) = self.spec.timeout_sec {
            ctx.timeout_secs = ctx.timeout_secs.min(limit.ceil() as u64);
        }
        ctx.extra_env.extend(self.spec.env.clone());
        let mut result = match &self.inner {
            Implementation::Judge(j) => j.grade_with_log(&ctx, log).await?,
            Implementation::Other(g) => g.grade(&ctx).await?,
        };
        if !matches!(self.spec.kind, GraderKind::Perf | GraderKind::Composite) {
            apply_gates(&mut result.reward, &self.spec.perf_gates);
        }
        Ok(result)
    }
}
#[async_trait]
impl Grader for Configured {
    fn kind(&self) -> &'static str {
        self.grader().kind()
    }
    fn deterministic(&self) -> bool {
        self.grader().deterministic()
    }
    async fn grade(&self, ctx: &GradeContext<'_>) -> Result<GradeOutcome> {
        self.run(ctx, "").await
    }
}
