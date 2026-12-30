use super::matrix::{cols, fit};
use crate::app::{Line, State};
use crate::{charts, labels};
use opentui::prelude::KeyEvent;
use tb_core::{
    Interval, RunDiff, TaskOutcome, TrialRecord, TrialStatus, Verdict,
    paired_bootstrap_diff_with_level,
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
    means: [f64; 2],
    lower: usize,
    higher: usize,
    delta: f64,
    ci: Interval,
    p: f64,
    /// Pass-rate verdict at the chosen level; cost and wall time have none.
    verdict: Option<Verdict>,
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
            Self::Pass => ("pass", "pts", 1, 100.),
            Self::Cost => ("cost", "USD", 4, 1.),
            Self::Wall => ("wall", "s", 1, 1.),
        }
    }
}

const SAMPLES: [usize; 4] = [5000, 10000, 25000, 1000];
const LEVELS: [usize; 3] = [95, 99, 90];
const SEED: u64 = 4740;

/// Prefer a sweep over a smoke test, then the selected candidate, then recency.
pub(crate) fn auto_select(s: &mut State) {
    let mut scored: Vec<_> = (0..s.data.runs.len())
        .filter(|&i| s.run_visible(i) && labels::scored(s, i) > 0)
        .collect();
    scored.sort_by_cached_key(|&i| {
        let rows = s.records(i);
        (
            rows.iter().all(|t| t.task_id == rows[0].task_id),
            i != s.run,
        )
    });
    for (pos, &b) in scored.iter().enumerate() {
        let tasks: std::collections::HashSet<_> = s
            .records(b)
            .iter()
            .filter(|t| charts::verdict(t).is_some())
            .map(|t| t.task_id.as_str())
            .collect();
        for &a in &scored[pos + 1..] {
            if s.records(a)
                .iter()
                .any(|t| charts::verdict(t).is_some() && tasks.contains(t.task_id.as_str()))
                && labels::comparable(s, a, b)
            {
                s.base = a;
                s.run = b;
                return;
            }
        }
    }
    // Leave two distinct sides available for manual comparison.
    s.run = scored
        .first()
        .copied()
        .unwrap_or(s.run.min(s.data.runs.len().saturating_sub(1)));
    s.base = scored
        .get(1)
        .copied()
        .unwrap_or_else(|| (s.run + 1) % s.data.runs.len().max(1));
}

pub(crate) fn compute(s: &State) -> RunDiff {
    let o = &s.comparison;
    let draws = SAMPLES[o.samples];
    let level = LEVELS[o.level];
    let mut d = RunDiff::compute(s.records(s.base), s.trials(), draws, SEED);
    // The app drills into d.tasks[row]. Reorder the actual slice, not its projection.
    let flips = d.regressions + d.improvements;
    let tail = &mut d.tasks[flips..];
    tail.sort_by_key(|t| match t.b.pass_rate().total_cmp(&t.a.pass_rate()) {
        std::cmp::Ordering::Less => 0,
        std::cmp::Ordering::Greater => 1,
        std::cmp::Ordering::Equal => 2,
    });
    let lower = tail.partition_point(|t| t.b.pass_rate() < t.a.pass_rate());
    let higher = tail[lower..].partition_point(|t| t.b.pass_rate() > t.a.pass_rate());
    let mut means = [0.; 2];
    for t in &d.tasks {
        means[0] += t.a.pass_rate();
        means[1] += t.b.pass_rate();
    }
    let means = means.map(|v| 100. * v / d.tasks.len().max(1) as f64);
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
        means,
        lower,
        higher,
        delta: b.delta,
        ci: b.ci95,
        p: b.p_value,
        verdict: (o.metric == Metric::Pass).then(|| b.verdict(level as f64 / 100.)),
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
            let delta = if key.matches("j") || key.matches("down") {
                1
            } else if key.matches("k") || key.matches("up") {
                n - 1
            } else {
                0
            };
            for _ in 0..n {
                row = (row + delta) % n;
                if s.run_visible(row) {
                    break;
                }
            }
            s.comparison.picker = Some((a, row.min(n - 1)));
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

/// A passing majority can hide a failed gate. Open that attempt first.
pub(crate) fn example<'a>(
    rows: &'a [TrialRecord],
    id: &str,
    passed: bool,
) -> Option<&'a TrialRecord> {
    rows.iter().filter(|t| t.task_id == id).min_by_key(|t| {
        (
            charts::verdict(t).is_none(),
            !(charts::verdict(t) == Some(false) && labels::reason(t).is_some()),
            (t.status == TrialStatus::Passed) != passed,
            &t.model,
            t.attempt,
            &t.trial_id,
        )
    })
}

pub(crate) fn len(s: &State) -> usize {
    let summary = s.comparison.summary.get();
    let changes = s.diff.regressions + s.diff.improvements + summary.lower + summary.higher;
    if s.unchanged {
        s.diff.tasks.len()
    } else {
        changes
    }
}

fn signed(value: f64, precision: usize) -> String {
    if value.abs() < 0.5 * 10f64.powi(-(precision as i32)) {
        format!("{:.*}", precision, 0.)
    } else {
        format!("{value:+.precision$}")
    }
}

fn cost(value: f64) -> String {
    signed(
        value,
        if value != 0. && value.abs() < 0.00005 {
            6
        } else {
            4
        },
    )
}

pub(crate) fn render(s: &State, width: usize, height: usize) -> Vec<Line> {
    let p = s.palette();
    let runs = &s.data.runs;
    let o = &s.comparison;
    if let Some((a, row)) = o.picker {
        let room = height.saturating_sub(2);
        let visible: Vec<_> = (0..runs.len()).filter(|&i| s.run_visible(i)).collect();
        let start = visible
            .iter()
            .position(|&i| i == row)
            .unwrap_or_default()
            .saturating_sub(room / 2)
            .min(visible.len().saturating_sub(room));
        let mut lines = vec![
            vec![(
                format!(
                    "Choose run {}    j/k move    Enter select    Esc cancel",
                    if a { "A" } else { "B" }
                ),
                p.muted,
            )],
            vec![],
        ];
        for &i in visible.iter().skip(start).take(room) {
            let r = &runs[i];
            let side = if i == s.base {
                "A"
            } else if i == s.run {
                "B"
            } else {
                " "
            };
            let mark = if i == row { "›" } else { " " };
            let records = s.records(i);
            let n = labels::scored(s, i);
            let score = if n == 0 {
                "—".to_owned()
            } else {
                let passed = records
                    .iter()
                    .filter(|t| t.status == TrialStatus::Passed)
                    .count();
                format!("{:>3.0}%", 100. * passed as f64 / n as f64)
            };
            let mut title = labels::title(s, i);
            if let Some(first) = records.first()
                && records.iter().all(|t| t.task_id == first.task_id)
                && !title.ends_with("(1 task)")
            {
                title.push_str(" (1t)");
            }
            lines.push(vec![(
                fit(
                    &format!("{mark} {side}  {score:>6}  #{:<3}  {title}", i + 1),
                    width,
                ),
                if i == row {
                    p.accent
                } else if n == 0 || r.status != tb_core::RunStatus::Completed {
                    p.muted
                } else {
                    p.ink
                },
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
    let [a, candidate] = [("A", s.base), ("B", s.run)].map(|(side, i)| {
        let r = &runs[i];
        let n = labels::scored(s, i);
        let total = r.total.max(s.records(i).len() as u64);
        let passed = s
            .records(i)
            .iter()
            .filter(|t| t.status == TrialStatus::Passed)
            .count();
        let rate = if n > 0 {
            format!("{:.1}%", passed as f64 * 100. / n as f64)
        } else {
            "—".into()
        };
        let prefix = format!(
            "{side} #{:<3} {:<9}  overall {rate:>6}  {n}/{total} scored   ",
            i + 1,
            r.status.as_str()
        );
        let title = fit(&labels::title(s, i), width.saturating_sub(cols(&prefix)));
        vec![(prefix, p.muted), (title, p.ink)]
    });
    if b.n_pairs == 0 {
        return vec![
            a,
            candidate,
            vec![(
                "No shared scored tasks. Choose a different run with a or b.".into(),
                p.muted,
            )],
        ];
    }
    let summary = o.summary.get();
    let (metric, unit, prec, scale) = o.metric.label();
    let flips = d.regressions + d.improvements;
    let mut counts = Vec::new();
    for (n, direction) in [
        (summary.lower + d.regressions, "lower"),
        (summary.higher + d.improvements, "higher"),
    ] {
        if n > 0 {
            counts.push(format!(
                "{n} {direction} rate{}",
                if n == 1 { "" } else { "s" }
            ));
        }
    }
    if counts.is_empty() {
        counts.push("All rates unchanged".into());
    }
    counts.push(format!(
        "{flips} verdict flip{}",
        if flips == 1 { "" } else { "s" }
    ));
    let excluded = d.only_in_a.len() + d.only_in_b.len();
    if excluded > 0 {
        counts.push(format!("{excluded} excluded"));
    }
    let color = if b.delta < 0. {
        p.fail
    } else if b.delta > 0. {
        p.muted
    } else {
        p.ink
    };
    let [ma, mb] = summary.means;
    let secondary = match o.metric {
        Metric::Pass => format!(
            "{} USD/attempt   {} s/attempt",
            cost(d.cost_delta_usd),
            signed(d.wall_delta_ms / 1000., 1)
        ),
        _ => format!(
            "Δ {metric} {} {unit}/attempt",
            signed(scale * summary.delta, prec)
        ),
    };
    let mut out = vec![
        vec![
            (format!("Paired task means   {ma:.1}% → {mb:.1}%   "), p.ink),
            (format!("{} pts", signed(b.delta * 100., 1)), color),
            (format!("   {} shared tasks", b.n_pairs), p.muted),
        ],
        vec![
            (counts.join(" · "), p.ink),
            ("   50% to pass".into(), p.muted),
        ],
        a,
        candidate,
        vec![
            (secondary, p.ink),
            (
                format!(
                    "   {}k draws   m metric   i CI   r draws",
                    SAMPLES[o.samples] / 1000
                ),
                p.muted,
            ),
        ],
        vec![(
            format!(
                "{metric}  {}% bootstrap CI [{}, {}] {unit}   sign-flip p={:.4}{}",
                LEVELS[o.level],
                signed(scale * summary.ci.low, prec),
                signed(scale * summary.ci.high, prec),
                summary.p,
                summary
                    .verdict
                    .map_or(String::new(), |v| format!("   {}", v.as_str()))
            ),
            p.muted,
        )],
    ];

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
        .min(width.saturating_sub(59));
    let mut failures = std::collections::HashMap::new();
    for (side, trials) in [("A", s.records(s.base)), ("B", s.trials())] {
        for t in trials.iter().filter(|t| charts::verdict(t) == Some(false)) {
            let key = (side, t.task_id.as_str());
            failures.entry(key).or_insert_with(Vec::new).push(t);
        }
    }
    for rows in failures.values_mut() {
        rows.sort_by_key(|t| {
            (
                labels::reason(t).is_none(),
                &t.model,
                t.attempt,
                &t.trial_id,
            )
        });
    }
    let mut rows = Vec::new();
    let mut cursor = 0;
    let mut first = 0;
    for (label, count, color) in [
        ("Regressions", d.regressions, p.fail),
        ("Improvements", d.improvements, p.muted),
        ("Lower rates · same verdict", summary.lower, p.fail),
        ("Higher rates · same verdict", summary.higher, p.muted),
        (
            "Unchanged rates",
            d.tasks.len() - flips - summary.lower - summary.higher,
            p.muted,
        ),
    ] {
        if count == 0 {
            continue;
        }
        let mut heading = vec![(format!("{label}  {count}"), color)];
        if label == "Unchanged rates" {
            heading.push((
                if tasks.len() == d.tasks.len() {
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
            let values = if o.metric == Metric::Pass {
                format!(
                    "{:>5} → {:<5}",
                    format!("{}/{}", t.a.passes, t.a.trials),
                    format!("{}/{}", t.b.passes, t.b.trials)
                )
            } else {
                format!("  {a:>8.prec$}→{b:>8.prec$}")
            };
            let mut line = vec![
                (
                    format!(
                        "{} {name}{}",
                        if on { "›" } else { " " },
                        " ".repeat(w - cols(&name))
                    ),
                    if on { p.accent } else { p.ink },
                ),
                (values, p.ink),
                (
                    format!(" {:>6} {unit}", signed(b - a, prec)),
                    if o.metric == Metric::Pass {
                        color
                    } else {
                        p.ink
                    },
                ),
            ];
            let sides = if t.b.pass_rate() > t.a.pass_rate() {
                ["A", "B"]
            } else {
                ["B", "A"]
            };
            if let Some((side, failed)) = sides
                .into_iter()
                .find_map(|side| failures.get(&(side, t.task_id.as_str())).map(|r| (side, r)))
            {
                let used: usize = line.iter().map(|(text, _)| cols(text)).sum();
                let attempt = failed[0];
                let reason =
                    labels::reason(attempt).unwrap_or_else(|| attempt.status.as_str().to_owned());
                let note = format!("  {side} #{}: {reason}", attempt.attempt);
                if on && (failed.len() > 1 || cols(&note) + used > width) {
                    rows.push(line);
                    for attempt in failed {
                        let reason = labels::reason(attempt)
                            .unwrap_or_else(|| attempt.status.as_str().to_owned());
                        let note = format!("    {side} #{}: {reason}", attempt.attempt);
                        rows.push(vec![(fit(&note, width), p.muted)]);
                    }
                    continue;
                }
                line.push((fit(&note, width.saturating_sub(used)), p.muted));
            } else if width >= w + 66 && o.metric == Metric::Pass {
                line.push((
                    format!(
                        "  {:>9} USD  {:>6} s",
                        cost(t.b.mean_cost_usd - t.a.mean_cost_usd),
                        signed((t.b.mean_wall_ms - t.a.mean_wall_ms) / 1000., 1)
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
    fn skips_dead_runs_and_disjoint_scores_and_shows_the_failed_gate() {
        use crate::charts::tests::trial;
        let mut s = State::default();
        for (id, left, right) in [
            ("smoke", TrialStatus::Cancelled, TrialStatus::Cancelled),
            ("partial", TrialStatus::Passed, TrialStatus::Cancelled),
            ("candidate", TrialStatus::Cancelled, TrialStatus::Failed),
            ("baseline", TrialStatus::Cancelled, TrialStatus::Passed),
        ] {
            let mut rows = vec![trial(id, "left", false, 0.), trial(id, "right", false, 0.)];
            rows[0].status = left;
            rows[1].status = right;
            if right == TrialStatus::Failed {
                rows[1].reward = Some(
                    tb_core::RewardRecord::parse_json(
                        r#"{"reward":0,"gates":{"atomicity":{"passed":false}}}"#,
                    )
                    .unwrap(),
                );
            }
            s.data.runs.push(tb_core::RunSummary {
                run_id: id.into(),
                passed: u64::from(left == TrialStatus::Passed || right == TrialStatus::Passed),
                ..Default::default()
            });
            s.data.trials.insert(id.into(), rows);
        }
        for id in ["probe1", "probe2"] {
            s.data.runs.push(tb_core::RunSummary {
                run_id: id.into(),
                ..Default::default()
            });
            s.data
                .trials
                .insert(id.into(), vec![trial(id, "left", true, 0.)]);
        }
        s.run = 4;
        auto_select(&mut s);
        assert_eq!((s.base, s.run), (3, 2));
        s.diff = compute(&s);
        for (width, height) in [(92, 25), (116, 33)] {
            for picker in [None, Some((true, 3))] {
                s.comparison.picker = picker;
                let lines = render(&s, width, height);
                assert!(lines.len() <= height);
                let text = lines
                    .into_iter()
                    .map(|line| {
                        let line = line.into_iter().map(|(part, _)| part).collect::<String>();
                        assert!(cols(&line) <= width, "{line}");
                        line
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if picker.is_some() {
                    assert!(text.contains("100%") && text.contains("2 tasks"), "{text}");
                } else {
                    assert!(
                        text.contains("1 lower rate · 1 verdict flip")
                            && text.contains("atomicity"),
                        "{text}"
                    );
                }
            }
        }
        s.comparison.picker = None;
        let rows = s.data.trials.get_mut("candidate").unwrap();
        rows[1].attempt = 3;
        rows.push(trial("candidate", "right", true, 0.));
        s.diff = compute(&s);
        assert_eq!(s.diff.unchanged_pass, 1);
        assert_eq!(len(&s), 1);
        assert_eq!(example(s.trials(), "right", true).unwrap().attempt, 3);
        assert!(
            render(&s, 92, 25)
                .iter()
                .flatten()
                .any(|(text, _)| text.contains("B #3: atomicity"))
        );
    }

    #[test]
    fn paired_means_exclude_unshared_tasks_and_rate_changes_keep_drilldown_order() {
        use crate::charts::tests::trial;
        let mut s = State::default();
        for id in ["base", "new"] {
            let mut rows = Vec::new();
            for task in 0..8 {
                for attempt in 1..=3 {
                    let pass =
                        attempt != 3 || !(task == 1 || (id == "new" && matches!(task, 3 | 6)));
                    let mut row = trial(id, &format!("task-{task}"), pass, 0.1);
                    row.attempt = attempt;
                    rows.push(row);
                }
            }
            if id == "new" {
                rows.push(trial(id, "unshared", false, 0.1));
            }
            s.data.runs.push(tb_core::RunSummary {
                run_id: id.into(),
                ..Default::default()
            });
            s.data.trials.insert(id.into(), rows);
        }
        s.run = 1;
        for metric in [Metric::Pass, Metric::Cost, Metric::Wall] {
            s.comparison.metric = metric;
            s.diff = compute(&s);
            assert_eq!(len(&s), 2);
            for (i, id) in ["task-3", "task-6"].into_iter().enumerate() {
                s.row = i;
                assert_eq!(s.diff.tasks[s.row].task_id, id);
                let lines = render(&s, 92, 25);
                let text = lines
                    .iter()
                    .flatten()
                    .map(|(t, _)| t.as_str())
                    .collect::<String>();
                for part in [
                    "95.8% → 87.5%   -8.3 pts",
                    "2 lower rates · 0 verdict flips",
                    "1 excluded",
                    "84.0%",
                    &format!("› {id}"),
                ] {
                    assert!(text.contains(part), "{part}: {text}");
                }
                if metric == Metric::Pass {
                    assert!(text.contains("3/3 → 2/3"));
                }
                // Two of eight tasks dipping is noise, and only pass rate gets a verdict.
                assert_eq!(
                    text.contains("inconclusive"),
                    metric == Metric::Pass,
                    "{text}"
                );
            }
        }
        s.unchanged = true;
        assert_eq!(len(&s), 8);
        assert!(
            s.diff.tasks[2..]
                .iter()
                .all(|t| t.a.pass_rate() == t.b.pass_rate())
        );
    }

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
