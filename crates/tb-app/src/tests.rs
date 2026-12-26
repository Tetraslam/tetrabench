//! The cockpit holds together: every workspace draws in both appearances and at the smallest
//! window, every key in the shortcuts sheet does what the sheet says, and the command line
//! turns into the right launch.

use rune::{Env, Key, KeyEvent, Mods, Runtime, Tx};
use rune_ui::DirectionTheme;
use tb_core::{RunStatus, TrialStatus};

use crate::app::{self, App, Conn, Dialog, Launch, MIN, Press, View, WINDOW, press_of};
use crate::theme::DEFAULT;
use crate::views::runs::Pane;
use crate::{commands, data, overlays, parse, spec};

mod keyboard;
mod mouse;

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
    rt.state.ws.dark = Some(dark);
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
    for dialog in [Dialog::Shortcuts, Dialog::NewRun, Dialog::Settings] {
        let mut app = App::demo();
        app.open_dialog(dialog);
        let mut rt = runtime(app, WINDOW, true);
        rt.frame(0.0);
        rt.frame(1.0);
        assert!(!rt.elements().is_empty(), "{dialog:?}");
    }
    let mut app = App::demo();
    app.ws.palette.open();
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
            app.ws.set_theme(theme);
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
fn initial_selection_uses_evidence_once_and_never_steals_focus() {
    let mut app = App::with(Launch::default());
    app.data = crate::demo::messy();
    app.finish_initial_selection();
    assert!(app.data.runs[app.runs.run].live());
    app.select_run(0);
    app.finish_initial_selection();
    assert_eq!(app.runs.run, 0);

    let mut data = crate::demo::messy();
    data.runs.retain(|r| !r.live());
    app.load_fixture(data);
    let selected = &app.data.runs[app.runs.run];
    assert_eq!(selected.stats().passed, 47);
    let (r, t) = app.traj.trial.unwrap();
    assert_eq!(app.runs.run, r);
    assert_eq!(selected.trials[t].rec.status, TrialStatus::Failed);
    assert_eq!(hinted(&app)[0], "focus tasks");
    app::on_key(&mut app, &key(Key::Enter), &mut Tx::default());
    assert_eq!(app.runs.pane, Pane::Matrix);
    app::on_key(&mut app, &key(Key::Enter), &mut Tx::default());
    assert_eq!(app.view, View::Trajectory);
    let (r, t) = app.traj.trial.unwrap();
    assert_eq!(app.data.runs[r].trials[t].rec.status, TrialStatus::Failed);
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
    // `l` crosses into the table; another `l` focuses a specific attempt.
    r.keys("l");
    assert_eq!(r.app.runs.pane, Pane::Matrix);
    let first = r.app.runs.task;
    r.keys("jjj");
    assert_ne!(r.app.runs.task, first);
    r.keys("kkk");
    assert_eq!(r.app.runs.task, first);
    r.keys("l");
    assert_eq!(r.app.runs.pane, Pane::Attempt);
    assert_eq!(r.app.runs.run, 1);
    r.keys("h");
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
    // The first row of a completed run with failures needs attention.
    r.keys("jl");
    let tasks = r.app.data.matrix_tasks();
    let task = &tasks[r.app.runs.task];
    r.enter();
    assert_eq!(r.app.view, View::Trajectory);
    let (run, trial) = r.app.traj.trial.expect("a trial is open");
    assert_eq!(run, 1);
    let t = &r.app.data.runs[run].trials[trial];
    assert_eq!(&t.rec.task_id, task);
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
    r.keys("l");
    r.enter();
    let (run, trial) = r.app.traj.trial.unwrap();
    assert!(r.app.data.runs[run].trials[trial].live());
    assert!(r.app.traj.follow, "a live trial opens following");
}

#[test]
fn d_compares_the_selected_run_with_the_best_matching_baseline() {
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
    assert!(r.app.ws.is_dark());
    r.keys("t");
    assert!(!r.app.ws.is_dark());
    r.keys("t");
    assert!(r.app.ws.is_dark());

    assert_eq!(r.app.ws.theme, DEFAULT);
    r.keys("]");
    assert_ne!(r.app.ws.theme, DEFAULT);
    r.keys("[");
    assert_eq!(r.app.ws.theme, DEFAULT);
    r.keys("[");
    assert_ne!(r.app.ws.theme, DEFAULT);
    r.keys("]");
    assert_eq!(r.app.ws.theme, DEFAULT);

    let open = r.app.ws.sidebar.open;
    assert!(r.press(ctrl('b')));
    assert_ne!(r.app.ws.sidebar.open, open);
    assert!(r.press(ctrl('b')));
    assert_eq!(r.app.ws.sidebar.open, open);

    assert!(r.press(ctrl('k')));
    assert!(r.app.ws.palette.is_open());
    // While the palette is up, bare keys are its query, not ours.
    assert!(!r.press(ch('2')));
    assert_eq!(r.app.view, View::Runs);
    assert!(r.press(ctrl('k')));
    assert!(!r.app.ws.palette.is_open());

    r.keys("?");
    assert_eq!(r.app.dialog, Some(Dialog::Shortcuts));
    assert!(!r.press(ch('2')), "a sheet owns its keys");
    r.esc();

    r.keys("n");
    assert_eq!(r.app.dialog, Some(Dialog::NewRun));
    r.esc();
    r.keys("xxR");
    assert!(r.app.resume.is_armed());
    assert_eq!(r.app.dialog, None);
    r.esc();

    let toasts = r.app.ws.toasts.len();
    r.keys("r");
    assert_eq!(
        r.app.ws.toasts.len(),
        toasts + 1,
        "refresh says what it did"
    );
}

#[test]
fn settings_owns_escape_and_preserves_the_studio_when_only_appearance_changes() {
    let mut r = Rig::new();
    r.app.new_run.k.set(64.);
    r.keys(",");
    assert!(r.app.ws.layers.hit("dialog").is_some());
    r.app.ws.set_theme(DirectionTheme::TufteDataInk);
    r.esc();
    assert!(r.app.ws.layers.hit("dialog").is_none());
    r.keys("n");
    assert_eq!(r.app.new_run.spec().k, 64);
    r.esc().keys(",");
    r.app.settings.defaults.k = 16;
    r.esc().keys("n");
    assert_eq!(r.app.new_run.spec().k, 16);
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
    rt.key(ch('i'));
    rt.frame(0.25);
    assert_eq!(rt.state.traj.search.query(), "i");
    assert!(!rt.state.traj.details);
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
        "?", "Ctrl B", "I",
    ] {
        assert!(listed.iter().any(|l| l == must), "{must} is on the sheet");
    }
}

/// Presses `caps` on a fresh cockpit left as `ready` leaves it.
fn sheet_key(caps: &[&str], ready: &dyn Fn(&mut App)) -> bool {
    let mut r = Rig::new();
    ready(&mut r.app);
    let shift = caps.len() > 1 && caps[0] == "Shift";
    let cap = caps[caps.len() - 1];
    r.press(match cap {
        "\u{21b5}" => key(Key::Enter),
        "Esc" => key(Key::Escape),
        "Tab" => key(Key::Tab),
        "\u{2193}" => key(Key::Down),
        "Space" => key(Key::Text(" ".into())),
        c => {
            let c = c.chars().next().unwrap();
            ch(if shift { c } else { c.to_ascii_lowercase() })
        }
    })
}

/// Whether `cap` is handled with the new-run sheet open, and does what it should.
fn in_new_run(cap: &str, ctrl: bool) -> bool {
    let mut r = Rig::new();
    r.keys("n");
    r.app.new_run.clear();
    let k = match cap {
        "\u{2191}" => Key::Up,
        "\u{2193}" => Key::Down,
        "Space" => Key::Text(" ".into()),
        _ => Key::Enter,
    };
    let handled = r.press(KeyEvent {
        key: k.clone(),
        mods: Mods {
            ctrl,
            ..Mods::default()
        },
    });
    let n = &r.app.new_run;
    handled
        && match (k, ctrl) {
            // Nothing is chosen, so the launch is refused and says why.
            (Key::Enter, true) => n.error.is_some() && r.app.dialog.is_some(),
            (Key::Up | Key::Down, _) => n.cursor.is_some(),
            _ => n.picked.len() == 1,
        }
}

#[test]
fn every_key_on_the_sheet_does_something_where_the_sheet_says() {
    let on = |view: View| move |s: &mut App| s.view = view;
    let live = |s: &mut App| {
        s.view = View::Trajectory;
        crate::views::trajectory::scene_live(s);
    };
    let searched = |s: &mut App| {
        s.view = View::Trajectory;
        crate::views::trajectory::scene_search(s, "fsync");
    };
    for (group, keys) in overlays::SHORTCUTS.iter().flat_map(|c| c.iter()) {
        for (caps, what) in keys.iter() {
            let works = match (*group, *caps) {
                ("In the new-run sheet", caps) => caps
                    .iter()
                    .filter(|c| **c != "Ctrl")
                    .all(|c| in_new_run(c, caps[0] == "Ctrl")),
                // The field has its own keys, which `views::trajectory` tests in place.
                ("Typing a search", _) => continue,
                ("Diff Lab", caps) => sheet_key(caps, &on(View::Diff)),
                ("Pareto", caps) => sheet_key(caps, &on(View::Pareto)),
                ("Engines", caps) => sheet_key(caps, &on(View::Engines)),
                ("Run info", caps) => sheet_key(caps, &|s| {
                    crate::views::on_key(s, Press::Char('i'), &mut Tx::default());
                }),
                ("Matrix", caps) => sheet_key(caps, &|s| {
                    for c in ['i', 'm'] {
                        crate::views::on_key(s, Press::Char(c), &mut Tx::default());
                    }
                }),
                ("Bench", ["Shift", "R"]) => {
                    let mut r = Rig::new();
                    r.keys("xxR");
                    r.app.resume.is_armed()
                }
                (_, ["{", "}"]) => ["{", "}"].into_iter().all(|c| {
                    sheet_key(&[c], &|s| {
                        s.view = View::Trajectory;
                        s.traj.tab = crate::views::trajectory::Tab::Diff;
                    })
                }),
                (_, ["Ctrl", c]) => Rig::new().press(ctrl(c.to_ascii_lowercase().parse().unwrap())),
                ("Go to", [g, v]) => {
                    let mut r = Rig::new();
                    r.press(ch(g.to_ascii_lowercase().parse().unwrap()))
                        && r.press(ch(v.to_ascii_lowercase().parse().unwrap()))
                }
                ("Trajectory", ["Shift", ..]) => {
                    let mut r = Rig::new();
                    r.keys("2");
                    let open = r.app.traj.trial;
                    let shifted = |key| KeyEvent {
                        key,
                        mods: Mods {
                            shift: true,
                            ..Mods::default()
                        },
                    };
                    let step = |r: &mut Rig, key| r.press(shifted(key)) && r.app.traj.trial != open;
                    step(&mut r, Key::Right) || step(&mut r, Key::Left)
                }
                // The rail's own keys: `h` puts the keyboard on it, and they act from there.
                ("Trajectory", ["H", "L"]) => {
                    let mut r = Rig::new();
                    r.keys("2h");
                    let on = r.app.traj.rail_focus;
                    r.keys("l");
                    on && !r.app.traj.rail_focus
                }
                ("Trajectory", ["\u{2190}", "\u{2192}"] | ["1\u{2013}9"]) => {
                    let mut r = Rig::new();
                    r.keys("2h");
                    let open = r.app.traj.trial;
                    match caps.len() {
                        1 => {
                            r.keys("1");
                            let first = r.app.traj.trial;
                            r.keys("2");
                            r.app.view == View::Trajectory && r.app.traj.trial != first
                        }
                        _ => {
                            let step = |r: &mut Rig, key| {
                                r.press(KeyEvent {
                                    key,
                                    mods: Mods::default(),
                                }) && r.app.traj.trial != open
                            };
                            step(&mut r, Key::Right) || step(&mut r, Key::Left)
                        }
                    }
                }
                // Prev, next: either cap alone.
                (_, [a, b]) if *a != "Shift" => {
                    sheet_key(&[a], &on(View::Trajectory)) && sheet_key(&[b], &on(View::Trajectory))
                }
                ("Trajectory" | "Reading" | "Trace controls", caps) => sheet_key(caps, &live),
                ("With a search on", caps) => sheet_key(caps, &searched),
                ("Tasks & Mine", caps) | (_, caps @ ["Tab"]) => sheet_key(caps, &on(View::Tasks)),
                (_, caps @ (["Esc"] | ["H"])) => sheet_key(caps, &|s| s.runs.pane = Pane::Matrix),
                (_, caps) => sheet_key(caps, &on(View::Runs)),
            };
            assert!(works, "{group}: {caps:?} {what}");
        }
    }
}

/// What the hint bar says, without its caps.
fn hinted(s: &App) -> Vec<&'static str> {
    app::hint_list(s)
        .into_iter()
        .map(|(_, what)| what)
        .collect()
}

#[test]
fn the_hint_bar_follows_the_pane_and_the_state() {
    let mut s = App::demo();
    assert_eq!(hinted(&s), ["focus tasks", "new run"]);
    s.runs.pane = Pane::Matrix;
    assert_eq!(hinted(&s), ["inspect", "attempts", "new run"]);
    s.data = data::Dataset::default();
    s.conn = Conn::Online {
        version: "2.0.0".into(),
    };
    assert_eq!(hinted(&s), ["copy command", "new run"]);
    s.conn = Conn::Connecting { since: 0.0 };
    assert!(hinted(&s).is_empty());
}

#[test]
fn an_empty_bench_copies_the_command_it_suggests() {
    let mut r = Rig::new();
    r.app.data = data::Dataset::default();
    let cmd = r.app.suggested().expect("a first command");
    assert!(cmd.starts_with("tb run ") && cmd.ends_with("--oracle"));
    let toasts = r.app.ws.toasts.len();
    r.keys("c");
    assert_eq!(r.app.ws.toasts.len(), toasts + 1, "copying says so");
    assert!(App::demo().suggested().is_none());
}

#[test]
fn offline_nothing_can_be_changed() {
    let mut r = Rig::new();
    r.app.conn = Conn::Offline {
        attempt: 2,
        error: "connection refused".into(),
        retry_secs: 2.0,
    };
    assert!(r.app.data.runs[0].live());
    r.keys("xx");
    assert!(!r.app.cancel.is_armed());
    assert_eq!(r.app.data.runs[0].status, RunStatus::Running);
    r.keys("n");
    assert_eq!(r.app.dialog, None);
    // Only actions available against the snapshot are offered.
    assert_eq!(hinted(&r.app), ["focus tasks"]);
    // Nor does the button answer, though the snapshot can still be read.
    let mut rt = runtime(r.app, WINDOW, true);
    rt.frame(0.0);
    rt.click("cancel-run");
    rt.frame(0.1);
    assert!(!rt.state.cancel.is_armed());
    assert!(rt.state.data.runs[0].live());
    assert!(
        rt.elements()
            .iter()
            .any(|e| e.text.as_deref() == Some("WAS RUNNING"))
    );
}

#[test]
fn a_middling_window_keeps_the_runs_in_reach() {
    let mut rt = runtime(App::demo(), (960.0, 640.0), true);
    rt.frame(0.0);
    assert_eq!(rt.state.nav_form(), app::NavForm::Rail);
    rt.click(&format!("run-{}", rt.state.data.runs[1].id));
    rt.frame(0.1);
    assert_eq!(rt.state.runs.run, 1);
    for v in View::ALL {
        rt.click(&format!("nav-{}", v.key()));
        rt.frame(0.1);
        assert_eq!(rt.state.view, v);
    }
    // Ctrl+B opens the rail out to the sidebar and draws it in again; it is never put away.
    for form in [app::NavForm::Sidebar, app::NavForm::Rail] {
        rt.update(|s, tx| {
            app::on_key(s, &ctrl('b'), tx);
        });
        rt.frame(0.2);
        rt.settle_all();
        rt.frame(0.2);
        assert_eq!(rt.state.nav_form(), form);
        for v in View::ALL {
            rt.click(&format!("nav-{}", v.key()));
            rt.frame(0.1);
            assert_eq!(rt.state.view, v, "{form:?}");
        }
    }
}

/// How much of the element keyed `key` is on screen: its height, and the part of it shown.
fn shown(rt: &Runtime<App>, key: &str) -> (f32, f32) {
    let e = rt
        .elements()
        .into_iter()
        .find(|e| e.path.ends_with(&format!("/{key}")))
        .unwrap_or_else(|| panic!("{key} is drawn"));
    (e.rect[3], e.visible[3])
}

fn whole(rt: &Runtime<App>, key: &str) -> bool {
    let (h, seen) = shown(rt, key);
    seen >= h - 0.5
}

#[test]
fn an_open_flip_leaves_the_others_in_sight() {
    let mut app = App::demo();
    app.view = View::Diff;
    let mut rt = runtime(app, WINDOW, true);
    for i in 0..4 {
        rt.frame(f64::from(i) * 0.1);
    }
    // Rate changes without verdict flips follow the actual regressions and improvements.
    // That longer tail scrolls; the flips should still fit above the fold.
    let s = &rt.state;
    let records = |i: usize| s.data.runs[i].records();
    let diff = tb_core::RunDiff::compute(&records(s.diff.a), &records(s.diff.b), 0, 0);
    for key in ["group-REGRESSIONS", "group-IMPROVEMENTS", "unchanged"] {
        assert!(whole(&rt, key), "{key}: {:?}", shown(&rt, key));
    }
    for task in diff.tasks {
        if matches!(
            task.flip,
            tb_core::TaskFlip::Regression | tb_core::TaskFlip::Improvement
        ) {
            let key = format!("row-{}", task.task_id);
            assert!(whole(&rt, &key), "{key}: {:?}", shown(&rt, &key));
        }
    }
}

#[test]
fn no_task_detail_opens_on_a_sliced_row() {
    for id in App::demo().data.tasks.iter().map(|t| t.id.clone()) {
        let mut app = App::demo();
        app.view = View::Tasks;
        let mut rt = runtime(app, WINDOW, true);
        rt.frame(0.0);
        let target = format!("task-{id}");
        rt.update(|_, tx| tx.scroll_into_view_in("task-rows", target.clone()));
        rt.frame(0.1);
        rt.settle_all();
        rt.frame(0.1);
        rt.click(&target);
        for i in 1..5 {
            rt.frame(f64::from(i) * 0.1);
        }
        let results: Vec<String> = rt
            .elements()
            .into_iter()
            .filter_map(|e| {
                e.key
                    .filter(|k| k.starts_with("result-") && k != "result-rows")
            })
            .collect();
        assert!(!results.is_empty(), "{id}");
        for key in &results {
            assert!(whole(&rt, key), "{id} {key}: {:?}", shown(&rt, key));
        }
        assert!(whole(&rt, "run-code"), "{id}: {:?}", shown(&rt, "run-code"));
    }
}

#[test]
fn a_tasks_detail_scrolls_to_its_last_line() {
    for size in [WINDOW, (960.0, 640.0)] {
        let mut app = App::demo();
        app.view = View::Tasks;
        let mut rt = runtime(app, size, true);
        rt.frame(0.0);
        // Over the detail in either arrangement: beside the list, or under it.
        let (x, y) = (size.0 - 200.0, size.1 - 120.0);
        for _ in 0..60 {
            rt.wheel(x, y, -120.0);
            rt.frame(1.0 / 60.0);
            rt.settle_all();
        }
        let last = rt
            .elements()
            .into_iter()
            .find(|e| e.path.ends_with("/check-code"))
            .expect("the check command is drawn");
        assert!(last.visible[3] >= last.rect[3] - 0.5, "{size:?} {last:?}");
        let foot = last.rect[1] + last.rect[3];
        assert!(
            foot < size.1 - 34.0 - 20.0,
            "{size:?}: {foot} is clear of the hints"
        );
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
    let run = format!("run:{}", r.app.data.runs[3].id);
    commands::run(&mut r.app, &run, &mut r.tx);
    assert_eq!((r.app.view, r.app.runs.run), (View::Runs, 3));
    commands::run(&mut r.app, "mine", &mut r.tx);
    assert!(r.app.view == View::Tasks && r.app.tasks.miner);
    commands::run(&mut r.app, "toggle-mode", &mut r.tx);
    assert!(!r.app.ws.is_dark());
    commands::run(&mut r.app, "theme-next", &mut r.tx);
    commands::run(&mut r.app, "theme-reset", &mut r.tx);
    assert_eq!(r.app.ws.theme, DEFAULT);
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
        "tb run @systems-hard --harness opencode --model ~deepseek/deepseek-flash-latest \
         --mod none --engine docker -k 1 -j 4 --name systems-hard"
    );
    r.app.new_run.set_mod("dotagents");
    assert!(
        r.app
            .new_run
            .command()
            .contains(" --mod ~/Programming/dotagents ")
    );
    r.app.new_run.toggle_harness("oracle");
    r.app.new_run.set_engine("local-ns");
    r.app.new_run.k.set(8.);
    assert_eq!(
        r.app.new_run.command(),
        "tb run @systems-hard --oracle --engine local-ns -k 8 -j 4 --name systems-hard"
    );
    r.app.new_run.clear();
    r.app.launch(&mut r.tx);
    assert!(r.app.new_run.error.is_some());
    assert_eq!(
        r.app.dialog,
        Some(Dialog::NewRun),
        "nothing selected launches nothing"
    );
    r.app.new_run.filter = rune::TextEdit::new("@perf-extreme");
    r.app.launch(&mut r.tx);
    assert_eq!(r.app.dialog, None);
    // What was typed is still the selection the next time the sheet opens.
    r.keys("n");
    assert!(r.app.new_run.command().starts_with("tb run @perf-extreme "));
}

#[test]
fn n_opens_the_sheet_on_the_selected_task_only_from_the_catalogue() {
    let mut r = Rig::new();
    r.keys("5jj");
    let id = r.app.data.tasks[2].id.clone();
    r.keys("n");
    assert_eq!(r.app.dialog, Some(Dialog::NewRun));
    assert_eq!(r.app.new_run.targets(), std::slice::from_ref(&id));
    assert_eq!(r.app.new_run.cursor.as_deref(), Some(id.as_str()));
    assert!(
        r.app
            .new_run
            .command()
            .starts_with(&format!("tb run {id} "))
    );
    // From the miner, and from every other workspace, it opens on what it last held.
    for view in View::ALL {
        let mut r = Rig::new();
        r.app.view = view;
        r.app.tasks.miner = true;
        r.keys("n");
        assert_eq!(r.app.dialog, Some(Dialog::NewRun), "{view:?}");
        assert_eq!(r.app.new_run.targets(), ["@systems-hard"], "{view:?}");
    }
    assert!(
        hinted(&{
            let mut s = App::demo();
            s.view = View::Tasks;
            s
        })
        .contains(&"options")
    );
}

#[test]
fn the_sheets_keys_walk_and_tick_the_task_list() {
    let mut r = Rig::new();
    r.keys("n");
    r.app.new_run.clear();
    let ids: Vec<String> = r.app.data.tasks.iter().map(|t| t.id.clone()).collect();
    assert!(r.press(key(Key::Down)) && r.press(key(Key::Down)));
    assert_eq!(r.app.new_run.cursor.as_deref(), Some(ids[1].as_str()));
    assert!(r.press(ch(' ')));
    assert!(r.press(key(Key::Down)) && r.press(key(Key::Enter)));
    assert_eq!(r.app.new_run.picked, ids[1..3]);
    assert!(r.press(key(Key::Up)) && r.press(ch(' ')));
    assert_eq!(r.app.new_run.picked, [ids[2].clone()]);
    // Ctrl+Enter launches from anywhere in the sheet.
    assert!(r.press(KeyEvent {
        key: Key::Enter,
        mods: Mods {
            ctrl: true,
            ..Mods::default()
        },
    }));
    assert_eq!(r.app.dialog, None);
    r.keys("n");
    // Everything else on the keyboard is the sheet's own.
    assert!(!r.press(ch('2')) && !r.press(ch('j')));
    assert_eq!(r.app.view, View::Runs);
    assert_eq!(r.app.dialog, Some(Dialog::NewRun));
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

    let (launch, rest) = parse(argv("--workspace trajectory"));
    assert!(!launch.demo && rest.is_empty());
    assert_eq!(App::with(launch).view, View::Trajectory);

    let (launch, rest) = parse(Vec::new());
    assert!(!launch.demo && launch.dark.is_none() && rest.is_empty());
}

#[test]
fn every_scene_named_in_the_brief_exists_and_draws() {
    let scenes = spec().scenes;
    for name in [
        "runs",
        "run-info",
        "messy",
        "resume",
        "cancel",
        "trajectory",
        "verifier",
        "patch",
        "logs",
        "trajectory-details",
        "live",
        "live-paused",
        "new-run",
        "new-run-advanced",
        "settings",
        "pareto",
        "diff",
        "tasks",
        "mine",
        "engines",
        "engines-online",
        "engines-sparse",
        "engines-down",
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

/// Every string the engines workspace draws in `scene` with the cursor on `kind`, and
/// those of the roster alone.
fn engines_copy(scene: &str, kind: &str, size: (f32, f32)) -> (Vec<String>, Vec<String>) {
    let (_, apply) = spec().scenes.iter().find(|(n, _)| *n == scene).unwrap();
    let mut app = App::demo();
    apply(&mut app);
    let rows = &app.data.engines.rows;
    app.engines.row = rows.iter().position(|r| r.kind == kind).unwrap();
    let mut rt = runtime(app, size, true);
    rt.frame(0.0);
    let drawn = rt.elements();
    let text = |roster: bool| {
        drawn
            .iter()
            .filter(|e| !roster || e.path.contains("/engine-rows/"))
            .filter_map(|e| e.text.as_deref().map(str::to_owned))
            .collect()
    };
    (text(false), text(true))
}

#[test]
fn engines_say_what_is_missing_instead_of_zero() {
    for size in [WINDOW, (960.0, 640.0), MIN] {
        let has = |copy: &[String], what: &str| copy.iter().any(|t| t.contains(what));
        // A daemon that only reports status says so once, and never as a wall of blanks.
        for kind in ["local-ns", "docker", "modal"] {
            let (sparse, _) = engines_copy("engines-sparse", kind, size);
            for fake in ["0 ms", "0.0 ms", "0.0", "0 KiB", "0 of 0", "0.0%"] {
                assert!(!sparse.iter().any(|t| t == fake), "{fake} in {sparse:?}");
            }
            assert!(has(&sparse, "reports status only"), "{kind}: {sparse:?}");
            assert!(sparse.iter().filter(|t| *t == "not reported").count() <= 1);
        }

        let (down, _) = engines_copy("engines-down", "docker", size);
        for said in [
            "3 faults",
            "1 degraded",
            "2 not configured",
            "Give tbd access to the Docker socket.",
            "connect /var/run/docker.sock: Permission denied",
            "none baked",
        ] {
            assert!(has(&down, said), "{said} not in {down:?}");
        }
        assert!(!has(&down, "not reported"), "{down:?}");

        let (docker, _) = engines_copy("engines-online", "docker", size);
        assert!(!has(&docker, "not reported"), "{docker:?}");
        assert!(has(&docker, "41 of 47") && has(&docker, "5 busy"));
        let (modal, _) = engines_copy("engines-online", "modal", size);
        assert!(has(&modal, "wal-mvcc-crash-recovery") && has(&modal, "tetrabench-worker"));
        let (ns, _) = engines_copy("engines-online", "local-ns", size);
        assert!(has(&ns, "namespaces") && has(&ns, "left over"));
    }
}

#[test]
fn an_unconfigured_engine_is_quiet_everywhere_it_is_said() {
    use crate::data::EngineState;
    for scene in [
        "engines",
        "engines-online",
        "engines-sparse",
        "engines-down",
    ] {
        for kind in ["ssh", "plugin"] {
            let (all, roster) = engines_copy(scene, kind, WINDOW);
            // Never the word a fault is said with: its own row says it was not set up.
            let at = roster.iter().position(|t| t == kind).unwrap();
            assert_eq!(roster[at + 1], "not configured", "{scene}: {roster:?}");
            assert!(roster[at + 2].starts_with("set TB_"), "{scene}: {roster:?}");
            assert_eq!(
                roster.iter().filter(|t| *t == "not configured").count(),
                2,
                "{scene}: {roster:?}"
            );
            let guide = if kind == "ssh" {
                "TB_SSH_HOST=user@host"
            } else {
                "TB_ENGINE_PLUGIN=/path/to/plugin"
            };
            assert!(all.iter().any(|t| t == guide), "{scene} {kind}: {all:?}");
            assert!(all.iter().any(|t| t == "OPTIONAL \u{b7} NOT CONFIGURED"));
            // The daemon's raw error for it is not shown as one.
            assert!(!all.iter().any(|t| t.contains("invalid SSH host")));
            assert!(!all.iter().any(|t| t.contains("could not start plugin")));
        }
        let (_, apply) = spec().scenes.iter().find(|(n, _)| *n == scene).unwrap();
        let mut app = App::demo();
        apply(&mut app);
        let e = &app.data.engines;
        assert_eq!(e.in_state(EngineState::Unconfigured), 2, "{scene}");
        // What nobody set up never counts as a fault.
        let faults = e.in_state(EngineState::Down);
        let (all, _) = engines_copy(scene, "local-ns", WINDOW);
        let said = all
            .iter()
            .any(|t| t.ends_with(" fault") || t.ends_with(" faults"));
        assert_eq!(said, faults > 0, "{scene}: {all:?}");
    }
}

#[test]
fn engine_counts_agree_with_the_rows() {
    for (scene, expected) in [
        ("engines", [4, 0, 0, 2]),
        ("engines-online", [4, 0, 0, 2]),
        ("engines-sparse", [3, 1, 0, 2]),
        ("engines-down", [0, 3, 1, 2]),
    ] {
        let (all, roster) = engines_copy(scene, "local-ns", WINDOW);
        let cells = |what: &str| roster.iter().filter(|t| *t == what).count();
        let counts = ["ready", "down", "degraded", "not configured"].map(cells);
        assert_eq!(counts, expected, "{scene}: {roster:?}");
        for (n, label) in [
            (counts[0], "ready"),
            (counts[1], if counts[1] == 1 { "fault" } else { "faults" }),
            (counts[2], "degraded"),
            (counts[3], "not configured"),
        ] {
            assert_eq!(
                all.iter().any(|t| *t == format!("{n} {label}")),
                n > 0,
                "{scene} {label}: {all:?}"
            );
        }
    }
}

#[test]
fn engine_scenes_agree_with_the_sidebar_on_what_is_running() {
    for scene in [
        "engines",
        "engines-online",
        "engines-sparse",
        "engines-down",
    ] {
        let (_, apply) = spec().scenes.iter().find(|(n, _)| *n == scene).unwrap();
        let mut app = App::demo();
        apply(&mut app);
        let live = app.data.runs.iter().filter(|r| r.live()).count() as u64;
        assert_eq!(app.data.engines.active_runs, live, "{scene}");
        let working = app.data.engines.rows.iter().any(|r| r.active > 0);
        assert_eq!(working, live > 0, "{scene}");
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
