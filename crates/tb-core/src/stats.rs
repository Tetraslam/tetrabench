//! Evaluation statistics: pass@k, pass^k, Wilson intervals, paired resampling,
//! Pareto frontiers, run-to-run diffs, and failure clustering.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::run::{TrialRecord, TrialStatus};

/// Two-sided 95% standard normal quantile.
pub const Z_95: f64 = 1.959_963_984_540_054;

const MAX_SIGNATURE_CHARS: usize = 160;

/// Unbiased probability that at least one of `k` attempts passes, given `c`
/// passes in `n` observed attempts: `1 - C(n-c, k) / C(n, k)`.
///
/// Returns `None` when the estimator is undefined (`k > n` or `c > n`).
pub fn pass_at_k(n: u64, c: u64, k: u64) -> Option<f64> {
    if k > n || c > n {
        return None;
    }
    if n - c < k {
        return Some(1.0);
    }
    // C(n-c, k) / C(n, k) is symmetric in c and k, so use the shorter product.
    // Log space with exp_m1 keeps precision when the result is close to zero.
    let (terms, step) = (c.min(k), c.max(k) as f64);
    // Product <= exp(-terms * step / n); below half an ulp at 1.
    if terms as f64 * step > 38.0 * n as f64 {
        return Some(1.0);
    }
    let ln_all_fail: f64 = (0..terms).map(|i| (-step / (n - i) as f64).ln_1p()).sum();
    // Subtracting from zero (instead of negating) avoids returning -0.0.
    Some((0.0 - ln_all_fail.exp_m1()).clamp(0.0, 1.0))
}

/// Unbiased probability that all `k` attempts pass, given `c` passes in `n`
/// observed attempts: `C(c, k) / C(n, k)`.
///
/// Returns `None` when the estimator is undefined (`k > n` or `c > n`).
pub fn pass_pow_k(n: u64, c: u64, k: u64) -> Option<f64> {
    if k > n || c > n {
        return None;
    }
    if c < k {
        return Some(0.0);
    }
    let failures = n - c;
    let (terms, step) = (failures.min(k), failures.max(k));
    if terms as f64 * step as f64 > 746.0 * n as f64 {
        return Some(0.0);
    }
    Some(
        (0..terms)
            .map(|i| (n - i - step) as f64 / (n - i) as f64)
            .product(),
    )
}

/// Closed interval `[low, high]`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Interval {
    pub low: f64,
    pub high: f64,
}

/// Wilson score interval for a binomial proportion.
///
/// Returns the uninformative `[0, 1]` when `total` is zero or `z` is not finite.
/// `successes` is capped at `total`.
pub fn wilson_ci(successes: u64, total: u64, z: f64) -> Interval {
    if total == 0 || !z.is_finite() {
        return Interval {
            low: 0.0,
            high: 1.0,
        };
    }
    let successes = successes.min(total);
    let n = total as f64;
    let p = successes as f64 / n;
    let z2 = z * z;
    let denominator = 1.0 + z2 / n;
    let center = (p + z2 / (2.0 * n)) / denominator;
    let margin = z.abs() / denominator * (p * (1.0 - p) / n + z2 / (4.0 * n * n)).sqrt();
    // The boundary cases are exact; do not let rounding move them.
    Interval {
        low: if successes == 0 {
            0.0
        } else {
            (center - margin).max(0.0)
        },
        high: if successes == total {
            1.0
        } else {
            (center + margin).min(1.0)
        },
    }
}

/// 95% Wilson score interval.
pub fn wilson_ci_95(successes: u64, total: u64) -> Interval {
    wilson_ci(successes, total, Z_95)
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn index(&mut self, len: usize) -> usize {
        ((u128::from(self.next_u64()) * len as u128) >> 64) as usize
    }
}

/// Result of [`paired_bootstrap_diff`]. `delta` is mean(b) - mean(a).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PairedBootstrap {
    pub n_pairs: usize,
    pub n_resamples: usize,
    pub delta: f64,
    pub ci95: Interval,
    pub p_value: f64,
}

/// Compares paired `(a, b)` observations. Deterministic for a given seed.
///
/// The interval is the 95% percentile bootstrap over resampled pairs. The
/// two-sided p-value is a wild bootstrap under the null of no difference: each
/// paired difference gets a random sign. Unlike a p-value taken from the
/// percentile distribution, it does not call one or two unanimous pairs
/// significant. The two methods can disagree near the 5% boundary.
///
/// Pairs with a non-finite difference are skipped; `n_pairs` counts those used.
/// With no pairs the result is a zero delta with `p_value = 1`. With no
/// resamples the interval falls back to the range of the differences.
pub fn paired_bootstrap_diff(
    pairs: &[(f64, f64)],
    n_resamples: usize,
    seed: u64,
) -> PairedBootstrap {
    paired_bootstrap_diff_with_level(pairs, n_resamples, seed, 0.95)
}

/// Like [`paired_bootstrap_diff`], but computes a central confidence interval at
/// `confidence` (e.g. `0.90`, `0.95`, `0.99`), stored in `ci95` for wire compatibility.
pub fn paired_bootstrap_diff_with_level(
    pairs: &[(f64, f64)],
    n_resamples: usize,
    seed: u64,
    confidence: f64,
) -> PairedBootstrap {
    let diffs: Vec<f64> = pairs
        .iter()
        .map(|(a, b)| b - a)
        .filter(|diff| diff.is_finite())
        .collect();
    if diffs.is_empty() {
        return PairedBootstrap {
            n_resamples,
            p_value: 1.0,
            ..Default::default()
        };
    }

    let n = diffs.len() as f64;
    let observed: f64 = diffs.iter().sum();
    // Sign flips that tie with the observed sum must count despite rounding.
    let tolerance = 1e-12 * diffs.iter().map(|diff| diff.abs()).sum::<f64>();
    let threshold = observed.abs() - tolerance;

    let mut rng = SplitMix64(seed);
    let mut means = Vec::with_capacity(n_resamples);
    let mut extreme = 0_usize;
    for _ in 0..n_resamples {
        let resampled: f64 = (0..diffs.len())
            .map(|_| diffs[rng.index(diffs.len())])
            .sum();
        means.push(resampled / n);

        let mut flipped = 0.0;
        for chunk in diffs.chunks(64) {
            let mut signs = rng.next_u64();
            for diff in chunk {
                flipped += if signs & 1 == 0 { *diff } else { -*diff };
                signs >>= 1;
            }
        }
        if flipped.abs() >= threshold {
            extreme += 1;
        }
    }

    let mut distribution = if means.is_empty() { diffs } else { means };
    distribution.sort_unstable_by(f64::total_cmp);
    let level = if confidence.is_finite() {
        confidence.clamp(0.01, 0.9999)
    } else {
        0.95
    };
    let tail = (1.0 - level) * 0.5;
    let ci95 = if n_resamples == 0 {
        Interval {
            low: distribution[0],
            high: distribution[distribution.len() - 1],
        }
    } else {
        Interval {
            low: quantile(&distribution, tail),
            high: quantile(&distribution, 1.0 - tail),
        }
    };

    PairedBootstrap {
        n_pairs: n as usize,
        n_resamples,
        delta: observed / n,
        ci95,
        p_value: (extreme + 1) as f64 / (n_resamples + 1) as f64,
    }
}

/// Whether B differs from A beyond resampling noise, for a metric where higher is better.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Improved,
    Regressed,
    #[default]
    Inconclusive,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Improved => "improved",
            Self::Regressed => "regressed",
            Self::Inconclusive => "inconclusive",
        }
    }
}

impl PairedBootstrap {
    /// Whether the difference is real at `confidence`, the level the interval was computed at.
    ///
    /// Both tests must agree: the percentile interval excludes zero and the sign-flip
    /// p-value is below `1 - confidence`. One task is never evidence.
    pub fn significant(&self, confidence: f64) -> bool {
        self.n_pairs >= 2
            && (self.ci95.low > 0.0 || self.ci95.high < 0.0)
            && self.p_value < 1.0 - confidence
    }

    /// [`Verdict`] for a metric where higher is better, such as pass rate.
    pub fn verdict(&self, confidence: f64) -> Verdict {
        if !self.significant(confidence) {
            Verdict::Inconclusive
        } else if self.delta > 0.0 {
            Verdict::Improved
        } else {
            Verdict::Regressed
        }
    }
}

/// Linearly interpolated quantile of a non-empty sorted slice.
fn quantile(sorted: &[f64], q: f64) -> f64 {
    let position = q * (sorted.len() - 1) as f64;
    let low = sorted[position.floor() as usize];
    let high = sorted[position.ceil() as usize];
    low + (high - low) * position.fract()
}

/// Interval level used when a caller does not choose one.
pub const DEFAULT_CONFIDENCE: f64 = 0.95;

fn default_confidence() -> f64 {
    DEFAULT_CONFIDENCE
}

/// Candidate for [`pareto_frontier`]. Higher accuracy is better; lower cost and
/// wall time are better.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ParetoPoint {
    pub id: String,
    pub accuracy: f64,
    pub cost_usd: Option<f64>,
    pub wall_ms: Option<f64>,
}

impl ParetoPoint {
    /// Objectives where lower is better: cost, wall, negated accuracy.
    fn objectives(&self) -> [f64; 3] {
        // A missing value ranks worst. Adding 0.0 turns -0.0 into 0.0 so that
        // sorting agrees with numeric comparison.
        let known = |value: Option<f64>| {
            value
                .filter(|value| value.is_finite())
                .map_or(f64::INFINITY, |value| value + 0.0)
        };
        [
            known(self.cost_usd),
            known(self.wall_ms),
            0.0 - self.accuracy,
        ]
    }
}

/// Returns the non-dominated points, ordered by cost, wall time, then
/// descending accuracy.
///
/// Leave `cost_usd` or `wall_ms` as `None` on every point to ignore that
/// objective. If only some points lack a value, those points rank worst on it.
/// Exact ties are all kept. Points with non-finite accuracy are dropped.
pub fn pareto_frontier(points: &[ParetoPoint]) -> Vec<ParetoPoint> {
    let mut candidates: Vec<([f64; 3], &ParetoPoint)> = points
        .iter()
        .filter(|point| point.accuracy.is_finite())
        .map(|point| (point.objectives(), point))
        .collect();
    candidates.sort_by(|(a, left), (b, right)| {
        a[0].total_cmp(&b[0])
            .then(a[1].total_cmp(&b[1]))
            .then(a[2].total_cmp(&b[2]))
            .then_with(|| left.id.cmp(&right.id))
    });

    // Earlier points are no more expensive. A Fenwick tree over wall times
    // gives the best earlier accuracy at or below each time in O(log n).
    let mut times: Vec<_> = candidates.iter().map(|(key, _)| key[1]).collect();
    times.sort_unstable_by(f64::total_cmp);
    times.dedup();
    let mut minima = vec![f64::INFINITY; times.len() + 1];
    let mut frontier = Vec::new();
    // Query exact ties as a group so they cannot dominate each other.
    for group in candidates.chunk_by(|a, b| a.0 == b.0) {
        let [_, wall, loss] = group[0].0;
        let rank = times.partition_point(|&t| t < wall) + 1;
        let mut i = rank;
        while i > 0 && minima[i] > loss {
            i &= i - 1;
        }
        if i != 0 {
            continue;
        }
        frontier.extend(group.iter().map(|&(_, point)| point.clone()));
        i = rank;
        while i < minima.len() {
            minima[i] = minima[i].min(loss);
            i += i.isolate_lowest_one();
        }
    }
    frontier
}

/// How a task's outcome changed from run A to run B.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TaskFlip {
    Regression,
    Improvement,
    UnchangedPass,
    #[default]
    UnchangedFail,
}

impl TaskFlip {
    pub fn new(passed_a: bool, passed_b: bool) -> Self {
        match (passed_a, passed_b) {
            (true, false) => Self::Regression,
            (false, true) => Self::Improvement,
            (true, true) => Self::UnchangedPass,
            (false, false) => Self::UnchangedFail,
        }
    }
}

/// Aggregate of one task's scored trials within a run.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskOutcome {
    pub trials: u64,
    pub passes: u64,
    pub mean_cost_usd: f64,
    pub mean_wall_ms: f64,
}

impl TaskOutcome {
    pub fn pass_rate(&self) -> f64 {
        if self.trials == 0 {
            0.0
        } else {
            self.passes as f64 / self.trials as f64
        }
    }

    /// Whether at least half of the scored trials passed.
    pub fn passed(&self) -> bool {
        self.trials > 0 && self.passes >= self.trials.div_ceil(2)
    }
}

/// One row of a run diff.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskDiff {
    pub task_id: String,
    pub flip: TaskFlip,
    pub a: TaskOutcome,
    pub b: TaskOutcome,
}

/// Task-by-task comparison of two runs. All deltas are B minus A.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RunDiff {
    /// Tasks scored in both runs: regressions first, then improvements.
    pub tasks: Vec<TaskDiff>,
    pub regressions: usize,
    pub improvements: usize,
    pub unchanged_pass: usize,
    pub unchanged_fail: usize,
    /// Tasks scored in only one run. They do not affect any other field.
    pub only_in_a: Vec<String>,
    pub only_in_b: Vec<String>,
    /// Paired comparison of per-task pass rates, with its interval at `confidence`.
    pub pass_rate: PairedBootstrap,
    /// Level of `pass_rate.ci95`, e.g. `0.95`.
    #[serde(default = "default_confidence")]
    pub confidence: f64,
    /// `pass_rate` judged at `confidence`; see [`PairedBootstrap::verdict`].
    #[serde(default)]
    pub verdict: Verdict,
    /// Mean change in per-task average cost and wall time.
    pub cost_delta_usd: f64,
    pub wall_delta_ms: f64,
}

impl RunDiff {
    /// Pairs trials by `task_id`, weighting every shared task equally.
    ///
    /// Passed, failed, errored, and timed-out trials are scored. Cancelled and
    /// unfinished ones are ignored. For matrix runs, filter each side to one
    /// model/harness/mod cell first, otherwise cells are averaged together.
    pub fn compute(a: &[TrialRecord], b: &[TrialRecord], n_resamples: usize, seed: u64) -> Self {
        Self::compute_at(a, b, n_resamples, seed, DEFAULT_CONFIDENCE)
    }

    /// Like [`RunDiff::compute`], with the pass-rate interval and verdict at `confidence`.
    pub fn compute_at(
        a: &[TrialRecord],
        b: &[TrialRecord],
        n_resamples: usize,
        seed: u64,
        confidence: f64,
    ) -> Self {
        let outcomes_a = task_outcomes(a);
        let mut outcomes_b = task_outcomes(b);
        let mut diff = Self::default();

        for (task_id, a) in outcomes_a {
            let Some(b) = outcomes_b.remove(task_id) else {
                diff.only_in_a.push(task_id.to_owned());
                continue;
            };
            let flip = TaskFlip::new(a.passed(), b.passed());
            match flip {
                TaskFlip::Regression => diff.regressions += 1,
                TaskFlip::Improvement => diff.improvements += 1,
                TaskFlip::UnchangedPass => diff.unchanged_pass += 1,
                TaskFlip::UnchangedFail => diff.unchanged_fail += 1,
            }
            diff.cost_delta_usd += b.mean_cost_usd - a.mean_cost_usd;
            diff.wall_delta_ms += b.mean_wall_ms - a.mean_wall_ms;
            diff.tasks.push(TaskDiff {
                task_id: task_id.to_owned(),
                flip,
                a,
                b,
            });
        }
        diff.only_in_b = outcomes_b.into_keys().map(str::to_owned).collect();

        if !diff.tasks.is_empty() {
            diff.cost_delta_usd /= diff.tasks.len() as f64;
            diff.wall_delta_ms /= diff.tasks.len() as f64;
        }
        let pairs: Vec<(f64, f64)> = diff
            .tasks
            .iter()
            .map(|task| (task.a.pass_rate(), task.b.pass_rate()))
            .collect();
        diff.pass_rate = paired_bootstrap_diff_with_level(&pairs, n_resamples, seed, confidence);
        diff.confidence = confidence;
        diff.verdict = diff.pass_rate.verdict(confidence);
        // Stable sort: task ids stay alphabetical within each flip kind.
        diff.tasks.sort_by_key(|task| task.flip);
        diff
    }
}

fn task_outcomes(trials: &[TrialRecord]) -> BTreeMap<&str, TaskOutcome> {
    let mut outcomes: BTreeMap<&str, TaskOutcome> = BTreeMap::new();
    for trial in trials {
        let passed = matches!(trial.status, TrialStatus::Passed);
        if !passed && failure_label(&trial.status).is_none() {
            continue;
        }
        let outcome = outcomes.entry(&trial.task_id).or_default();
        outcome.trials += 1;
        outcome.passes += u64::from(passed);
        // Sums until the division below.
        outcome.mean_cost_usd += trial.cost_usd;
        outcome.mean_wall_ms +=
            trial.setup_ms as f64 + trial.agent_ms as f64 + trial.verify_ms as f64;
    }
    for outcome in outcomes.values_mut() {
        outcome.mean_cost_usd /= outcome.trials as f64;
        outcome.mean_wall_ms /= outcome.trials as f64;
    }
    outcomes
}

/// Label for statuses that count as a scored failure.
fn failure_label(status: &TrialStatus) -> Option<&'static str> {
    match status {
        TrialStatus::Failed => Some("failed"),
        TrialStatus::Errored => Some("errored"),
        TrialStatus::TimedOut => Some("timed_out"),
        TrialStatus::Queued
        | TrialStatus::Preparing
        | TrialStatus::RunningAgent
        | TrialStatus::Grading
        | TrialStatus::Passed
        | TrialStatus::Cancelled => None,
    }
}

/// Failing trials that share a status and a failure signature.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureCluster {
    /// Display key, e.g. `failed: gates[tests]` or `errored: exit code 137`.
    pub signature: String,
    /// `failed`, `errored`, or `timed_out`.
    pub status: String,
    /// Gates that failed, sorted by name.
    pub failed_gates: Vec<String>,
    /// Normalized error. Set only when no gate failed.
    pub error_signature: Option<String>,
    /// Unmodified error from the first trial in the cluster that has one.
    pub example_error: Option<String>,
    pub count: usize,
    pub trial_ids: Vec<String>,
    /// Distinct affected tasks, sorted.
    pub task_ids: Vec<String>,
}

/// Groups failed, errored, and timed-out trials, largest cluster first.
///
/// Trials cluster by their exact set of failed gates. When no gate failed they
/// cluster by error text with paths, ids, and incidental numbers masked.
pub fn cluster_failures(trials: &[TrialRecord]) -> Vec<FailureCluster> {
    type Key<'a> = (&'static str, Vec<&'a str>, Option<String>);
    let mut groups: BTreeMap<Key<'_>, Vec<&TrialRecord>> = BTreeMap::new();
    for trial in trials {
        let Some(status) = failure_label(&trial.status) else {
            continue;
        };
        let gates: Vec<&str> = trial
            .reward
            .iter()
            .flat_map(|reward| &reward.gates)
            .filter(|(_, gate)| !gate.passed)
            .map(|(name, _)| name.as_str())
            .collect();
        let error = if gates.is_empty() {
            trial.error.as_deref().and_then(error_signature)
        } else {
            None
        };
        groups
            .entry((status, gates, error))
            .or_default()
            .push(trial);
    }

    let mut clusters: Vec<FailureCluster> = groups
        .into_iter()
        .map(|((status, gates, error_signature), members)| {
            let signature = match &error_signature {
                Some(error) => format!("{status}: {error}"),
                None if gates.is_empty() => status.to_owned(),
                None => format!("{status}: gates[{}]", gates.join(", ")),
            };
            let task_ids: BTreeSet<&str> =
                members.iter().map(|trial| trial.task_id.as_str()).collect();
            FailureCluster {
                signature,
                status: status.to_owned(),
                failed_gates: gates.into_iter().map(str::to_owned).collect(),
                error_signature,
                example_error: members.iter().find_map(|trial| trial.error.clone()),
                count: members.len(),
                trial_ids: members.iter().map(|trial| trial.trial_id.clone()).collect(),
                task_ids: task_ids.into_iter().map(str::to_owned).collect(),
            }
        })
        .collect();
    clusters.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.signature.cmp(&b.signature))
    });
    clusters
}

/// Reduces an error to a stable one-line signature, or `None` if it is blank.
fn error_signature(error: &str) -> Option<String> {
    let mut lines = error.lines().map(str::trim).filter(|line| !line.is_empty());
    let first = lines.next()?;
    // Python puts the exception on the last line of a traceback.
    let line = if first.starts_with("Traceback") {
        lines.next_back().unwrap_or(first)
    } else {
        first
    };

    let is_word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '~');
    let mut signature = String::with_capacity(line.len());
    let mut previous = "";
    let mut rest = line;
    while let Some(c) = rest.chars().next() {
        if is_word(c) {
            let end = rest.find(|c| !is_word(c)).unwrap_or(rest.len());
            let (word, tail) = rest.split_at(end);
            // "exit code 137" and "HTTP 429" name distinct failures.
            let keep_number = ["code", "status", "signal", "exit", "http", "errno"]
                .iter()
                .any(|label| previous.eq_ignore_ascii_case(label));
            if keep_number && word.trim_matches(['-', '.']).parse::<u32>().is_ok() {
                signature.push_str(word);
            } else {
                mask_word(word, &mut signature);
            }
            previous = word;
            rest = tail;
        } else {
            if !c.is_whitespace() {
                signature.push(c);
            } else if !signature.ends_with(' ') {
                signature.push(' ');
            }
            rest = &rest[c.len_utf8()..];
        }
    }
    Some(signature.chars().take(MAX_SIGNATURE_CHARS).collect())
}

fn mask_word(word: &str, out: &mut String) {
    if word.starts_with('/') || word.starts_with("~/") {
        // Keep the file name: which file is missing matters, where it lived does not.
        if let Some((_, name)) = word.trim_end_matches('/').rsplit_once('/') {
            out.push_str("<path>/");
            mask_word(name, out);
            return;
        }
    }
    let bare = word.trim_end_matches('.');
    if is_opaque_id(bare) {
        out.push_str("<id>");
        out.push_str(&word[bare.len()..]);
        return;
    }

    // Digits that directly follow a letter stay ("E0308", "python3").
    let mut after_letter = false;
    let mut chars = word.chars().peekable();
    while let Some(c) = chars.next() {
        if !c.is_ascii_digit() || after_letter {
            out.push(c);
            after_letter = c.is_alphanumeric();
            continue;
        }
        out.push_str("<n>");
        // Consume the rest of the number, including decimal points and dots
        // between version components.
        while let Some(&next) = chars.peek() {
            let mut ahead = chars.clone();
            ahead.next();
            let inner_dot = next == '.' && ahead.peek().is_some_and(char::is_ascii_digit);
            if !next.is_ascii_digit() && !inner_dot {
                break;
            }
            chars.next();
        }
    }
}

/// Pointers, hashes, and UUIDs. All-digit words are left to number masking.
fn is_opaque_id(word: &str) -> bool {
    if let Some(hex) = word.strip_prefix("0x") {
        return !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    let hex_digits = word.bytes().filter(u8::is_ascii_hexdigit).count();
    hex_digits >= 8
        && word.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
        && word.bytes().any(|b| b.is_ascii_digit())
        && word.bytes().any(|b| b.is_ascii_alphabetic())
}

#[cfg(test)]
// Fixtures use `..Default::default()` so new record fields do not break them.
#[allow(clippy::needless_update)]
mod tests {
    #[test]
    fn huge_balanced_populations_saturate() {
        let half = u64::MAX / 2;
        assert_eq!(super::pass_at_k(u64::MAX, half, half), Some(1.0));
        assert_eq!(super::pass_pow_k(u64::MAX, half, half), Some(0.0));
    }
    use super::*;
    use crate::run::{GateResult, RewardRecord};

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-9,
            "expected {expected}, got {actual}"
        );
    }

    /// Brute force over every k-subset of n attempts where the first c pass.
    fn enumerate(n: u64, c: u64, k: u64) -> (f64, f64) {
        let passes = (1_u32 << c) - 1;
        let (mut total, mut any, mut all) = (0_u32, 0_u32, 0_u32);
        for subset in (0_u32..1 << n).filter(|subset| u64::from(subset.count_ones()) == k) {
            total += 1;
            any += u32::from(subset & passes != 0);
            all += u32::from(subset & !passes == 0);
        }
        (
            f64::from(any) / f64::from(total),
            f64::from(all) / f64::from(total),
        )
    }

    #[test]
    fn pass_estimators_match_enumeration() {
        for n in 0..=8 {
            for c in 0..=n {
                for k in 0..=n {
                    let (any, all) = enumerate(n, c, k);
                    assert_close(pass_at_k(n, c, k).unwrap(), any);
                    assert_close(pass_pow_k(n, c, k).unwrap(), all);
                }
            }
        }
    }

    #[test]
    fn pass_estimators_reject_undefined_inputs() {
        assert_eq!(pass_at_k(3, 1, 4), None);
        assert_eq!(pass_at_k(3, 4, 1), None);
        assert_eq!(pass_pow_k(3, 1, 4), None);
        assert_eq!(pass_pow_k(3, 4, 1), None);
        assert_eq!(pass_at_k(0, 0, 1), None);
    }

    #[test]
    fn pass_estimators_are_stable_for_large_inputs() {
        // One pass in n: pass@k is exactly k/n.
        let n = 1_000_000_000_000;
        let estimate = pass_at_k(n, 1, 3).unwrap();
        assert!((estimate / 3e-12 - 1.0).abs() < 1e-12);

        let estimate = pass_at_k(100_000, 50_000, 50_000).unwrap();
        assert_eq!(estimate, 1.0);
        assert_eq!(pass_pow_k(100_000, 50_000, 50_000), Some(0.0));
        assert_close(pass_pow_k(100_000, 99_999, 50_000).unwrap(), 0.5);
    }

    #[test]
    fn pass_at_k_has_no_negative_zero() {
        assert!(pass_at_k(5, 0, 3).unwrap().is_sign_positive());
    }

    #[test]
    fn wilson_matches_reference_values() {
        let ci = wilson_ci_95(8, 10);
        assert!((ci.low - 0.490_162).abs() < 1e-6, "{ci:?}");
        assert!((ci.high - 0.943_318).abs() < 1e-6, "{ci:?}");

        // z = 1, 1 of 2: center 0.5, margin sqrt(1/8 + 1/16) / 1.5.
        let ci = wilson_ci(1, 2, 1.0);
        let margin = 0.1875_f64.sqrt() / 1.5;
        assert_close(ci.low, 0.5 - margin);
        assert_close(ci.high, 0.5 + margin);
    }

    #[test]
    fn wilson_handles_boundaries() {
        let unknown = Interval {
            low: 0.0,
            high: 1.0,
        };
        assert_eq!(wilson_ci_95(0, 0), unknown);
        assert_eq!(wilson_ci(1, 2, f64::NAN), unknown);

        for total in 1..200 {
            let none = wilson_ci_95(0, total);
            let all = wilson_ci_95(total, total);
            assert_eq!(none.low, 0.0);
            assert_eq!(all.high, 1.0);
            assert_close(none.high, 1.0 - all.low);
            assert!(none.high > 0.0 && none.high < 1.0);
        }
        assert_eq!(wilson_ci_95(9, 5), wilson_ci_95(5, 5));
        assert_eq!(wilson_ci(3, 7, -2.0), wilson_ci(3, 7, 2.0));

        let point = wilson_ci(1, 4, 0.0);
        assert_close(point.low, 0.25);
        assert_close(point.high, 0.25);
    }

    #[test]
    fn splitmix64_matches_reference_vector() {
        let mut rng = SplitMix64(0);
        assert_eq!(rng.next_u64(), 0xe220_a839_7b1d_cdaf);
        assert_eq!(rng.next_u64(), 0x6e78_9e6a_a1b9_65f4);
        assert_eq!(rng.next_u64(), 0x06c4_5d18_8009_454f);
    }

    #[test]
    fn bootstrap_is_deterministic_per_seed() {
        let pairs: Vec<(f64, f64)> = (0..40)
            .map(|i| (f64::from(i % 3), f64::from(i % 7) / 2.0))
            .collect();
        let first = paired_bootstrap_diff(&pairs, 1000, 7);
        assert_eq!(first, paired_bootstrap_diff(&pairs, 1000, 7));
        assert_ne!(first, paired_bootstrap_diff(&pairs, 1000, 8));
    }

    #[test]
    fn bootstrap_detects_a_consistent_shift() {
        let pairs: Vec<(f64, f64)> = (0..100)
            .map(|i| (0.0, if i % 5 == 0 { 0.0 } else { 1.0 }))
            .collect();
        let result = paired_bootstrap_diff(&pairs, 5000, 1);
        assert_eq!((result.n_pairs, result.n_resamples), (100, 5000));
        assert_close(result.delta, 0.8);
        // Normal approximation: 0.8 +/- 1.96 * sqrt(0.8 * 0.2 / 100).
        assert!((result.ci95.low - 0.7216).abs() < 0.02, "{result:?}");
        assert!((result.ci95.high - 0.8784).abs() < 0.02, "{result:?}");
        assert_close(result.p_value, 1.0 / 5001.0);

        let swapped: Vec<(f64, f64)> = pairs.iter().map(|&(a, b)| (b, a)).collect();
        let swapped = paired_bootstrap_diff(&swapped, 5000, 1);
        assert_close(swapped.delta, -0.8);
        assert_close(swapped.p_value, result.p_value);
    }

    #[test]
    fn bootstrap_p_value_approximates_the_exact_sign_test() {
        // Three equal differences: 2 of the 8 sign patterns are as extreme.
        let result = paired_bootstrap_diff(&[(0.1, 0.4); 3], 20_000, 3);
        assert!((result.p_value - 0.25).abs() < 0.02, "{result:?}");
        // A single pair can never be evidence.
        assert_eq!(paired_bootstrap_diff(&[(0.0, 1.0)], 500, 3).p_value, 1.0);
    }

    #[test]
    fn bootstrap_reports_no_effect_for_balanced_pairs() {
        let pairs: Vec<(f64, f64)> = (0..50)
            .map(|i| if i % 2 == 0 { (0.0, 1.0) } else { (1.0, 0.0) })
            .collect();
        let result = paired_bootstrap_diff(&pairs, 2000, 11);
        assert_eq!(result.delta, 0.0);
        assert_eq!(result.p_value, 1.0);
        assert!(result.ci95.low < 0.0 && result.ci95.high > 0.0);
    }

    #[test]
    fn bootstrap_handles_degenerate_inputs() {
        let empty = paired_bootstrap_diff(&[], 100, 0);
        assert_eq!((empty.n_pairs, empty.delta, empty.p_value), (0, 0.0, 1.0));

        let filtered = paired_bootstrap_diff(&[(f64::NAN, 1.0), (1.0, 1.0)], 100, 0);
        assert_eq!((filtered.n_pairs, filtered.p_value), (1, 1.0));

        let unsampled = paired_bootstrap_diff(&[(0.0, 1.0), (0.0, -1.0)], 0, 0);
        assert_eq!(unsampled.p_value, 1.0);
        assert_eq!((unsampled.ci95.low, unsampled.ci95.high), (-1.0, 1.0));
    }

    #[test]
    fn quantile_interpolates() {
        let sorted = [0.0, 1.0, 2.0, 3.0];
        assert_eq!(quantile(&sorted, 0.0), 0.0);
        assert_eq!(quantile(&sorted, 0.5), 1.5);
        assert_eq!(quantile(&sorted, 1.0), 3.0);
        assert_eq!(quantile(&[4.0], 0.975), 4.0);
    }

    fn point(id: &str, accuracy: f64, cost: Option<f64>, wall: Option<f64>) -> ParetoPoint {
        ParetoPoint {
            id: id.into(),
            accuracy,
            cost_usd: cost,
            wall_ms: wall,
        }
    }

    fn frontier_ids(points: &[ParetoPoint]) -> Vec<String> {
        pareto_frontier(points)
            .into_iter()
            .map(|point| point.id)
            .collect()
    }

    #[test]
    fn pareto_uses_whichever_objectives_are_present() {
        let both = [
            point("slow", 0.8, Some(1.0), Some(900.0)),
            point("fast", 0.8, Some(2.0), Some(100.0)),
            point("best", 0.9, Some(5.0), Some(500.0)),
            point("bad", 0.7, Some(5.0), Some(900.0)),
        ];
        assert_eq!(frontier_ids(&both), ["slow", "fast", "best"]);

        let cost_only = both.clone().map(|p| ParetoPoint { wall_ms: None, ..p });
        assert_eq!(frontier_ids(&cost_only), ["slow", "best"]);

        let wall_only = both.clone().map(|p| ParetoPoint {
            cost_usd: None,
            ..p
        });
        assert_eq!(frontier_ids(&wall_only), ["fast", "best"]);

        let accuracy_only = both.map(|p| point(&p.id, p.accuracy, None, None));
        assert_eq!(frontier_ids(&accuracy_only), ["best"]);
    }

    #[test]
    fn pareto_handles_ties_missing_and_non_finite_values() {
        assert!(pareto_frontier(&[]).is_empty());
        let tie = [
            point("b", 0.5, Some(0.0), None),
            point("a", 0.5, Some(-0.0), None),
        ];
        assert_eq!(frontier_ids(&tie), ["a", "b"]);

        let mixed = [
            point("known", 0.5, Some(1.0), None),
            point("unknown", 0.5, None, None),
            point("unknown-best", 0.9, Some(f64::NAN), None),
            point("nan", f64::NAN, Some(0.0), None),
        ];
        assert_eq!(frontier_ids(&mixed), ["known", "unknown-best"]);
    }

    #[test]
    fn pareto_matches_brute_force() {
        let mut rng = SplitMix64(42);
        let points: Vec<ParetoPoint> = (0..200)
            .map(|i| {
                let mut draw = || rng.index(12) as f64;
                point(&format!("{i:03}"), draw(), Some(draw()), Some(draw()))
            })
            .collect();
        let dominates = |a: &ParetoPoint, b: &ParetoPoint| {
            let (cost, wall) = (
                (a.cost_usd.unwrap(), b.cost_usd.unwrap()),
                (a.wall_ms.unwrap(), b.wall_ms.unwrap()),
            );
            a.accuracy >= b.accuracy
                && cost.0 <= cost.1
                && wall.0 <= wall.1
                && (a.accuracy > b.accuracy || cost.0 < cost.1 || wall.0 < wall.1)
        };
        let expected: Vec<String> = points
            .iter()
            .filter(|b| !points.iter().any(|a| dominates(a, b)))
            .map(|point| point.id.clone())
            .collect();
        let mut actual = frontier_ids(&points);
        actual.sort();
        assert_eq!(actual, expected);
    }

    fn trial(task: &str, attempt: u32, status: TrialStatus) -> TrialRecord {
        TrialRecord {
            trial_id: format!("{task}-{attempt}"),
            task_id: task.into(),
            attempt,
            status,
            ..Default::default()
        }
    }

    fn with_error(task: &str, status: TrialStatus, error: &str) -> TrialRecord {
        TrialRecord {
            error: Some(error.into()),
            ..trial(task, 0, status)
        }
    }

    fn with_gates(task: &str, attempt: u32, gates: &[(&str, bool)]) -> TrialRecord {
        let gates = gates
            .iter()
            .map(|&(name, passed)| {
                let gate = GateResult {
                    passed,
                    ..Default::default()
                };
                (name.to_owned(), gate)
            })
            .collect();
        TrialRecord {
            reward: Some(RewardRecord {
                gates,
                ..Default::default()
            }),
            ..trial(task, attempt, TrialStatus::Failed)
        }
    }

    #[test]
    fn run_diff_classifies_every_flip() {
        use TrialStatus::{Errored, Failed, Passed, TimedOut};
        let a = [
            trial("regressed", 0, Passed),
            trial("improved", 0, TimedOut),
            trial("good", 0, Passed),
            trial("bad", 0, Failed),
            trial("old", 0, Passed),
        ];
        let b = [
            trial("regressed", 0, Errored),
            trial("improved", 0, Passed),
            trial("good", 0, Passed),
            trial("bad", 0, Failed),
            trial("new", 0, Passed),
        ];
        let diff = RunDiff::compute(&a, &b, 200, 1);
        let rows: Vec<(&str, TaskFlip)> = diff
            .tasks
            .iter()
            .map(|task| (task.task_id.as_str(), task.flip))
            .collect();
        assert_eq!(
            rows,
            [
                ("regressed", TaskFlip::Regression),
                ("improved", TaskFlip::Improvement),
                ("good", TaskFlip::UnchangedPass),
                ("bad", TaskFlip::UnchangedFail),
            ]
        );
        assert_eq!(
            (
                diff.regressions,
                diff.improvements,
                diff.unchanged_pass,
                diff.unchanged_fail
            ),
            (1, 1, 1, 1)
        );
        assert_eq!(diff.only_in_a, ["old"]);
        assert_eq!(diff.only_in_b, ["new"]);
        assert_eq!(diff.pass_rate.n_pairs, 4);
        assert_eq!(diff.pass_rate.delta, 0.0);
    }

    #[test]
    fn run_diff_aggregates_attempts_and_skips_unscored() {
        use TrialStatus::{Cancelled, Failed, Passed, Queued};
        let timed = |attempt, status, cost_usd, agent_ms| TrialRecord {
            cost_usd,
            setup_ms: 10,
            agent_ms,
            verify_ms: 5,
            ..trial("t", attempt, status)
        };
        let a = [timed(0, Passed, 1.0, 100), timed(1, Passed, 3.0, 300)];
        let b = [
            timed(0, Passed, 1.0, 50),
            timed(1, Failed, 1.0, 50),
            timed(2, Failed, 1.0, 50),
            timed(3, Cancelled, 99.0, 9999),
            timed(4, Queued, 99.0, 9999),
        ];
        let diff = RunDiff::compute(&a, &b, 100, 1);
        let task = &diff.tasks[0];
        assert_eq!(task.flip, TaskFlip::Regression);
        assert_eq!((task.a.trials, task.a.passes), (2, 2));
        assert_eq!((task.b.trials, task.b.passes), (3, 1));
        assert_close(diff.pass_rate.delta, 1.0 / 3.0 - 1.0);
        assert_close(diff.cost_delta_usd, -1.0);
        assert_close(diff.wall_delta_ms, 65.0 - 215.0);
    }

    #[test]
    fn half_of_the_attempts_counts_as_a_pass() {
        let outcome = |trials, passes| TaskOutcome {
            trials,
            passes,
            ..Default::default()
        };
        assert!(outcome(2, 1).passed());
        assert!(outcome(3, 2).passed());
        assert!(!outcome(3, 1).passed());
        assert!(!outcome(0, 0).passed());
        assert_eq!(outcome(0, 0).pass_rate(), 0.0);
    }

    #[test]
    fn run_diff_of_empty_runs_is_neutral() {
        let diff = RunDiff::compute(&[], &[], 100, 1);
        assert!(diff.tasks.is_empty());
        assert_eq!(diff.pass_rate.p_value, 1.0);
        assert_eq!((diff.cost_delta_usd, diff.wall_delta_ms), (0.0, 0.0));
    }

    #[test]
    fn failures_cluster_by_failed_gate_set() {
        let mut noisy = with_gates("t2", 0, &[("tests", false), ("lint", true)]);
        noisy.error = Some("verifier exited 1".into());
        let trials = [
            with_gates("t1", 0, &[("tests", false)]),
            with_gates("t1", 1, &[("tests", false)]),
            noisy,
            with_gates("t3", 0, &[("tests", false), ("lint", false)]),
            trial("t4", 0, TrialStatus::Passed),
            trial("t5", 0, TrialStatus::Cancelled),
        ];
        let clusters = cluster_failures(&trials);
        assert_eq!(clusters.len(), 2);
        assert_eq!(clusters[0].signature, "failed: gates[tests]");
        assert_eq!(clusters[0].count, 3);
        assert_eq!(clusters[0].trial_ids, ["t1-0", "t1-1", "t2-0"]);
        assert_eq!(clusters[0].task_ids, ["t1", "t2"]);
        assert_eq!(
            clusters[0].example_error.as_deref(),
            Some("verifier exited 1")
        );
        assert_eq!(clusters[0].error_signature, None);
        assert_eq!(clusters[1].failed_gates, ["lint", "tests"]);
    }

    #[test]
    fn failures_without_gates_cluster_by_error_then_status() {
        use TrialStatus::{Errored, Failed, TimedOut};
        let trials = [
            with_error("a", Errored, "container 3f9a1c0b7d2e exited after 30.5s"),
            with_error("b", Errored, "container 99ab00cd11ef exited after 7s"),
            with_error("c", TimedOut, "  \n "),
            trial("d", 0, TimedOut),
            trial("e", 0, Failed),
        ];
        let clusters = cluster_failures(&trials);
        let summary: Vec<(&str, usize)> = clusters
            .iter()
            .map(|cluster| (cluster.signature.as_str(), cluster.count))
            .collect();
        assert_eq!(
            summary,
            [
                ("errored: container <id> exited after <n>s", 2),
                ("timed_out", 2),
                ("failed", 1),
            ]
        );
        assert!(cluster_failures(&[]).is_empty());
    }

    #[test]
    fn error_signature_masks_noise_and_keeps_meaning() {
        let cases = [
            ("exit code 137", "exit code 137"),
            ("exit status: 1", "exit status: 1"),
            ("HTTP 429 after 12 retries", "HTTP 429 after <n> retries"),
            (
                "error[E0308]: python3 mismatch",
                "error[E0308]: python3 mismatch",
            ),
            (
                "/tmp/run-81/test.sh: not found",
                "<path>/test.sh: not found",
            ),
            ("fault at 0xdeadbeef.", "fault at <id>."),
            (
                "trial 0190d3a2-7c1e-7abc-8def-0123456789ab lost",
                "trial <id> lost",
            ),
            ("at 2026-12-25   job 12345678", "at <n>-<n>-<n> job <n>"),
            (
                "Traceback (most recent call last):\n  File \"x.py\", line 3\nValueError: bad",
                "ValueError: bad",
            ),
            ("\n first line\nsecond", "first line"),
            ("échec № 5", "échec № <n>"),
        ];
        for (input, expected) in cases {
            assert_eq!(error_signature(input).as_deref(), Some(expected));
        }
        assert_eq!(error_signature(" \n\t"), None);

        let long = error_signature(&"é ".repeat(500)).unwrap();
        assert_eq!(long.chars().count(), MAX_SIGNATURE_CHARS);
    }

    #[test]
    fn public_types_round_trip_through_json() {
        let a = [trial("t", 0, TrialStatus::Passed)];
        let b = [with_error("t", TrialStatus::Errored, "boom")];
        let diff = RunDiff::compute(&a, &b, 50, 1);
        let json = serde_json::to_string(&diff).unwrap();
        assert!(json.contains("\"flip\":\"regression\""));
        assert_eq!(serde_json::from_str::<RunDiff>(&json).unwrap(), diff);

        let clusters = cluster_failures(&b);
        let json = serde_json::to_string(&clusters).unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<FailureCluster>>(&json).unwrap(),
            clusters
        );
    }

    #[test]
    fn verdict_needs_two_tasks_and_both_tests() {
        let shift: Vec<(f64, f64)> = (0..30).map(|_| (1.0, 0.0)).collect();
        let down = paired_bootstrap_diff(&shift, 2000, 1);
        assert!(down.significant(0.95));
        assert_eq!(down.verdict(0.95), Verdict::Regressed);
        let up: Vec<(f64, f64)> = shift.iter().map(|&(a, b)| (b, a)).collect();
        assert_eq!(
            paired_bootstrap_diff(&up, 2000, 1).verdict(0.95),
            Verdict::Improved
        );

        // One task: the interval excludes zero, but it is not evidence.
        let single = paired_bootstrap_diff(&[(1.0, 0.0)], 2000, 1);
        assert!(single.ci95.high < 0.0);
        assert_eq!(single.verdict(0.95), Verdict::Inconclusive);

        // Three unanimous tasks: the interval is [-1, -1], but p = 0.25 fails at 95%.
        let three = paired_bootstrap_diff(&[(1.0, 0.0); 3], 2000, 1);
        assert!(three.ci95.high < 0.0 && three.p_value > 0.05);
        assert_eq!(three.verdict(0.95), Verdict::Inconclusive);
        assert_eq!(three.verdict(0.5), Verdict::Regressed);
    }

    #[test]
    fn run_diff_judges_pass_rate_at_its_level() {
        use TrialStatus::{Failed, Passed};
        let tasks: Vec<String> = (0..12).map(|i| format!("t{i:02}")).collect();
        let a: Vec<_> = tasks.iter().map(|t| trial(t, 0, Passed)).collect();
        let b: Vec<_> = tasks
            .iter()
            .enumerate()
            .map(|(i, t)| trial(t, 0, if i < 9 { Failed } else { Passed }))
            .collect();
        let diff = RunDiff::compute(&a, &b, 2000, 1);
        assert_eq!((diff.confidence, diff.verdict), (0.95, Verdict::Regressed));
        assert_close(diff.pass_rate.delta, -0.75);

        let strict = RunDiff::compute_at(&a, &b, 2000, 1, 0.99);
        assert_eq!(strict.confidence, 0.99);
        assert!(strict.pass_rate.ci95.low <= diff.pass_rate.ci95.low);
        assert!(strict.pass_rate.ci95.high >= diff.pass_rate.ci95.high);

        let same = RunDiff::compute(&a, &a, 2000, 1);
        assert_eq!(same.verdict, Verdict::Inconclusive);
    }

    #[test]
    fn run_diff_without_a_verdict_reads_as_95_percent_inconclusive() {
        let mut json = serde_json::to_value(RunDiff::compute(&[], &[], 10, 1)).unwrap();
        let fields = json.as_object_mut().unwrap();
        fields.remove("confidence");
        fields.remove("verdict");
        let old: RunDiff = serde_json::from_value(json).unwrap();
        assert_eq!((old.confidence, old.verdict), (0.95, Verdict::Inconclusive));
    }
}
