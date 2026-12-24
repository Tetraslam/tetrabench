use crate::app::{Line, State};

pub(crate) fn render(s: &State, width: usize, height: usize) -> Vec<Line> {
    let p = s.palette();
    let data = &s.data;
    let mut lines = vec![vec![(
        " ENGINES    active    warm pool (busy / idle / capacity)".into(),
        p.muted,
    )]];
    if data.engines.is_empty() {
        lines.push(vec![(" engine telemetry unavailable".into(), p.muted)]);
    }
    for e in &data.engines {
        let (mark, c) = if e.available {
            ("●", p.pass)
        } else {
            ("○", p.warn)
        };
        let pool = e
            .pool
            .as_ref()
            .map(|x| format!("{} / {} / {}", x.busy, x.idle, x.capacity))
            .unwrap_or_default();
        lines.push(vec![
            (
                format!(" {mark} {:<10} {:>4}    {pool}", e.kind, e.active),
                c,
            ),
            (e.error.clone().unwrap_or_default(), p.warn),
        ]);
    }
    lines.push(vec![(
        format!(
            " OPENCODE.DB   top sessions   {} ranked",
            data.sessions.len()
        ),
        p.accent,
    )]);
    if data.sessions.is_empty() {
        lines.push(vec![(" no mined sessions".into(), p.muted)]);
    }
    for m in &data.sessions {
        lines.push(vec![
            (
                format!(
                    " {:>6.2}  {:>3} retries  {:>4} calls  ",
                    m.score, m.retries, m.tool_calls
                ),
                p.muted,
            ),
            (m.title.clone(), p.ink),
        ]);
    }
    lines.push(vec![(
        format!(" DISCOVERED TASKS   {}", data.tasks.len()),
        p.accent,
    )]);
    if data.tasks.is_empty() {
        lines.push(vec![(" no tasks discovered".into(), p.muted)]);
    }
    let cols = (width / 35).clamp(1, 4);
    let w = width / cols;
    let rows = data.tasks.len().div_ceil(cols);
    let cursor = lines.len() + s.row % rows.max(1);
    for row in 0..rows {
        lines.push(
            (row..data.tasks.len())
                .step_by(rows)
                .map(|i| {
                    let (mark, c) = if i == s.row {
                        ("▌", p.accent)
                    } else {
                        (" ", p.ink)
                    };
                    (
                        format!(
                            "{mark}{:prec$.prec$}",
                            data.tasks[i],
                            prec = w.saturating_sub(1)
                        ),
                        c,
                    )
                })
                .collect(),
        );
    }
    if let Some(task) = data.tasks.get(s.row)
        && let Some(run) = data.runs.get(s.run)
    {
        let mut attempts = 0;
        let mut passed = 0;
        for t in s.trials().iter().filter(|t| t.task_id == *task) {
            if let Some(pass) = crate::charts::verdict(t) {
                attempts += 1;
                passed += usize::from(pass);
            }
        }
        let suite = data.suites.get(task).map_or("", String::as_str);
        let coverage = if attempts == 0 {
            "no scored trials".to_string()
        } else {
            format!("{passed}/{attempts} passed")
        };
        lines.push(vec![
            (format!(" {suite}  {task}  "), p.accent),
            (format!("{}   {coverage}", run.name), p.muted),
        ]);
    }
    let start = cursor
        .saturating_add(1)
        .saturating_sub(height)
        .min(lines.len().saturating_sub(height));
    lines.into_iter().skip(start).take(height).collect()
}
