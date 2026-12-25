use super::matrix::{cols, fit};
use crate::app::{Line, State};
use tb_core::{TrialRecord, TrialStatus};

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

pub(crate) fn len(s: &State) -> usize {
    if s.unchanged {
        s.diff.tasks.len()
    } else {
        s.diff.regressions + s.diff.improvements
    }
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
    let name_width = width.saturating_sub(9) / 2;
    let names = vec![
        ("A ".into(), p.muted),
        (fit(&runs[s.base].name, name_width), p.ink),
        ("  →  B ".into(), p.muted),
        (fit(&runs[s.run].name, name_width), p.ink),
    ];
    if b.n_pairs == 0 {
        return vec![
            names,
            vec![(
                "No shared scored tasks. Change A with h/l or B with [ / ].".into(),
                p.warn,
            )],
        ];
    }
    let mut out = vec![
        vec![
            (format!("Δ pass {:+.1} pp", 100. * b.delta), p.ink),
            (
                format!(
                    "   {:+.4} USD/task   {:+.1} s/task   {} shared tasks",
                    d.cost_delta_usd,
                    d.wall_delta_ms / 1000.,
                    b.n_pairs
                ),
                p.muted,
            ),
        ],
        names,
        vec![(
            format!(
                "95% CI [{:+.1}, {:+.1}] pp   p={:.3}   pass threshold 50%",
                100. * b.ci95.low,
                100. * b.ci95.high,
                b.p_value
            ),
            p.muted,
        )],
    ];
    if !d.only_in_a.is_empty() || !d.only_in_b.is_empty() {
        out.push(vec![(
            format!(
                "Excluded: {} only in A, {} only in B",
                d.only_in_a.len(),
                d.only_in_b.len()
            ),
            p.muted,
        )]);
    }

    // RunDiff orders flips first, so visible indices also identify inspect targets.
    let tasks = &d.tasks[..len(s)];
    let selected = s.row.min(tasks.len().saturating_sub(1));
    let w = d
        .tasks
        .iter()
        .map(|t| cols(&t.task_id))
        .max()
        .unwrap_or(0)
        .clamp(22, 48)
        .min(width.saturating_sub(30));
    let mut rows = Vec::new();
    let mut cursor = 0;
    let mut first = 0;
    for (label, count, color) in [
        ("Regressions", d.regressions, p.fail),
        ("Improvements", d.improvements, p.pass),
        (
            "Unchanged verdict",
            d.unchanged_pass + d.unchanged_fail,
            p.muted,
        ),
    ] {
        let mut heading = vec![(
            format!("{label}  {count}"),
            if count == 0 { p.muted } else { color },
        )];
        if label == "Unchanged verdict" && count > 0 {
            heading.push((
                if s.unchanged {
                    "   u hide"
                } else {
                    "   u show"
                }
                .into(),
                p.muted,
            ));
        }
        rows.push(Vec::new());
        rows.push(heading);
        for (i, t) in tasks.iter().enumerate().skip(first).take(count) {
            let on = i == selected;
            if on {
                cursor = rows.len();
            }
            let name = fit(&t.task_id, w);
            let mut line = vec![
                (
                    format!(
                        "{} {name}{}",
                        if on { "›" } else { " " },
                        " ".repeat(w - cols(&name))
                    ),
                    if on { p.accent } else { p.ink },
                ),
                (
                    format!(
                        "  {:>5.1}% → {:>5.1}%",
                        t.a.pass_rate() * 100.,
                        t.b.pass_rate() * 100.
                    ),
                    p.ink,
                ),
                (
                    format!("  {:>+6.1} pp", (t.b.pass_rate() - t.a.pass_rate()) * 100.),
                    color,
                ),
            ];
            if width >= w + 53 {
                line.push((
                    format!(
                        "  {:>+7.3} USD  {:>+6.1} s",
                        t.b.mean_cost_usd - t.a.mean_cost_usd,
                        (t.b.mean_wall_ms - t.a.mean_wall_ms) / 1000.
                    ),
                    p.muted,
                ));
            }
            rows.push(line);
        }
        first += count;
    }
    let n = height.saturating_sub(out.len());
    let start = cursor
        .saturating_sub(n / 2)
        .min(rows.len().saturating_sub(n));
    out.extend(rows.into_iter().skip(start).take(n));
    out
}
