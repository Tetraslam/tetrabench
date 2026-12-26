//! What opens over the window: every key on one sheet, and the sheet a run is launched from.

mod studio;
use rune::{El, Key, KeyEvent, ScrollSpec, Tx, col, el, icon, row, text, text_input};
use rune_ui::color::mix_srgb;
use rune_ui::{
    Button, ButtonSize, ModalPanel, ModalSheet, ModalWidth, Paint, ScrimBounds, Segmented,
    ShortcutSheet, TextField, icons, interact, modal, ornament, surface,
};

use crate::app::{ATTEMPTS, App, Dialog, ENGINES};
use crate::data::TaskInfo;
use crate::picker::{MODS, NewRun};
use crate::ui;

/// The new-run sheet's filter field, which has the keyboard when the sheet opens.
pub const FILTER_INPUT: &str = "new-run-filter-input";
/// The custom mod's path field.
pub const MOD_INPUT: &str = "new-run-mod-input";
/// The scrolling list of tasks in the new-run sheet.
pub const PICK_ROWS: &str = "new-run-tasks";
const PICK_H: f32 = 32.0;
/// The sheet is two columns wide: what to run, and how.
const SHEET_W: f32 = 1080.0;
/// Under this window width the two columns stand one over the other.
const SHEET_SPLIT_W: f32 = 900.0;
const CHIP_H: f32 = 26.0;

/// A task's row in the new-run sheet's list.
pub fn pick_key(task: &str) -> String {
    format!("pick-{task}")
}

pub fn mount(s: &App, p: Paint, layer: &mut Vec<El>) {
    let Some(dialog) = s.dialog else { return };
    let panel = match dialog {
        Dialog::Shortcuts => shortcuts(p, s.win.get().0),
        Dialog::NewRun => new_run(s, p),
        Dialog::Settings => crate::settings::panel(s, p),
    };
    // The native modal fades overflow, but a persistent thumb also shows how
    // much remains below the fold when the footer is pinned.
    fn mark_scroll(p: Paint, node: &mut El) {
        if node.key_ref() == Some("modal-body") {
            *node = ui::scroller(p, std::mem::replace(node, col()));
        } else {
            for child in &mut node.children {
                mark_scroll(p, child);
            }
        }
    }
    let mut panel = panel;
    mark_scroll(p, &mut panel);
    ModalSheet::new("dialog", panel)
        .bounds(ScrimBounds::Window)
        // Closing a sheet always gives the keyboard back to the workspace.
        .on_close_tx(App::close_dialog)
        .mount(p, layer);
}

/// A key or chord, and what it does.
type Binding = (&'static [&'static str], &'static str);

/// Every key the cockpit answers to, in the three columns the sheet sets them in. The key
/// tests walk this table, so it cannot drift from what the keys do.
pub const SHORTCUTS: [&[(&str, &[Binding])]; 3] = [
    &[
        (
            "Workspaces",
            &[
                (&["1"], "Runs & Matrix"),
                (&["2"], "Trajectory"),
                (&["3"], "Pareto & Analytics"),
                (&["4"], "Diff Lab"),
                (&["5"], "Tasks & Mine"),
                (&["6"], "Engines"),
            ],
        ),
        (
            "Go to",
            &[
                (&["G", "R"], "Runs"),
                (&["G", "T"], "Trajectory"),
                (&["G", "P"], "Pareto"),
                (&["G", "D"], "Diff"),
                (&["G", "M"], "Tasks & Mine"),
                (&["G", "E"], "Engines"),
            ],
        ),
        (
            "Tasks & Mine",
            &[
                (&["N"], "Run this task"),
                (&["O"], "Oracle check"),
                (&["S"], "Copy shell command"),
            ],
        ),
        (
            "Diff Lab",
            &[
                (&["A"], "Cycle baseline"),
                (&["B"], "Cycle candidate"),
                (&["S"], "Swap runs"),
                (&["O"], "Candidate trace"),
                (&["Shift", "O"], "Baseline trace"),
            ],
        ),
    ],
    &[
        (
            "Move",
            &[
                (&["J"], "Down"),
                (&["K"], "Up"),
                (&["H"], "Left: run or pane"),
                (&["L"], "Right: run or pane"),
                (&["\u{21b5}"], "Open selection"),
                (&["Esc"], "Back or close"),
                (&["Tab"], "Next tab"),
                (&["/"], "Search or filter"),
            ],
        ),
        (
            "Window",
            &[
                (&["Ctrl", "K"], "Commands"),
                (&["Ctrl", "B"], "Toggle sidebar"),
                (&[","], "Settings"),
                (&["T"], "Dark or light"),
                (&["["], "Prev theme outside trace"),
                (&["]"], "Next theme outside trace"),
                (&["?"], "This sheet"),
            ],
        ),
        (
            "In the new-run sheet",
            &[
                (&["\u{2191}", "\u{2193}"], "Move between tasks"),
                (&["Space"], "Toggle task"),
                (&["\u{21b5}"], "Toggle task or add selector"),
                (&["Ctrl", "\u{21b5}"], "Launch run"),
            ],
        ),
        ("Pareto", &[(&["S"], "Log or linear cost")]),
    ],
    &[
        (
            "Bench",
            &[
                (&["D"], "Compare on shared tasks"),
                (&["R"], "Refresh"),
                (&["N"], "New run"),
                (&["X"], "Cancel run, twice"),
            ],
        ),
        (
            "Trajectory",
            &[
                (&["F"], "Follow a live trial"),
                (&["I"], "Toggle details"),
                (&["[", "]"], "Previous / next rollout"),
                (&["-", "="], "Prev, next attempt"),
                (&["<", ">"], "Newer, older run"),
                (&["B"], "Rollouts rail"),
            ],
        ),
        (
            "Typing a search",
            &[
                (&["\u{21b5}"], "Next or best match"),
                (&["Shift", "\u{21b5}"], "Previous match"),
                (&["Tab"], "To the results"),
                (&["\u{2193}"], "To the trace"),
            ],
        ),
        (
            "With a search on",
            &[
                (&["M"], "Next match"),
                (&["Shift", "M"], "Previous match"),
                (&["O"], "Results elsewhere"),
                (&["A"], "This run or all runs"),
            ],
        ),
    ],
];

fn shortcuts(p: Paint, width: f32) -> El {
    let mut sheet = ShortcutSheet::new("shortcuts-dialog", "Keyboard shortcuts")
        .close_button_tx(App::close_dialog);
    for groups in SHORTCUTS {
        for &(title, bindings) in groups {
            sheet = sheet.section(title, bindings);
        }
    }
    // ShortcutSheet's zero minimum shrinks all twelve groups onto one line.
    // Give its wrapping row a readable column width, keeping native keycaps.
    fn fit(el: &mut El, width: f32, p: Paint) {
        if el.key_ref() == Some("shortcut-columns") {
            // Keep related groups together instead of padding every row to the
            // height of its tallest group.
            if width >= 1060. {
                let mut groups = std::mem::take(&mut el.children).into_iter();
                for column in SHORTCUTS {
                    el.children.push(
                        col()
                            .grow(1.)
                            .flex_basis(0.)
                            .min_w(280.)
                            .gap(20.)
                            .children(groups.by_ref().take(column.len()).map(El::w_full)),
                    );
                }
                return;
            }
            *el = std::mem::replace(el, row()).gap(8.);
            for group in &mut el.children {
                *group = std::mem::replace(group, col()).min_w(((width - 128.) / 2.).max(224.));
                if width >= 960. {
                    let mut rows = std::mem::take(&mut group.children).into_iter();
                    if let Some(title) = rows.next() {
                        group.children.push(title.mb(2.));
                    }
                    while let Some(first) = rows.next() {
                        let mut pair = row().w_full().gap(16.);
                        for mut item in std::iter::once(first).chain(rows.next()) {
                            if let Some(description) = item.children.first_mut() {
                                *description = std::mem::replace(description, col())
                                    .font(ui::sans(p, 12., 400.));
                            }
                            pair = pair.child(item.min_h(19.).flex_basis(0.).grow(1.));
                        }
                        group.children.push(pair);
                    }
                }
            }
        } else {
            for child in &mut el.children {
                fit(child, width, p);
            }
        }
    }
    let mut panel = sheet.build(p).max_w(SHEET_W);
    fit(&mut panel, width, p);
    panel
}

/// The arrows, Space and Enter in the new-run sheet's task list. `typing` is the filter field
/// having the keyboard: there Space types wherever no task is showing to tick.
pub fn on_list_key(s: &mut App, ev: &KeyEvent, tx: &mut Tx, typing: bool) -> bool {
    if ev.mods.ctrl || ev.mods.cmd || ev.mods.alt {
        return false;
    }
    let by = match &ev.key {
        Key::Up => -1,
        Key::Down => 1,
        Key::Enter => {
            s.new_run.submit(&s.data);
            if typing {
                tx.focus_when_shown(FILTER_INPUT, false);
            }
            return true;
        }
        Key::Text(t) if t == " " => return s.new_run.toggle_cursor(&s.data) || !typing,
        _ => return false,
    };
    if let Some(id) = s.new_run.step(&s.data, by) {
        tx.instant();
        tx.scroll_into_view_in(PICK_ROWS, pick_key(&id));
    }
    true
}

/// How many task rows the sheet shows at once: fewer where the columns are stacked.
fn pick_rows(s: &App) -> usize {
    let (w, h) = s.win.get();
    if studio::compact(s) {
        2
    } else if w < SHEET_SPLIT_W || h < 680. || (s.new_run.advanced && h < 880.) {
        4
    } else if h < 740. || s.new_run.advanced {
        5
    } else {
        7
    }
}

/// A selector or a model, one click away. Lit when it is in the run.
fn chip(p: Paint, key: String, name: &str, note: Option<String>, on: bool) -> El {
    let label = match &note {
        Some(note) => format!("{name}, {note}"),
        None => name.to_owned(),
    };
    let c = ui::tactile(row(), p)
        .key(key)
        .role("button")
        .label(label)
        .checked(on)
        .h(CHIP_H)
        .px(8.0)
        .gap(6.0)
        .center_y()
        .radius(p.round(4.0))
        .border(
            p.spec.border_width.max(1.0),
            if on {
                p.accent().alpha(0.6)
            } else {
                mix_srgb(p.spec.border, p.faint(), 0.35)
            },
        )
        .child(
            text(name.to_owned())
                .font(ui::fig(p, 11.5))
                .color(if on { p.text() } else { p.muted() })
                .truncate()
                .min_w(0.)
                .shrink(),
        );
    let mut c = c.fill(if on {
        mix_srgb(p.spec.bg_card, p.accent(), 0.16)
    } else {
        surface::control_fill(p, false)
    });
    if let Some(note) = note {
        c = c.child(text(note).font(ui::fig(p, 11.0)).color(p.muted()).nowrap());
    }
    c
}

fn chips(key: &str, chips: Vec<El>) -> El {
    row()
        .key(key.to_owned())
        .w_full()
        .flex_wrap()
        .gap(8.0)
        .children(chips)
}

/// Fixed-height rows let the first checked task lead the viewport, not just
/// peek in at the bottom. Respect the active filter when locating it.
fn reveal_selection(s: &mut App, tx: &mut Tx) {
    let n = &mut s.new_run;
    n.reveal_selection = false;
    let shown = n.shown(&s.data);
    let first = shown.iter().position(|t| n.covers(t)).unwrap_or(0);
    n.cursor = shown
        .get(first)
        .filter(|_| first > 0 || n.cursor.is_some())
        .map(|t| t.id.clone());
    tx.scroll_to_instant(PICK_ROWS, 0., first as f32 * PICK_H);
}

/// `@all`, every discovered suite with its task count, and the selectors typed and kept.
fn suite_chips(s: &App, p: Paint) -> El {
    let n = &s.new_run;
    let mut out = vec![
        chip(
            p,
            "suite-chip-all".to_owned(),
            "@all",
            Some(s.data.tasks.len().to_string()),
            n.all,
        )
        .on_press(|s: &mut App, tx: &mut Tx| {
            s.new_run.toggle_all();
            reveal_selection(s, tx);
        }),
    ];
    for suite in s.data.suites() {
        let (inside, total) = n.suite_count(&s.data, suite);
        let whole = !n.all && n.suites.iter().any(|x| x == suite);
        // A suite with only some of its tasks ticked says how many.
        let note = if whole || n.all || inside == 0 {
            total.to_string()
        } else {
            format!("{inside}/{total}")
        };
        let name = suite.to_owned();
        out.push(
            chip(
                p,
                format!("suite-chip-{suite}"),
                &format!("@{suite}"),
                Some(note),
                whole,
            )
            .on_press(move |s: &mut App, tx: &mut Tx| {
                let App { new_run, data, .. } = s;
                new_run.toggle_suite(data, &name);
                reveal_selection(s, tx);
            }),
        );
    }
    for (i, custom) in n.custom.iter().enumerate() {
        out.push(
            chip(
                p,
                format!("custom-chip-{i}"),
                custom,
                Some("\u{d7}".to_owned()),
                true,
            )
            .help("Remove this selector")
            .on_press(move |s: &mut App| s.new_run.drop_custom(i)),
        );
    }
    chips("suite-chips", out)
}

fn filter_field(s: &App, p: Paint) -> El {
    let font = p.row_title();
    let input = surface::caret(text_input(&s.new_run.filter, font), p, font)
        .key(FILTER_INPUT)
        .single_line()
        .label("Filter tasks, or type a selector")
        .placeholder("Filter tasks or add @suite, tag:name, ./path", p.muted())
        .color(p.text())
        .grow(1.0)
        .min_w(0.0)
        .on_edit(|s: &mut App| &mut s.new_run.filter)
        .on_input_key(|s: &mut App, ev, tx| on_list_key(s, ev, tx, true));
    surface::control_field(
        row()
            .key("new-run-filter")
            .w_full()
            .h(34.0)
            .px(10.0)
            .gap(8.0)
            .center_y(),
        p,
        p.m.radii.md,
        false,
    )
    .child(icon(&icons::SEARCH, 13.0).color(p.muted()).a11y_hidden())
    .child(input)
}

/// The tick at the head of a task's row.
fn tick(p: Paint, on: bool) -> El {
    let b = el()
        .key("tick")
        .size(14.0, 14.0)
        .radius(p.round(3.0))
        .center()
        .a11y_hidden();
    if on {
        b.fill(p.accent()).child(
            icon(&icons::CHECK, 11.0)
                .color(p.spec.bg_card)
                .a11y_hidden(),
        )
    } else {
        b.border(1.0, p.faint())
    }
}

fn pick_row(p: Paint, n: &NewRun, t: &TaskInfo, under_keys: bool) -> El {
    let on = n.covers(t);
    let base = row()
        .key(pick_key(&t.id))
        .role("checkbox")
        .label(format!("{}, {}", t.id, t.suite))
        .checked(on)
        .w_full()
        .h(PICK_H)
        .px(9.0)
        .gap(9.0)
        .center_y()
        .press(p.k.c.pressed);
    let base = if under_keys && !on {
        base.border(1., p.accent().alpha(0.7))
    } else if under_keys {
        ornament::selected(base, p, 0.0)
    } else {
        interact::hover_row(base, p, 0.0)
    };
    let id = t.id.clone();
    base.on_press(move |s: &mut App| {
        let App { new_run, data, .. } = s;
        new_run.toggle_task(data, &id);
    })
    .child(tick(p, on))
    .child(
        text(t.id.clone())
            .font(if on {
                ui::fig_strong(p, 12.0)
            } else {
                ui::fig(p, 12.0)
            })
            .color(if on { p.text() } else { p.muted() })
            .truncate()
            .grow(1.0)
            .shrink()
            .min_w(0.0),
    )
    .child(
        row().w(104.0).child(
            text(t.suite.clone())
                .font(ui::fig(p, 11.0))
                .color(p.muted())
                .truncate(),
        ),
    )
    .child(
        row().w(44.0).justify_end().child(
            text(t.difficulty.clone())
                .font(ui::sans(p, 11.5, 400.0))
                .color(p.muted())
                .nowrap(),
        ),
    )
}

/// The discovered tasks the filter lets through, a few rows of them at a time.
fn pick_list(s: &App, p: Paint) -> El {
    let n = &s.new_run;
    let shown = n.shown(&s.data);
    let h = PICK_H * pick_rows(s) as f32;
    let body = if shown.is_empty() {
        let typed = n.typed();
        let copy = if !typed.is_empty() {
            format!("{} runs as typed. \u{21b5} keeps it.", typed.join(" "))
        } else if s.data.tasks.is_empty() {
            "No tasks discovered. Type @suite, tag: or ./path.".to_owned()
        } else {
            format!("No task matches \u{201c}{}\u{201d}.", n.filter.text.trim())
        };
        col().key("no-picks").w_full().h(h).px(16.0).center().child(
            text(copy)
                .font(ui::sans(p, 12.5, 400.0))
                .color(p.muted())
                .truncate(),
        )
    } else {
        let at = n.cursor_in(&shown);
        let rows = shown
            .iter()
            .enumerate()
            .map(|(i, t)| pick_row(p, n, t, i == at));
        ui::scroller(
            p,
            col()
                .key(PICK_ROWS)
                .role("list")
                .label("Tasks")
                .w_full()
                .h(h)
                .scroll(ScrollSpec::default())
                .on_layout_tx(|s: &mut App, _, tx| {
                    if s.new_run.reveal_selection {
                        reveal_selection(s, tx);
                    }
                })
                .child(col().key("rows").w_full().instant_changes().children(rows)),
        )
    };
    ui::well(p, col().key("new-run-list").w_full().child(body))
}

/// A choice under its engraved label.
fn choice(p: Paint, key: &str, label: &str, control: El) -> El {
    col()
        .key(key.to_owned())
        .gap(8.0)
        .child(ui::eyebrow(p, label))
        .child(control)
}

/// What to run: suites at a click, a filter, and the tasks to tick.
fn task_picker(s: &App, p: Paint) -> El {
    let n = &s.new_run;
    let (count, more) = n.count(&s.data);
    let total = s.data.tasks.len();
    let tally = match (total, more) {
        (0, _) => String::new(),
        (_, true) => format!("{count}+ of {total}"),
        (_, false) => format!("{count} of {total}"),
    };
    let mut head = row()
        .key("new-run-summary")
        .w_full()
        .gap(10.0)
        .center_y()
        .child(ui::eyebrow(p, "Tasks"))
        .child(
            text(n.summary())
                .key("summary")
                .font(ui::fig(p, 11.5))
                .color(if n.targets().is_empty() {
                    p.faint()
                } else {
                    p.text()
                })
                .truncate()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        )
        .child(
            text(tally)
                .key("tally")
                .font(ui::fig(p, 11.5))
                .color(p.muted())
                .nowrap(),
        );
    if !n.targets().is_empty() {
        head = head.child(
            Button::new("Clear")
                .key("clear-targets")
                .size(ButtonSize::Small)
                .on_press_tx(|s: &mut App, tx| {
                    s.new_run.clear();
                    reveal_selection(s, tx);
                    tx.focus_when_shown(FILTER_INPUT, false);
                })
                .build(p),
        );
    }
    col()
        .key("new-run-tasks-pane")
        .gap(if studio::compact(s) { 4. } else { 10. })
        .child(head)
        .child(suite_chips(s, p))
        .child(filter_field(s, p))
        .child(pick_list(s, p))
        .children(
            n.error
                .filter(|msg| *msg == crate::picker::NO_TARGET && n.targets().is_empty())
                .map(|msg| modal::field_error(p, "new-run-tasks-err", Some(msg))),
        )
}

/// The command the sheet stands for. It breaks between arguments, never inside one, and a flag
/// keeps its value.
fn command(p: Paint, n: &NewRun) -> El {
    let f = ui::fig(p, 11.5);
    if n.targets().is_empty() {
        return ui::well(
            p,
            row().key("new-run-command").w_full().px(12.).py(10.).child(
                text("Select tasks to preview the command.")
                    .font(p.row_title())
                    .color(p.muted()),
            ),
        );
    }
    let parts = n.command_parts().into_iter().enumerate().map(|(i, part)| {
        // A space's width after each, so a line never starts with one.
        row()
            .key(format!("part-{i}"))
            .pr(7.0)
            .shrink()
            .min_w(0.0)
            .child(
                text(part)
                    .font(f)
                    .color(p.text())
                    .wrap()
                    .shrink()
                    .min_w(0.0)
                    .selectable(true),
            )
    });
    ui::well(
        p,
        row()
            .key("new-run-command")
            .label(n.command())
            .w_full()
            .pl(12.0)
            .pr(6.0)
            .py(6.0)
            .gap(10.0)
            .center_y()
            .child(
                row()
                    .key("parts")
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .flex_wrap()
                    .max_h(68.)
                    .scroll(ScrollSpec::default())
                    .children(parts),
            )
            .child(
                Button::new("Copy CLI")
                    .key("new-run-copy")
                    .size(ButtonSize::Small)
                    .on_press_tx(|s: &mut App, tx: &mut Tx| {
                        if !s.new_run.check() {
                            tx.focus_when_shown(s.new_run.error_input(), false);
                            return;
                        }
                        let cmd = s.new_run.command();
                        s.copy(cmd, tx);
                    })
                    .build(p),
            ),
    )
}

fn new_run(s: &App, p: Paint) -> El {
    let n = &s.new_run;
    let stacked = s.win.get().0 < SHEET_SPLIT_W;
    let (tasks, settings) = studio::panes(s, p);
    let panes = if stacked {
        col()
            .key("new-run-panes")
            .w_full()
            .gap(24.0)
            .child(tasks.w_full())
            .child(settings.w_full())
    } else {
        row()
            .key("new-run-panes")
            .w_full()
            .gap(28.0)
            .items_start()
            .child(tasks.grow(1.).flex_basis(0.0).min_w(0.0))
            .child(settings.grow(1.0).flex_basis(0.0).min_w(0.0))
    };
    let fields = col()
        .key("new-run-fields")
        .w_full()
        .px(p.m.row_px)
        .child(panes);
    let summary = if s.offline() {
        "Offline · reconnect to launch".into()
    } else if !n.advanced && n.has_advanced_options(&s.settings.defaults) {
        format!("{} · advanced options applied", n.trials(&s.data))
    } else {
        n.trials(&s.data)
    };
    let mut lead = row()
        .key("new-run-mode")
        .gap(14.)
        .center_y()
        .shrink()
        .min_w(0.)
        .child(
            Segmented::new(
                "run-mode",
                &["Simple", "Advanced"],
                Some(usize::from(n.advanced)),
            )
            .compact(true)
            .label("Run controls")
            .on_pick(|s: &mut App, i, _| s.new_run.advanced = i == 1)
            .build(p),
        )
        .child(
            text(summary)
                .key("trial-count")
                .font(ui::fig_strong(p, 12.))
                .color(p.text())
                .wrap()
                .min_w(0.)
                .grow(1.)
                .shrink(),
        )
        .w_full()
        .child(
            Button::new("Cancel")
                .key("new-run-cancel")
                .on_press_tx(App::close_dialog)
                .build(p),
        );
    if !s.offline() {
        lead = lead.child(ui::primary(
            p,
            Button::new(if s.is_demo() { "Preview run" } else { "Launch" })
                .key("new-run-launch")
                .on_press_tx(|s: &mut App, tx: &mut Tx| s.launch(tx)),
        ));
    }
    let footer = col()
        .key("launch-bar")
        .w_full()
        .gap(10.)
        .child(command(p, n))
        .child(lead);
    ModalPanel::new(
        "new-run-dialog",
        if s.is_demo() {
            "New run · demo only"
        } else {
            "New run"
        },
        ModalWidth::Wide,
    )
    .body(fields)
    .footer_lead(footer)
    .build(p)
    .max_w(if stacked {
        ModalWidth::Wide.px()
    } else {
        SHEET_W
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    #[test]
    fn opening_and_switching_suites_reveal_the_first_checked_task() {
        let mut app = App::demo();
        let last = app.data.tasks.last().unwrap().id.clone();
        app.new_run.only_task(&last);
        let mut rt = Runtime::new(app, crate::app::view, (960., 640.), Env::new(true, 2.));
        rt.frame(0.);
        rt.update(|s, tx| s.open_new_run(tx));
        let check = |rt: &mut Runtime<App>| {
            rt.frame(0.1);
            rt.settle_all();
            rt.frame(0.1);
            let n = &rt.state.new_run;
            let id = &rt.state.data.tasks.iter().find(|t| n.covers(t)).unwrap().id;
            let all = rt.elements();
            let rect = |key: &str| {
                all.iter()
                    .find(|e| e.key.as_deref() == Some(key))
                    .unwrap()
                    .rect
            };
            let list = rect(PICK_ROWS);
            let row = rect(&pick_key(id));
            assert!(
                row[1] >= list[1] && row[1] + row[3] <= list[1] + list[3],
                "{id}: {row:?} outside {list:?}"
            );
        };
        check(&mut rt);
        rt.click("suite-chip-all");
        check(&mut rt);
        let suite = rt.state.data.suites().last().unwrap().to_string();
        rt.click(&format!("suite-chip-{suite}"));
        check(&mut rt);
    }

    #[test]
    fn settings_and_run_fields_fit_the_scroll_viewport() {
        for size in [(960., 640.), (1440., 900.)] {
            for (dialog, advanced) in [
                (Dialog::Settings, false),
                (Dialog::NewRun, false),
                (Dialog::NewRun, true),
            ] {
                let mut app = App::demo();
                if dialog == Dialog::Settings {
                    app.fixture = false;
                    app.conn = crate::app::Conn::Online {
                        version: "test".into(),
                    };
                }
                app.open_dialog(dialog);
                app.new_run.seed(&app.data);
                if advanced {
                    app.new_run.demo_matrix();
                }
                let mut rt = Runtime::new(app, crate::app::view, size, Env::new(true, 2.));
                rt.frame(0.);
                rt.settle_all();
                rt.frame(0.1);
                let elements = rt.elements();
                let rect = |key: &str| {
                    elements
                        .iter()
                        .find(|e| e.key.as_deref() == Some(key))
                        .unwrap()
                        .rect
                };
                let [x, y, w, h] = rect("modal-body");
                let keys: &[&str] = if dialog == Dialog::Settings {
                    &["display-settings", "run-settings"]
                } else {
                    &["new-run-fields"]
                };
                for key in keys {
                    let [left, top, width, height] = rect(key);
                    assert!(
                        left >= x && top >= y && left + width <= x + w && top + height <= y + h,
                        "{size:?} {key} {:?} outside {:?}",
                        rect(key),
                        rect("modal-body")
                    );
                }
                if advanced {
                    rt.click("run-mode-0");
                    rt.frame(0.1);
                    assert!(rt.elements().iter().any(|e| {
                        e.text
                            .as_deref()
                            .is_some_and(|t| t.contains("advanced options applied"))
                    }));
                    rt.settle_all();
                    rt.frame(0.1);
                    rt.click("clear-targets");
                    rt.frame(0.1);
                    assert!(rt.state.new_run.targets().is_empty());
                    assert!(rt.find("new-run-copy").is_none());
                }
            }
        }
    }

    #[test]
    fn shortcuts_wrap_and_the_matrix_footer_stays_visible() {
        for (size, columns) in [((1440., 900.), 3), ((960., 640.), 2)] {
            let mut rt = Runtime::new(App::demo(), crate::app::view, size, Env::new(true, 2.));
            rt.frame(0.);
            rt.update(|s, _| {
                s.open_dialog(Dialog::Shortcuts);
            });
            rt.frame(0.1);
            rt.settle_all();
            rt.frame(0.1);
            let groups: Vec<_> = rt
                .elements()
                .into_iter()
                .filter(|e| {
                    e.key
                        .as_deref()
                        .is_some_and(|k| k.starts_with("shortcut-group-"))
                })
                .collect();
            assert_eq!(
                groups
                    .iter()
                    .filter(|e| e.rect[1] == groups[0].rect[1])
                    .count(),
                columns
            );
            assert!(groups.iter().all(|e| e.rect[2] >= 220.
                && e.rect[0] + e.rect[2] <= size.0
                && e.rect[1] + e.rect[3] <= size.1));
            rt.update(|s, tx| {
                s.close_dialog(tx);
                s.open_new_run(tx);
                s.new_run.demo_matrix();
            });
            rt.frame(0.1);
            rt.settle_all();
            rt.frame(0.1);
            for key in [
                "new-run-command",
                "new-run-copy",
                "new-run-launch",
                "trial-count",
            ] {
                let rect = rt
                    .elements()
                    .into_iter()
                    .find(|e| e.key.as_deref() == Some(key))
                    .unwrap()
                    .rect;
                assert!(
                    rect[1] + rect[3] <= size.1 && rect[0] + rect[2] <= size.0,
                    "{key} {rect:?}"
                );
            }
            rt.click("remove-stack-0");
            rt.frame(0.1);
            assert_eq!(rt.state.new_run.spec().mods, ["none"]);
        }
    }
}
