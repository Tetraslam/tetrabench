use crate::data::Trial;
use std::collections::{BTreeMap, BTreeSet};

use rune::{El, Tx, col, el, row};
use rune_ui::{
    Button, ButtonSize, ButtonTone, Paint, Picker, PickerOption, PickerState, PickerStyle,
    SearchBar, SearchBarState, Segmented,
};
use tb_core::RunStatus;

use super::{App, Press, Run, ui};

pub(super) const METRICS: [&str; 5] = ["pass@1", "pass@k", "pass^k", "cost", "wall"];
const SORTS: [&str; 5] = ["Attention", "Hardest", "Easiest", "Name", "Suite"];
const FACETS: [&str; 4] = ["Status", "Tag", "Model", "Harness"];
const TOGGLES: [&str; 3] = ["Oracle", "Failed", "Queued"];

#[derive(Default)]
pub(super) struct Filters {
    pub search: SearchBarState,
    expanded: bool,
    values: [String; 4],
    pickers: [PickerState; 4],
    hidden: [bool; 3],
}

impl Filters {
    fn accepts(&self, r: &Run, query: &str) -> bool {
        let [status, tag, model, harness] = &self.values;
        let [oracle, failed, queued] = self.hidden;
        !(oracle && r.harness == "oracle"
            || failed && r.status == RunStatus::Failed
            || queued && r.status == RunStatus::Queued)
            && (status.is_empty() || status == r.status.as_str())
            && (tag.is_empty() || r.tags.contains(tag))
            && (model.is_empty() || model == &r.model)
            && (harness.is_empty() || harness == &r.harness)
            && (query.is_empty()
                || [&r.id, &r.name, &r.model, &r.harness]
                    .into_iter()
                    .chain(&r.tags)
                    .any(|v| v.to_lowercase().contains(query)))
    }

    fn count(&self) -> usize {
        self.values.iter().filter(|v| !v.is_empty()).count()
            + self.hidden.iter().filter(|&&v| v).count()
    }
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

fn configs(run: usize, r: &Run) -> Vec<Column> {
    let mut grouped = BTreeMap::new();
    let mut cols = Vec::new();
    for (i, t) in r.trials.iter().enumerate() {
        let rec = &t.rec;
        let key = (
            &rec.model,
            &rec.harness,
            &rec.mod_name,
            &rec.mod_digest,
            &rec.engine_kind,
        );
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

    /// The rail's Enter target and the preview highlight must agree, even after sorting.
    pub fn attention(&self, s: &App) -> Option<(usize, usize, usize)> {
        self.rows
            .iter()
            .flat_map(|(ti, task)| {
                self.cells
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.run == s.runs.run)
                    .filter_map(move |(j, c)| c.representative(s, task).map(|i| (*ti, j, i)))
            })
            .min_by_key(|&(_, _, i)| priority(&s.data.runs[s.runs.run].trials[i]))
    }
    pub fn new(s: &App) -> Self {
        let filters = &s.runs.filters;
        let query = filters.search.query().to_lowercase();
        let columns: Vec<_> = s
            .data
            .runs
            .iter()
            .enumerate()
            .filter_map(|(i, r)| {
                (s.runs.rail.accepts(r) && filters.accepts(r, &query)).then_some(i)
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
        let mut cells = configs(selected, run);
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
                let mut peer = configs(i, &s.data.runs[i]);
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
                let (rank, passed, scored) =
                    outcomes
                        .entry(task.as_str())
                        .or_insert((u8::MAX, 0u64, 0u64));
                for &i in ids {
                    let t = &s.data.runs[cell.run].trials[i];
                    *rank = (*rank).min(priority(t));
                    *passed += u64::from(t.passed());
                    *scored += u64::from(t.scored());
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
        match s.runs.sort {
            0 => rows.sort_by_key(|(_, t)| outcomes[t.as_str()].0),
            1 | 2 => {
                let rank = |task: &str| {
                    let (_, passed, scored) = outcomes[task];
                    if scored == 0 {
                        return f64::INFINITY;
                    }
                    let rate = passed as f64 / scored as f64;
                    if s.runs.sort == 1 { rate } else { -rate }
                };
                rows.sort_by(|a, b| rank(&a.1).total_cmp(&rank(&b.1)));
            }
            3 => rows.sort_by(|a, b| a.1.cmp(&b.1)),
            _ => rows.sort_by(|a, b| s.data.suite_of(&a.1).cmp(s.data.suite_of(&b.1))),
        }
        Self {
            columns,
            rows,
            cells,
            comparing,
        }
    }
}

pub(super) fn reselect(s: &mut App) {
    let grid = Projection::new(s);
    if let Some(&first) = grid.columns.first()
        && !grid.columns.contains(&s.runs.run)
    {
        s.select_run(first);
        return reselect(s);
    }
    if let Some((first, _)) = grid.rows.first()
        && !grid.rows.iter().any(|r| r.0 == s.runs.task)
    {
        s.runs.task = *first;
    }
}

fn clear(s: &mut App) {
    s.runs.filters = Filters::default();
    s.runs.rail = Default::default();
    reselect(s);
}

fn sort(s: &mut App, index: usize, tx: &mut Tx) {
    s.runs.sort = index;
    if let Some(task) = s.data.matrix_tasks().get(s.runs.task) {
        tx.scroll_into_view_in("matrix-scroll", format!("mrow-{task}"));
    }
}

pub(super) fn on_key(s: &mut App, press: Press, tx: &mut Tx) -> bool {
    match press {
        Press::Char('/') => s.runs.filters.search.open_and_focus("run-search-input", tx),
        Press::Char('m') => s.runs.metric = (s.runs.metric + 1) % METRICS.len(),
        Press::Char('s') => sort(s, (s.runs.sort + 1) % SORTS.len(), tx),
        Press::Char('o') => {
            s.runs.filters.hidden[0] = !s.runs.filters.hidden[0];
            reselect(s);
        }
        Press::Char('f') => s.runs.filters.expanded = !s.runs.filters.expanded,
        Press::Esc if s.runs.filters.search.is_active() => {
            s.runs.filters.search.clear_and_close(tx);
            reselect(s);
        }
        Press::Esc if s.runs.filters.expanded => s.runs.filters.expanded = false,
        _ => return false,
    }
    true
}

pub(super) fn reset(p: Paint) -> El {
    Button::new("Clear filters")
        .key("matrix-clear")
        .size(ButtonSize::Small)
        .on_press(clear)
        .build(p)
}

pub(super) fn rail_search(s: &App, p: Paint) -> El {
    let filters = &s.runs.filters;
    let n = filters.count();
    let bar = if super::narrow(s) {
        row()
    } else {
        row().w_full().px(16.0)
    };
    bar.center_y()
        .gap(6.0)
        .h(36.0)
        .child(
            SearchBar::new("run-search", &filters.search, |s: &mut App| {
                &mut s.runs.filters.search
            })
            .placeholder("Find runs")
            .always_open(true)
            .width(if n > 0 { 158.0 } else { 178.0 })
            .on_change(|s, _| reselect(s))
            .build(p),
        )
        .child(
            Button::new(if n == 0 {
                "Filters".to_owned()
            } else {
                format!("Filters · {n}")
            })
            .key("matrix-filters")
            .size(ButtonSize::Small)
            .tone(if filters.expanded || n > 0 {
                ButtonTone::Neutral
            } else {
                ButtonTone::Ghost
            })
            .on_press(|s: &mut App| s.runs.filters.expanded = !s.runs.filters.expanded)
            .build(p),
        )
}

pub(super) fn toolbar(s: &App, p: Paint, grid: &Projection, layer: &mut Vec<El>) -> El {
    let filters = &s.runs.filters;
    let sorts = SORTS.map(|name| PickerOption::new(name, name));
    let mut bar = col().key("matrix-toolbar").w_full().px(ui::PAD).child(
        row()
            .w_full()
            .h(44.0)
            .center_y()
            .gap(8.0)
            .children(
                (super::narrow(s) && !grid.columns.is_empty())
                    .then(|| super::switcher(s, p, &grid.columns)),
            )
            .child(ui::eyebrow(p, &format!("{} tasks", grid.rows.len())))
            .child(
                Picker::new(
                    "matrix-sort",
                    &sorts,
                    Some(SORTS[s.runs.sort]),
                    &s.runs.sort_picker,
                    |s: &mut App| &mut s.runs.sort_picker,
                )
                .label("Sort tasks by")
                .on_choose(|s, id, tx: &mut Tx| {
                    if let Some(i) = SORTS.iter().position(|&name| name == id) {
                        sort(s, i, tx);
                    }
                })
                .build(p, layer),
            )
            .children((!grid.matrix() || grid.comparing).then(|| {
                Button::new(if grid.comparing {
                    "Single run"
                } else {
                    "Matrix"
                })
                .key("matrix-compare")
                .size(ButtonSize::Small)
                .tone(if grid.comparing {
                    ButtonTone::Neutral
                } else {
                    ButtonTone::GhostMuted
                })
                .help("Compare up to six scored runs with shared tasks")
                .on_press(|s: &mut App| {
                    s.runs.compare = !s.runs.compare;
                    s.runs.column = 0;
                })
                .build(p)
            }))
            .child(el().grow(1.0))
            .children(super::narrow(s).then(|| rail_search(s, p))),
    );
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
    if filters.expanded {
        let mut choices: [BTreeSet<&str>; 4] = Default::default();
        for r in &s.data.runs {
            choices[0].insert(r.status.as_str());
            choices[1].extend(r.tags.iter().map(String::as_str));
            choices[2].insert(&r.model);
            choices[3].insert(&r.harness);
        }
        let mut facets = row().w_full().h(36.0).gap(6.0).center_y();
        for (i, name) in FACETS.iter().enumerate() {
            let mut options = vec![PickerOption::new(
                "",
                format!("All {}", ["statuses", "tags", "models", "harnesses"][i]),
            )];
            options.extend(
                choices[i]
                    .iter()
                    .filter(|v| !v.is_empty())
                    .map(|&v| PickerOption::new(v, v)),
            );
            facets = facets.child(
                Picker::new(
                    format!("matrix-{name}"),
                    &options,
                    Some(&filters.values[i]),
                    &filters.pickers[i],
                    move |s: &mut App| &mut s.runs.filters.pickers[i],
                )
                .label(*name)
                .style(PickerStyle::Field)
                .placeholder(&filters.values[i])
                .width(((super::main_w(s) - 60.0) / 4.0).min(220.0))
                .min_width(210.0)
                .on_choose(move |s, id, _| {
                    id.clone_into(&mut s.runs.filters.values[i]);
                    reselect(s);
                })
                .build(p, layer),
            );
        }
        let mut toggles = row()
            .w_full()
            .h(38.0)
            .center_y()
            .gap(6.0)
            .child(ui::eyebrow(p, "include"));
        for (i, name) in TOGGLES.iter().enumerate() {
            let hidden = filters.hidden[i];
            toggles = toggles.child(
                Button::new(*name)
                    .key(format!("include-{name}"))
                    .size(ButtonSize::Small)
                    .tone(if hidden {
                        ButtonTone::GhostMuted
                    } else {
                        ButtonTone::Neutral
                    })
                    .help(format!(
                        "{} {name} runs",
                        if hidden { "Show" } else { "Hide" }
                    ))
                    .on_press(move |s: &mut App| {
                        s.runs.filters.hidden[i] = !hidden;
                        reselect(s);
                    })
                    .build(p),
            );
        }
        bar = bar
            .child(facets)
            .child(toggles.child(el().grow(1.0)).child(reset(p)));
    }
    bar
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facets_intersect_and_each_inclusion_switch_excludes_only_its_runs() {
        let mut r = Run {
            status: RunStatus::Failed,
            tags: vec!["nightly".into()],
            model: "astra".into(),
            harness: "codex".into(),
            ..Run::default()
        };
        let mut filters = Filters {
            values: ["failed", "nightly", "astra", "codex"].map(str::to_owned),
            ..Filters::default()
        };
        assert!(filters.accepts(&r, "astr"));
        for i in 0..4 {
            let old = std::mem::replace(&mut filters.values[i], "other".into());
            assert!(!filters.accepts(&r, ""));
            filters.values[i] = old;
        }
        filters.values = Default::default();
        filters.hidden[1] = true;
        assert!(!filters.accepts(&r, ""));
        r.status = RunStatus::Queued;
        assert!(filters.accepts(&r, ""));
        filters.hidden[2] = true;
        assert!(!filters.accepts(&r, ""));
        r.status = RunStatus::Completed;
        r.harness = "oracle".into();
        assert!(filters.accepts(&r, ""));
        filters.hidden[0] = true;
        assert!(!filters.accepts(&r, ""));
    }
}
