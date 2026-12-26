//! The run rail, a task inspector, and an opt-in comparison matrix.
use super::Hint;
use crate::app::{App, Press};
use crate::data::Run;
use crate::ui;
use rune::{El, Tx, col, row};
use rune_ui::{Button, Paint};

mod controls;
pub(crate) mod summary;
mod table;
use controls::Projection;

/// Keyboard focus, from run to task to individual attempt.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pane {
    #[default]
    Rail,
    Matrix,
    Attempt,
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
    search: rune_ui::SearchBarState,
    show_all: bool,
    info: bool,
    compare: bool,
    column: usize,
    attempt: usize,
}

fn rail_w(s: &App) -> f32 {
    (s.pane_w() * 0.28).clamp(214., 288.)
}

fn main_w(s: &App) -> f32 {
    s.pane_w() - rail_w(s) - 1.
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
    let mut main = col().key("runs-main").grow(1.).min_w(0.).h_full().min_h(0.);
    if grid.columns.is_empty() {
        let searching = !s.runs.search.query().is_empty();
        main = main
            .center()
            .gap(10.)
            .child(ui::word(
                p,
                if searching {
                    "No matching runs"
                } else {
                    "No live or passing runs"
                },
                p.muted(),
            ))
            .child(
                Button::new(if searching {
                    "Clear search"
                } else {
                    "Show incomplete"
                })
                .key("empty-reset")
                .on_press_tx(move |s: &mut App, tx: &mut Tx| {
                    if searching {
                        s.runs.search.clear_and_close(tx);
                    } else {
                        s.runs.show_all = true;
                    }
                    reconcile(s);
                })
                .build(p),
            );
    } else if grid.columns.contains(&s.runs.run) {
        main = main.child(summary::header(s, p, main_w(s)));
        if s.runs.info {
            main = main.child(summary::info(s, p));
        } else {
            main = main.child(table::strip(s, p, &grid)).child(ui::hrule(p));
            if s.runs.compare {
                main = main.child(controls::toolbar(s, p, &grid));
            }
            main = main.child(table::view(s, p, &grid));
        }
    }
    row()
        .key("runs")
        .w_full()
        .h_full()
        .min_h(0.)
        .child(summary::rail(s, p, &grid))
        .child(ui::vrule(p))
        .child(main)
}

fn run_help(s: &App, run: &Run) -> String {
    format!(
        "{} · {} · {} ago",
        run.name,
        run.id,
        ui::age(s.data.now_unix, run.started_unix)
    )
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

/// An explicit jump (palette, notification, newly launched run) outranks filters.
pub fn reveal(s: &mut App) {
    s.runs.search = Default::default();
    s.runs.show_all |= s
        .data
        .runs
        .get(s.runs.run)
        .is_some_and(controls::incomplete);
    s.runs.pane = Pane::Rail;
    s.runs.info = false;
    reconcile(s);
}

pub fn reconcile(s: &mut App) {
    let grid = Projection::new(s);
    if !grid.columns.contains(&s.runs.run) {
        s.runs.pane = Pane::Rail;
        s.runs.info = false;
        let Some(&next) = grid
            .columns
            .iter()
            .find(|&&i| s.data.runs[i].live())
            .or(grid.columns.first())
        else {
            return;
        };
        s.select_run(next);
        return reconcile(s);
    }
    s.runs.column = grid.cursor(s);
    if s.runs.pane == Pane::Rail || !grid.rows.iter().any(|r| r.0 == s.runs.task) {
        s.runs.task = grid.rows.first().map_or(0, |r| r.0);
        s.runs.column = 0;
    }
    if s.runs.pane == Pane::Attempt
        && !grid.rows.iter().any(|(ti, name)| {
            *ti == s.runs.task && grid.cells[0].attempts[name].contains(&s.runs.attempt)
        })
    {
        s.runs.pane = Pane::Matrix;
    }
}

fn select(s: &mut App, i: usize, tx: &mut Tx) {
    s.select_run(i);
    s.runs.pane = Pane::Rail;
    s.runs.info = false;
    reconcile(s);
    tx.scroll_into_view_in("rail-scroll", format!("run-{}", s.data.runs[i].id));
    if let Some(t) = s.data.matrix_tasks().get(s.runs.task) {
        tx.scroll_into_view_in("matrix-scroll", format!("mrow-{t}"));
    }
    tx.instant();
}

fn toggle(s: &mut App) {
    s.runs.show_all = !s.runs.show_all;
    reconcile(s);
}

fn search(s: &mut App, tx: &mut Tx) {
    s.runs.pane = Pane::Rail;
    s.runs.info = false;
    s.runs.search.open_and_focus("run-search-input", tx);
}

fn open(s: &mut App, tx: &mut Tx, ri: usize, ti: usize, i: usize, pane: Pane) {
    if pane == Pane::Attempt {
        s.runs.compare = false;
        s.runs.column = 0;
    }
    s.runs.task = ti;
    s.runs.attempt = i;
    s.runs.pane = pane;
    s.open_trial(ri, i, tx);
}

pub fn on_key(s: &mut App, press: Press, tx: &mut Tx) -> bool {
    match press {
        Press::Char('/') => {
            search(s, tx);
            return true;
        }
        Press::Char('H') => {
            toggle(s);
            return true;
        }
        Press::Esc if s.runs.info => {
            s.runs.info = false;
            return true;
        }
        Press::Esc if s.runs.search.is_active() && s.runs.pane == Pane::Rail => {
            s.runs.search.clear_and_close(tx);
            reconcile(s);
            return true;
        }
        _ => {}
    }
    let grid = Projection::new(s);
    let Some(col) = grid.columns.iter().position(|&i| i == s.runs.run) else {
        return false;
    };
    let cursor = grid.cursor(s);
    let row = grid
        .rows
        .iter()
        .position(|r| r.0 == s.runs.task)
        .unwrap_or(0);
    let advance = |at, n| match press {
        Press::Down => step(at, 1, n),
        Press::Up => step(at, -1, n),
        Press::Home => 0,
        _ => n - 1,
    };
    match (s.runs.pane, press) {
        (_, Press::Char('i')) => s.runs.info = !s.runs.info,
        (_, Press::Left) if s.runs.info => s.runs.info = false,
        (_, Press::Char('c' | 'y')) if s.runs.info => {
            summary::copy(s, tx, press == Press::Char('c'));
            return true;
        }
        (_, Press::Char('m')) if s.runs.info => {
            summary::toggle_matrix(s);
            return true;
        }
        (_, Press::Down | Press::Up) if s.runs.info => {
            tx.scroll_by_f64(
                "run-info-sheet",
                None,
                Some(if press == Press::Down { 96. } else { -96. }),
            );
            return true;
        }
        (_, Press::Home) if s.runs.info => {
            tx.scroll_to_instant("run-info-sheet", 0., 0.);
            return true;
        }
        (_, Press::End) if s.runs.info => {
            tx.scroll_to_bottom_instant("run-info-sheet");
            return true;
        }
        _ if s.runs.info => return false,
        (_, Press::Char('m')) if grid.matrix() => {
            s.runs.metric = (s.runs.metric + 1) % controls::METRICS.len()
        }
        (Pane::Rail, Press::Down | Press::Up | Press::Home | Press::End) => {
            select(s, grid.columns[advance(col, grid.columns.len())], tx);
            return true;
        }
        (Pane::Rail, Press::Right | Press::Enter) => {
            if let Some(&(ti, _)) = grid.rows.first() {
                s.runs.pane = Pane::Matrix;
                s.runs.task = ti;
                s.runs.column = 0;
                reveal_column(tx, 0);
            }
        }
        (Pane::Attempt, Press::Esc) => s.runs.pane = Pane::Matrix,
        (Pane::Matrix, Press::Esc | Press::Left) if cursor == 0 || press == Press::Esc => {
            s.runs.pane = Pane::Rail;
            tx.scroll_into_view_in("rail-scroll", format!("run-{}", s.data.runs[s.runs.run].id));
        }
        _ if grid.rows.is_empty() => return false,
        (_, Press::Down | Press::Up | Press::Home | Press::End) => {
            let (ti, name) = &grid.rows[advance(row, grid.rows.len())];
            if s.runs.pane == Pane::Attempt {
                let cell = &grid.cells[0];
                let at = cell.attempts[&grid.rows[row].1]
                    .iter()
                    .position(|&i| i == s.runs.attempt)
                    .unwrap_or(0);
                let ids = &cell.attempts[name];
                s.runs.attempt = ids[at.min(ids.len() - 1)];
            }
            s.runs.task = *ti;
        }
        (Pane::Matrix, Press::Left | Press::Right) if grid.matrix() => {
            s.runs.column = step(
                cursor,
                if press == Press::Left { -1 } else { 1 },
                grid.cells.len(),
            );
            reveal_column(tx, s.runs.column);
        }
        (Pane::Matrix, Press::Right) => {
            s.runs.attempt = grid.cells[0].attempts[&grid.rows[row].1][0];
            s.runs.pane = Pane::Attempt;
        }
        (Pane::Attempt, Press::Left | Press::Right) => {
            let ids = &grid.cells[0].attempts[&grid.rows[row].1];
            let at = ids.iter().position(|&i| i == s.runs.attempt).unwrap_or(0);
            if press == Press::Left && at == 0 {
                s.runs.pane = Pane::Matrix;
            } else {
                s.runs.attempt =
                    ids[step(at, if press == Press::Left { -1 } else { 1 }, ids.len())];
            }
        }
        (pane, Press::Enter) => {
            let (ti, task) = &grid.rows[row];
            let cell = &grid.cells[cursor];
            let target = if pane == Pane::Attempt {
                Some(s.runs.attempt)
            } else {
                cell.representative(s, task)
            };
            if let Some(i) = target {
                open(s, tx, cell.run, *ti, i, pane);
            } else {
                s.toast(
                    rune_ui::Toast::new(format!("No attempt at {task} in this column")),
                    tx,
                );
            }
            return true;
        }
        _ => return false,
    }
    if s.runs.pane != Pane::Rail
        && let Some(t) = s.data.matrix_tasks().get(s.runs.task)
    {
        tx.scroll_into_view_in("matrix-scroll", format!("mrow-{t}"));
        if s.runs.pane == Pane::Attempt {
            tx.scroll_into_view_in(
                "matrix-horizontal",
                format!("attempt-{}-{}", s.runs.run, s.runs.attempt),
            );
        }
    }
    tx.instant();
    true
}

pub fn hints(s: &App) -> Vec<Hint> {
    if s.runs.info {
        return vec![
            (&["J", "K"], "scroll"),
            (&["C"], "copy CLI"),
            (&["Y"], "copy ID"),
            (&["M"], "matrix"),
            (&["Esc"], "close"),
        ];
    }
    let mut out: Vec<Hint> = vec![(
        &["↵"],
        if s.runs.pane == Pane::Rail {
            "focus tasks"
        } else {
            "inspect"
        },
    )];
    if s.runs.pane == Pane::Matrix {
        out.push((
            &["L"],
            if s.runs.compare {
                "next column"
            } else {
                "attempts"
            },
        ));
    }
    if !s.offline() {
        out.push((&["N"], "new run"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hidden_runs_stay_reachable_and_live_and_archived_are_kept() {
        let mut s = App::demo();
        s.load_fixture(crate::demo::messy());
        s.select_run(0);
        reconcile(&mut s);
        assert!(s.data.runs[s.runs.run].live());
        assert!(!Projection::new(&s).columns.contains(&0));
        s.select_run(0);
        reveal(&mut s);
        assert_eq!(s.runs.run, 0);
        assert!(Projection::new(&s).columns.contains(&0));
        assert!(on_key(&mut s, Press::Char('H'), &mut Tx::default()));
        assert_ne!(s.runs.run, 0);
        s.data.runs[0].trials.clear();
        s.data.runs[0].archived_passes = 1;
        assert!(Projection::new(&s).columns.contains(&0));
    }

    #[test]
    fn entering_a_task_uses_attention_but_a_tick_opens_exactly() {
        let mut s = App::demo();
        s.select_run(1);
        let grid = Projection::new(&s);
        let (ti, name) = &grid.rows[0];
        let ids = &grid.cells[0].attempts[name];
        let mut tx = Tx::default();
        assert!(on_key(&mut s, Press::Enter, &mut tx));
        assert_eq!((s.runs.pane, s.runs.task), (Pane::Matrix, *ti));
        for &i in ids {
            assert!(on_key(&mut s, Press::Right, &mut tx));
            assert_eq!((s.runs.pane, s.runs.attempt), (Pane::Attempt, i));
        }
        assert!(on_key(&mut s, Press::Enter, &mut tx));
        assert_eq!(s.traj.trial, Some((1, *ids.last().unwrap())));
        for pane in [Pane::Matrix, Pane::Rail] {
            assert!(on_key(&mut s, Press::Esc, &mut tx));
            assert_eq!(s.runs.pane, pane);
        }
    }

    #[test]
    fn task_columns_keep_the_header_geometry_at_both_widths() {
        for size in [crate::app::MIN, crate::app::WINDOW] {
            let mut rt = rune::Runtime::new(
                App::demo(),
                crate::app::view,
                size,
                rune::Env::new(true, 2.),
            );
            rt.frame(0.);
            let nodes = rt.elements();
            let columns = |index| {
                nodes
                    .iter()
                    .filter(|e| e.parent == Some(index))
                    .map(|e| (e.rect[0], e.rect[2]))
                    .collect::<Vec<_>>()
            };
            let head = nodes
                .iter()
                .position(|e| e.key.as_deref() == Some("matrix-head"))
                .unwrap();
            let expected = columns(head);
            assert!(expected.len() >= 3);
            let mut count = 0;
            for (i, node) in nodes.iter().enumerate() {
                if node.key.as_deref().is_some_and(|k| k.starts_with("mrow-")) {
                    assert_eq!(columns(i), expected);
                    count += 1;
                }
            }
            assert!(count > 0);
        }
    }

    #[test]
    fn info_keyboard_scroll_copy_and_compare() {
        use rune::{Key, KeyEvent};
        let mut rt = rune::Runtime::new(
            App::demo(),
            crate::app::view,
            crate::app::MIN,
            rune::Env::new(true, 2.),
        );
        rt.on_key = Some(crate::app::on_key);
        rt.frame(0.);
        let send = |rt: &mut rune::Runtime<App>, c: &str| {
            rt.key(KeyEvent {
                key: Key::Text(c.into()),
                mods: Default::default(),
            });
            rt.frame(0.1);
            rt.frame(0.3);
        };
        send(&mut rt, "i");
        let elements = rt.elements();
        let cli = elements
            .iter()
            .find(|e| e.text.as_deref().is_some_and(|x| x.starts_with("tb run ")))
            .unwrap();
        let copy = elements
            .iter()
            .find(|e| e.key.as_deref() == Some("run-copy-cli"))
            .unwrap();
        assert!(cli.wrap && cli.rect[0] + cli.rect[2] <= copy.rect[0]);
        for c in ["c", "y", "j"] {
            send(&mut rt, c);
        }
        assert_eq!(rt.state.ws.toasts.len(), 2);
        let copy_y = |rt: &rune::Runtime<App>| {
            rt.elements()
                .iter()
                .find(|e| e.key.as_deref() == Some("run-copy-cli"))
                .unwrap()
                .rect[1]
        };
        assert!(
            copy_y(&rt) < copy.rect[1],
            "{} vs {}",
            copy_y(&rt),
            copy.rect[1]
        );
        send(&mut rt, "k");
        assert_eq!(copy_y(&rt), copy.rect[1]);
        send(&mut rt, "m");
        assert!(!rt.state.runs.info && rt.state.runs.compare);
    }

    #[test]
    fn info_and_ticks_work_at_minimum_window_size() {
        let mut s = App::demo();
        s.select_run(1);
        let mut rt = rune::Runtime::new(
            s,
            crate::app::view,
            crate::app::MIN,
            rune::Env::new(true, 2.),
        );
        rt.frame(0.);
        rt.click("run-info");
        rt.frame(0.1);
        assert!(rt.state.runs.info);
        rt.click("run-info-close");
        rt.frame(0.2);
        assert!(!rt.state.runs.info);
        let tick = rt
            .elements()
            .into_iter()
            .find(|e| {
                e.key
                    .as_deref()
                    .is_some_and(|key| key.starts_with("tick-1-"))
                    && e.visible[2] > 4.
            })
            .unwrap();
        let key = tick.key.unwrap();
        rt.click(&key);
        rt.frame(0.3);
        assert_eq!(rt.state.traj.trial, Some((1, key[7..].parse().unwrap())));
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
        s.runs.compare = true;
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
            for t in [0.2, 0.6] {
                if rt
                    .elements()
                    .iter()
                    .any(|e| e.key.as_deref() == Some("matrix-next"))
                {
                    rt.click("matrix-next");
                    rt.frame(t);
                    rt.frame(t + 0.3);
                }
            }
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
