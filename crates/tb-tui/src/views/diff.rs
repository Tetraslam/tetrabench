use crate::app::{Line, State};
use tb_core::{TaskFlip, TrialRecord, TrialStatus};

/// Pick a reproducible example of the task verdict, preferring a scored trial.
pub(crate) fn example<'a>(
    rows: &'a [TrialRecord],
    id: &str,
    passed: bool,
) -> Option<&'a TrialRecord> {
    rows.iter().filter(|t| t.task_id == id).min_by_key(|t| {
        (
            !t.status.is_terminal() || t.status == TrialStatus::Cancelled,
            (t.status == TrialStatus::Passed) != passed,
            &t.model,
            t.attempt,
            &t.trial_id,
        )
    })
}

pub(crate) fn render(s: &State, width: usize, height: usize) -> Vec<Line> {
    let p = s.palette();
    let runs = &s.data.runs;
    if runs.len() < 2 {
        return vec![vec![(
            "Run diff needs two runs with shared tasks.".into(),
            p.muted,
        )]];
    }
    let d = &s.diff;
    let b = &d.pass_rate;
    let name_width = width.saturating_sub(12) / 2;
    let mut out = vec![vec![
        (
            format!(" A  {:<name_width$.name_width$}", runs[s.base].name),
            p.ink,
        ),
        (
            format!(" →  B  {:.name_width$}", runs[s.run].name),
            p.accent,
        ),
    ]];
    if b.n_pairs == 0 {
        out.push(vec![(
            "No shared scored tasks. Change A with h/l or B with [ / ].".into(),
            p.warn,
        )]);
        return out;
    }
    out.push(vec![(
        format!(
            " Δ pass {:+.1} pp   paired bootstrap 95% CI [{:+.1}, {:+.1}] pp   p={:.3}   n={}",
            100. * b.delta,
            100. * b.ci95.low,
            100. * b.ci95.high,
            b.p_value,
            b.n_pairs
        ),
        p.ink,
    )]);
    out.push(vec![(
        format!(
            " Δ/task {:+.4} USD   {:+.0} ms   tasks only A {} / B {}   pass ≥50%",
            d.cost_delta_usd,
            d.wall_delta_ms,
            d.only_in_a.len(),
            d.only_in_b.len()
        ),
        p.muted,
    )]);
    let w = width.saturating_sub(51).clamp(14, 54);
    out.push(vec![(
        format!(
            "  {:w$}   A pass   B pass    Δ pp   Δ $/task      Δ ms",
            "TASK"
        ),
        p.muted,
    )]);
    let mut rows = Vec::new();
    let mut cursor = 0;
    for (label, count, color, flip) in [
        (
            "REGRESSIONS",
            d.regressions,
            p.fail,
            Some(TaskFlip::Regression),
        ),
        (
            "IMPROVEMENTS",
            d.improvements,
            p.pass,
            Some(TaskFlip::Improvement),
        ),
        (
            "UNCHANGED",
            d.unchanged_pass + d.unchanged_fail,
            p.muted,
            None,
        ),
    ] {
        rows.push(vec![(format!(" {label}  {count}"), color)]);
        for (i, t) in d.tasks.iter().enumerate().filter(|(_, t)| match flip {
            Some(f) => t.flip == f,
            None => matches!(t.flip, TaskFlip::UnchangedPass | TaskFlip::UnchangedFail),
        }) {
            let rate = |o: &tb_core::TaskOutcome| {
                (
                    format!("{:>8.1}%", 100. * o.pass_rate()),
                    if o.passed() { p.pass } else { p.fail },
                )
            };
            let on = i == s.row;
            if on {
                cursor = rows.len();
            }
            rows.push(vec![
                (
                    format!("{} {:w$.w$}", if on { "▌" } else { " " }, t.task_id),
                    if on { p.accent } else { p.ink },
                ),
                rate(&t.a),
                rate(&t.b),
                (
                    format!(
                        "{:>+8.1} {:>+10.4} {:>+9.0}",
                        (t.b.pass_rate() - t.a.pass_rate()) * 100.,
                        t.b.mean_cost_usd - t.a.mean_cost_usd,
                        t.b.mean_wall_ms - t.a.mean_wall_ms
                    ),
                    p.muted,
                ),
            ]);
        }
    }
    let n = height.saturating_sub(out.len());
    let start = cursor
        .saturating_sub(n / 2)
        .min(rows.len().saturating_sub(n));
    out.extend(rows.into_iter().skip(start).take(n));
    if let Some(task) = d.tasks.get(s.row)
        && out.len() + 3 <= height
    {
        out.push(vec![(
            format!(" {}   example trials", task.task_id),
            p.accent,
        )]);
        for (label, index, passed) in [
            ("A", s.base, task.a.passed()),
            ("B", s.run, task.b.passed()),
        ] {
            if let Some(t) = example(s.records(index), &task.task_id, passed) {
                let gates = t
                    .reward
                    .iter()
                    .flat_map(|r| r.gates.iter())
                    .filter(|(_, g)| !g.passed)
                    .map(|(k, _)| k.as_str())
                    .collect::<Vec<_>>();
                out.push(vec![
                    (
                        format!(" {label}  {}  {}  #{}  ", t.model, t.harness, t.attempt),
                        p.muted,
                    ),
                    (
                        format!("{}  {}", t.status, gates.join(", ")),
                        if passed { p.pass } else { p.fail },
                    ),
                ]);
            }
        }
    }
    out
}
