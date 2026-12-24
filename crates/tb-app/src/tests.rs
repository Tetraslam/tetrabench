//! The cockpit holds together: every workspace draws in both appearances and at the smallest
//! window, every key in the shortcuts sheet does what the sheet says, and the command line
//! turns into the right launch.

use rune::{Env, Key, KeyEvent, Mods, Runtime, Tx};
use rune_ui::DirectionTheme;
use tb_core::{RunStatus, TrialStatus};

use crate::app::{self, App, Conn, Dialog, Launch, MIN, Press, View, WINDOW, press_of};
use crate::theme::BenchTheme;
use crate::views::runs::Pane;
use crate::{commands, data, overlays, parse, spec};

fn key(k: Key) -> KeyEvent {
    KeyEvent {
        key: k,
        mods: Mods::default(),
    }
}

fn ch(c: char) -> KeyEvent {
    KeyEvent {
        key: Key::Text(c.to_string()),
        mods: Mods {
            shift: c.is_ascii_uppercase() || c == '?',
            ..Mods::default()
        },
    }
}

fn ctrl(c: char) -> KeyEvent {
    KeyEvent {
        key: Key::Command(c),
        mods: Mods {
            ctrl: true,
            ..Mods::default()
        },
    }
}

struct Rig {
    app: App,
    tx: Tx,
}

impl Rig {
    fn new() -> Self {
        Self {
            app: App::demo(),
            tx: Tx::default(),
        }
    }

    fn press(&mut self, ev: KeyEvent) -> bool {
        app::on_key(&mut self.app, &ev, &mut self.tx)
    }

    /// Presses each character in turn; every one must be handled.
    fn keys(&mut self, chars: &str) -> &mut Self {
        for c in chars.chars() {
            assert!(
                self.press(ch(c)),
                "{c:?} was not handled on {:?}",
                self.app.view
            );
        }
        self
    }

    fn enter(&mut self) -> &mut Self {
        assert!(self.press(key(Key::Enter)), "Enter was not handled");
        self
    }

    fn esc(&mut self) -> &mut Self {
        assert!(self.press(key(Key::Escape)), "Esc was not handled");
        self
    }
}

fn runtime(app: App, size: (f32, f32), dark: bool) -> Runtime<App> {
    let mut rt = Runtime::new(app, app::view, size, Env::new(dark, 2.0));
    rt.state.dark = dark;
    rt
}

#[test]
fn every_workspace_draws_dark_light_and_small() {
    for view in View::ALL {
        for (dark, size) in [(true, WINDOW), (false, WINDOW), (true, MIN)] {
            let mut app = App::demo();
            app.view = view;
            let mut rt = runtime(app, size, dark);
            rt.frame(0.0);
            rt.frame(0.5);
            assert!(!rt.elements().is_empty(), "{view:?} dark={dark} {size:?}");
        }
    }
}

#[test]
fn every_workspace_draws_with_nothing_to_show() {
    for conn in [
        Conn::Connecting { since: 0.0 },
        Conn::Online {
            version: "2.0.0".into(),
        },
        Conn::Offline {
            attempt: 2,
            error: "connection refused".into(),
            retry_secs: 2.0,
        },
    ] {
        for view in View::ALL {
            let mut app = App::with(Launch::default());
            app.conn = conn.clone();
            app.view = view;
            let mut rt = runtime(app, WINDOW, true);
            rt.frame(0.0);
            rt.frame(1.0);
            assert!(!rt.elements().is_empty(), "{view:?} {conn:?}");
        }
    }
}

#[test]
fn every_workspace_survives_ragged_data() {
    // One run with no trials, a run on a task the catalogue has never heard of, no tasks.
    let mut app = App::demo();
    app.data.tasks.clear();
    app.data.runs.truncate(2);
    app.data.runs[0].trials.clear();
    app.data.runs[1].trials.truncate(1);
    app.data.runs[1].trials[0].rec.task_id = "not-in-the-catalogue".into();
    app.data.sessions.clear();
    app.data.engines = data::Engines::default();
    app.traj = crate::views::trajectory::State::default();
    app.settle();
    for view in View::ALL {
        app.view = view;
        let mut tx = Tx::default();
        for press in [
            Press::Down,
            Press::Up,
            Press::Right,
            Press::Left,
            Press::Enter,
        ] {
            crate::views::on_key(&mut app, press, &mut tx);
            app.view = view;
        }
    }
    for view in View::ALL {
        let mut one = App::demo();
        one.data = data::Dataset {
            runs: app.data.runs.clone(),
            ..data::Dataset::default()
        };
        one.traj = crate::views::trajectory::State::default();
        one.settle();
        one.view = view;
        let mut rt = runtime(one, WINDOW, true);
        rt.frame(0.0);
        assert!(!rt.elements().is_empty(), "{view:?}");
    }
}

#[test]
fn overlays_and_borrowed_directions_draw() {
    for dialog in [Dialog::Shortcuts, Dialog::NewRun] {
        let mut app = App::demo();
        app.dialog = Some(dialog);
        let mut rt = runtime(app, WINDOW, true);
        rt.frame(0.0);
        rt.frame(1.0);
        assert!(!rt.elements().is_empty(), "{dialog:?}");
    }
    let mut app = App::demo();
    app.palette.open();
    let mut rt = runtime(app, WINDOW, false);
    rt.frame(0.0);
    assert!(
        rt.elements()
            .iter()
            .any(|e| e.text.as_deref().is_some_and(|t| t.contains("New run")))
    );
    for theme in [
        DirectionTheme::HardwareSpecimen,
        DirectionTheme::TufteDataInk,
        DirectionTheme::RetroWin95,
        DirectionTheme::GameBoyDmg,
    ] {
        for view in View::ALL {
            let mut app = App::demo();
            app.theme = BenchTheme::Direction(theme);
            app.view = view;
            let mut rt = runtime(app, WINDOW, false);
            rt.frame(0.0);
            assert!(!rt.elements().is_empty(), "{theme:?} {view:?}");
        }
    }
}

#[test]
fn digits_and_g_chords_reach_every_workspace() {
    let mut r = Rig::new();
    for v in View::ALL {
        r.keys(&v.digit().to_string());
        assert_eq!(r.app.view, v);
    }
    for v in View::ALL {
        r.keys("1g");
        assert!(r.app.chord.active);
        r.keys(&v.chord().to_string());
        assert_eq!(r.app.view, v, "g {}", v.chord());
        assert!(!r.app.chord.active);
    }
    // Esc drops an armed chord without going anywhere.
    r.keys("1g").esc();
    assert!(!r.app.chord.active);
    assert_eq!(r.app.view, View::Runs);
}

#[test]
fn arrows_and_vi_keys_walk_the_rail_and_the_matrix() {
    let mut r = Rig::new();
    assert_eq!((r.app.runs.run, r.app.runs.pane), (0, Pane::Rail));
    r.keys("jj");
    assert_eq!(r.app.runs.run, 2);
    r.keys("k");
    assert_eq!(r.app.runs.run, 1);
    assert!(r.press(key(Key::Down)) && r.press(key(Key::Up)));
    assert_eq!(r.app.runs.run, 1);
    // `l` crosses into the matrix; there `j`/`k` walk tasks and `h`/`l` walk runs.
    r.keys("l");
    assert_eq!(r.app.runs.pane, Pane::Matrix);
    r.keys("jjj");
    assert_eq!(r.app.runs.task, 3);
    r.keys("l");
    assert_eq!(r.app.runs.run, 2);
    r.keys("hh");
    assert_eq!(r.app.runs.run, 0);
    assert_eq!(r.app.runs.pane, Pane::Matrix);
    r.keys("h");
    assert_eq!(r.app.runs.pane, Pane::Rail);
    // The ends hold.
    r.keys("kkkk");
    assert_eq!(r.app.runs.run, 0);
    r.keys("G");
    assert_eq!(r.app.runs.run, r.app.data.runs.len() - 1);
}

#[test]
fn enter_on_a_cell_opens_that_trial_and_esc_comes_back() {
    let mut r = Rig::new();
    // astra nightly (run 1), work-stealing-dag-scheduler (row 3): 1 of 3 passed.
    r.keys("jljjj");
    let tasks = r.app.data.matrix_tasks();
    assert_eq!(tasks[3], "work-stealing-dag-scheduler");
    r.enter();
    assert_eq!(r.app.view, View::Trajectory);
    let (run, trial) = r.app.traj.trial.expect("a trial is open");
    assert_eq!(run, 1);
    let t = &r.app.data.runs[run].trials[trial];
    assert_eq!(t.rec.task_id, tasks[3]);
    assert!(!t.passed(), "a cell opens on its first failure");
    r.esc();
    assert_eq!(r.app.view, View::Runs);
    assert_eq!(r.app.runs.pane, Pane::Matrix);
    // Esc again leaves the matrix for the rail, and then has nothing left to close.
    r.esc();
    assert_eq!(r.app.runs.pane, Pane::Rail);
    assert!(!r.press(key(Key::Escape)));
}

#[test]
fn a_live_cell_opens_the_running_attempt() {
    let mut r = Rig::new();
    let tasks = r.app.data.matrix_tasks();
    let row = tasks
        .iter()
        .position(|t| t == "grpo-reward-collapse")
        .unwrap();
    r.keys("l");
    for _ in 0..row {
        r.keys("j");
    }
    r.enter();
    let (run, trial) = r.app.traj.trial.unwrap();
    assert!(r.app.data.runs[run].trials[trial].live());
    assert!(r.app.traj.follow, "a live trial opens following");
}

#[test]
fn d_compares_the_selected_run_with_the_one_before_it() {
    let mut r = Rig::new();
    r.keys("jd");
    assert_eq!(r.app.view, View::Diff);
    assert_eq!((r.app.diff.a, r.app.diff.b), (5, 1));
    assert_eq!(r.app.data.runs[5].model, r.app.data.runs[1].model);
    // Esc closes the open inspection first, then comes back.
    r.esc();
    if r.app.view == View::Diff {
        r.esc();
    }
    assert_eq!(r.app.view, View::Runs);
}

#[test]
fn x_asks_once_then_cancels_and_esc_withdraws_the_question() {
    let mut r = Rig::new();
    assert!(r.app.data.runs[0].live());
    r.keys("x");
    assert!(r.app.cancel.is_armed());
    assert_eq!(r.app.data.runs[0].status, RunStatus::Running);
    r.esc();
    assert!(!r.app.cancel.is_armed());
    assert_eq!(r.app.data.runs[0].status, RunStatus::Running);
    r.keys("xx");
    assert_eq!(r.app.data.runs[0].status, RunStatus::Cancelled);
    assert!(
        r.app.data.runs[0]
            .trials
            .iter()
            .all(|t| t.rec.status.is_terminal())
    );
    assert!(
        r.app.data.runs[0]
            .trials
            .iter()
            .any(|t| t.rec.status == TrialStatus::Cancelled)
    );
    // A finished run has nothing to cancel, so nothing arms.
    r.keys("jx");
    assert!(!r.app.cancel.is_armed());
    assert_eq!(r.app.data.runs[1].status, RunStatus::Completed);
}

#[test]
fn moving_to_another_run_withdraws_a_pending_cancel() {
    let mut r = Rig::new();
    r.keys("xj");
    assert!(!r.app.cancel.is_armed());
    r.keys("kx2");
    assert!(!r.app.cancel.is_armed(), "so does leaving the workspace");
}

#[test]
fn window_keys_toggle_theme_sidebar_palette_and_sheets() {
    let mut r = Rig::new();
    assert!(r.app.dark);
    r.keys("t");
    assert!(!r.app.dark);
    r.keys("t");
    assert!(r.app.dark);

    assert_eq!(r.app.theme, BenchTheme::Instrument);
    r.keys("]");
    assert_eq!(r.app.theme, BenchTheme::Direction(DirectionTheme::ALL[0]));
    r.keys("[");
    assert_eq!(r.app.theme, BenchTheme::Instrument);
    r.keys("[");
    assert!(matches!(r.app.theme, BenchTheme::Direction(_)));
    r.keys("]");
    assert_eq!(r.app.theme, BenchTheme::Instrument);

    let open = r.app.sidebar.open;
    assert!(r.press(ctrl('b')));
    assert_ne!(r.app.sidebar.open, open);
    assert!(r.press(ctrl('b')));
    assert_eq!(r.app.sidebar.open, open);

    assert!(r.press(ctrl('k')));
    assert!(r.app.palette.is_open());
    // While the palette is up, bare keys are its query, not ours.
    assert!(!r.press(ch('2')));
    assert_eq!(r.app.view, View::Runs);
    assert!(r.press(ctrl('k')));
    assert!(!r.app.palette.is_open());

    r.keys("?");
    assert_eq!(r.app.dialog, Some(Dialog::Shortcuts));
    assert!(!r.press(ch('2')), "a sheet owns its keys");
    r.app.dialog = None;

    r.keys("n");
    assert_eq!(r.app.dialog, Some(Dialog::NewRun));
    r.app.dialog = None;
    r.keys("R");
    assert_eq!(r.app.dialog, Some(Dialog::NewRun));
    r.app.dialog = None;

    let toasts = r.app.toasts.len();
    r.keys("r");
    assert_eq!(r.app.toasts.len(), toasts + 1, "refresh says what it did");
}

#[test]
fn slash_goes_to_the_trace_and_opens_its_search() {
    let mut r = Rig::new();
    r.keys("3/");
    assert_eq!(r.app.view, View::Trajectory);
    assert!(r.app.traj.search.open);
    // Esc with the bar open clears it before it goes anywhere.
    r.esc();
    assert!(!r.app.traj.search.open);
    assert_eq!(r.app.view, View::Trajectory);
}

#[test]
fn esc_in_a_focused_field_gives_the_keyboard_back() {
    let mut app = App::demo();
    app.view = View::Trajectory;
    let mut rt = Runtime::new(app, app::view, WINDOW, Env::new(true, 2.0));
    rt.frame(0.0);
    rt.update(|s, tx| {
        crate::views::on_key(s, Press::Char('/'), tx);
    });
    rt.frame(0.1);
    rt.frame(0.2);
    let focused = |rt: &Runtime<App>| rt.elements().into_iter().any(|e| e.focused);
    assert!(focused(&rt), "the search field took focus");
    rt.key(key(Key::Escape));
    rt.frame(0.3);
    rt.frame(0.4);
    assert!(!focused(&rt), "Esc blurred it");
    assert!(!rt.state.traj.search.open);
}

#[test]
fn modified_keys_are_not_bare_presses() {
    let held = KeyEvent {
        key: Key::Text("j".into()),
        mods: Mods {
            ctrl: true,
            ..Mods::default()
        },
    };
    assert_eq!(press_of(&held), None);
    assert_eq!(press_of(&ch('j')), Some(Press::Down));
    assert_eq!(press_of(&ch('G')), Some(Press::End));
    assert_eq!(press_of(&key(Key::Left)), Some(Press::Left));
    assert_eq!(press_of(&ch('o')), Some(Press::Char('o')));
}

#[test]
fn the_shortcuts_sheet_lists_every_workspace_key() {
    let listed: Vec<String> = overlays::SHORTCUTS
        .iter()
        .flat_map(|column| column.iter())
        .flat_map(|(_, keys)| keys.iter())
        .map(|(caps, _)| caps.join(" "))
        .collect();
    for v in View::ALL {
        assert!(listed.contains(&v.digit().to_string()), "{v:?} digit");
        assert!(
            listed.contains(&format!("G {}", v.chord().to_ascii_uppercase())),
            "{v:?} chord"
        );
    }
    for must in [
        "J", "K", "H", "L", "\u{21b5}", "Esc", "/", "Ctrl K", "D", "R", "N", "X", "T", "[", "]",
        "?", "Ctrl B",
    ] {
        assert!(listed.iter().any(|l| l == must), "{must} is on the sheet");
    }
}

#[test]
fn the_palette_reaches_every_workspace_run_and_action() {
    let mut r = Rig::new();
    let items = commands::items(&r.app);
    let ids: Vec<&str> = items.iter().map(|i| i.id.as_str()).collect();
    for v in View::ALL {
        let id = format!("go:{}", v.key());
        assert!(ids.contains(&id.as_str()));
        commands::run(&mut r.app, &id, &mut r.tx);
        assert_eq!(r.app.view, v);
    }
    assert_eq!(ids.iter().filter(|i| i.starts_with("run:")).count(), 6);
    commands::run(&mut r.app, "run:3", &mut r.tx);
    assert_eq!((r.app.view, r.app.runs.run), (View::Runs, 3));
    commands::run(&mut r.app, "mine", &mut r.tx);
    assert!(r.app.view == View::Tasks && r.app.tasks.miner);
    commands::run(&mut r.app, "appearance", &mut r.tx);
    assert!(!r.app.dark);
    commands::run(&mut r.app, "theme-next", &mut r.tx);
    commands::run(&mut r.app, "theme-reset", &mut r.tx);
    assert_eq!(r.app.theme, BenchTheme::Instrument);
    commands::run(&mut r.app, "new-run", &mut r.tx);
    assert_eq!(r.app.dialog, Some(Dialog::NewRun));
    // Cancel is only offered while the selected run is running.
    r.app.runs.run = 0;
    assert!(commands::items(&r.app).iter().any(|i| i.id == "cancel"));
    r.app.runs.run = 1;
    assert!(commands::items(&r.app).iter().all(|i| i.id != "cancel"));
}

#[test]
fn the_new_run_sheet_writes_the_command_it_will_run() {
    let mut r = Rig::new();
    r.keys("n");
    assert_eq!(
        r.app.new_run.command(),
        "tb run @systems-hard --harness opencode --model claude-opus-5 --engine docker -k 3"
    );
    r.app.new_run.harness = 4;
    r.app.new_run.engine = 0;
    r.app.new_run.k = 0;
    assert_eq!(
        r.app.new_run.command(),
        "tb run @systems-hard --oracle --engine local-ns -k 1"
    );
    r.app.new_run.tasks = rune::TextEdit::new("  ");
    r.app.launch(&mut r.tx);
    assert!(r.app.new_run.error.is_some());
    assert_eq!(
        r.app.dialog,
        Some(Dialog::NewRun),
        "an empty selector launches nothing"
    );
    r.app.new_run.tasks = rune::TextEdit::new("@perf-chase");
    r.app.launch(&mut r.tx);
    assert_eq!(r.app.dialog, None);
}

#[test]
fn the_demo_run_streams_and_the_open_trial_follows_it() {
    let mut r = Rig::new();
    let (run, trial) = (0..r.app.data.runs[0].trials.len())
        .find(|&i| r.app.data.runs[0].trials[i].live())
        .map(|i| (0, i))
        .unwrap();
    r.app.open_trial(run, trial, &mut r.tx);
    let before = r.app.data.runs[run].trials[trial].steps.len();
    let mut now = 0.0;
    for _ in 0..4 {
        now += 2.0;
        r.app.poll(now, &mut r.tx);
    }
    let after = r.app.data.runs[run].trials[trial].steps.len();
    assert!(after > before, "{before} -> {after}");
    assert_eq!(
        r.app.traj.step,
        after - 1,
        "following keeps the newest step selected"
    );
    // It runs to its end, is graded, and the run completes.
    for _ in 0..40 {
        now += 2.0;
        r.app.poll(now, &mut r.tx);
    }
    assert!(r.app.data.runs[run].trials[trial].passed());
}

#[test]
fn our_flags_become_runes_and_a_scene_implies_the_fixture() {
    let argv = |s: &str| s.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
    let (launch, rest) = parse(argv(
        "--demo --light --width 1200 --height 800 --out /tmp/x --frames 2",
    ));
    assert!(launch.demo);
    assert_eq!(launch.dark, Some(false));
    assert_eq!(rest, argv("--out /tmp/x --frames 2 --size 1200x800"));

    let (launch, rest) = parse(argv(
        "--scene pareto --dark --fps 60 --start 0.5 --script keys.json",
    ));
    assert!(launch.demo, "a scene is a state of the fixture");
    assert_eq!(launch.dark, Some(true));
    assert_eq!(
        rest,
        argv("--scene pareto --fps 60 --start 0.5 --script keys.json")
    );

    let (launch, rest) = parse(argv("--daemon=http://127.0.0.1:9 --scene=diff"));
    assert_eq!(launch.daemon.as_deref(), Some("http://127.0.0.1:9"));
    assert_eq!(rest, argv("--scene diff"));

    let (launch, rest) = parse(Vec::new());
    assert!(!launch.demo && launch.dark.is_none() && rest.is_empty());
}

#[test]
fn every_scene_named_in_the_brief_exists_and_draws() {
    let scenes = spec().scenes;
    for name in [
        "runs",
        "trajectory",
        "pareto",
        "diff",
        "tasks",
        "mine",
        "engines",
        "palette",
        "shortcuts",
        "empty",
        "offline",
    ] {
        let (_, apply) = scenes
            .iter()
            .find(|(n, _)| *n == name)
            .unwrap_or_else(|| panic!("scene {name}"));
        let mut app = App::demo();
        apply(&mut app);
        let mut rt = runtime(app, WINDOW, true);
        rt.frame(0.0);
        rt.frame(0.5);
        assert!(!rt.elements().is_empty(), "{name}");
    }
}

#[test]
fn without_the_fixture_the_window_waits_on_the_daemon() {
    let app = App::with(Launch::default());
    assert!(matches!(app.conn, Conn::Connecting { .. }));
    assert!(app.data.runs.is_empty());
    assert_eq!(
        app.daemon,
        std::env::var("TB_DAEMON")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or(app::DEFAULT_DAEMON.to_owned())
            .trim_end_matches('/')
    );
    let explicit = App::with(Launch {
        daemon: Some("http://10.0.0.2:4740/".into()),
        ..Launch::default()
    });
    assert_eq!(explicit.daemon, "http://10.0.0.2:4740");
}
