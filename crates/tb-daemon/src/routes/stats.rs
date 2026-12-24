//! Aggregates over a run's trials.

use std::collections::BTreeMap;
use tb_core::{
    AggregateStats, MatrixCell, ParetoPoint, RunRecord, TrialRecord, TrialStatus, pass_at_k,
    pass_pow_k, wilson_ci_95,
};

type CellKey<'a> = (&'a str, &'a str, &'a str, &'a str);

fn cell_key(trial: &TrialRecord) -> CellKey<'_> {
    (
        &trial.model,
        &trial.harness,
        &trial.mod_name,
        &trial.mod_digest,
    )
}

/// `trials` counts the scored ones: passed, failed, errored or timed out, as in `RunDiff`.
/// pass@k and pass^k are averaged over each task in each cell. Cost and duration are sums
/// over every trial, cancelled ones included, since that money was spent.
pub fn aggregate<'a>(trials: impl IntoIterator<Item = &'a TrialRecord>, k: u32) -> AggregateStats {
    let mut stats = AggregateStats::default();
    let mut groups: BTreeMap<(&str, CellKey), (u64, u64)> = BTreeMap::new();
    for trial in trials {
        stats.cost_usd += trial.cost_usd;
        stats.duration_ms += trial.setup_ms + trial.agent_ms + trial.verify_ms;
        if !trial.status.is_terminal() || trial.status == TrialStatus::Cancelled {
            continue;
        }
        let passed = u64::from(trial.status == TrialStatus::Passed);
        let group = groups.entry((&trial.task_id, cell_key(trial))).or_default();
        group.0 += 1;
        group.1 += passed;
        stats.trials += 1;
        stats.passed += passed;
    }
    for &(n, c) in groups.values() {
        // A task part-way through its attempts is estimated from the ones it has.
        let k = u64::from(k).clamp(1, n);
        stats.pass_at_k += pass_at_k(n, c, k).unwrap_or_default();
        stats.pass_pow_k += pass_pow_k(n, c, k).unwrap_or_default();
    }
    if !groups.is_empty() {
        stats.pass_at_k /= groups.len() as f64;
        stats.pass_pow_k /= groups.len() as f64;
    }
    let ci = wilson_ci_95(stats.passed, stats.trials);
    stats.wilson_ci = [ci.low, ci.high];
    stats
}

/// Like [`aggregate`], with the wall-clock duration of the run, up to now if it is going.
pub fn run_stats(run: &RunRecord, trials: &[TrialRecord]) -> AggregateStats {
    let mut stats = aggregate(trials, run.spec.k);
    let parse = |at: &Option<String>| chrono::DateTime::parse_from_rfc3339(at.as_deref()?).ok();
    let ended = match parse(&run.ended_at) {
        None if !run.status.is_terminal() => Some(chrono::Utc::now().fixed_offset()),
        ended => ended,
    };
    if let (Some(started), Some(ended)) = (parse(&run.started_at), ended) {
        stats.duration_ms = (ended - started).num_milliseconds().max(0) as u64;
    }
    stats
}

/// One cell per model, harness and mod stack.
pub fn cells(run: &RunRecord, trials: &[TrialRecord]) -> Vec<MatrixCell> {
    let mut groups: BTreeMap<CellKey, Vec<&TrialRecord>> = BTreeMap::new();
    for trial in trials {
        groups.entry(cell_key(trial)).or_default().push(trial);
    }
    let cell = |((model, harness, name, digest), trials): (CellKey, Vec<_>)| MatrixCell {
        run_id: run.run_id.clone(),
        model: model.into(),
        harness: harness.into(),
        // Stacks without a digest are still told apart by name.
        mod_digest: if digest.is_empty() { name } else { digest }.into(),
        stats: aggregate(trials, run.spec.k),
    };
    groups.into_iter().map(cell).collect()
}

/// Sorts cells best first and picks the Pareto-optimal ones. Cost and time are per scored
/// trial, so runs of different sizes compare. A point's ID joins the cell's
/// `run_id|model|harness|mod_digest`.
pub fn rank(cells: &mut [MatrixCell]) -> Vec<ParetoPoint> {
    let per_trial = |cell: &MatrixCell, total: f64| total / cell.stats.trials.max(1) as f64;
    let accuracy = |cell: &MatrixCell| per_trial(cell, cell.stats.passed as f64);
    let cost = |cell: &MatrixCell| per_trial(cell, cell.stats.cost_usd);
    cells.sort_by(|a, b| {
        // Cells with nothing scored yet have no place in the ranking.
        (a.stats.trials == 0)
            .cmp(&(b.stats.trials == 0))
            .then(accuracy(b).total_cmp(&accuracy(a)))
            .then(cost(a).total_cmp(&cost(b)))
    });
    let points: Vec<_> = cells
        .iter()
        .filter(|cell| cell.stats.trials > 0)
        .map(|cell| ParetoPoint {
            id: [&cell.run_id, &cell.model, &cell.harness, &cell.mod_digest]
                .map(String::as_str)
                .join("|"),
            accuracy: accuracy(cell),
            cost_usd: Some(cost(cell)),
            wall_ms: Some(per_trial(cell, cell.stats.duration_ms as f64)),
        })
        .collect();
    tb_core::pareto_frontier(&points)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trial(task: &str, model: &str, status: TrialStatus, cost_usd: f64) -> TrialRecord {
        TrialRecord {
            task_id: task.into(),
            model: model.into(),
            status,
            cost_usd,
            agent_ms: 10,
            ..Default::default()
        }
    }

    #[test]
    fn aggregates_score_finished_trials_only() {
        use TrialStatus::*;
        let trials = [
            trial("a", "m", Passed, 1.),
            trial("a", "m", Failed, 1.),
            trial("b", "m", Passed, 1.),
            trial("b", "m", Passed, 1.),
            trial("c", "m", Cancelled, 1.),
            trial("c", "m", RunningAgent, 0.),
        ];
        let stats = aggregate(&trials, 2);
        assert_eq!((stats.trials, stats.passed), (4, 3));
        assert_eq!((stats.pass_at_k, stats.pass_pow_k), (1., 0.5));
        assert_eq!((stats.cost_usd, stats.duration_ms), (5., 60));
        let empty = aggregate(&[], 2);
        assert_eq!((empty.pass_at_k, empty.wilson_ci), (0., [0., 1.]));
    }

    #[test]
    fn ranks_cells_and_drops_dominated_ones() {
        use TrialStatus::*;
        let trials = [
            trial("a", "cheap", Failed, 1.),
            trial("a", "best", Passed, 2.),
            trial("a", "waste", Failed, 9.),
            trial("a", "idle", Queued, 0.),
        ];
        let mut cells = cells(&RunRecord::default(), &trials);
        let frontier = rank(&mut cells);
        let order: Vec<_> = cells.iter().map(|cell| cell.model.as_str()).collect();
        assert_eq!(order, ["best", "cheap", "waste", "idle"]);
        let ids: Vec<_> = frontier.iter().map(|point| point.id.as_str()).collect();
        assert_eq!(ids, ["|cheap||", "|best||"]);
    }
}
