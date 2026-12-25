use crate::{
    app::{Line, State},
    charts::{clip_text, verdict},
};
use std::collections::HashMap;

fn engines(s: &State, width: usize) -> Line {
    let p = s.palette();
    let engines = &s.data.engines;
    if engines.is_empty() {
        return vec![("engine status unavailable".into(), p.muted)];
    }
    let mut line = vec![("engines".into(), p.muted)];
    for e in engines {
        let (mark, color) = if e.available {
            ("●", p.pass)
        } else {
            ("○", p.muted)
        };
        line.push((format!("   {mark} "), color));
        line.push((e.kind.clone(), if e.available { p.ink } else { p.muted }));
        if e.active > 0 {
            line.push((format!(" {} active", e.active), p.muted));
        }
    }
    if line
        .iter()
        .map(|(text, _)| text.chars().count())
        .sum::<usize>()
        > width
    {
        let ready = engines.iter().filter(|e| e.available).count();
        return vec![(format!("{ready}/{} engines ready", engines.len()), p.muted)];
    }
    line
}

pub(crate) fn render(s: &State, width: usize, height: usize) -> Vec<Line> {
    let p = s.palette();
    let tasks = &s.data.tasks;
    let suite = |i: usize| {
        s.data
            .suites
            .get(&tasks[i])
            .map_or("ungrouped", String::as_str)
    };
    let mut lines = Vec::new();
    if tasks.is_empty() {
        lines.push(vec![("no tasks discovered".into(), p.muted)]);
    } else {
        let mut scores = HashMap::new();
        for trial in s.trials() {
            if let Some(pass) = verdict(trial) {
                let (passed, total) = scores.entry(&trial.task_id).or_insert((0usize, 0usize));
                *passed += usize::from(pass);
                *total += 1;
            }
        }
        let show_scores = width >= 36 && s.run < s.data.runs.len();
        let col = width.min(64).saturating_sub(16);
        if height >= 6 {
            let count = format!(
                "{} task{}",
                tasks.len(),
                if tasks.len() == 1 { "" } else { "s" }
            );
            let available = width.min(64).saturating_sub(count.len());
            let mut header = vec![(count, p.ink)];
            if show_scores {
                let name = clip_text(&s.data.runs[s.run].name, available.saturating_sub(2));
                header.push((format!("{name:>available$}"), p.muted));
            }
            lines.extend([header, vec![]]);
        }

        // Budget backwards in task indices, reserving a heading even for a partial suite.
        let room = (height - lines.len()).saturating_sub(if height >= 6 { 2 } else { 0 });
        let spaced = tasks.len() < room
            && tasks.len()
                + 1
                + 2 * (1..tasks.len())
                    .filter(|&i| suite(i - 1) != suite(i))
                    .count()
                <= room;
        let selected = s.row.min(tasks.len() - 1);
        let mut start = selected;
        let mut used = 2;
        while start > 0 {
            used += 1 + usize::from(suite(start - 1) != suite(start));
            if used > room {
                break;
            }
            start -= 1;
        }
        let end = lines.len() + room;
        for (i, task) in tasks.iter().enumerate().skip(start) {
            if lines.len() >= end {
                break;
            }
            if room >= 2 && (i == start || suite(i) != suite(i - 1)) {
                if lines.len() + 1 == end {
                    break;
                }
                if spaced && i > start {
                    lines.push(vec![]);
                }
                lines.push(vec![(clip_text(suite(i), width), p.muted)]);
            }
            let (mark, color) = if i == selected {
                ("› ", p.accent)
            } else {
                ("  ", p.ink)
            };
            let name = clip_text(
                task,
                (if show_scores { col } else { width }).saturating_sub(2),
            );
            let mut line = vec![(format!("{mark}{name}"), color)];
            if show_scores && let Some((passed, total)) = scores.get(task) {
                let score = format!("{passed}/{total} passed");
                let pad = col + 16 - name.chars().count() - 2;
                line.push((format!("{score:>pad$}"), p.muted));
            }
            lines.push(line);
        }
    }
    if lines.len() + 2 <= height {
        lines.extend([vec![], engines(s, width)]);
    }
    lines.truncate(height);
    lines
}
