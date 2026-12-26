use super::matrix::{cols, fit};
use crate::app::{Line, State};
use opentui::prelude::KeyEvent;
use tb_core::{
    Interval, RunDiff, TaskOutcome, TrialRecord, TrialStatus, paired_bootstrap_diff_with_level,
};

#[derive(Default)]
pub(crate) struct Options {
    picker: Option<(bool, usize)>,
    samples: usize,
    level: usize,
    metric: Metric,
    // Recompute with the diff, never on a repaint.
    summary: std::cell::Cell<Summary>,
}

#[derive(Default, Copy, Clone)]
struct Summary {
    delta: f64,
    ci: Interval,
    p: f64,
}

#[derive(Default, Copy, Clone, PartialEq)]
enum Metric {
    #[default]
    Pass,
    Cost,
    Wall,
}

impl Metric {
    fn value(self, t: &TaskOutcome) -> f64 {
        match self {
            Self::Pass => t.pass_rate(),
            Self::Cost => t.mean_cost_usd,
            Self::Wall => t.mean_wall_ms / 1000.,
        }
    }
    fn label(self) -> (&'static str, &'static str, usize, f64) {
        match self {
            Self::Pass => ("pass", "pp", 1, 100.),
            Self::Cost => ("cost", "USD", 4, 1.),
            Self::Wall => ("wall", "s", 1, 1.),
        }
    }
}

const SAMPLES: [usize; 4] = [5000, 10000, 25000, 1000];
const LEVELS: [usize; 3] = [95, 99, 90];
const SEED: u64 = 4740;

pub(crate) fn compute(s: &State) -> RunDiff {
    let o = &s.comparison;
    let draws = SAMPLES[o.samples];
    let level = LEVELS[o.level];
    let d = RunDiff::compute(s.records(s.base), s.trials(), draws, SEED);
    let mut b = d.pass_rate.clone();
    if o.metric != Metric::Pass || level != 95 {
        let mut tasks: Vec<_> = d.tasks.iter().collect();
        tasks.sort_unstable_by_key(|t| &t.task_id);
        let pairs: Vec<_> = tasks
            .iter()
            .map(|t| (o.metric.value(&t.a), o.metric.value(&t.b)))
            .collect();
        b = paired_bootstrap_diff_with_level(&pairs, draws, SEED, level as f64 / 100.);
    }
    o.summary.set(Summary {
        delta: b.delta,
        ci: b.ci95,
        p: b.p_value,
    });
    d
}

pub(crate) fn modal(s: &State) -> bool {
    s.comparison.picker.is_some()
}

pub(crate) fn key(s: &mut State, key: &KeyEvent) -> bool {
    let n = s.data.runs.len();
    let o = &mut s.comparison;
    if let Some((a, mut row)) = o.picker.take() {
        if key.matches("escape") || n < 2 {
            return true;
        }
        if key.matches("enter") {
            if row >= n {
                return true;
            }
            if row == if a { s.run } else { s.base } {
                std::mem::swap(&mut s.run, &mut s.base);
            } else if a {
                s.base = row;
            } else {
                s.run = row;
            }
        } else {
            if key.matches("j") || key.matches("down") {
                row = (row + 1) % n;
            }
            if key.matches("k") || key.matches("up") {
                row = (row + n - 1) % n;
            }
            o.picker = Some((a, row.min(n - 1)));
            return true;
        }
    } else if key.matches("a") || key.matches("b") {
        let a = key.matches("a");
        if n >= 2 {
            o.picker = Some((a, if a { s.base } else { s.run }));
        }
        return true;
    } else if key.matches("s") {
        std::mem::swap(&mut s.run, &mut s.base);
    } else if key.matches("u") {
        s.unchanged = !s.unchanged;
        s.row = s.row.min(len(s).saturating_sub(1));
        return true;
    } else if key.matches("r") {
        o.samples = (o.samples + 1) % SAMPLES.len();
    } else if key.matches("i") {
        o.level = (o.level + 1) % LEVELS.len();
    } else if key.matches("m") {
        o.metric = match o.metric {
            Metric::Pass => Metric::Cost,
            Metric::Cost => Metric::Wall,
            Metric::Wall => Metric::Pass,
        };
    } else {
        return false;
    }
    s.row = 0;
    s.compare();
    true
}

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
    let o = &s.comparison;
    if let Some((a, row)) = o.picker {
        let room = height.saturating_sub(2);
        let start = row
            .saturating_sub(room / 2)
            .min(runs.len().saturating_sub(room));
        let mut lines = vec![
            vec![(
                format!(
                    "Choose run {}    ↑ ↓ move    Enter select    Esc cancel",
                    if a { "A" } else { "B" }
                ),
                p.muted,
            )],
            vec![],
        ];
        for (i, r) in runs.iter().enumerate().skip(start).take(room) {
            let side = if i == s.base {
                "A"
            } else if i == s.run {
                "B"
            } else {
                " "
            };
            let mark = if i == row { "›" } else { " " };
            lines.push(vec![(
                format!(
                    "{mark} {side}  {:<24}  {}",
                    fit(&r.run_id, 24),
                    fit(&r.name, width.saturating_sub(31))
                ),
                if i == row { p.accent } else { p.ink },
            )]);
        }
        return lines;
    }
    if runs.len() < 2 {
        return vec![vec![(
            "Run diff needs two runs with shared tasks.".into(),
            p.muted,
        )]];
    }
    let d = &s.diff;
    let b = &d.pass_rate;
    let name_width = width.saturating_sub(30) / 2;
    let names = vec![
        ("A ".into(), p.muted),
        (fit(&runs[s.base].name, name_width), p.ink),
        ("  →  B ".into(), p.muted),
        (fit(&runs[s.run].name, name_width), p.ink),
        ("    a/b pick   s swap".into(), p.muted),
    ];
    if b.n_pairs == 0 {
        return vec![
            names,
            vec![(
                "No shared scored tasks. Choose a different run with a or b.".into(),
                p.warn,
            )],
        ];
    }
    let summary = o.summary.get();
    let (metric, unit, prec, scale) = o.metric.label();
    let secondary = if o.metric == Metric::Pass && width >= 80 {
        format!(
            "   {:+.4} USD/task   {:+.1} s/task",
            d.cost_delta_usd,
            d.wall_delta_ms / 1000.
        )
    } else {
        String::new()
    };
    let mut out = vec![
        vec![
            (
                format!("Δ {metric} {:+.prec$} {unit}", scale * summary.delta),
                p.ink,
            ),
            (
                format!(
                    "{secondary}   {} shared tasks    {}k draws",
                    b.n_pairs,
                    SAMPLES[o.samples] / 1000
                ),
                p.muted,
            ),
        ],
        names,
        vec![(
            format!(
                "{}% CI [{:+.prec$}, {:+.prec$}] {unit}   p={:.4}    m metric   i CI   r draws   flips at 50% pass",
                LEVELS[o.level],
                scale * summary.ci.low,
                scale * summary.ci.high,
                summary.p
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
        .min(width.saturating_sub(39));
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
            let (a, b) = (o.metric.value(&t.a) * scale, o.metric.value(&t.b) * scale);
            let suffix = if o.metric == Metric::Pass { "%" } else { "" };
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
                    format!("  {a:>8.prec$}{suffix} → {b:>8.prec$}{suffix}"),
                    p.ink,
                ),
                (
                    format!("  {:>+8.prec$} {unit}", b - a),
                    if o.metric == Metric::Pass {
                        color
                    } else {
                        p.ink
                    },
                ),
            ];
            if width >= w + 64 && o.metric == Metric::Pass {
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn metric_switch_keeps_the_same_pairs_and_pass_verdicts() {
        use crate::charts::tests::trial;
        let mut s = State::default();
        for (id, pass, cost) in [("a", false, 0.25), ("b", true, 0.5)] {
            s.data.runs.push(tb_core::RunSummary {
                run_id: id.into(),
                ..Default::default()
            });
            s.data
                .trials
                .insert(id.into(), vec![trial("model", "task", pass, cost)]);
        }
        s.run = 1;
        for (metric, delta) in [
            (Metric::Pass, 1.),
            (Metric::Wall, 25.),
            (Metric::Cost, 0.25),
        ] {
            s.comparison.metric = metric;
            let d = compute(&s);
            assert_eq!(d.improvements, 1);
            assert_eq!(d.pass_rate.delta, 1.);
            let summary = s.comparison.summary.get();
            assert_eq!(summary.delta, delta);
            assert_eq!(
                summary.ci,
                Interval {
                    low: delta,
                    high: delta
                }
            );
        }
    }
}
