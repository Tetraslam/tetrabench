//! Immutable run plans, scheduler state and verifier output.
pub use crate::api::DaemonEvent;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    fmt,
    ops::Range,
    str::FromStr,
};

macro_rules! status {
    ($name:ident { $($variant:ident => $wire:literal),+ }) => {
        #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum $name {
            #[default]
            #[serde(rename = "queued")]
            Queued,
            $(#[serde(rename = $wire)] $variant),+
        }
        impl $name {
            pub const fn as_str(self) -> &'static str {
                match self { Self::Queued => "queued", $(Self::$variant => $wire),+ }
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
        impl FromStr for $name {
            type Err = anyhow::Error;
            fn from_str(s: &str) -> Result<Self> {
                match s {
                    "queued" => Ok(Self::Queued),
                    $($wire => Ok(Self::$variant),)+
                    _ => anyhow::bail!("unknown {}: {s}", stringify!($name)),
                }
            }
        }
    };
}
status!(RunStatus {
    Running => "running",
    Completed => "completed",
    Failed => "failed",
    Cancelled => "cancelled"
});
status!(TrialStatus {
    Preparing => "preparing",
    RunningAgent => "running_agent",
    Grading => "grading",
    Passed => "passed",
    Failed => "failed",
    Errored => "errored",
    TimedOut => "timed_out",
    Cancelled => "cancelled"
});
impl RunStatus {
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}
impl TrialStatus {
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Passed | Self::Failed | Self::Errored | Self::TimedOut | Self::Cancelled
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatrixAxis {
    Task,
    Model,
    Harness,
    Mod,
    Attempt,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RunSpec {
    pub name: String,
    pub tags: Vec<String>,
    pub tasks: Vec<String>,
    pub models: Vec<String>,
    pub harnesses: Vec<String>,
    /// Alternative mod stacks, not the layers within a single stack.
    pub mods: Vec<String>,
    pub mod_digests: BTreeMap<String, String>,
    pub engine: String,
    pub k: u32,
    pub concurrency: Option<u32>,
    pub timeout_secs: Option<u64>,
    pub profile: Option<String>,
    pub notify: bool,
}
impl Default for RunSpec {
    fn default() -> Self {
        Self {
            name: String::new(),
            tags: vec![],
            tasks: vec![],
            models: vec![],
            harnesses: vec!["oracle".into()],
            mods: vec![],
            mod_digests: BTreeMap::new(),
            engine: "local-ns".into(),
            k: 1,
            concurrency: None,
            timeout_secs: None,
            profile: None,
            notify: false,
        }
    }
}

/// Copy only schedulable defaults, never the enclosing profile's auth bindings.
impl From<&crate::config::RunDefaults> for RunSpec {
    fn from(defaults: &crate::config::RunDefaults) -> Self {
        Self {
            tags: defaults.tags.clone(),
            models: defaults.models.clone(),
            harnesses: vec![defaults.harness.clone()],
            engine: defaults.engine.as_str().into(),
            k: defaults.attempts,
            concurrency: Some(defaults.concurrency),
            timeout_secs: defaults.timeout_secs,
            ..Default::default()
        }
    }
}

/// Lazily decode the Cartesian product, attempts varying fastest. IDs depend on
/// axis values (not positions), so reordering a sweep does not invalidate retries.
#[derive(Debug, Clone)]
pub struct MatrixExpansion<'a> {
    run_id: &'a str,
    spec: &'a RunSpec,
    indices: Range<usize>,
}
impl RunSpec {
    pub fn expand<'a>(&'a self, run_id: &'a str) -> Result<MatrixExpansion<'a>> {
        ensure!(
            !run_id.trim().is_empty() && !self.engine.trim().is_empty(),
            "missing run ID or engine"
        );
        ensure!(
            self.k > 0 && self.concurrency != Some(0) && self.timeout_secs != Some(0),
            "k, concurrency and timeout must be positive"
        );
        ensure!(
            !self.tasks.is_empty() && !self.harnesses.is_empty(),
            "missing tasks or harnesses"
        );
        let mut size = self.k as usize;
        for (axis, values) in [
            (MatrixAxis::Task, &self.tasks),
            (MatrixAxis::Model, &self.models),
            (MatrixAxis::Harness, &self.harnesses),
            (MatrixAxis::Mod, &self.mods),
        ] {
            let mut seen = HashSet::new();
            for v in values {
                ensure!(
                    !v.trim().is_empty() && seen.insert(v),
                    "empty or duplicate {axis:?} value"
                )
            }
            size = size
                .checked_mul(values.len().max(1))
                .ok_or_else(|| anyhow::anyhow!("matrix too large"))?;
        }
        Ok(MatrixExpansion {
            spec: self,
            run_id,
            indices: 0..size,
        })
    }
}
impl Iterator for MatrixExpansion<'_> {
    type Item = TrialRecord;
    fn next(&mut self) -> Option<Self::Item> {
        self.nth(0)
    }
    fn nth(&mut self, n: usize) -> Option<Self::Item> {
        let s = self.spec;
        let mut idx = self.indices.nth(n)?;
        let attempt = (idx % s.k as usize) as u32 + 1;
        idx /= s.k as usize;
        fn pick<'a>(values: &'a [String], idx: &mut usize) -> &'a str {
            if values.is_empty() {
                return "";
            }
            let item = &values[*idx % values.len()];
            *idx /= values.len();
            item
        }
        let stack = pick(&s.mods, &mut idx);
        let harness = pick(&s.harnesses, &mut idx);
        let model = pick(&s.models, &mut idx);
        let task_id = pick(&s.tasks, &mut idx);
        let mod_digest = s
            .mod_digests
            .get(stack)
            .map(String::as_str)
            .unwrap_or_default();
        let mut hash = Sha256::new();
        for v in [
            self.run_id,
            task_id,
            model,
            harness,
            stack,
            mod_digest,
            &s.engine,
        ] {
            hash.update((v.len() as u64).to_be_bytes());
            hash.update(v);
        }
        hash.update(attempt.to_be_bytes());
        Some(TrialRecord {
            trial_id: hex::encode(&hash.finalize()[..16]),
            run_id: self.run_id.into(),
            task_id: task_id.into(),
            model: model.into(),
            harness: harness.into(),
            mod_name: stack.into(),
            mod_digest: mod_digest.into(),
            engine_kind: s.engine.clone(),
            attempt,
            ..Default::default()
        })
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.indices.size_hint()
    }
}
impl ExactSizeIterator for MatrixExpansion<'_> {}
impl std::iter::FusedIterator for MatrixExpansion<'_> {}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    pub run_id: String,
    pub spec: RunSpec,
    pub status: RunStatus,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub git_sha: Option<String>,
    pub host: String,
}
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TrialRecord {
    pub trial_id: String,
    pub run_id: String,
    pub task_id: String,
    pub model: String,
    pub harness: String,
    pub mod_name: String,
    pub mod_digest: String,
    pub engine_kind: String,
    pub attempt: u32,
    pub status: TrialStatus,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub setup_ms: u64,
    pub agent_ms: u64,
    pub verify_ms: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub tokens_cache_read: u64,
    pub tokens_reasoning: u64,
    pub cost_usd: f64,
    pub cost_source: String,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub reward: Option<RewardRecord>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GateResult {
    pub passed: bool,
    #[serde(alias = "actual")]
    pub value: Option<f64>,
    pub threshold: Option<f64>,
    pub unit: Option<String>,
    pub message: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "VerifierOutput")]
pub struct RewardRecord {
    pub reward: f64,
    pub passed: bool,
    pub gates: BTreeMap<String, GateResult>,
    pub metrics: BTreeMap<String, f64>,
    pub grader_kind: String,
    pub deterministic: bool,
    pub notes: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifierOutput {
    #[serde(alias = "score")]
    reward: f64,
    passed: Option<bool>,
    #[serde(default)]
    gates: BTreeMap<String, GateResult>,
    #[serde(default)]
    metrics: BTreeMap<String, f64>,
    grader_kind: Option<String>,
    deterministic: Option<bool>,
    notes: Option<String>,
}
impl TryFrom<VerifierOutput> for RewardRecord {
    type Error = &'static str;
    fn try_from(v: VerifierOutput) -> Result<Self, Self::Error> {
        if !v.reward.is_finite() || v.metrics.values().any(|x| !x.is_finite()) {
            return Err("reward and metrics must be finite");
        }
        let gates_passed = v.gates.values().all(|g| g.passed);
        if v.passed == Some(true) && !gates_passed {
            return Err("a passing reward cannot have a failed gate");
        }
        let passed = v.passed.unwrap_or(v.reward >= 1. && gates_passed);
        let grader_kind = v.grader_kind.unwrap_or_else(|| "script".into());
        let judge = matches!(grader_kind.as_str(), "llm-judge" | "llm_judge");
        Ok(Self {
            reward: v.reward,
            passed,
            gates: v.gates,
            metrics: v.metrics,
            grader_kind,
            deterministic: !judge && v.deterministic.unwrap_or(true),
            notes: v.notes,
        })
    }
}
impl Default for RewardRecord {
    fn default() -> Self {
        Self {
            reward: 0.,
            passed: false,
            gates: BTreeMap::new(),
            metrics: BTreeMap::new(),
            grader_kind: "script".into(),
            deterministic: true,
            notes: None,
        }
    }
}
impl RewardRecord {
    /// A bare score passes at 1.0. Graders with another threshold must supply
    /// `passed`; no explicit flag can override a failed gate.
    pub fn parse_json(bytes: impl AsRef<[u8]>) -> serde_json::Result<Self> {
        let bytes = bytes.as_ref();
        if bytes.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
            return Err(serde::de::Error::custom("expected a reward object"));
        }
        serde_json::from_slice(bytes)
    }

    pub fn read_json(path: impl AsRef<std::path::Path>) -> Result<Self> {
        use anyhow::Context;
        let path = path.as_ref();
        let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
        Self::parse_json(bytes).with_context(|| format!("parse {}", path.display()))
    }
}

impl FromStr for RewardRecord {
    type Err = serde_json::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_json(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cartesian_stable_and_lazy() {
        let mut s = RunSpec {
            tasks: vec!["a".into(), "b".into()],
            models: vec!["c".into(), "d".into()],
            harnesses: vec!["h".into(), "g".into()],
            mods: vec!["x".into(), "y".into()],
            k: 3,
            ..Default::default()
        };
        let ids = |s: &RunSpec, r: &str| {
            s.expand(r)
                .unwrap()
                .map(|t| t.trial_id)
                .collect::<HashSet<_>>()
        };
        let a = ids(&s, "r");
        assert_eq!(a.len(), 48);
        assert!(a.is_disjoint(&ids(&s, "s")));
        s.tasks.reverse();
        assert_eq!(ids(&s, "r"), a);
        s.k = u32::MAX;
        assert_eq!(
            s.expand("r")
                .unwrap()
                .nth(u32::MAX as usize - 1)
                .unwrap()
                .attempt,
            u32::MAX
        );
        s.k = 0;
        assert!(s.expand("r").is_err());
        s.k = 1;
        s.tasks.push("a".into());
        assert!(s.expand("r").is_err());
    }
    #[test]
    fn oracle_and_status_wire() {
        let s: RunSpec = serde_json::from_str(r#"{"tasks":["hello"]}"#).unwrap();
        let t = s.expand("r").unwrap().next().unwrap();
        assert_eq!(t.attempt, 1);
        assert_eq!(t.status, TrialStatus::Queued);
        assert_eq!(TrialStatus::RunningAgent.as_str(), "running_agent");
        assert!("timed_out".parse::<TrialStatus>().unwrap().is_terminal());
        assert!("done".parse::<RunStatus>().is_err());
    }
    #[test]
    fn strict_rewards() {
        for bad in [
            "1",
            "[1,null,{},{},null,null,null]",
            r#"{"reward":1,"passed":true,"gates":{"x":{"passed":false}}}"#,
            "{}",
            r#"{"score":1,"reward":0}"#,
            r#"{"score":"1"}"#,
            r#"{"score":1e400}"#,
            r#"{"reward":1,"metrics":{"x":false}}"#,
            r#"{"reward":0,"reward":1}"#,
        ] {
            assert!(RewardRecord::parse_json(bad).is_err(), "{bad}");
        }
        assert!(RewardRecord::parse_json(r#"{"reward":1}"#).unwrap().passed);
        let record = RewardRecord::parse_json(
            r#"{"score":0.8,"gates":{"latency":{"passed":false}},"metrics":{"ms":50}}"#,
        )
        .unwrap();
        assert!(!record.passed);
        assert_eq!(record.metrics["ms"], 50.);
        assert_eq!(
            RewardRecord::parse_json(serde_json::to_vec(&record).unwrap()).unwrap(),
            record
        );
    }
}
