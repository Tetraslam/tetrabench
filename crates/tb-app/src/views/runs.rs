//! The run rail, a task inspector, and an opt-in comparison matrix.
use super::Hint;
use crate::app::{App, Press};
use crate::data::Run;
use crate::ui;
use rune::{El, Tx, col, row, text};
use rune_ui::{Button, Paint};

mod controls;
pub(crate) mod summary;
mod table;
use controls::{Filters, Projection};

/// Which half of the workspace the arrows move in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pane {
    #[default]
    Rail,
    Matrix,
}

#[derive(Default)]
pub struct State {
    /// The selected run: the rail's row and the matrix's column.
    pub run: usize,
    /// The matrix cursor's row, as an index into `Dataset::matrix_tasks`.
    pub task: usize,
    pub pane: Pane,
    /// pass@1, pass@k, pass^k, cost, wall.
    pub metric: usize,
    rail: summary::RailState,
    compare: bool,
    column: usize,
    filters: Filters,
    sort: usize,
    sort_picker: rune_ui::PickerState,
}

const RAIL_W: f32 = 296.0;
const NARROW: f32 = 1020.0;

fn narrow(s: &App) -> bool {
    s.pane_w() < NARROW
}

fn main_w(s: &App) -> f32 {
    s.pane_w() - if narrow(s) { 0.0 } else { RAIL_W + 1.0 }
}

/// Whether another run goes by the same name, so a name alone does not say which is meant.
pub fn namesake(s: &App, run: &Run) -> bool {
    s.data
        .runs
        .iter()
        .any(|r| r.id != run.id && r.name == run.name)
}

/// Use the same suffix in both panes, extending it when two ids share a tail.
fn suffix<'a>(s: &App, run: &'a Run) -> &'a str {
    run.id
        .char_indices()
        .rev()
        .skip(3)
        .map(|(i, _)| &run.id[i..])
        .find(|tail| {
            !s.data
                .runs
                .iter()
                .any(|r| r.id != run.id && r.id.ends_with(tail))
        })
        .unwrap_or(&run.id)
}

/// The end of a run's id beside its name, where the name is shared.
pub fn id_mark(s: &App, p: Paint, run: &Run) -> Option<El> {
    namesake(s, run).then(|| ui::word(p, ui::short_id(&run.id), p.muted()))
}

pub fn view(s: &App, p: Paint) -> El {
    let grid = Projection::new(s);
    let mut layer = Vec::new();
    let mut r = row().key("runs").w_full().h_full().min_h(0.0);
    if !narrow(s) {
        r = r.child(summary::rail(s, p, &grid)).child(ui::vrule(p));
    }
    r.child(main(s, p, &grid, &mut layer)).children(layer)
}

fn run_help(s: &App, run: &Run) -> String {
    format!(
        "{} · {} · {} ago",
        run.name,
        run.id,
        ui::age(s.data.now_unix, run.started_unix)
    )
}

fn main(s: &App, p: Paint, grid: &Projection, layer: &mut Vec<El>) -> El {
    let toolbar = controls::toolbar(s, p, grid, layer);
    let main = col()
        .key("runs-main")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .min_h(0.0);
    if !grid.columns.contains(&s.runs.run) {
        // Keep the search field in place when a keystroke removes the last match.
        let (message, action) = match grid.columns.first() {
            None => (
                "No runs match these filters",
                controls::reset(p).key("empty-reset"),
            ),
            Some(&first) => (
                "Selected run no longer matches",
                Button::new("Select first match")
                    .on_press(move |s: &mut App| s.select_run(first))
                    .build(p),
            ),
        };
        return main
            .child(ui::header(p, "run-head", "Runs", "", vec![]))
            .child(ui::hrule(p))
            .child(
                row()
                    .h(88.0)
                    .px(ui::PAD)
                    .gap(12.0)
                    .center_y()
                    .child(ui::word(p, message, p.muted()))
                    .child(action),
            )
            .child(ui::hrule(p))
            .child(toolbar);
    }
    main.child(summary::header(s, p, main_w(s)))
        .child(ui::hrule(p))
        .child(toolbar)
        .child(ui::hrule(p))
        .child(table::view(s, p, grid))
}

/// Steps through the runs by hand where there is no room for the rail that lists them.
fn switcher(s: &App, p: Paint, columns: &[usize]) -> El {
    let n = columns.len();
    let at = columns
        .iter()
        .position(|&i| i == s.runs.run)
        .unwrap_or_default();
    let arrow = |key: &str, glyph: &str, said: &str, to: Option<usize>| {
        let b = row()
            .key(key.to_owned())
            .role("button")
            .label(said.to_owned())
            .size(24.0, 24.0)
            .center()
            .child(
                text(glyph.to_owned())
                    .font(ui::fig(p, 13.0))
                    .color(if to.is_some() { p.text() } else { p.faint() })
                    .nowrap(),
            );
        match to {
            Some(to) => ui::tactile(b, p).on_press(move |s: &mut App| s.select_run(to)),
            None => b.disabled(true),
        }
    };
    row()
        .key("run-switcher")
        .role("group")
        .label("Pick a run")
        .h(28.0)
        .px(2.0)
        .center_y()
        .border(p.hair.max(0.5), p.spec.border_strong)
        .radius(p.m.radii.sm)
        .child(arrow(
            "run-prev",
            "\u{2190}",
            "Newer run",
            at.checked_sub(1).map(|i| columns[i]),
        ))
        .child(
            text(format!("run {}/{n}", at + 1))
                .font(ui::fig(p, 11.5))
                .color(p.muted())
                .nowrap(),
        )
        .child(arrow(
            "run-next",
            "\u{2192}",
            "Older run",
            columns.get(at + 1).copied(),
        ))
}

/// A harness in few enough letters to stand under its model.
fn harness_short(h: &str) -> &str {
    match h {
        "claude-code" => "claude",
        h => h,
    }
}

/// A model's name on as many lines as its column needs, two at most, broken after a hyphen.
fn name_lines(model: &str, width: f32) -> Vec<String> {
    // Inter at 11.5 pt averages under 6.4 points a letter in these names.
    let fits = (width / 6.4).floor() as usize;
    if model.chars().count() <= fits {
        return vec![model.to_owned()];
    }
    let at = model
        .rmatch_indices('-')
        .map(|(i, _)| i + 1)
        .find(|&i| i <= fits && i < model.len());
    match at {
        Some(i) => vec![model[..i].to_owned(), model[i..].to_owned()],
        None => vec![model.to_owned()],
    }
}

fn figure(metric: usize, v: f64) -> String {
    match metric {
        3 => ui::usd(v),
        4 => ui::dur(v.round() as u64),
        _ => ui::rate(v),
    }
}

fn step(at: usize, by: isize, len: usize) -> usize {
    (at as isize + by).clamp(0, len.saturating_sub(1) as isize) as usize
}

fn reveal_column(tx: &mut Tx, index: usize) {
    let target = if index == 0 {
        "matrix-tasks".to_owned()
    } else {
        format!("mhead-{index}")
    };
    tx.scroll_into_view_in("matrix-horizontal", target);
}

pub fn on_key(s: &mut App, press: Press, tx: &mut Tx) -> bool {
    if controls::on_key(s, press, tx) {
        return true;
    }
    let grid = Projection::new(s);
    let n_runs = grid.columns.len();
    if n_runs == 0 {
        return false;
    }
    let tasks = &grid.rows;
    let col = grid
        .columns
        .iter()
        .position(|&i| i == s.runs.run)
        .unwrap_or_default();
    if narrow(s) && s.runs.pane == Pane::Rail {
        // No rail to be in: the arrows belong to the matrix.
        s.runs.pane = Pane::Matrix;
        if let Some(first) = tasks.first() {
            s.runs.task = first.0;
        }
    }
    let row = tasks
        .iter()
        .position(|r| r.0 == s.runs.task)
        .unwrap_or_default();
    let index = grid.cursor(s);
    let mut selected = s.runs.run;
    match (s.runs.pane, press) {
        (Pane::Rail, Press::Down) => selected = grid.columns[step(col, 1, n_runs)],
        (Pane::Rail, Press::Up) => selected = grid.columns[step(col, -1, n_runs)],
        (Pane::Rail, Press::Home) => selected = grid.columns[0],
        (Pane::Rail, Press::End) => selected = grid.columns[n_runs - 1],
        (Pane::Rail, Press::Enter) => {
            let top = grid.attention(s);
            s.runs.pane = Pane::Matrix;
            if let Some((ti, j, i)) = top {
                s.runs.task = ti;
                s.runs.column = j;
                s.open_trial(s.runs.run, i, tx);
            }
            return true;
        }
        (Pane::Rail, Press::Right) => {
            s.runs.pane = Pane::Matrix;
            if let Some(first) = tasks.first() {
                s.runs.task = first.0;
            }
        }
        (Pane::Matrix, Press::Down | Press::Up | Press::Home | Press::End) => {
            let next = match press {
                Press::Down => step(row, 1, tasks.len()),
                Press::Up => step(row, -1, tasks.len()),
                Press::Home => 0,
                _ => tasks.len().saturating_sub(1),
            };
            if let Some((ti, _)) = tasks.get(next) {
                s.runs.task = *ti;
            }
        }
        (Pane::Matrix, Press::Left) if index == 0 && (grid.matrix() || col == 0) && !narrow(s) => {
            s.runs.pane = Pane::Rail
        }
        (Pane::Matrix, Press::Left | Press::Right) => {
            let by = if matches!(press, Press::Left) { -1 } else { 1 };
            if grid.matrix() {
                s.runs.column = step(index, by, grid.cells.len());
                reveal_column(tx, s.runs.column);
            } else {
                selected = grid.columns[step(col, by, n_runs)];
            }
        }
        (Pane::Matrix, Press::Esc) if !narrow(s) => s.runs.pane = Pane::Rail,
        (Pane::Matrix, Press::Enter) => {
            if let (Some(cell), Some((ti, task))) = (grid.cells.get(index), tasks.get(row)) {
                if let Some(trial) = cell.representative(s, task) {
                    s.runs.task = *ti;
                    s.open_trial(cell.run, trial, tx);
                } else {
                    s.toast(
                        rune_ui::Toast::new(format!("No attempt at {task} in this column")),
                        tx,
                    );
                }
            }
            return true;
        }
        _ => return false,
    }
    if selected != s.runs.run {
        s.select_run(selected);
        s.runs.column = 0;
        controls::reselect(s);
        tx.scroll_into_view_in("rail-scroll", format!("run-{}", s.data.runs[selected].id));
    }
    if s.runs.pane == Pane::Matrix
        && let Some(t) = s.data.matrix_tasks().get(s.runs.task)
    {
        tx.scroll_into_view_in("matrix-scroll", format!("mrow-{t}"));
    }
    tx.instant();
    true
}

pub fn hints(s: &App) -> Vec<Hint> {
    let mut out: Vec<Hint> = if s.runs.pane == Pane::Matrix || narrow(s) {
        vec![(&["\u{21b5}"], "inspect")]
    } else {
        let action = match s
            .data
            .runs
            .get(s.runs.run)
            .and_then(|run| run.trials.iter().map(controls::priority).min())
        {
            Some(0) => "open active attempt",
            Some(1) => "open failed attempt",
            Some(_) => "open attempt",
            None => "focus tasks",
        };
        vec![(&["↵"], action)]
    };
    out.push((&["D"], "compare"));
    if !s.offline() {
        out.push((&["N"], "new run"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tb_core::RunStatus;

    #[test]
    fn rail_enter_prioritizes_live_then_failed_even_under_name_sort() {
        for (run, priority) in [(0, 0), (1, 1)] {
            let mut s = App::demo();
            s.select_run(run);
            s.runs.sort = 3;
            assert!(on_key(&mut s, Press::Enter, &mut Tx::default()));
            let (ri, ti) = s.traj.trial.unwrap();
            assert_eq!(ri, run);
            assert_eq!(controls::priority(&s.data.runs[ri].trials[ti]), priority);
        }
    }

    #[test]
    fn narrow_attempt_click_opens_the_exact_attempt_instead_of_the_row_default() {
        let mut s = App::demo();
        s.select_run(1);
        let grid = Projection::new(&s);
        let task = &grid.rows[0].1;
        let cell = &grid.cells[0];
        let default = cell.representative(&s, task).unwrap();
        let i = *cell.attempts[task].iter().find(|&&i| i != default).unwrap();
        let mut rt =
            rune::Runtime::new(s, crate::app::view, (960., 640.), rune::Env::new(true, 2.0));
        rt.frame(0.);
        rt.click(&format!("attempt-1-{i}"));
        rt.frame(0.1);
        assert_eq!(rt.state.traj.trial, Some((1, i)));
    }

    #[test]
    fn config_columns_never_mix_attempts_or_other_runs() {
        let mut s = App::demo();
        s.select_run(1);
        s.data.runs[1].trials[0].rec.mod_digest = "alternate".into();
        let task = &s.data.runs[1].trials[0].rec.task_id;
        let grid = Projection::new(&s);
        assert_eq!(grid.cells.len(), 2);
        assert!(grid.cells.iter().all(|c| c.run == 1));
        assert_eq!(grid.cells[0].attempts[task], [0]);
        assert_ne!(grid.cells[1].representative(&s, task), Some(0));
    }

    #[test]
    fn compare_requires_scored_overlap_and_caps_columns() {
        let mut s = App::demo();
        s.select_run(1);
        let mut peer = s.data.runs[1].clone();
        for t in &mut s.data.runs[0].trials {
            t.rec.status = tb_core::TrialStatus::Cancelled;
        }
        for t in &mut s.data.runs[2].trials {
            t.rec.task_id = "not-shared".into();
        }
        for i in 0..6 {
            peer.id = format!("peer-{i}");
            s.data.runs.push(peer.clone());
        }
        assert_eq!(Projection::new(&s).cells.len(), 1);
        s.runs.compare = true;
        let grid = Projection::new(&s);
        assert_eq!(grid.cells.len(), 6);
        assert_eq!(grid.cells[0].run, 1);
        assert!(grid.cells.iter().all(|c| c.run != 0 && c.run != 2));
        assert!(!grid.rows.iter().any(|(_, task)| task == "not-shared"));
        for size in [(960., 640.), (1440., 900.)] {
            let mut app = App::demo();
            app.data = s.data.clone();
            app.select_run(1);
            app.runs.compare = true;
            let mut rt = rune::Runtime::new(app, crate::app::view, size, rune::Env::new(true, 2.));
            rt.frame(0.);
            rt.frame(0.1);
            let last = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("mhead-5"))
                .unwrap();
            assert!(last.visible[2] >= 116., "{size:?} {last:?}");
        }
    }

    #[test]
    fn metrics_use_scored_attempts_and_the_runs_k() {
        let mut run = Run {
            k: 2,
            ..Default::default()
        };
        for i in 1..=3 {
            let mut t = crate::data::Trial::default();
            t.rec.task_id = "a".into();
            t.rec.status = if i == 1 {
                tb_core::TrialStatus::Failed
            } else {
                tb_core::TrialStatus::Passed
            };
            t.rec.cost_usd = 0.25;
            t.rec.agent_ms = i * 1000;
            run.trials.push(t);
        }
        let value =
            |metric| table::measure(metric, run.k, &run.trials.iter().collect::<Vec<_>>()).unwrap();
        assert_eq!(value(0), 2.0 / 3.0);
        assert_eq!(value(1), 1.0);
        assert!((value(2) - 1.0 / 3.0).abs() < 1e-9);
        assert_eq!(value(3), 0.75);
        assert_eq!(value(4), 2000.0);
        for metric in [1, 2] {
            assert_eq!(table::measure(metric, 2, &[&run.trials[0]]), None);
        }
        for i in 0..5 {
            assert_eq!(table::measure(i, run.k, &[]), None);
        }
    }

    #[test]
    fn ten_attempts_scroll_instead_of_crushing_the_columns() {
        let mut s = App::demo();
        let run = &mut s.data.runs[0];
        run.k = 10;
        let first = run.trials[0].clone();
        run.trials = (1..=10)
            .map(|i| {
                let mut t = first.clone();
                t.rec.attempt = i;
                t
            })
            .collect();
        let mut rt =
            rune::Runtime::new(s, crate::app::view, (960., 640.), rune::Env::new(true, 2.));
        rt.frame(0.);
        let elements = rt.elements();
        let width = |key: &str| {
            elements
                .iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap()
                .rect[2]
        };
        assert!(width("matrix-head") > width("matrix-horizontal"));
        assert!(width("attempt-0-9") >= 38.);
    }

    #[test]
    fn toolbar_changes_the_matrix_through_real_clicks() {
        use crate::app::{WINDOW, view};
        let mut rt = rune::Runtime::new(App::demo(), view, WINDOW, rune::Env::new(true, 2.0));
        rt.frame(0.0);
        let mut click = |key: &str| {
            rt.click(key);
            rt.frame(0.1);
            rt.frame(0.3);
        };
        click("matrix-compare");
        click("matrix-metric-4");
        click("matrix-sort-trigger");
        click("matrix-sort-option-2");
        click("matrix-filters");
        click("include-Oracle");
        click("matrix-Status-trigger");
        click("matrix-Status-option-1");
        assert_eq!(rt.state.runs.metric, 4);
        assert_eq!(rt.state.runs.sort, 2);
        let grid = Projection::new(&rt.state);
        assert!(!grid.columns.is_empty());
        assert!(grid.columns.iter().all(|&i| {
            let r = &rt.state.data.runs[i];
            r.status == RunStatus::Completed && r.harness != "oracle"
        }));
    }

    #[test]
    fn sorting_and_filtering_keep_the_original_cell_address() {
        let mut s = App::demo();
        let mut tx = Tx::default();
        s.runs.pane = Pane::Matrix;
        s.runs.sort = 3;
        let grid = Projection::new(&s);
        assert!(grid.rows.windows(2).all(|w| w[0].1 <= w[1].1));
        assert!(on_key(&mut s, Press::Home, &mut tx));
        assert_eq!(s.runs.task, grid.rows[0].0);
        let id = s.data.runs.last().unwrap().id.clone();
        s.runs.filters.search.edit = rune::TextEdit::new(&id);
        controls::reselect(&mut s);
        assert_eq!(s.data.runs[s.runs.run].id, id);
        assert!(on_key(&mut s, Press::Left, &mut tx));
        assert_eq!(s.data.runs[s.runs.run].id, id);
        s.runs.filters.search.edit = rune::TextEdit::new("missing-run");
        assert!(Projection::new(&s).columns.is_empty());
        assert!(!on_key(&mut s, Press::Enter, &mut tx));
    }

    #[test]
    fn suffix_only_extends_for_a_shared_tail() {
        let mut s = App::demo();
        s.data.runs[0].id = "r-0411".into();
        s.data.runs[1].id = "r-1418".into();
        s.data.runs.truncate(2);
        assert_eq!(suffix(&s, &s.data.runs[0]), "0411");
        s.data.runs[1].id = "r-b0411".into();
        assert_eq!(suffix(&s, &s.data.runs[1]), "b0411");
    }

    #[test]
    fn runs_that_share_a_name_are_told_apart_by_id() {
        let mut s = App::demo();
        let marked = |s: &App| -> Vec<bool> {
            s.data
                .runs
                .iter()
                .map(|r| namesake(s, r))
                .collect::<Vec<_>>()
        };
        assert_eq!(marked(&s).iter().filter(|m| **m).count(), 2);
        // The daemon names a run after its selector, so there they often all share one.
        for (i, r) in s.data.runs.iter_mut().enumerate() {
            r.name = "systems-hard".to_owned();
            r.id = format!("20261225-03561{i}-ab12cd3{i}");
        }
        assert!(marked(&s).iter().all(|m| *m));
        let mut ids: Vec<&str> = s.data.runs.iter().map(|r| ui::short_id(&r.id)).collect();
        ids.dedup();
        assert_eq!(ids.len(), s.data.runs.len());
    }

    #[test]
    fn a_long_model_name_breaks_after_a_hyphen() {
        assert_eq!(name_lines("oracle", 90.0), ["oracle"]);
        assert_eq!(
            name_lines("deepseek-v4.1-flash", 90.0),
            ["deepseek-v4.1-", "flash"]
        );
        assert_eq!(name_lines("onewordthatistoolong", 60.0).len(), 1);
    }
}
