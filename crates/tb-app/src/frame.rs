//! Responsive workspace chrome. AppFrame owns the palette and toast stack.

use rune::{Cx, El, Spring, Tx, col, el, icon, row, text};
use rune_ui::{
    AppFrame, ChordBar, ChordHint, NavItem, Paint, SidebarSection, icons, interact, lens,
};

use crate::app::*;
use crate::views::runs;
use crate::{commands, overlays, ui};

/// The sidebar's first row: the wordmark and the collapse button share its centre line, which
/// is also the centre line of the pane's own title beside it.
pub(crate) const HEAD_H: f32 = 52.0;
/// Air over that row, so its centre meets the pane header's under the shell's own.
const HEAD_TOP: f32 = SHELL_TOP + (ui::BAR_H - HEAD_H) / 2.0;
/// Where every sidebar glyph is centred, expanded or collapsed: the middle of the rail.
const AXIS: f32 = RAIL_W / 2.0;
const GLYPH: f32 = 16.0;
const NAV_ROW: f32 = 32.0;
/// The sidebar's glide between its two widths: mechanical, critically damped.
pub(crate) const SNAPPY: Spring = Spring::new(0.16, 0.0);

fn glide(p: Paint) -> Spring {
    if p.reduced_motion {
        Spring::NONE
    } else {
        SNAPPY
    }
}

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
    if form != NavForm::Top {
        let tall = s.win.get().1;
        body = row()
            .key("railed")
            .w_full()
            .h_full()
            .min_h(0.0)
            .items_stretch()
            .child(side(s, p))
            .child(
                el().key("side-rule")
                    .w(1.0)
                    .h(tall)
                    .mt(-SHELL_TOP)
                    .fill(p.spec.border)
                    .motion(glide(p))
                    .a11y_hidden(),
            )
            .child(body.grow(1.0).shrink().w(0.0).motion(glide(p)));
    }
    let title = format!("{} – tetrabench", s.view.title());
    let frame = AppFrame::new(title, s, lens!(App => ws), body)
        .fill_body(true)
        .header_idiomatic()
        .focus_return("nav-commands");
    // The desktop sidebar is ours, in both of its widths: the shell never adds one of its
    // own, nor a toggle floating over the pane.
    let mut frame = match form {
        NavForm::Top => frame.nav_sections([compact_nav(s)]),
        NavForm::Rail | NavForm::Sidebar => frame.no_sidebar(),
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

/// One sidebar row: its glyph on the rail's axis whatever the width, then whatever names it.
fn side_row(p: Paint, key: String, open: bool, h: f32, glyph: El) -> El {
    let base = row()
        .key(key)
        .role("button")
        .h(h)
        .pl(AXIS - GLYPH / 2.0)
        .gap(12.0)
        .center_y();
    let base = if open {
        base.w_full().pr(14.0)
    } else {
        base.w(RAIL_W)
    };
    ui::tactile(base, p).child(row().size(GLYPH, GLYPH).center().child(glyph))
}

/// A row's name and its key, which only the open sidebar has room for.
fn named(p: Paint, row: El, open: bool, name: &str, cap: &str, strong: bool) -> El {
    if !open {
        return row.help(if cap.is_empty() {
            name.to_owned()
        } else {
            format!("{name}  {cap}")
        });
    }
    row.child(
        text(name.to_owned())
            .grow(1.0)
            .min_w(0.0)
            .truncate()
            .font(if strong { p.strong() } else { p.row_title() })
            .color(if strong { p.text() } else { p.muted() }),
    )
    .child(
        text(cap.to_owned())
            .font(ui::fig(p, 11.0))
            .color(p.faint())
            .nowrap(),
    )
}

/// Collapses the sidebar to its rail, or opens the rail out.
fn toggle(s: &App, p: Paint, open: bool) -> El {
    let said = if open {
        "Collapse sidebar"
    } else {
        "Expand sidebar"
    };
    interact::focus_ring(
        ui::tactile(row(), p)
            .key("sidebar-toggle")
            .role("button")
            .label(said)
            .help(format!("{said}  Ctrl+B"))
            .expanded(open)
            .size(28.0, 28.0)
            .radius(p.round(4.0))
            .center()
            .focusable(true)
            .on_press(|s: &mut App| s.ws.sidebar.toggle()),
        p,
        0.0,
    )
    .child(
        icon(&icons::LAYOUT_LEFT, GLYPH)
            .color(if s.ws.sidebar.open == open {
                p.muted()
            } else {
                p.text()
            })
            .a11y_hidden(),
    )
}

/// The wordmark and what this window is reading, with the collapse button on the same line;
/// drawn in, that line holds the button alone.
fn head(s: &App, p: Paint, open: bool) -> El {
    let (dot, line) = conn_mark(s, p);
    let head = row().key("side-head").h(HEAD_H).center_y();
    if !open {
        return head.w(RAIL_W).center().child(toggle(s, p, open));
    }
    head.w_full()
        .pl(AXIS - 10.0)
        .pr(10.0)
        .gap(10.0)
        .child(mark(p))
        .child(
            col()
                .key("brand")
                .grow(1.0)
                .min_w(0.0)
                .child(
                    text("tetrabench")
                        .font(ui::title(p, 14.0))
                        .color(p.text())
                        .truncate(),
                )
                .child(
                    row().key("conn").gap(6.0).center_y().child(dot).child(
                        text(line)
                            .font(ui::fig(p, 10.5))
                            .color(p.muted())
                            .truncate(),
                    ),
                ),
        )
        .child(toggle(s, p, open))
}

/// The desktop navigation in either of its widths. It is never put away: collapsed, it is a
/// rail of the same rows with their glyphs where they were.
fn side(s: &App, p: Paint) -> El {
    let open = s.nav_form() == NavForm::Sidebar;
    let (w, tall) = (s.nav_w(), s.win.get().1);
    let mut nav = col()
        .key("destinations")
        .role("list")
        .focus_group()
        .focus_follows()
        .w_full();
    for v in View::ALL {
        let active = s.view == v;
        let glyph = icon(v.icon(), GLYPH)
            .color(if active { p.accent() } else { p.muted() })
            .a11y_hidden();
        let item = side_row(p, format!("nav-{}", v.key()), open, NAV_ROW, glyph)
            .label(v.title())
            .a11y_selected(active)
            .focusable(true)
            .focus_selected(active)
            .on_press(move |s: &mut App, tx: &mut Tx| {
                tx.blur();
                s.go(v);
            });
        let item = named(
            p,
            interact::focus_ring(item, p, 0.0),
            open,
            v.title(),
            &v.digit().to_string(),
            active,
        );
        // The open workspace: a short bar on the leading edge, in both widths.
        nav = nav.child(item.children(active.then(|| {
            el().key("nav-mark")
                .absolute(0.0, (NAV_ROW - 16.0) / 2.0)
                .size(2.0, 16.0)
                .fill(p.accent())
                .inert()
                .a11y_hidden()
        })));
    }
    let live: Vec<(usize, &crate::data::Run)> = s
        .data
        .runs
        .iter()
        .enumerate()
        .filter(|(_, r)| r.live())
        .collect();
    let mut running = col().key("side-live").w_full();
    if !live.is_empty() {
        let stale = s.offline();
        running = running.child(if open {
            row()
                .key("group-live")
                .w_full()
                .h(30.0)
                .pl(AXIS - GLYPH / 2.0)
                .pb(5.0)
                .items_end()
                .child(ui::eyebrow(
                    p,
                    if stale { "Was running" } else { "Running" },
                ))
        } else {
            row()
                .key("group-live")
                .w(RAIL_W)
                .h(17.0)
                .center()
                .child(el().w(GLYPH).h(1.0).fill(p.spec.border).a11y_hidden())
        });
        for (i, r) in live {
            let st = r.stats();
            let name = if r.model.is_empty() {
                r.name.as_str()
            } else {
                ui::short_model(&r.model)
            };
            let count = format!("{}/{}", st.scored, st.trials);
            let item = side_row(
                p,
                format!("live-{}", r.id),
                open,
                28.0,
                ui::run_dot(p, stale, 6.0),
            )
            .label(format!("Open {}", r.name))
            .on_press(move |s: &mut App| {
                s.reveal_run(i);
            });
            running = running.child(if open {
                item.child(
                    text(name.to_owned())
                        .font(p.row_title())
                        .color(p.muted())
                        .truncate()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                )
                .child(text(count).font(ui::fig(p, 11.0)).color(p.muted()).nowrap())
            } else {
                item.help(format!("{}  {count}", runs::summary::title(r)))
            });
        }
    }
    let foot_glyph = |g: &'static rune::Icon| icon(g, GLYPH).color(p.muted()).a11y_hidden();
    let settings = side_row(
        p,
        "nav-settings".to_owned(),
        open,
        30.0,
        foot_glyph(&icons::SLIDERS),
    )
    .label("Settings")
    .on_press(|s: &mut App| {
        s.open_dialog(Dialog::Settings);
    });
    let theme = side_row(
        p,
        "theme-toggle".to_owned(),
        open,
        30.0,
        foot_glyph(theme_icon(s)),
    )
    .label(theme_action(s))
    .on_press(toggle_dark);
    let foot = col()
        .key("appearance-footer")
        .w_full()
        .child(named(p, settings, open, "Settings", ",", false))
        .child(named(p, theme, open, theme_action(s), "t", false));
    let inner = col()
        .key("side-inner")
        .absolute(0.0, 0.0)
        .w(w)
        .h(tall)
        .pt(HEAD_TOP)
        .pb(10.0)
        .child(head(s, p, open))
        .child(el().h(6.0))
        .child(nav)
        .child(running)
        .child(el().grow(1.0))
        .child(foot);
    // The width glides; the rows are already at the width it is going to, so nothing in
    // them reflows on the way and the pane's edge is all that moves.
    el().key("sidebar")
        .role("navigation")
        .label(if open { "Sidebar" } else { "Icon rail" })
        .mt(-SHELL_TOP)
        .w(w)
        .h(tall)
        .motion(glide(p))
        .fill(p.spec.bg_sidebar)
        .clip_rounded(0.0)
        .child(inner.instant_changes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_glide_is_snappy_and_a_cut_under_reduced_motion() {
        let p = crate::theme::instrument(true, rune_ui::Density::Compact, 1.0);
        assert_eq!(glide(p), SNAPPY);
        assert_eq!(glide(p.with_reduced_motion(true)), Spring::NONE);
    }

    #[test]
    fn the_sidebar_head_is_centred_on_the_pane_headers_line() {
        assert_eq!(HEAD_TOP + HEAD_H / 2.0, SHELL_TOP + ui::BAR_H / 2.0);
    }
}
