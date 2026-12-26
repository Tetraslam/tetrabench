//! `tb-app`: the native GPU cockpit for tetrabench, on Rune and rune-ui.
//!
//! ```text
//! tb-app                      connect to tbd at $TB_DAEMON or 127.0.0.1:4740
//! tb-app --demo               the built-in fixture, no daemon
//! tb-app --workspace trajectory  open a live workspace without loading a fixture
//! tb-app --scene pareto --light --width 1440 --height 900 --out DIR
//!                             render headlessly to DIR/frame_*.png; no window opens
//! tb-app --scene runs --collapsed --snap OUT.png
//!                             the sidebar drawn in to its icon rail
//! tb-app --messy --scene diff --out DIR
//!                             inspect a workspace with noisy sweep history
//! ```

mod app;
mod client;
mod commands;
mod data;
mod demo;
mod frame;
mod overlays;
mod picker;
mod preferences;
mod settings;
mod theme;
mod ui;
mod views;

use rune::{App as RuneApp, AppSpec, Tx, WindowOptions};
use rune_ui::fonts;

use app::{App, Conn, Dialog, LAUNCH, Launch, MIN, View, WINDOW};

/// Flags of ours, translated into Rune's or kept for `App`. Returns Rune's argv.
fn parse(args: Vec<String>) -> (Launch, Vec<String>) {
    let mut launch = Launch::default();
    let mut rest = Vec::new();
    let (mut w, mut h) = (None, None);
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_owned(), Some(v.to_owned())),
            _ => (arg.clone(), None),
        };
        let value = |it: &mut std::vec::IntoIter<String>| inline.clone().or_else(|| it.next());
        match flag.as_str() {
            "--demo" => launch.demo = true,
            "--messy" => {
                launch.demo = true;
                launch.messy = true;
            }
            "--collapsed" => launch.collapsed = true,
            "--dark" => launch.dark = Some(true),
            "--light" => launch.dark = Some(false),
            "--theme" => {
                launch.direction = value(&mut it)
                    .as_deref()
                    .and_then(rune_ui::DirectionTheme::from_id)
            }
            "--daemon" => launch.daemon = value(&mut it),
            "--workspace" => launch.workspace = value(&mut it).as_deref().and_then(View::from_key),
            "--width" => w = value(&mut it).and_then(|v| v.parse::<f32>().ok()),
            "--height" => h = value(&mut it).and_then(|v| v.parse::<f32>().ok()),
            // A scene is a state of the fixture.
            "--scene" => {
                launch.demo = true;
                rest.push(flag);
                rest.extend(value(&mut it));
            }
            _ => rest.push(arg),
        }
    }
    if w.is_some() || h.is_some() {
        rest.push("--size".to_owned());
        rest.push(format!(
            "{}x{}",
            w.unwrap_or(WINDOW.0),
            h.unwrap_or(WINDOW.1)
        ));
    }
    (launch, rest)
}

fn scene_view(s: &mut App, view: View) {
    s.view = view;
    s.back.clear();
}

/// The engines workspace as a daemon answering `/api/engines` with `body` would leave it.
fn scene_engines(s: &mut App, body: &str) {
    scene_view(s, View::Engines);
    s.conn = Conn::Online {
        version: "2.0.0".into(),
    };
    s.data.engines = data::Engines {
        version: "2.0.0".into(),
        uptime_secs: 1_034,
        db: s.data.engines.db.clone(),
        ..data::Engines::default()
    };
    let body = serde_json::from_str(body).unwrap_or_default();
    client::fold_engines(&mut s.data, &body);
    // The fixture's running run stays only where the payload has trials for it to be running.
    if s.data.engines.rows.iter().all(|r| r.active == 0) {
        s.data.runs.retain(|r| !r.live());
        s.runs = views::runs::State::default();
        s.traj = views::trajectory::State::default();
        s.diff = views::diff::State::default();
        s.settle();
    }
    s.data.engines.active_runs = s.data.runs.iter().filter(|r| r.live()).count() as u64;
}

fn spec() -> AppSpec<App> {
    AppSpec {
        min_size: Some(MIN),
        scenes: &[
            ("runs", |s| scene_view(s, View::Runs)),
            ("run-info", |s| {
                scene_view(s, View::Runs);
                views::on_key(s, app::Press::Char('i'), &mut Tx::default());
            }),
            ("messy", |s| {
                s.load_fixture(demo::messy());
                scene_view(s, View::Runs);
            }),
            ("resume", |s| {
                scene_view(s, View::Runs);
                if let Some(i) = s.data.runs.iter().position(|r| {
                    matches!(
                        r.status,
                        tb_core::RunStatus::Cancelled | tb_core::RunStatus::Failed
                    )
                }) {
                    s.reveal_run(i);
                } else {
                    s.cancel_selected(&mut Tx::default());
                }
                s.resume_selected(&mut Tx::default());
            }),
            ("trajectory", |s| scene_view(s, View::Trajectory)),
            ("prompt", |s| {
                scene_view(s, View::Trajectory);
                if let Some(r) = s
                    .data
                    .runs
                    .iter()
                    .position(|run| run.mod_name == "dotagents" && !run.trials.is_empty())
                {
                    s.select_run(r);
                    s.traj.open(r, 0, false);
                }
                s.traj.tab = views::trajectory::Tab::Prompt;
            }),
            ("trajectory-task", |s| {
                scene_view(s, View::Trajectory);
                s.traj.step = 1;
                s.traj.expanded = true;
            }),
            ("trajectory-tool", |s| {
                scene_view(s, View::Trajectory);
                s.traj.step = 2;
                s.traj.expanded = true;
            }),
            ("verifier", |s| {
                scene_view(s, View::Trajectory);
                s.traj.tab = views::trajectory::Tab::Verifier;
            }),
            ("patch", |s| {
                scene_view(s, View::Trajectory);
                s.traj.tab = views::trajectory::Tab::Diff;
            }),
            ("logs", |s| {
                scene_view(s, View::Trajectory);
                s.traj.tab = views::trajectory::Tab::Logs;
            }),
            ("trajectory-details", |s| {
                scene_view(s, View::Trajectory);
                views::on_key(s, app::Press::Char('i'), &mut Tx::default());
            }),
            ("pareto", |s| scene_view(s, View::Pareto)),
            ("pareto-suite", |s| {
                scene_view(s, View::Pareto);
                views::pareto::scene(s, "suite");
            }),
            ("pareto-hidden", |s| {
                scene_view(s, View::Pareto);
                views::pareto::scene(s, "hidden");
            }),
            ("pareto-more", |s| {
                scene_view(s, View::Pareto);
                views::pareto::scene(s, "more");
            }),
            ("diff", |s| scene_view(s, View::Diff)),
            ("tasks", |s| scene_view(s, View::Tasks)),
            ("mine", |s| {
                scene_view(s, View::Tasks);
                s.tasks.show_miner();
            }),
            ("engines", |s| scene_view(s, View::Engines)),
            ("engines-probed", |s| {
                scene_view(s, View::Engines);
                let mut tx = Tx::default();
                views::on_key(s, app::Press::Enter, &mut tx);
            }),
            ("engines-probe-all", |s| {
                scene_view(s, View::Engines);
                let mut tx = Tx::default();
                views::on_key(s, app::Press::Char('p'), &mut tx);
            }),
            ("engines-docker", |s| {
                scene_view(s, View::Engines);
                s.engines.row = 1;
            }),
            ("engines-modal", |s| {
                scene_view(s, View::Engines);
                s.engines.row = 2;
            }),
            ("engines-ssh", |s| {
                scene_view(s, View::Engines);
                s.engines.row = 4;
            }),
            ("engines-online", |s| {
                scene_engines(s, include_str!("../fixtures/engines-telemetry.json"));
            }),
            ("engines-sparse", |s| {
                scene_engines(s, include_str!("../fixtures/engines-core.json"));
            }),
            ("engines-down", |s| {
                scene_engines(s, include_str!("../fixtures/engines-down.json"));
            }),
            ("palette", |s| s.ws.palette.open()),
            ("shortcuts", |s| {
                s.open_dialog(Dialog::Shortcuts);
            }),
            ("settings", |s| {
                s.open_dialog(Dialog::Settings);
            }),
            ("new-run-advanced", |s| {
                s.new_run.seed(&s.data);
                s.new_run.demo_matrix();
                s.open_dialog(Dialog::NewRun);
            }),
            ("new-run", |s| {
                s.new_run.seed(&s.data);
                s.open_dialog(Dialog::NewRun);
            }),
            ("new-run-frontier", |s| {
                s.new_run.seed(&s.data);
                s.new_run.toggle_pack("frontier");
                s.open_dialog(Dialog::NewRun);
            }),
            ("new-run-oracle", |s| {
                s.new_run.seed(&s.data);
                s.new_run.toggle_harness("oracle");
                s.new_run.set_engine("local-ns");
                s.open_dialog(Dialog::NewRun);
            }),
            ("new-run-task", |s| {
                scene_view(s, View::Tasks);
                let id = s
                    .data
                    .tasks
                    .get(5)
                    .map(|t| t.id.clone())
                    .unwrap_or_default();
                s.new_run.seed(&s.data);
                s.new_run.only_task(&id);
                s.new_run.set_mod(picker::CUSTOM_MOD);
                s.new_run.mod_path =
                    rune::TextEdit::new("~/Programming/dotagents?disable=skill:critique");
                s.open_dialog(Dialog::NewRun);
            }),
            ("new-run-filter", |s| {
                s.new_run.seed(&s.data);
                s.new_run.filter = rune::TextEdit::new("cache");
                s.new_run.set_mod("dotagents");
                s.open_dialog(Dialog::NewRun);
            }),
            ("search", |s| {
                scene_view(s, View::Trajectory);
                views::trajectory::scene_search(s, "fsync");
            }),
            ("live", |s| {
                scene_view(s, View::Trajectory);
                views::trajectory::scene_live(s);
            }),
            ("live-paused", |s| {
                scene_view(s, View::Trajectory);
                views::trajectory::scene_live(s);
                s.traj.follow = false;
                s.traj.step = 2;
            }),
            ("live-logs", |s| {
                scene_view(s, View::Trajectory);
                views::trajectory::scene_live(s);
                views::trajectory::scene_agent_output(s);
            }),
            ("cancel", |s| {
                scene_view(s, View::Runs);
                let mut tx = Tx::default();
                s.press_cancel(&mut tx);
            }),
            ("empty", |s| {
                s.data = data::Dataset::default();
                s.conn = Conn::Online {
                    version: "2.0.0".into(),
                };
                s.traj = views::trajectory::State::default();
            }),
            ("offline", |s| {
                s.conn = Conn::Offline {
                    attempt: 3,
                    error: "connection refused".into(),
                    retry_secs: 4.0,
                };
            }),
        ],
        fonts: theme::FONTS,
        families: fonts::FAMILIES,
        setup: Some(app::setup),
        poll: Some(app::poll),
        on_key: Some(app::on_key),
        ..AppSpec::new("tetrabench", WINDOW, App::new, app::view)
    }
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,tb_app=info")),
        )
        .init();
    let (launch, argv) = parse(std::env::args().skip(1).collect());
    let _ = LAUNCH.set(launch);
    rune::set_app_id("dev.tetraslam.tetrabench");
    RuneApp::new(spec())
        .prewarm_shaders(rune_ui::reactive_field::shaders())
        .args(argv)
        .window_options(WindowOptions::default().min_size(MIN).resizable(true))
        .run();
}

#[cfg(test)]
mod tests;
