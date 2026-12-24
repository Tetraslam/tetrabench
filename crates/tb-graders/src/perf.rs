//! Threshold gates (speedup, latency, memory) over a grader's reported metrics.

use anyhow::{Result, ensure};
use async_trait::async_trait;
use tb_core::{GateResult, GraderKind, GraderSpec, PerfGate, RewardRecord};

use crate::{GradeContext, GradeOutcome, Grader, ScriptGrader};

const KIND: &str = "perf";

/// Runs the benchmark command, or the task's verifier script when there is none,
/// then holds the metrics to the spec's gates.
#[derive(Debug)]
pub struct PerfGrader {
    spec: GraderSpec,
}

impl PerfGrader {
    pub fn new(spec: GraderSpec) -> Result<Self> {
        ensure!(
            spec.kind == GraderKind::Perf,
            "perf grader got a {:?} spec",
            spec.kind
        );
        ensure!(
            !spec.perf_gates.is_empty(),
            "a perf grader needs at least one gate"
        );
        for gate in &spec.perf_gates {
            ensure!(
                !gate.metric.trim().is_empty(),
                "perf gate has an empty metric"
            );
            ensure!(
                gate.threshold.is_finite(),
                "perf gate `{}` has a non-finite threshold",
                gate_name(gate)
            );
        }
        Ok(Self { spec })
    }

    fn command_backed(&self) -> bool {
        self.spec
            .command
            .as_deref()
            .is_some_and(|command| !command.trim().is_empty())
    }

    fn finish(&self, mut outcome: GradeOutcome) -> GradeOutcome {
        // A Harbor script's verdict lives in reward.json, so only a benchmark
        // command is judged by its exit status.
        if self.command_backed() && outcome.exit_code != 0 {
            let note = format!("perf command exited with status {}", outcome.exit_code);
            reject(&mut outcome.reward);
            add_note(&mut outcome.reward, &note);
        }
        apply_gates(&mut outcome.reward, &self.spec.perf_gates);
        outcome.reward.grader_kind = KIND.into();
        outcome.reward.deterministic = true;

        let log = &mut outcome.verifier_log;
        for (name, gate) in &outcome.reward.gates {
            if !log.is_empty() && !log.ends_with('\n') {
                log.push('\n');
            }
            let verdict = if gate.passed { "pass" } else { "FAIL" };
            let message = gate.message.as_deref().unwrap_or("reported by verifier");
            log.push_str(&format!("[perf] {verdict} {name}: {message}\n"));
        }
        outcome
    }
}

#[async_trait]
impl Grader for PerfGrader {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn deterministic(&self) -> bool {
        true
    }

    async fn grade(&self, ctx: &GradeContext<'_>) -> Result<GradeOutcome> {
        let outcome = if self.command_backed() || self.spec.output.is_some() {
            crate::command::run_command(ctx, &self.spec).await?
        } else {
            ScriptGrader.grade(ctx).await?
        };
        Ok(self.finish(outcome))
    }
}

/// Evaluates `gates` against `reward.metrics` and records each under its name, or its
/// metric when unnamed.
///
/// Gates only ever tighten a verdict. One that shares a name with an earlier result is
/// merged with it, and passes only if both do. Failing any of `gates` zeroes the reward;
/// a gate the verifier itself failed clears `passed` but leaves its partial score.
/// Non-finite metrics cannot be stored in a reward, so they are dropped and fail the trial.
pub fn apply_gates(reward: &mut RewardRecord, gates: &[PerfGate]) {
    if !reward.reward.is_finite() {
        let note = format!("non-finite reward {}", reward.reward);
        reject(reward);
        add_note(reward, &note);
    }

    let mut failed = false;
    for gate in gates {
        let result = evaluate(gate, reward.metrics.get(gate.metric.as_str()).copied());
        failed |= !result.passed;
        let name = gate_name(gate).to_owned();
        let merged = match reward.gates.remove(&name) {
            Some(earlier) => merge(earlier, result),
            None => result,
        };
        reward.gates.insert(name, merged);
    }

    let mut dropped = Vec::new();
    reward.metrics.retain(|name, value| {
        if !value.is_finite() {
            dropped.push(format!("{name}={value}"));
        }
        value.is_finite()
    });
    if !dropped.is_empty() {
        failed = true;
        add_note(
            reward,
            &format!("non-finite metrics: {}", dropped.join(", ")),
        );
    }

    if failed {
        reject(reward);
    }
    reward.passed &= reward.gates.values().all(|gate| gate.passed);
}

fn gate_name(gate: &PerfGate) -> &str {
    gate.name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(&gate.metric)
}

fn evaluate(gate: &PerfGate, value: Option<f64>) -> GateResult {
    let (passed, message) = match value {
        _ if !gate.threshold.is_finite() => (false, format!("invalid threshold in gate `{gate}`")),
        None => (
            false,
            format!("metric `{}` is missing, required {gate}", gate.metric),
        ),
        Some(value) if !value.is_finite() => (
            false,
            format!("metric `{}` is {value}, required {gate}", gate.metric),
        ),
        Some(value) => (
            gate.passes(value),
            format!("measured {value}, required {gate}"),
        ),
    };
    GateResult {
        passed,
        value: value.filter(|value| value.is_finite()),
        threshold: Some(gate.threshold).filter(|threshold| threshold.is_finite()),
        unit: gate.unit.clone(),
        message: Some(message),
    }
}

/// Keeps the numbers of whichever result failed, preferring the earlier one, and both messages.
fn merge(earlier: GateResult, new: GateResult) -> GateResult {
    let message = match (&earlier.message, &new.message) {
        (Some(a), Some(b)) => Some(join(a, b)),
        (a, b) => a.clone().or_else(|| b.clone()),
    };
    let same_verdict = earlier.passed == new.passed;
    let (mut kept, other) = if earlier.passed && !new.passed {
        (new, earlier)
    } else {
        (earlier, new)
    };
    // Numbers from a passing result would make a failed gate look satisfied.
    if same_verdict && kept.value.is_none() && kept.threshold.is_none() {
        kept.value = other.value;
        kept.threshold = other.threshold;
        kept.unit = kept.unit.or(other.unit);
    }
    kept.message = message;
    kept
}

/// Appends `new` unless it is already there, so applying gates twice changes nothing.
fn join(old: &str, new: &str) -> String {
    if old.is_empty() || old.split("; ").any(|part| part == new) {
        return if old.is_empty() { new } else { old }.to_owned();
    }
    format!("{old}; {new}")
}

fn add_note(reward: &mut RewardRecord, note: &str) {
    reward.notes = Some(join(reward.notes.as_deref().unwrap_or_default(), note));
}

fn reject(reward: &mut RewardRecord) {
    reward.passed = false;
    reward.reward = 0.;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tb_core::GateOp;

    fn gate(metric: &str, op: GateOp, threshold: f64) -> PerfGate {
        PerfGate {
            metric: metric.into(),
            op,
            threshold,
            ..PerfGate::default()
        }
    }

    fn passing(metrics: &[(&str, f64)]) -> RewardRecord {
        RewardRecord {
            reward: 1.0,
            passed: true,
            metrics: metrics.iter().map(|&(k, v)| (k.to_owned(), v)).collect(),
            ..RewardRecord::default()
        }
    }

    fn spec(command: Option<&str>, perf_gates: Vec<PerfGate>) -> GraderSpec {
        GraderSpec {
            kind: GraderKind::Perf,
            command: command.map(str::to_owned),
            perf_gates,
            ..GraderSpec::default()
        }
    }

    fn outcome(reward: RewardRecord, exit_code: i32) -> GradeOutcome {
        GradeOutcome {
            reward,
            verifier_log: "bench output".into(),
            verify_ms: 7,
            exit_code,
        }
    }

    fn message<'a>(reward: &'a RewardRecord, name: &str) -> &'a str {
        reward.gates[name].message.as_deref().unwrap()
    }

    #[test]
    fn boundaries_for_every_operator() {
        let (below, above) = (10f64.next_down(), 10f64.next_up());
        for (op, expected) in [
            (GateOp::Lt, [true, false, false]),
            (GateOp::Lte, [true, true, false]),
            (GateOp::Gt, [false, false, true]),
            (GateOp::Gte, [false, true, true]),
        ] {
            for (value, expected) in [below, 10.0, above].into_iter().zip(expected) {
                let mut reward = passing(&[("x", value)]);
                apply_gates(&mut reward, &[gate("x", op, 10.0)]);
                assert_eq!(reward.passed, expected, "{value} {op} 10");
                assert_eq!(reward.reward, f64::from(u8::from(expected)));
                assert_eq!(reward.gates["x"].passed, expected);
                assert_eq!(reward.gates["x"].value, Some(value));
                assert_eq!(reward.gates["x"].threshold, Some(10.0));
            }
        }
    }

    #[test]
    fn signed_zero_and_negative_thresholds() {
        let mut reward = passing(&[("zero", -0.0), ("delta", -5.0)]);
        let gates = [
            gate("zero", GateOp::Gte, 0.0),
            gate("delta", GateOp::Lt, -4.0),
        ];
        apply_gates(&mut reward, &gates);
        assert!(reward.passed);
    }

    #[test]
    fn missing_metric_fails_closed() {
        let mut reward = passing(&[("Speedup", 99.0)]);
        apply_gates(&mut reward, &[gate("speedup", GateOp::Gte, 2.0)]);
        assert!(!reward.passed);
        assert_eq!(reward.reward, 0.0);
        assert_eq!(reward.gates["speedup"].value, None);
        assert_eq!(
            message(&reward, "speedup"),
            "metric `speedup` is missing, required speedup >= 2"
        );
    }

    #[test]
    fn non_finite_metrics_fail_even_when_the_comparison_holds() {
        for (value, op) in [
            (f64::INFINITY, GateOp::Gte),
            (f64::NEG_INFINITY, GateOp::Lte),
            (f64::NAN, GateOp::Lte),
        ] {
            let mut reward = passing(&[("x", value)]);
            apply_gates(&mut reward, &[gate("x", op, 1.0)]);
            assert!(!reward.passed, "{value}");
            assert_eq!(reward.reward, 0.0);
            assert_eq!(reward.gates["x"].value, None);
            assert!(message(&reward, "x").contains(&format!("metric `x` is {value}")));
            assert!(!reward.metrics.contains_key("x"));
            let json = serde_json::to_vec(&reward).unwrap();
            assert_eq!(RewardRecord::parse_json(json).unwrap(), reward);
        }
    }

    #[test]
    fn ungated_non_finite_metrics_and_rewards_fail() {
        let mut reward = passing(&[("ok", 1.0), ("bad", f64::NAN)]);
        apply_gates(&mut reward, &[gate("ok", GateOp::Lte, 1.0)]);
        assert!(!reward.passed && reward.gates["ok"].passed);
        assert_eq!(reward.notes.as_deref(), Some("non-finite metrics: bad=NaN"));

        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut reward = passing(&[]);
            reward.reward = bad;
            apply_gates(&mut reward, &[]);
            assert!(!reward.passed);
            assert_eq!(reward.reward, 0.0);
            assert!(reward.notes.unwrap().contains("non-finite reward"));
        }
    }

    #[test]
    fn invalid_threshold_fails() {
        for threshold in [f64::NAN, f64::INFINITY] {
            let mut reward = passing(&[("x", 1.0)]);
            apply_gates(&mut reward, &[gate("x", GateOp::Lt, threshold)]);
            assert!(!reward.passed);
            assert_eq!(reward.gates["x"].threshold, None);
            assert!(message(&reward, "x").contains("invalid threshold"));
        }
    }

    #[test]
    fn names_units_and_verifier_gates_are_kept() {
        let mut reward = passing(&[("p99_ms", 2.5)]);
        let verifier = GateResult {
            passed: true,
            message: Some("42 cases".into()),
            ..GateResult::default()
        };
        reward.gates.insert("correct".into(), verifier.clone());
        let mut named = gate("p99_ms", GateOp::Lt, 3.0);
        named.name = Some("latency".into());
        named.unit = Some("ms".into());
        apply_gates(&mut reward, &[named]);
        assert!(reward.passed);
        assert_eq!(reward.gates.len(), 2);
        assert_eq!(reward.gates["correct"], verifier);
        assert_eq!(reward.gates["latency"].unit.as_deref(), Some("ms"));
        assert_eq!(
            message(&reward, "latency"),
            "measured 2.5, required p99_ms < 3 ms"
        );
    }

    #[test]
    fn blank_gate_name_falls_back_to_the_metric() {
        let mut blank = gate("x", GateOp::Lte, 1.0);
        blank.name = Some(" ".into());
        let mut reward = passing(&[("x", 1.0)]);
        apply_gates(&mut reward, &[blank]);
        assert!(reward.gates.contains_key("x"));
    }

    #[test]
    fn a_passing_gate_cannot_clear_a_verifier_failure() {
        let mut reward = passing(&[("speedup", 30.0)]);
        reward.reward = 0.5;
        reward.gates.insert(
            "speedup".into(),
            GateResult {
                message: Some("output was wrong".into()),
                ..GateResult::default()
            },
        );
        apply_gates(&mut reward, &[gate("speedup", GateOp::Gte, 25.0)]);
        assert!(!reward.passed && !reward.gates["speedup"].passed);
        assert_eq!(reward.gates["speedup"].value, None);
        assert_eq!(reward.reward, 0.5);
        assert_eq!(
            message(&reward, "speedup"),
            "output was wrong; measured 30, required speedup >= 25"
        );
    }

    #[test]
    fn a_failing_gate_overrides_a_verifier_pass() {
        let mut reward = passing(&[("speedup", 3.0)]);
        reward.gates.insert(
            "speedup".into(),
            GateResult {
                passed: true,
                value: Some(99.0),
                threshold: Some(2.0),
                ..GateResult::default()
            },
        );
        apply_gates(&mut reward, &[gate("speedup", GateOp::Gte, 25.0)]);
        let result = &reward.gates["speedup"];
        assert!(!reward.passed && !result.passed);
        assert_eq!((result.value, result.threshold), (Some(3.0), Some(25.0)));
    }

    #[test]
    fn two_bounds_on_one_metric_both_count() {
        let gates = [gate("x", GateOp::Gte, 1.0), gate("x", GateOp::Lte, 5.0)];
        for (value, expected) in [(0.0, false), (1.0, true), (5.0, true), (6.0, false)] {
            let mut reward = passing(&[("x", value)]);
            apply_gates(&mut reward, &gates);
            assert_eq!(reward.passed, expected, "{value}");
            assert!(message(&reward, "x").contains("x >= 1"));
            assert!(message(&reward, "x").contains("x <= 5"));
        }
    }

    #[test]
    fn applying_gates_twice_changes_nothing() {
        let gates = [
            gate("x", GateOp::Gte, 1.0),
            gate("x", GateOp::Lte, 5.0),
            gate("gone", GateOp::Lte, 5.0),
        ];
        for value in [0.0, 3.0, 6.0] {
            let mut once = passing(&[("x", value)]);
            apply_gates(&mut once, &gates);
            let mut twice = once.clone();
            apply_gates(&mut twice, &gates);
            assert_eq!(once, twice);
        }
    }

    #[test]
    fn gates_never_upgrade_a_verdict() {
        let mut failed = passing(&[("x", 1.0)]);
        failed.passed = false;
        failed.reward = 0.4;
        apply_gates(&mut failed, &[gate("x", GateOp::Lte, 1.0)]);
        assert!(!failed.passed);
        assert_eq!(failed.reward, 0.4);

        let mut penalty = passing(&[]);
        penalty.reward = -1.0;
        apply_gates(&mut penalty, &[gate("x", GateOp::Lte, 1.0)]);
        assert_eq!(penalty.reward, 0.0);
    }

    #[test]
    fn no_gates_still_enforces_verifier_gates() {
        let mut clean = passing(&[("x", 1.0)]);
        let before = clean.clone();
        apply_gates(&mut clean, &[]);
        assert_eq!(clean, before);

        let mut reward = passing(&[]);
        reward.gates.insert("bad".into(), GateResult::default());
        apply_gates(&mut reward, &[]);
        assert!(!reward.passed);
    }

    #[test]
    fn rejects_unusable_specs() {
        let ok = gate("x", GateOp::Lte, 1.0);
        assert!(PerfGrader::new(spec(None, vec![ok.clone()])).is_ok());
        for bad in [
            spec(None, vec![]),
            spec(None, vec![gate(" ", GateOp::Lte, 1.0)]),
            spec(None, vec![gate("x", GateOp::Lte, f64::NAN)]),
            GraderSpec {
                kind: GraderKind::Command,
                ..spec(None, vec![ok])
            },
        ] {
            assert!(PerfGrader::new(bad).is_err());
        }
    }

    #[test]
    fn finish_labels_the_reward_and_logs_gates() {
        let gates = vec![gate("x", GateOp::Lte, 1.0), gate("y", GateOp::Lte, 1.0)];
        let grader = PerfGrader::new(spec(Some("bench"), gates)).unwrap();
        assert_eq!((grader.kind(), grader.deterministic()), ("perf", true));
        let result = grader.finish(outcome(passing(&[("x", 1.0), ("y", 2.0)]), 0));
        assert_eq!(result.reward.grader_kind, "perf");
        assert!(result.reward.deterministic && !result.reward.passed);
        assert_eq!((result.verify_ms, result.exit_code), (7, 0));
        assert_eq!(
            result.verifier_log,
            "bench output\n\
             [perf] pass x: measured 1, required x <= 1\n\
             [perf] FAIL y: measured 2, required y <= 1\n"
        );
    }

    #[test]
    fn exit_status_only_judges_commands() {
        let gates = vec![gate("x", GateOp::Lte, 1.0)];
        for (command, expected) in [(Some("bench"), false), (Some("  "), true), (None, true)] {
            let grader = PerfGrader::new(spec(command, gates.clone())).unwrap();
            let result = grader.finish(outcome(passing(&[("x", 1.0)]), 3));
            assert_eq!(result.reward.passed, expected, "{command:?}");
            assert_eq!(result.reward.notes.is_some(), !expected);
        }
    }
}
