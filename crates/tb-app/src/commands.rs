//! The command palette: every workspace, every run, and every action, by name.

use rune::Tx;
use rune_ui::{PaletteItem, icons};

use crate::app::{App, Dialog, View};
use crate::ui;

pub fn items(s: &App) -> Vec<PaletteItem> {
    let mut out: Vec<PaletteItem> = View::ALL
        .into_iter()
        .map(|v| {
            let (digit, chord) = (
                v.digit().to_string(),
                v.chord().to_ascii_uppercase().to_string(),
            );
            PaletteItem::new(format!("go:{}", v.key()), v.title(), "Go to")
                .icon(v.icon())
                .keys(&[digit.as_str()])
                .aliases(&[format!("g {chord}").as_str(), v.key()])
        })
        .collect();
    out.extend([
        PaletteItem::new("new-run", "New run", "Bench")
            .icon(&icons::PLUS)
            .keys(&["N"])
            .aliases(&["launch", "start", "tb run"]),
        PaletteItem::new("compare", "Compare with the previous run", "Bench")
            .icon(&icons::LAYOUT_RIGHT)
            .keys(&["D"])
            .aliases(&["diff", "regression"]),
        PaletteItem::new("refresh", "Refresh", "Bench")
            .icon(&icons::REFRESH)
            .keys(&["R"])
            .aliases(&["reload", "reconnect"]),
        PaletteItem::new("search", "Search this trajectory", "Bench")
            .icon(&icons::SEARCH)
            .keys(&["/"])
            .aliases(&["find", "fts"]),
        PaletteItem::new("mine", "Mine opencode.db for tasks", "Bench")
            .icon(&icons::SPARKLES)
            .aliases(&["sessions", "draft"]),
    ]);
    if s.data.runs.get(s.runs.run).is_some_and(|r| r.live()) {
        out.push(
            PaletteItem::new("cancel", "Cancel the selected run", "Bench")
                .icon(&icons::POWER)
                .keys(&["X"])
                .aliases(&["stop", "kill"]),
        );
    }
    out.extend([
        PaletteItem::new(
            "appearance",
            if s.dark {
                "Switch to light"
            } else {
                "Switch to dark"
            },
            "Window",
        )
        .icon(if s.dark { &icons::SUN } else { &icons::MOON })
        .keys(&["T"])
        .aliases(&["dark", "light", "theme"]),
        PaletteItem::new("theme-next", "Next direction theme", "Window")
            .icon(&icons::PALETTE)
            .keys(&["]"])
            .subtitle(s.theme.label()),
        PaletteItem::new("theme-prev", "Previous direction theme", "Window")
            .icon(&icons::PALETTE)
            .keys(&["["]),
        PaletteItem::new(
            "theme-reset",
            "Back to the Bench Instrument theme",
            "Window",
        )
        .icon(&icons::PALETTE),
        PaletteItem::new("sidebar", "Hide or show the sidebar", "Window")
            .icon(&icons::LAYOUT_LEFT)
            .keys(&["Ctrl", "B"]),
        PaletteItem::new("shortcuts", "Show every key", "Window")
            .icon(&icons::KEYBOARD)
            .keys(&["?"]),
        PaletteItem::new("demo", "Load the demo fixture", "Window").icon(&icons::BOOK),
    ]);
    for (i, r) in s.data.runs.iter().enumerate() {
        let st = r.stats();
        out.push(
            PaletteItem::new(format!("run:{i}"), format!("{}  {}", r.id, r.name), "Runs")
                .subtitle(format!(
                    "{} · {} · {}/{} · {}",
                    r.model,
                    r.harness,
                    st.passed,
                    st.scored,
                    ui::usd(st.cost_usd)
                ))
                .aliases(&[r.model.as_str(), r.harness.as_str()]),
        );
    }
    out
}

pub fn run(s: &mut App, id: &str, tx: &mut Tx) {
    if let Some(view) = id.strip_prefix("go:").and_then(View::from_key) {
        s.go(view);
        return;
    }
    if let Some(i) = id
        .strip_prefix("run:")
        .and_then(|v| v.parse::<usize>().ok())
    {
        s.runs.run = i.min(s.data.runs.len().saturating_sub(1));
        s.go(View::Runs);
        return;
    }
    match id {
        "new-run" => s.open_new_run(tx),
        "compare" => s.compare_previous(tx),
        "refresh" => s.refresh(tx),
        "search" => {
            s.go(View::Trajectory);
            crate::views::on_key(s, crate::app::Press::Char('/'), tx);
        }
        "mine" => {
            s.go(View::Tasks);
            s.tasks.show_miner();
        }
        "cancel" => s.press_cancel(tx),
        "appearance" => {
            let next = !s.dark;
            s.set_dark(next, tx);
        }
        "theme-next" => s.step_theme(1),
        "theme-prev" => s.step_theme(-1),
        "theme-reset" => s.theme = crate::theme::BenchTheme::Instrument,
        "sidebar" => s.sidebar.toggle(),
        "shortcuts" => s.dialog = Some(Dialog::Shortcuts),
        "demo" => {
            s.load_demo();
            s.toast(rune_ui::Toast::new("Demo fixture loaded"), tx);
        }
        _ => {}
    }
}
