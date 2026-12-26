use crate::data::Trial;
use std::collections::{BTreeMap, BTreeSet};

use super::{App, Run, ui};
use rune::{El, Tx, el, row};
use rune_ui::{Button, ButtonSize, ButtonTone, Paint, Segmented};

pub(super) const METRICS: [&str; 5] = ["pass@1", "pass@k", "pass^k", "cost", "wall"];

pub(super) fn incomplete(run: &Run) -> bool {
    !(run.live()
        || run.trials.iter().any(Trial::passed)
        || run.trials.is_empty() && run.archived_passes > 0)
}

/// Preserve source indices: neither filtering nor grouping may change the trial opened.
#[derive(Clone, Default)]
pub(super) struct Column {
    pub run: usize,
    pub attempts: BTreeMap<String, Vec<usize>>,
}

pub(super) fn priority(t: &Trial) -> u8 {
    if t.live() {
        0
    } else if t.scored() && !t.passed() {
        1
    } else if t.rec.status == tb_core::TrialStatus::Cancelled {
        2
    } else if t.passed() {
        4
    } else {
        3
    }
}

impl Column {
    pub fn representative(&self, s: &App, task: &str) -> Option<usize> {
        self.attempts
            .get(task)?
            .iter()
            .copied()
            .min_by_key(|&i| priority(&s.data.runs[self.run].trials[i]))
    }
}

fn configs(run: usize, r: &Run, split: bool) -> Vec<Column> {
    let mut grouped = BTreeMap::new();
    let mut cols = Vec::new();
    for (i, t) in r.trials.iter().enumerate() {
        let rec = &t.rec;
        let key = split.then_some((
            &rec.model,
            &rec.harness,
            &rec.mod_name,
            &rec.mod_digest,
            &rec.engine_kind,
        ));
        let j = *grouped.entry(key).or_insert_with(|| {
            cols.push(Column {
                run,
                ..Default::default()
            });
            cols.len() - 1
        });
        cols[j]
            .attempts
            .entry(rec.task_id.clone())
            .or_default()
            .push(i);
    }
    for col in &mut cols {
        for ids in col.attempts.values_mut() {
            ids.sort_by_key(|&i| r.trials[i].rec.attempt);
        }
    }
    cols
}

#[derive(Default)]
pub(super) struct Projection {
    pub columns: Vec<usize>,
    pub rows: Vec<(usize, String)>,
    pub cells: Vec<Column>,
    pub comparing: bool,
}

impl Projection {
    pub fn matrix(&self) -> bool {
        self.cells.len() > 1
    }
    pub fn cursor(&self, s: &App) -> usize {
        s.runs.column.min(self.cells.len().saturating_sub(1))
    }

    pub fn new(s: &App) -> Self {
        let query = s.runs.search.query().to_lowercase();
        let columns: Vec<_> = s
            .data
            .runs
            .iter()
            .enumerate()
            .filter_map(|(i, r)| {
                ((s.runs.show_all || !incomplete(r))
                    && (query.is_empty()
                        || [&r.id, &r.name, &r.model, &r.harness]
                            .into_iter()
                            .chain(&r.tags)
                            .any(|v| v.to_lowercase().contains(&query))
                        || super::summary::title(r).to_lowercase().contains(&query)))
                .then_some(i)
            })
            .collect();
        let selected = s.runs.run;
        if !columns.contains(&selected) {
            return Self {
                columns,
                ..Default::default()
            };
        }
        let run = &s.data.runs[selected];
        let mut cells = configs(selected, run, s.runs.compare);
        let comparing = s.runs.compare && cells.len() == 1;
        if comparing {
            let scored: BTreeSet<_> = run
                .trials
                .iter()
                .filter(|t| t.scored())
                .map(|t| &t.rec.task_id)
                .collect();
            let mut peers = Vec::new();
            for &i in &columns {
                let other = &s.data.runs[i];
                if i == selected || (other.harness == "oracle") != (run.harness == "oracle") {
                    continue;
                }
                let overlap = other
                    .trials
                    .iter()
                    .filter(|t| t.scored() && scored.contains(&t.rec.task_id))
                    .map(|t| &t.rec.task_id)
                    .collect::<BTreeSet<_>>()
                    .len();
                if overlap > 0 {
                    peers.push((std::cmp::Reverse(overlap), i));
                }
            }
            peers.sort_unstable();
            for (_, i) in peers {
                let mut peer = configs(i, &s.data.runs[i], true);
                if peer.len() == 1 {
                    cells.append(&mut peer);
                }
                if cells.len() == 6 {
                    break;
                }
            }
        }
        let mut outcomes = BTreeMap::new();
        for cell in &cells {
            for (task, ids) in &cell.attempts {
                if comparing && !cells[0].attempts.contains_key(task) {
                    continue;
                }
                let rank = outcomes.entry(task.as_str()).or_insert(u8::MAX);
                for &i in ids {
                    *rank = (*rank).min(priority(&s.data.runs[cell.run].trials[i]));
                }
            }
        }
        let mut rows: Vec<_> = s
            .data
            .matrix_tasks()
            .into_iter()
            .enumerate()
            .filter(|(_, t)| outcomes.contains_key(t.as_str()))
            .collect();
        rows.sort_by_key(|(_, t)| outcomes[t.as_str()]);
        Self {
            columns,
            rows,
            cells,
            comparing,
        }
    }
}

pub(super) fn toolbar(s: &App, p: Paint, grid: &Projection) -> El {
    let mut bar = row().key("matrix-toolbar").w_full().px(ui::PAD);
    if grid.matrix() {
        let count = grid.cells.len();
        let visible = super::table::visible_columns(s, count);
        let page = |key: &str, label: &str, target: usize| {
            Button::new(label.to_owned())
                .key(key.to_owned())
                .size(ButtonSize::Small)
                .tone(ButtonTone::Ghost)
                .on_press_tx(move |s: &mut App, tx: &mut Tx| {
                    s.runs.column = target;
                    s.runs.pane = super::Pane::Matrix;
                    super::reveal_column(tx, target);
                })
                .build(p)
        };
        bar = bar.child(
            row()
                .w_full()
                .h(36.0)
                .center_y()
                .child(
                    Segmented::new("matrix-metric", &METRICS, Some(s.runs.metric))
                        .compact(super::main_w(s) < 800.0)
                        .label("Cell metric")
                        .segment_help(0, "Fraction of scored attempts passed")
                        .segment_help(1, "At least one pass in k attempts; requires k scored")
                        .segment_help(2, "All k attempts passed; requires k scored")
                        .segment_help(3, "Total spend per task (USD)")
                        .segment_help(4, "Median wall time of scored attempts")
                        .on_pick(|s: &mut App, i, _| s.runs.metric = i)
                        .build(p),
                )
                .child(el().grow(1.0))
                .children(
                    (visible < count)
                        .then(|| page("matrix-prev", "←", grid.cursor(s).saturating_sub(visible))),
                )
                .child(ui::eyebrow(
                    p,
                    &format!(
                        "{} {}",
                        if visible < count {
                            format!("{}/{count}", grid.cursor(s) + 1)
                        } else {
                            count.to_string()
                        },
                        if grid.comparing { "runs" } else { "configs" }
                    ),
                ))
                .children((visible < count).then(|| {
                    page(
                        "matrix-next",
                        "→",
                        (grid.cursor(s) + visible).min(count - 1),
                    )
                })),
        );
    } else if grid.comparing {
        bar = bar.child(row().h(30.0).child(ui::word(
            p,
            "No other scored run shares these tasks",
            p.muted(),
        )));
    }
    bar
}
