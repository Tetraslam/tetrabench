//! The command palette: every workspace, every run, and every action, by name.

use crate::app::{App, Dialog, View};
use crate::ui;
use crate::views::runs::summary::title;
use rune::{El, Tx, el};
use rune_ui::{DirectionTheme, Paint, PaletteItem, icons};

pub fn selected(s: &App, items: &mut Vec<PaletteItem>) -> Option<String> {
    let palette = &s.ws.palette;
    let len = items.len();
    items.extend(s.ws.appearance_items());
    let hits = palette.hits(items);
    let key = palette
        .selected(hits.len())
        .and_then(|i| hits.get(i))
        .map(|hit| rune_ui::palette::row_key(&palette.active_items(items)[hit.item].id));
    items.truncate(len);
    key
}

/// AppFrame owns input, submenus and focus. Match the cockpit's selection rail.
pub fn style_palette(node: &mut El, p: Paint, selected: Option<&str>) {
    match node.key_ref() {
        Some("window") => {}
        Some("palette-scrim") => {
            *node = std::mem::replace(node, el()).fill(p.k.c.scrim);
        }
        Some("palette-scroll") => {
            // Decorate the existing rows before the scroll bar wraps this viewport.
            for child in &mut node.children {
                style_palette(child, p, selected);
            }
            *node = ui::scroller(p, std::mem::replace(node, el()));
        }
        Some(key) if Some(key) == selected => {
            *node = std::mem::replace(node, el()).radius(p.m.radii.sm).child(
                el().key("select-bar")
                    .absolute(0., 0.)
                    .h_full()
                    .w(3.)
                    .fill(p.accent())
                    .inert()
                    .a11y_hidden(),
            );
        }
        _ => {
            for child in &mut node.children {
                style_palette(child, p, selected);
            }
        }
    }
}

pub fn items(s: &App) -> Vec<PaletteItem> {
    let destinations = View::ALL.into_iter().map(|v| {
        let (digit, chord) = (
            v.digit().to_string(),
            v.chord().to_ascii_uppercase().to_string(),
        );
        PaletteItem::new(format!("go:{}", v.key()), v.title(), "Go to")
            .icon(v.icon())
            .keys(&[digit.as_str()])
            .aliases(&[format!("g {chord}").as_str(), v.key()])
    });
    let mut out = Vec::new();
    // Offline these stay listed, and say what they are waiting on.
    let needs_tbd = |item: PaletteItem| {
        if s.offline() {
            item.subtitle("needs tbd, which is offline")
        } else {
            item
        }
    };
    out.extend([
        needs_tbd(PaletteItem::new("new-run", "New run", "Bench"))
            .icon(&icons::PLUS)
            .keys(&["N"])
            .aliases(&["launch", "start", "tb run"]),
        PaletteItem::new("compare", "Compare runs on shared tasks", "Bench")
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
            needs_tbd(PaletteItem::new(
                "cancel",
                "Cancel the selected run",
                "Bench",
            ))
            .icon(&icons::POWER)
            .keys(&["X"])
            .aliases(&["stop", "kill"]),
        );
    } else if s.can_resume() {
        out.push(
            needs_tbd(
                PaletteItem::new("resume", "Resume the selected run", "Bench")
                    .keys(&["Shift", "R"])
                    .subtitle("Confirm in Runs to retry unfinished and failed trials"),
            )
            .aliases(&["retry", "restart"]),
        );
    }
    out.extend(destinations);
    out.extend([
        PaletteItem::new(
            "toggle-mode",
            if s.ws.is_dark() {
                "Switch to light"
            } else {
                "Switch to dark"
            },
            "Window",
        )
        .icon(if s.ws.is_dark() {
            &icons::SUN
        } else {
            &icons::MOON
        })
        .keys(&["T"])
        .aliases(&["dark", "light", "theme"]),
        PaletteItem::new("theme-next", "Next direction theme", "Window")
            .icon(&icons::PALETTE)
            .keys(&["]"])
            .subtitle(s.ws.theme.label()),
        PaletteItem::new("theme-prev", "Previous direction theme", "Window")
            .icon(&icons::PALETTE)
            .keys(&["["]),
        PaletteItem::new("theme-reset", "Back to Hardware Specimen", "Window")
            .icon(&icons::PALETTE),
        PaletteItem::new("settings", "Settings", "Window")
            .icon(&icons::SLIDERS)
            .keys(&[","])
            .aliases(&["preferences", "defaults", "connection"]),
        PaletteItem::new("sidebar", "Collapse or expand the sidebar", "Window")
            .icon(&icons::LAYOUT_LEFT)
            .keys(&["Ctrl", "B"]),
        PaletteItem::new("shortcuts", "Show every key", "Window")
            .icon(&icons::KEYBOARD)
            .keys(&["?"]),
        PaletteItem::new("demo", "Load the demo fixture", "Window").icon(&icons::BOOK),
    ]);
    out.extend(DirectionTheme::EXPERIMENTAL.iter().map(|t| {
        PaletteItem::new(format!("theme:{}", t.id()), t.label(), "Experimental")
            .icon(&icons::PALETTE)
    }));
    for r in &s.data.runs {
        let st = r.stats();
        out.push(
            PaletteItem::new(format!("run:{}", r.id), title(r), "Runs")
                .subtitle(format!(
                    "{} · {} · {} · {} · #{}",
                    r.status.as_str(),
                    ui::short_model(&r.model),
                    if r.live() {
                        format!("{}/{} done", st.scored, st.trials)
                    } else if st.scored > 0 {
                        format!("{}/{} passed", st.passed, st.scored)
                    } else {
                        "unscored".to_owned()
                    },
                    ui::usd(st.cost_usd),
                    ui::short_id(&r.id)
                ))
                .aliases(&[&r.id, &r.name, &r.model, &r.harness]),
        );
    }
    out
}

pub fn run(s: &mut App, id: &str, tx: &mut Tx) {
    if let Some(view) = id.strip_prefix("go:").and_then(View::from_key) {
        s.go(view);
        return;
    }
    if let Some(i) = id.strip_prefix("run:").and_then(|v| s.data.run_index(v)) {
        s.reveal_run(i);
        tx.scroll_into_view_in("rail-scroll", format!("run-{}", s.data.runs[i].id));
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
        "cancel" => {
            s.go(View::Runs);
            s.press_cancel(tx);
        }
        "resume" => {
            s.go(View::Runs);
            s.resume_selected(tx);
        }
        "toggle-mode" => {
            let next = !s.ws.is_dark();
            s.set_dark(next, tx);
        }
        "theme-next" => s.step_theme(1),
        "theme-prev" => s.step_theme(-1),
        "theme-reset" => s.ws.set_theme(crate::theme::DEFAULT),
        "sidebar" => s.ws.sidebar.toggle(),
        "shortcuts" => {
            s.open_dialog(Dialog::Shortcuts);
        }
        "settings" => {
            s.open_dialog(Dialog::Settings);
        }
        "demo" => {
            s.load_demo();
            s.toast(rune_ui::Toast::new("Demo fixture loaded"), tx);
        }
        _ => {}
    }
}
