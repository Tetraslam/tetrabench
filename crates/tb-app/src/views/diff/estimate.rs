//! Confidence intervals over paired tasks. The scale changes, never the sampling unit.
use super::{Run, RunDiff, SEED, signed, signed_dur, signed_usd, task_cost};
use tb_core::{Interval, Verdict, paired_bootstrap_diff_with_level};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) enum Metric {
    #[default]
    Rate,
    Cost,
    Wall,
}

impl Metric {
    pub(super) const ALL: [Self; 3] = [Self::Rate, Self::Cost, Self::Wall];
    pub(super) fn format(self, v: f64) -> String {
        match self {
            Self::Rate => format!("{} pts", signed(v * 100., 1)),
            Self::Cost => signed_usd(v),
            Self::Wall => signed_dur(v),
        }
    }
}

pub(super) struct Estimate {
    pub delta: f64,
    pub p: f64,
    pub ci: Interval,
    pub level: usize,
    pub metric: Metric,
    /// The shared rule `tb diff` and `/api/diff` apply, for a metric where higher is better.
    pub verdict: Verdict,
    significant: bool,
}

impl Estimate {
    pub fn compute(
        a: &Run,
        b: &Run,
        d: &RunDiff,
        metric: Metric,
        samples: usize,
        level: usize,
    ) -> Self {
        // RunDiff computes in task-id order before grouping flips. Preserve
        // that order so swaps and confidence changes reuse the same draws.
        let mut tasks: Vec<_> = d.tasks.iter().collect();
        tasks.sort_unstable_by_key(|t| &t.task_id);
        let pairs: Vec<_> = tasks
            .iter()
            .map(|t| match metric {
                Metric::Rate => (t.a.pass_rate(), t.b.pass_rate()),
                Metric::Cost => (task_cost(a, &t.task_id), task_cost(b, &t.task_id)),
                Metric::Wall => (t.a.mean_wall_ms, t.b.mean_wall_ms),
            })
            .collect();
        let confidence = level as f64 / 100.;
        let boot = paired_bootstrap_diff_with_level(&pairs, samples, SEED, confidence);
        Self {
            verdict: boot.verdict(confidence),
            significant: boot.significant(confidence),
            delta: boot.delta,
            p: boot.p_value,
            ci: boot.ci95,
            level,
            metric,
        }
    }
    /// Lower cost and wall time are better, so only their sign differs from `verdict`.
    pub fn significant(&self) -> bool {
        self.significant
    }
}
