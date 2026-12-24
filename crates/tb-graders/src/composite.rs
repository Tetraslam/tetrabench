use crate::{GradeContext, GradeOutcome, Grader, perf::apply_gates, traits::Configured};
use anyhow::{Result, ensure};
use async_trait::async_trait;
use std::time::Instant;
use tb_core::{GateResult, GraderKind, GraderSpec, PerfGate, RewardRecord};

pub struct CompositeGrader {
    children: Vec<Configured>,
    gates: Vec<PerfGate>,
}
impl CompositeGrader {
    pub fn new(spec: GraderSpec) -> Result<Self> {
        ensure!(
            spec.kind == GraderKind::Composite && !spec.graders.is_empty(),
            "composite requires children"
        );
        let mut children = spec
            .graders
            .into_iter()
            .map(Configured::new)
            .collect::<Result<Vec<_>>>()?;
        let mut total = 0.;
        for c in &children {
            let w = c.spec.weight.unwrap_or(1.);
            ensure!(w.is_finite() && w >= 0., "invalid grader weight");
            total += w;
        }
        ensure!(total.is_finite() && total > 0., "invalid total weight");
        children.sort_by_key(|c| (!c.deterministic(), !c.spec.required));
        Ok(Self {
            children,
            gates: spec.perf_gates,
        })
    }
}

#[async_trait]
impl Grader for CompositeGrader {
    fn kind(&self) -> &'static str {
        "composite"
    }
    fn deterministic(&self) -> bool {
        self.children.iter().all(Grader::deterministic)
    }
    async fn grade(&self, ctx: &GradeContext<'_>) -> Result<GradeOutcome> {
        let start = Instant::now();
        let mut reward = RewardRecord {
            grader_kind: self.kind().into(),
            deterministic: self.deterministic(),
            passed: true,
            ..Default::default()
        };
        let mut log = String::new();
        let mut exit_code = 0;
        let mut score = 0.;
        let mut total = 0.;
        let mut checked = false;
        for (i, child) in self.children.iter().enumerate() {
            if !child.deterministic() && !checked {
                apply_gates(&mut reward, &self.gates);
                checked = true;
                if !reward.passed {
                    break;
                }
            }
            let result = child.run(ctx, &log).await?;
            let r = result.reward;
            let label = child
                .spec
                .name
                .clone()
                .unwrap_or_else(|| format!("{}_{i}", child.kind()));
            let weight = child.spec.weight.unwrap_or(1.);
            total += weight;
            score += weight * r.reward;
            reward.deterministic &= r.deterministic;
            log.push_str(&format!(
                "[{label}] reward={} passed={}\n{}\n",
                r.reward, r.passed, result.verifier_log
            ));
            if let Some(note) = &r.notes {
                log.push_str(note);
                log.push('\n');
            }
            for (key, value) in r.metrics {
                reward.metrics.entry(key.clone()).or_insert(value);
                reward.metrics.insert(format!("{label}.{key}"), value);
            }
            // A passing RewardRecord cannot contain failed gates. Preserve
            // advisory failures in the log rather than making them mandatory.
            for (key, gate) in r.gates {
                if child.spec.required || gate.passed {
                    reward.gates.insert(format!("{label}.{key}"), gate);
                } else {
                    log.push_str(&format!("optional {label}.{key}: {gate:?}\n"));
                }
            }
            if child.spec.required {
                reward.gates.insert(
                    label,
                    GateResult {
                        passed: r.passed,
                        value: Some(r.reward),
                        message: r.notes,
                        ..Default::default()
                    },
                );
                if !r.passed {
                    reward.passed = false;
                    exit_code = result.exit_code;
                    break;
                }
            }
        }
        if !checked && reward.passed {
            apply_gates(&mut reward, &self.gates);
        }
        if reward.passed {
            reward.reward = score / total;
            ensure!(reward.reward.is_finite(), "invalid composite score");
        }
        Ok(GradeOutcome {
            reward,
            verifier_log: log,
            verify_ms: start.elapsed().as_millis() as u64,
            exit_code,
        })
    }
}
