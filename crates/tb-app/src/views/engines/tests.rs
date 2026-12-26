use super::*;
use crate::app::{View, WINDOW};
use rune::{ElementInfo, Env, Key, KeyEvent, Runtime};

fn telemetry() -> App {
    let mut app = App::demo();
    crate::scene_engines(
        &mut app,
        include_str!("../../../fixtures/engines-telemetry.json"),
    );
    app
}

fn open(app: App, size: (f32, f32)) -> Runtime<App> {
    let mut rt = Runtime::new(app, crate::app::view, size, Env::new(true, 1.));
    rt.frame(0.);
    rt.frame(0.1);
    rt
}

fn demo(size: (f32, f32)) -> Runtime<App> {
    let mut app = App::demo();
    app.view = View::Engines;
    open(app, size)
}

/// The text of the element keyed `key` somewhere under `within`.
fn text_of(all: &[ElementInfo], within: &str, key: &str) -> String {
    let found = all
        .iter()
        .find(|e| e.path.contains(within) && e.path.ends_with(key));
    found
        .and_then(|e| e.text.clone())
        .unwrap_or_else(|| panic!("{within}…{key} is drawn"))
}

#[test]
fn every_roster_and_layer_row_matches_its_columns() {
    for size in [WINDOW, (960., 640.)] {
        let rt = open(telemetry(), size);
        let all = rt.elements();
        let children = |parent: &str| {
            all.iter()
                .filter(|e| !e.exiting && e.path.rsplit_once('/').is_some_and(|(p, _)| p == parent))
                .collect::<Vec<_>>()
        };
        // Each cell sits in a track; a row is its tracks, left edge and width. What dresses
        // the whole row (its selection wash and bar) is as wide as the row and is no track.
        let tracks = |row: &ElementInfo| {
            children(&row.path)
                .into_iter()
                .filter(|e| e.rect[0] > row.rect[0] && e.rect[2] < row.rect[2])
                .map(|e| (e.rect[0], e.rect[2]))
                .collect::<Vec<_>>()
        };
        let head = all.iter().find(|e| e.path.ends_with("/engine-rows/head"));
        let expected = tracks(head.unwrap());
        assert_eq!(expected.len(), 5);
        let engines: Vec<_> = all
            .iter()
            .filter(|e| e.key.as_deref().is_some_and(|k| k.starts_with("engine-")))
            .filter(|e| e.path.contains("/engine-rows/"))
            .collect();
        assert_eq!(engines.len(), 6);
        for row in engines {
            assert_eq!(tracks(row), expected, "{size:?} {}", row.path);
        }
        let layers = all.iter().find(|e| e.path.ends_with("/layer-rows"));
        let layers = children(&layers.unwrap().path);
        assert!(layers.len() >= 4);
        for row in &layers {
            assert_eq!(tracks(row), tracks(layers[0]), "{size:?} {}", row.path);
        }
    }
}

#[test]
fn the_roster_leads_with_what_runs_and_divides_off_what_was_never_set_up() {
    for size in [WINDOW, (960., 640.)] {
        let rt = demo(size);
        let all = rt.elements();
        let top = |key: &str| {
            let found = all.iter().find(|e| e.path.ends_with(key));
            found.unwrap_or_else(|| panic!("{key} is drawn")).rect[1]
        };
        let divider = top("/optional-divider");
        for kind in ["local-ns", "docker", "modal", "harbor"] {
            assert!(top(&format!("/engine-{kind}")) < divider, "{kind}");
        }
        for kind in ["ssh", "plugin"] {
            assert!(top(&format!("/engine-{kind}")) > divider, "{kind}");
        }
        assert_eq!(
            text_of(&all, "/engine-ssh/", "/summary"),
            "set TB_SSH_HOST",
            "what to do, not what went wrong"
        );
        assert_eq!(
            text_of(&all, "/engine-docker/", "/summary"),
            "6 warm \u{b7} 2 busy"
        );
    }
    // With every engine set up there is nothing to divide off.
    let mut app = App::demo();
    app.view = View::Engines;
    for r in &mut app.data.engines.rows {
        r.configured = true;
        r.available = true;
        r.note.clear();
    }
    let rt = open(app, WINDOW);
    assert!(
        !rt.elements()
            .iter()
            .any(|e| e.path.ends_with("/optional-divider"))
    );
}

#[test]
fn the_page_is_two_columns_when_wide_and_one_when_not() {
    let rect = |rt: &Runtime<App>, key: &str| {
        let all = rt.elements();
        let found = all.iter().find(|e| e.path.ends_with(key));
        found.unwrap_or_else(|| panic!("{key} is drawn")).rect
    };
    let wide = demo(WINDOW);
    let (roster, inspector) = (
        rect(&wide, "/engines-left"),
        rect(&wide, "/engine-inspector"),
    );
    assert!(inspector[0] >= roster[0] + roster[2], "side by side");
    assert!((inspector[1] - roster[1]).abs() < 1.0);
    let share = roster[2] / (roster[2] + inspector[2]);
    assert!((0.50..0.54).contains(&share), "{share}");

    let narrow = demo((960., 640.));
    let (roster, inspector) = (
        rect(&narrow, "/engines-left"),
        rect(&narrow, "/engine-inspector"),
    );
    assert!(inspector[1] >= roster[1] + roster[3], "stacked");
    assert_eq!(inspector[0], roster[0]);
    assert_eq!(inspector[2], roster[2]);
}

#[test]
fn each_engine_shows_its_own_few_facts() {
    for (kind, facts) in [
        (
            "local-ns",
            &[
                "isolation",
                "filesystem",
                "cache directory",
                "free space",
                "median spawn",
            ][..],
        ),
        (
            "docker",
            &["warm pool", "container reuse", "median oracle trial"][..],
        ),
        ("modal", &["worker", "storage", "detached trials"][..]),
        ("harbor", &["bridge", "median setup"][..]),
    ] {
        let mut app = App::demo();
        app.view = View::Engines;
        app.engines.row = (app.data.engines.rows.iter())
            .position(|r| r.kind == kind)
            .unwrap();
        let rt = open(app, WINDOW);
        let all = rt.elements();
        let labels: Vec<&str> = all
            .iter()
            .filter(|e| e.path.contains("/key-facts/"))
            .filter_map(|e| e.key.as_deref())
            .filter(|k| facts.contains(k))
            .collect();
        assert_eq!(labels, facts, "{kind}");
        assert_eq!(text_of(&all, "/engine-inspector/", "/inspector-name"), kind);
        assert!(
            (all.iter()).any(|e| e.text.as_deref() == Some(purpose(kind))),
            "{kind} says what it is for"
        );
        // The pool is drawn only for the engine that has one.
        let slots = all.iter().filter(|e| e.path.contains("/pool-slots/"));
        assert_eq!(slots.count(), if kind == "docker" { 18 } else { 0 });
        assert!(
            !all.iter().any(|e| e.path.ends_with("/setup")),
            "{kind} needs no setup"
        );
    }
    // The daemon and its layers close the inspector whatever engine is selected.
    let rt = demo(WINDOW);
    let all = rt.elements();
    let ledger: Vec<_> = all
        .iter()
        .filter(|e| e.path.contains("/daemon-ledger/"))
        .filter_map(|e| e.text.as_deref())
        .collect();
    assert_eq!(
        ledger.join(""),
        "tbd 2.0.0 \u{b7} up 3d 04h \u{b7} 419 runs \u{b7} 20,338 trials \u{b7} 1.8 GiB \u{b7} search p99 3.1 ms"
    );
    assert!(
        text_of(&all, "/daemon/", "/daemon-sync")
            .starts_with("Tigris tetrabench-artifacts \u{b7} 14 pending")
    );
}

#[test]
fn workers_are_one_quiet_line_until_something_runs() {
    let rt = demo(WINDOW);
    let all = rt.elements();
    assert!(all.iter().any(|e| e.path.ends_with("/inspect-oldest")));
    assert!((all.iter()).any(|e| e.text.as_deref() == Some("1 run active \u{b7} 2 workers busy")));

    let mut app = App::demo();
    app.view = View::Engines;
    app.data.runs.retain(|r| !r.live());
    crate::demo::sync_workers(&mut app.data);
    let rt = open(app, WINDOW);
    let all = rt.elements();
    assert_eq!(
        text_of(&all, "/workers/", "/workers-idle"),
        "All workers idle"
    );
    assert!(!all.iter().any(|e| e.path.ends_with("/inspect-oldest")));
}

#[test]
fn pending_modal_imports_are_not_busy_workers() {
    let mut e = Engines::default();
    for (kind, active) in [("docker", 2), ("modal", 5), ("local-ns", 1)] {
        e.rows.push(EngineRow {
            kind: kind.into(),
            available: true,
            active,
            ..Default::default()
        });
    }
    assert_eq!(worker_counts(&e), (3, 5));
}

#[test]
fn a_fault_says_what_to_do_and_keeps_the_cause() {
    let row = |kind: &str, note: &str| EngineRow {
        kind: kind.into(),
        note: note.into(),
        ..Default::default()
    };
    let docker = row(
        "docker",
        "connect /var/run/docker.sock: Permission denied (os error 13)",
    );
    assert_eq!(docker.state(), EngineState::Down);
    assert_eq!(guidance(&docker), "Give tbd access to the Docker socket.");
    let unknown = row("ssh", "exe.dev: no route to host");
    assert_eq!(guidance(&unknown), "exe.dev: no route to host");
    // Only an engine nobody set up is spared the word.
    let unset = EngineRow {
        configured: false,
        ..row("ssh", "invalid SSH host \"\"")
    };
    assert_eq!(unset.state(), EngineState::Unconfigured);
    assert_eq!(unset.state().word(), "not configured");
}

#[test]
fn probe_results_read_in_a_few_words() {
    let answer = |ok, latency_ms, error: Option<&str>| {
        Probe::Done(EngineProbeResponse {
            kind: "docker".into(),
            ok,
            latency_ms,
            detail: "container exec true, teardown".into(),
            error: error.map(str::to_owned),
        })
    };
    assert_eq!(
        verdict(&answer(true, 38, None)),
        ("Passed \u{b7} 38 ms".into(), false)
    );
    assert_eq!(
        verdict(&answer(true, 1_840, None)),
        ("Passed \u{b7} 1.8 s".into(), false)
    );
    assert_eq!(
        verdict(&answer(false, 12, Some("no such image (os error 2)"))),
        ("Failed \u{b7} no such image".into(), true)
    );
    assert_eq!(verdict(&Probe::Running), ("Probing\u{2026}".into(), false));
    assert_eq!(
        verdict(&Probe::Unreached("tbd is offline".into())),
        ("Not probed \u{b7} tbd is offline".into(), true)
    );
}

#[test]
fn a_probe_against_a_daemon_is_one_request_and_never_two_at_once() {
    let mut app = telemetry();
    let (bridge, mut reqs) = crate::client::Bridge::tap();
    app.fixture = false;
    app.bridge = Some(bridge);
    let mut tx = Tx::default();
    probe(&mut app, "local-ns", &mut tx);
    probe(&mut app, "local-ns", &mut tx);
    assert!(matches!(reqs.try_recv(), Ok(Req::Probe(kind)) if kind == "local-ns"));
    assert!(reqs.try_recv().is_err(), "one probe at a time");
    assert!(app.data.engines.probes["local-ns"].running());
    // Nothing is asked of an engine nobody configured.
    probe(&mut app, "ssh", &mut tx);
    assert!(reqs.try_recv().is_err());
    assert!(!app.data.engines.probes.contains_key("ssh"));
    // Every configured engine, and only those.
    probe_all(&mut app, &mut tx);
    let mut asked = Vec::new();
    while let Ok(Req::Probe(kind)) = reqs.try_recv() {
        asked.push(kind);
    }
    assert_eq!(asked, ["docker", "modal", "harbor"]);
}

#[test]
fn keyboard_opens_the_options_and_chooses_a_smoke_suite() {
    let mut rt = demo(WINDOW);
    rt.update(|s, tx| assert!(on_key(s, Press::Char('o'), tx)));
    rt.frame(0.1);
    assert!(rt.state.engines.options);
    for key in [
        Key::Tab,
        Key::Enter,
        Key::Text("j".into()),
        Key::Enter,
        Key::Escape,
    ] {
        rt.key(KeyEvent {
            key,
            mods: Default::default(),
        });
        rt.frame(0.1);
        rt.frame(0.1);
    }
    assert!(rt.state.engines.suite.is_some());
    assert!(!rt.state.engines.options);
    let suite = rt.state.engines.suite.clone().unwrap();
    assert_eq!(
        smoke_command(&rt.state, "docker"),
        format!("tb run @{suite} --oracle --engine docker")
    );
}

#[test]
fn changing_or_pausing_the_interval_keeps_the_last_answer_as_origin() {
    let mut s = State::default();
    s.answered(50.);
    s.set_interval(std::time::Duration::from_secs(3));
    assert_eq!(s.due(), 53.);
    s.paused = true;
    assert!(!s.ask(100.));
    assert!(s.due().is_infinite());
    s.paused = false;
    assert!(s.ask(100.));
    s.set_interval(std::time::Duration::from_secs(20));
    assert!(!s.ask(150.));
    s.answered(151.);
    assert_eq!(s.due(), 171.);
}

#[test]
fn polls_wait_for_their_answer_then_rest() {
    let mut s = State::default();
    assert!(s.ask(0.0));
    assert!(!s.ask(100.0), "one poll at a time");
    assert_eq!(s.due(), f64::INFINITY);
    s.answered(100.0);
    assert!(!s.ask(100.0 + POLL_SECS - 0.1));
    assert_eq!(s.due(), 100.0 + POLL_SECS);
    assert!(s.ask(100.0 + POLL_SECS));
}

#[test]
fn causes_drop_the_errno() {
    assert_eq!(cause("no uv: not found (os error 2)"), "no uv: not found");
    assert_eq!(cause("  "), "no cause given");
    assert_eq!(
        cause("exe.dev: no route to host"),
        "exe.dev: no route to host"
    );
    assert_eq!(uptime(3 * 86_400 + 4 * 3600 + 17 * 60), "3d 04h");
    assert_eq!(uptime(4 * 3600 + 17 * 60), "4h 17m");
    assert_eq!(uptime(17 * 60 + 5), "17m 05s");
    assert_eq!(uptime(24), "24s");
}
