//! The command palette: every workspace, every run, and every action, by name.

use rune::{El, Tx, el};
use rune_ui::palette::row_key;
use rune_ui::{CommandPalette, Paint, PaletteItem, icons, ornament};

use crate::app::{App, Dialog, View};
use crate::ui;

/// Mounts the palette and dresses it as the rest of the instrument is: the leading bar on the
/// selected row, ruled capitals over each group, and a thumb where the list runs on.
pub fn mount(s: &App, p: Paint, layer: &mut Vec<El>) {
    let items = items(s);
    let hits = s.palette.hits(&items);
    let selected = s
        .palette
        .selected(hits.len())
        .and_then(|at| hits.get(at))
        .and_then(|hit| items.get(hit.item))
        .map(|item| row_key(&item.id));
    let mut mounted = Vec::new();
    CommandPalette::new(&s.palette, items, |s: &mut App| &mut s.palette, run)
        .placeholder("Go to a workspace, open a run, or run a command")
        .mount(p, &mut mounted);
    layer.extend(
        mounted
            .into_iter()
            .map(|e| dress(e, p, selected.as_deref())),
    );
}

fn dress(mut e: El, p: Paint, selected: Option<&str>) -> El {
    let key = e.key.as_deref().unwrap_or_default().to_owned();
    if let Some(group) = key.strip_prefix("palette-heading-") {
        e.children = vec![
            ornament::section_label(p, "group", group, 3)
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        ];
        return e;
    }
    if key == "esc-hint" {
        return ui::keys(p, "esc-hint", &["Esc"]);
    }
    if selected == Some(key.as_str()) {
        return p.corner(e, p.m.radii.sm).child(
            el().key("select-bar")
                .absolute(0.0, 0.0)
                .w(3.0)
                .h_full()
                .fill(p.accent())
                .inert()
                .a11y_hidden(),
        );
    }
    if key == "count" {
        return e.color(p.muted());
    }
    e.children = std::mem::take(&mut e.children)
        .into_iter()
        .map(|c| dress(c, p, selected))
        .collect();
    match key.as_str() {
        "palette-scroll" => ui::scroller(p, e),
        _ => e,
    }
}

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
            needs_tbd(PaletteItem::new(
                "cancel",
                "Cancel the selected run",
                "Bench",
            ))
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
        s.select_run(i.min(s.data.runs.len().saturating_sub(1)));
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
