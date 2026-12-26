use std::collections::BTreeSet;

use rune::{El, Tx, col, el, row};
use rune_ui::{
    Button, ButtonSize, ButtonTone, Paint, Picker, PickerOption, PickerState, PickerStyle,
    SearchBar, SearchBarState, Segmented,
};
use tb_core::RunStatus;

use super::{App, Press, Run, ui};

pub(super) const METRICS: [&str; 5] = ["pass@1", "pass@k", "pass^k", "cost", "wall"];
const SORTS: [&str; 4] = ["Suite", "Hardest", "Easiest", "Name"];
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

/// Both the virtual rail and matrix navigate these same source indices.
pub(super) struct Projection {
    pub columns: Vec<usize>,
    pub rows: Vec<(usize, String)>,
}

impl Projection {
    pub fn new(s: &App) -> Self {
        let filters = &s.runs.filters;
        let query = filters.search.query().to_lowercase();
        let columns: Vec<_> = s
            .data
            .runs
            .iter()
            .enumerate()
            .filter_map(|(i, r)| filters.accepts(r, &query).then_some(i))
            .collect();
        let unfiltered = columns.len() == s.data.runs.len();
        let by_rate = matches!(s.runs.sort, 1 | 2);
        let mut outcomes = std::collections::BTreeMap::<&str, (u64, u64)>::new();
        if !unfiltered || by_rate {
            for &i in &columns {
                let run = &s.data.runs[i];
                for t in &run.trials {
                    let (passed, scored) = outcomes.entry(&t.rec.task_id).or_default();
                    if run.harness != "oracle" && t.scored() {
                        *passed += u64::from(t.passed());
                        *scored += 1;
                    }
                }
            }
        }
        let mut rows: Vec<_> = s
            .data
            .matrix_tasks()
            .into_iter()
            .enumerate()
            .filter(|(_, task)| unfiltered || outcomes.contains_key(task.as_str()))
            .collect();
        match s.runs.sort {
            1 | 2 => {
                // Difficulty follows pass@1 even when inspecting time or spend.
                let rank = |task: &str| {
                    let (passed, scored) = outcomes[task];
                    if scored == 0 {
                        return f64::INFINITY;
                    }
                    let rate = passed as f64 / scored as f64;
                    if s.runs.sort == 1 { rate } else { -rate }
                };
                rows.sort_by(|a, b| rank(&a.1).total_cmp(&rank(&b.1)));
            }
            3 => rows.sort_by(|a, b| a.1.cmp(&b.1)),
            _ => {}
        }
        Self { columns, rows }
    }
}

pub(super) fn reselect(s: &mut App) {
    let grid = Projection::new(s);
    if let Some(&first) = grid.columns.first()
        && !grid.columns.contains(&s.runs.run)
    {
        s.select_run(first);
    }
    if let Some((first, _)) = grid.rows.first()
        && !grid.rows.iter().any(|r| r.0 == s.runs.task)
    {
        s.runs.task = *first;
    }
}

fn clear(s: &mut App) {
    s.runs.filters = Filters::default();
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

pub(super) fn height(s: &App) -> f32 {
    if s.runs.filters.expanded { 120.0 } else { 44.0 }
}

pub(super) fn toolbar(s: &App, p: Paint, layer: &mut Vec<El>) -> El {
    let filters = &s.runs.filters;
    let n = filters.count();
    let sorts = SORTS.map(|name| PickerOption::new(name, name));
    let mut bar = col()
        .key("matrix-toolbar")
        .w_full()
        .h(height(s))
        .px(ui::PAD)
        .child(
            row()
                .w_full()
                .h(44.0)
                .center_y()
                .gap(8.0)
                .child(
                    Segmented::new("matrix-metric", &METRICS, Some(s.runs.metric))
                        .compact(super::main_w(s) < 800.0)
                        .label("Cell metric")
                        .segment_help(0, "Fraction of scored attempts passed")
                        .segment_help(
                            1,
                            "At least one pass in k attempts, capped at the number scored",
                        )
                        .segment_help(2, "All k attempts passed, capped at the number scored")
                        .segment_help(3, "Total spend per task (USD)")
                        .segment_help(4, "Median wall time of scored attempts")
                        .on_pick(|s: &mut App, i, _| s.runs.metric = i)
                        .build(p),
                )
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
                .child(el().grow(1.0))
                .child(
                    SearchBar::new("run-search", &filters.search, |s: &mut App| {
                        &mut s.runs.filters.search
                    })
                    .placeholder("Find runs")
                    .always_open(true)
                    .width(186.0)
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
                ),
        );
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
