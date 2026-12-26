//! Responsive workspace chrome. AppFrame owns the palette and toast stack.

use rune::{Cx, El, ScrollSpec, col, el, row};
use rune_ui::{AppFrame, ChordBar, ChordHint, NavItem, SidebarSection, lens};

use crate::app::*;
use crate::{commands, overlays, ui};

pub fn view(s: &App, cx: &mut Cx<App>) -> El {
    cx.press_on_return();
    s.win.set(cx.window_size());
    let p = s.ws.paint(cx);
    // Leave the shell textured, but give trace punctuation a quiet ground.
    let mut body = col()
        .key("body")
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .fill(crate::theme::work_surface(p));
    if let Some(banner) = banner(s, p) {
        body = body.child(banner).child(ui::hrule(p));
    }
    body = body
        .child(
            el().key(format!("view-{}", s.view.key()))
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(workspace(s, p)),
        )
        .child(hints(s, p));

    let form = s.nav_form();
    if form == NavForm::Rail {
        body = row()
            .key("railed")
            .w_full()
            .h_full()
            .min_h(0.0)
            .items_stretch()
            .child(rail(s, p))
            .child(ui::vrule(p).h(s.win.get().1).mt(-SHELL_TOP))
            .child(body.grow(1.0).shrink().w(0.0));
    }
    let title = format!("{} – tetrabench", s.view.title());
    let frame = AppFrame::new(title, s, lens!(App => ws), body)
        .fill_body(true)
        .header_idiomatic()
        .focus_return("nav-commands");
    let mut frame = match form {
        NavForm::Rail => frame.no_sidebar(),
        NavForm::Top => frame.nav_sections([compact_nav(s)]),
        NavForm::Sidebar | NavForm::Hidden => frame
            .sidebar_head(brand(s, p))
            .sidebar_content(
                col()
                    .key("destinations")
                    .role("list")
                    .focus_group()
                    .focus_follows()
                    .w_full()
                    .h_full()
                    .scroll(ScrollSpec::default())
                    .children(nav(s, p)),
            )
            .sidebar_foot(foot(s, p)),
    };
    let mut selected = None;
    if s.ws.palette.is_open() {
        let mut items = commands::items(s);
        selected = commands::selected(s, &mut items);
        frame = frame.commands(items, commands::run);
    }
    let mut root = frame
        .overlays(|p, layer| {
            if s.chord.active {
                ChordBar::new(
                    "g",
                    View::ALL
                        .into_iter()
                        .map(|v| {
                            ChordHint::new(v.chord().to_ascii_uppercase().to_string(), v.title())
                        })
                        .collect(),
                )
                .mount(p, layer);
            }
            if s.ws.layers.hit("dialog").is_some() {
                overlays::mount(s, p, layer);
            }
        })
        .build(cx);
    if s.ws.palette.is_open() {
        commands::style_palette(&mut root, p, selected.as_deref());
    }
    root
}

fn compact_nav(s: &App) -> SidebarSection {
    let mut tabs = SidebarSection::new("workspaces", "");
    for v in View::ALL {
        let title = match v {
            View::Runs => "Runs",
            View::Pareto => "Pareto",
            View::Tasks => "Tasks",
            _ => v.title(),
        };
        tabs = tabs.item(
            NavItem::new(format!("nav-{}", v.key()), v.icon(), title)
                .selected(s.view == v)
                .on_press(move |s: &mut App| s.go(v)),
        );
    }
    tabs
}
