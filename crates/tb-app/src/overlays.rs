//! What opens over the window: every key on one sheet, and the sheet a run is launched from.

mod studio;
use rune::{El, Key, KeyEvent, ScrollSpec, Tx, col, el, icon, row, text, text_input};
use rune_ui::color::mix_srgb;
use rune_ui::{
    Button, ButtonSize, ModalPanel, ModalSheet, ModalWidth, Paint, ScrimBounds, Segmented,
    ShortcutSheet, TextField, icons, interact, modal, ornament, surface,
};

use crate::app::{ATTEMPTS, App, Dialog};
use crate::data::TaskInfo;
use crate::picker::NewRun;
use crate::ui;

/// The new-run sheet's filter field, which has the keyboard when the sheet opens.
pub const FILTER_INPUT: &str = "new-run-filter-input";
/// The custom mod's path field.
pub const MOD_INPUT: &str = "new-run-mod-input";
/// The model filter, where a model is found or typed.
pub const MODEL_INPUT: &str = "new-run-model-filter-input";
/// The scrolling list of tasks in the new-run sheet.
pub const PICK_ROWS: &str = "new-run-tasks";
/// The scrolling list of models.
pub const MODEL_ROWS: &str = "new-run-models";
const PICK_H: f32 = 32.0;
/// The sheet is two columns wide: what to run, and what runs it.
const SHEET_W: f32 = 1120.0;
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
        Dialog::Shortcuts => shortcuts(p, s.win.get().0, s.keys_page),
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
    // Editors (notably tags and scrub numbers) otherwise consume Enter or
    // Escape before the window's shortcut handler sees the chord.
    let panel = panel.on_key_preview(|s: &mut App, ev, tx| {
        if ev.key == Key::Escape {
            s.close_dialog(tx);
            return true;
        }
        if s.dialog == Some(Dialog::NewRun)
            && ev.mods.alt
            && let Key::Text(t) = &ev.key
            && let Some(at) = t.parse::<usize>().ok().and_then(|n| n.checked_sub(1))
            && let Some(pack) = s.new_run.catalog.body.packs.get(at)
        {
            let id = pack.id.clone();
            s.new_run.toggle_pack(&id);
            return true;
        }
        if s.dialog == Some(Dialog::NewRun) && ev.key == Key::Enter && (ev.mods.ctrl || ev.mods.cmd)
        {
            if matches!(
                tx.focused(),
                Some("run-k-input" | "run-j-input" | "run-timeout-input")
            ) {
                // Commit the numeric draft before reading the launch spec.
                tx.send_key(Key::Enter.into());
                tx.send_key(ev.clone());
            } else {
                s.launch(tx);
            }
            return true;
        }
        false
    });
    ModalSheet::new("dialog", panel)
        .bounds(ScrimBounds::Window)
        // Closing a sheet always gives the keyboard back to the workspace.
        .on_close_tx(App::close_dialog)
        .mount(p, layer);
}

/// A key or chord, and what it does.
type Binding = (&'static [&'static str], &'static str);

/// Three pages, shared with the dispatch tests.
pub const SHORTCUTS: [&[(&str, &[Binding])]; 3] = [
    &[
        (
            "Workspaces",
            &[
                (&["1"], "Runs"),
                (&["2"], "Trajectory"),
                (&["3"], "Pareto"),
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
            "Move",
            &[
                (&["J"], "Down"),
                (&["K"], "Up"),
                (&["H"], "Left pane or attempt"),
                (&["L"], "Right pane or attempt"),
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
                (&["Ctrl", "B"], "Sidebar or icon rail"),
                (&[","], "Settings"),
                (&["T"], "Dark or light"),
                (&["["], "Prev theme outside 2 / 4"),
                (&["]"], "Next theme outside 2 / 4"),
                (&["?"], "This sheet"),
            ],
        ),
        (
            "Bench",
            &[
                (&["D"], "Compare on shared tasks"),
                (&["R"], "Refresh"),
                (&["N"], "New run"),
                (&["X"], "Cancel run, twice"),
                (&["Shift", "R"], "Resume stopped run, twice"),
            ],
        ),
        (
            "In the new-run sheet",
            &[
                (&["\u{2191}", "\u{2193}"], "Move between tasks or models"),
                (&["Space"], "Toggle task"),
                (&["\u{21b5}"], "Toggle, or add what is typed"),
                (&["Alt", "1\u{2013}9"], "Take a model pack"),
                (&["Ctrl", "\u{21b5}"], "Launch run"),
            ],
        ),
    ],
    &[
        (
            "Trajectory",
            &[
                (&["F"], "Follow a live trial"),
                (&["I"], "Toggle details"),
                (&["[", "]"], "Previous / next rollout"),
                (&["-", "="], "Prev, next attempt"),
                (&["Shift", "\u{2190}", "\u{2192}"], "Prev, next attempt"),
                (&["H", "L"], "Rollouts rail, trace"),
                (&["\u{2190}", "\u{2192}"], "Attempt, on the rail"),
                (&["1\u{2013}9"], "Pick attempt, on the rail"),
                (&["<", ">"], "Newer, older run"),
                (&["B"], "Rollouts rail"),
                (&["Tab"], "Next tab"),
                (&["O"], "Timeline options"),
            ],
        ),
        (
            "Reading",
            &[
                (&["P"], "Prompt"),
                (&["Shift", "C"], "Copy prompt"),
                (&["Shift", "V"], "Verifier"),
                (&["!"], "First error"),
                (&["E"], "Fold or expand all"),
                (&["↵"], "Step, diff or log detail"),
                (&["V"], "Trace filter or log → step"),
            ],
        ),
        (
            "Trace controls",
            &[
                (&["Z"], "Tool output threshold"),
                (&["W"], "Wrap lines"),
                (&["Y"], "Timestamps"),
                (&["Shift", "J"], "Page down"),
                (&["Shift", "K"], "Page up"),
                (&["{", "}"], "Diff files or log steps"),
                (&["U"], "Search rollouts"),
                (&["Shift", "F"], "Filter rollouts"),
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
    &[
        (
            "Tasks & Mine",
            &[
                (&["N"], "Run this task"),
                (&["O"], "Oracle check"),
                (&["I"], "Options"),
                (&["L"], "Focus actions"),
                (&["S"], "Copy command or draft path"),
                (&["Tab"], "Tasks or Mine"),
                (&["↵"], "Open failure or draft task"),
            ],
        ),
        (
            "Diff Lab",
            &[
                (&["A"], "Cycle baseline"),
                (&["B"], "Cycle candidate"),
                (&["Shift", "A"], "Previous baseline"),
                (&["Shift", "B"], "Previous candidate"),
                (&["Tab"], "Focus trace"),
                (&["S"], "Swap runs"),
                (&["O"], "Options"),
                (&["["], "Baseline trace"),
                (&["]"], "Candidate trace"),
            ],
        ),
        (
            "Pareto",
            &[
                (&["Space"], "Show or hide model"),
                (&["S"], "Next suite"),
                (&["Shift", "S"], "Previous suite"),
                (&["Y"], "Cycle Y axis"),
                (&["X"], "Cycle X axis"),
                (&["Shift", "L"], "Log or linear"),
                (&["O"], "More options"),
                (&["D"], "Diff vs neighbor"),
            ],
        ),
        (
            "Engines",
            &[
                (&["J", "K"], "Select engine"),
                (&["↵"], "Run live probe"),
                (&["P"], "Probe every engine"),
                (&["C"], "Copy smoke command"),
                (&["O"], "Polling options"),
            ],
        ),
        (
            "Runs",
            &[
                (&["I"], "Run info"),
                (&["Shift", "H"], "Include incomplete runs"),
            ],
        ),
        (
            "Run info",
            &[
                (&["C"], "Copy CLI"),
                (&["Y"], "Copy ID"),
                (&["M"], "Toggle matrix"),
            ],
        ),
        ("Matrix", &[(&["M"], "Cycle metric")]),
    ],
];

fn shortcuts(p: Paint, width: f32, page: usize) -> El {
    let mut sheet = ShortcutSheet::new("shortcuts-dialog", "Keyboard shortcuts")
        .close_button_tx(App::close_dialog);
    for &(title, bindings) in SHORTCUTS[page] {
        sheet = sheet.section(title, bindings);
    }
    fn fit(el: &mut El, width: f32, p: Paint, page: usize) {
        if el.key_ref() == Some("modal-body") {
            el.children.insert(
                0,
                row()
                    .center_y()
                    .gap(14.)
                    .px(p.m.row_px)
                    .child(
                        Segmented::new(
                            "keys-page",
                            &["General", "Trajectory", "Workspaces"],
                            Some(page),
                        )
                        .compact(true)
                        .label("Shortcut pages")
                        .on_pick(|s: &mut App, i, _| s.keys_page = i)
                        .build(p),
                    )
                    .child(ui::word(p, "h / l   change page", p.muted())),
            );
        }
        if el.key_ref() == Some("shortcut-columns") {
            let n = if width >= 1060. { 3 } else { 2 };
            let mut columns: Vec<_> = (0..n)
                .map(|_| {
                    col()
                        .grow(1.)
                        .flex_basis(0.)
                        .min_w(220.)
                        .gap(if n == 2 { 8. } else { 14. })
                })
                .collect();
            let mut heights = vec![0; n];
            for mut group in std::mem::take(&mut el.children) {
                let i = (0..n).min_by_key(|&i| heights[i]).unwrap();
                heights[i] += group.children.len() + 1;
                if n == 2 {
                    group = group.gap(0.);
                    for item in group.children.iter_mut().skip(1) {
                        *item = std::mem::replace(item, row()).min_h(19.);
                    }
                }
                columns[i].children.push(group.w_full());
            }
            el.children = columns;
        } else {
            for child in &mut el.children {
                fit(child, width, p, page);
            }
        }
    }
    let mut panel = sheet.build(p).max_w(SHEET_W);
    fit(&mut panel, width, p, page);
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

/// The arrows and Enter in the model list. `typing` is the model filter having the keyboard.
pub fn on_model_key(s: &mut App, ev: &KeyEvent, tx: &mut Tx, typing: bool) -> bool {
    if ev.mods.ctrl || ev.mods.cmd || ev.mods.alt {
        return false;
    }
    let by = match &ev.key {
        Key::Up => -1,
        Key::Down => 1,
        Key::Enter => {
            let taken = s.new_run.submit_model();
            // A typed model clears the field, which would otherwise drop the keyboard.
            if typing {
                tx.focus_when_shown(MODEL_INPUT, false);
            }
            return taken;
        }
        Key::Text(t) if t == " " && !typing => return s.new_run.submit_model(),
        _ => return false,
    };
    if let Some(id) = s.new_run.step_model(by) {
        tx.instant();
        tx.scroll_into_view_in(MODEL_ROWS, format!("model-{id}"));
    }
    true
}

/// How many task rows the sheet shows at once: fewer in a short window.
fn pick_rows(s: &App) -> usize {
    match s.win.get().1 {
        h if h < 680. => 4,
        h if h < 760. => 5,
        h if h < 860. => 7,
        _ => 8,
    }
}

/// How many model rows show at once.
fn model_rows(s: &App) -> usize {
    match s.win.get().1 {
        h if h < 680. => 3,
        h if h < 760. => 4,
        h if h < 860. => 5,
        _ => 6,
    }
}

/// A selector or a model, one click away. Lit when it is in the run.
fn chip(p: Paint, key: String, name: &str, note: Option<String>, on: bool) -> El {
    let label = match &note {
        Some(note) => format!("{name}, {note}"),
        None => name.to_owned(),
    };
    let c = interact::focus_ring(ui::tactile(row(), p), p, 0.)
        .focusable(true)
        .keyboard_focus_only()
        .focus_selected(on)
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
        .focus_group()
        .no_focus_follows()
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
    .child(interact::focus_ring(input, p, 0.))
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
            interact::focus_ring(col(), p, -2.)
                .key(PICK_ROWS)
                .focusable(true)
                .keyboard_focus_only()
                .on_key(|s: &mut App, ev, tx| on_list_key(s, ev, tx, false))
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

/// `4 tasks · systems-hard`: how many the run covers, and what was chosen to get there.
fn selection_pill(s: &App, p: Paint) -> El {
    let n = &s.new_run;
    let (count, more) = n.count(&s.data);
    let empty = n.targets().is_empty();
    let copy = if empty {
        "nothing selected".to_owned()
    } else {
        let tasks = match (count, more) {
            (0, true) => "tasks pending".to_owned(),
            (n, true) => format!("{n}+ tasks"),
            (1, false) => "1 task".to_owned(),
            (n, false) => format!("{n} tasks"),
        };
        let what = n.summary().replace('@', "");
        // "2 tasks selected" would only repeat the count.
        if what.ends_with(" selected") {
            tasks
        } else {
            format!("{tasks} \u{b7} {what}")
        }
    };
    row()
        .key("new-run-pill")
        .h(22.)
        .px(8.)
        .center_y()
        .radius(p.round(11.))
        .shrink()
        .min_w(0.)
        .border(
            p.spec.border_width.max(1.),
            mix_srgb(p.spec.border, p.faint(), 0.35),
        )
        .child(
            text(copy)
                .key("summary")
                .font(ui::fig(p, 11.5))
                .color(if empty { p.faint() } else { p.text() })
                .truncate()
                .min_w(0.)
                .shrink(),
        )
}

/// What to run: suites at a click, a filter, and the tasks to tick.
fn task_picker(s: &App, p: Paint) -> El {
    let n = &s.new_run;
    let mut head = row()
        .key("new-run-summary")
        .w_full()
        .h(26.)
        .gap(10.0)
        .center_y()
        .child(ui::eyebrow(p, "Tasks"))
        .child(selection_pill(s, p))
        .child(row().grow(1.0).min_w(0.0).child(ui::hrule(p)));
    if !n.targets().is_empty() {
        head = head.child(
            Button::new("Clear")
                .key("clear-targets")
                .tone(rune_ui::ButtonTone::Ghost)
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
        .gap(if studio::compact(s) { 8. } else { 10. })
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

/// The one quiet toggle everything rare sits behind.
fn more_toggle(s: &App, p: Paint) -> El {
    let n = &s.new_run;
    let applied = !n.advanced && n.has_advanced_options(&s.settings.defaults);
    let note = if applied {
        "options applied"
    } else if n.advanced {
        ""
    } else {
        "concurrency \u{b7} timeout \u{b7} name \u{b7} tags \u{b7} notify \u{b7} harness matrix \u{b7} mod ablation"
    };
    interact::focus_ring(ui::tactile(row(), p), p, 0.)
        .focusable(true)
        .keyboard_focus_only()
        .key("more-options")
        .role("button")
        .label("More options")
        .expanded(n.advanced)
        .w_full()
        .h(28.)
        .gap(10.)
        .center_y()
        .radius(p.round(4.))
        .on_press(|s: &mut App| s.new_run.advanced ^= true)
        .child(
            text(if n.advanced {
                "\u{2212} Fewer options"
            } else {
                "+ More options"
            })
            .font(ui::sans(p, 12.5, 500.))
            .color(p.text())
            .nowrap(),
        )
        .child(
            text(note)
                .key("more-note")
                .font(ui::fig(p, 11.))
                .color(if applied { p.text() } else { p.faint() })
                .truncate()
                .shrink()
                .min_w(0.),
        )
        .child(row().grow(1.0).min_w(0.0).child(ui::hrule(p)))
}

fn new_run(s: &App, p: Paint) -> El {
    let n = &s.new_run;
    let stacked = s.win.get().0 < SHEET_SPLIT_W;
    let (tasks, settings) = studio::panes(s, p);
    let panes = if stacked {
        col()
            .key("new-run-panes")
            .w_full()
            .gap(20.0)
            .child(tasks.w_full())
            .child(settings.w_full())
    } else {
        row()
            .key("new-run-panes")
            .w_full()
            .gap(32.0)
            .items_start()
            .child(tasks.grow(0.42).flex_basis(0.0).min_w(0.0))
            .child(settings.grow(0.58).flex_basis(0.0).min_w(0.0))
    };
    let mut fields = col()
        .key("new-run-fields")
        .w_full()
        .px(p.m.row_px)
        .gap(if studio::compact(s) { 6. } else { 12. })
        .child(panes)
        .child(more_toggle(s, p));
    if n.advanced {
        fields = fields.child(studio::more(s, p, stacked));
    }
    let total = n.trial_total(&s.data);
    let summary = if s.offline() {
        "Offline \u{b7} reconnect to launch".into()
    } else {
        n.trials(&s.data)
    };
    let mut lead = row()
        .key("launch-bar")
        .gap(12.)
        .center_y()
        .w_full()
        .child(
            text(summary)
                .key("trial-count")
                .font(ui::fig_strong(p, 13.))
                .color(p.text())
                .wrap()
                .min_w(0.)
                .grow(1.)
                .shrink(),
        )
        .child(
            Button::new("Cancel")
                .key("new-run-cancel")
                .shortcut_caps(&["Esc"])
                .on_press_tx(App::close_dialog)
                .build(p),
        );
    if !s.offline() {
        let label = match total {
            Some(1) => "Launch 1 trial".to_owned(),
            Some(n) if n > 0 => format!("Launch {} trials", ui::thousands(n as u64)),
            _ => "Launch".to_owned(),
        };
        lead = lead.child(ui::primary(
            p,
            Button::new(label)
                .key("new-run-launch")
                .shortcut_caps(&["Ctrl", "\u{21b5}"])
                .on_press_tx(|s: &mut App, tx: &mut Tx| s.launch(tx)),
        ));
    }
    ModalPanel::new(
        "new-run-dialog",
        if s.is_demo() {
            "New run \u{b7} demo only"
        } else {
            "New run"
        },
        ModalWidth::Wide,
    )
    .body(fields)
    .footer_lead(lead)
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

    fn press(rt: &mut Runtime<App>, key: Key) {
        rt.key(key.into());
        rt.frame(0.1);
    }

    fn tab_to(rt: &mut Runtime<App>, prefix: &str) {
        let mut seen = Vec::new();
        for _ in 0..36 {
            press(rt, Key::Tab);
            let key = rt.presented_focus_key().unwrap_or_default();
            if key.starts_with(prefix) {
                return;
            }
            seen.push(key.to_string());
        }
        panic!("missing {prefix} in {seen:?}");
    }

    #[test]
    fn keyboard_walks_the_run_sheet_and_launches_from_an_editor() {
        let mut rt = Runtime::new(
            App::demo(),
            crate::app::view,
            (960., 640.),
            Env::new(true, 1.),
        );
        rt.on_key = Some(crate::app::on_key);
        rt.frame(0.);
        press(&mut rt, Key::Text("n".into()));
        rt.frame(0.1);
        rt.settle_all();
        rt.frame(0.1);
        assert_eq!(rt.presented_focus_key(), Some(FILTER_INPUT));
        let mut back: KeyEvent = Key::Tab.into();
        back.mods.shift = true;
        rt.key(back);
        rt.frame(0.1);
        assert!(rt.presented_focus_key().unwrap().starts_with("suite-chip-"));
        press(&mut rt, Key::Home);
        press(&mut rt, Key::Enter);
        assert!(rt.state.new_run.all);
        press(&mut rt, Key::Tab);
        assert_eq!(rt.presented_focus_key(), Some(FILTER_INPUT));
        press(&mut rt, Key::Tab);
        assert_eq!(rt.presented_focus_key(), Some(PICK_ROWS));
        press(&mut rt, Key::Down);
        press(&mut rt, Key::Text(" ".into()));
        assert!(!rt.state.new_run.all);
        // Attempts: the presets answer the arrows, the figure takes a typed count.
        tab_to(&mut rt, "attempts-");
        press(&mut rt, Key::Right);
        assert_eq!(rt.state.new_run.spec().k, 3);
        // A pack is one key: four models across four families.
        tab_to(&mut rt, "pack-");
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.new_run.models.len(), 4);
        tab_to(&mut rt, "model-chip-");
        tab_to(&mut rt, MODEL_INPUT);
        for c in "flash".chars() {
            press(&mut rt, Key::Text(c.to_string()));
        }
        press(&mut rt, Key::Enter);
        assert!(
            rt.state
                .new_run
                .has_model("~deepseek/deepseek-flash-latest")
        );
        assert_eq!(rt.state.new_run.models.len(), 5);
        tab_to(&mut rt, "family-");
        tab_to(&mut rt, MODEL_ROWS);
        press(&mut rt, Key::Down);
        press(&mut rt, Key::Text(" ".into()));
        assert_eq!(rt.state.new_run.models.len(), 6);
        // Harness and engine: Tab in, arrows across, Enter to choose.
        tab_to(&mut rt, "run-harness-");
        press(&mut rt, Key::Right);
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.new_run.harness, "claude-code");
        tab_to(&mut rt, "run-engine-");
        press(&mut rt, Key::Home);
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.new_run.engine, "local-ns");
        tab_to(&mut rt, "run-mod-");
        tab_to(&mut rt, "more-options");
        press(&mut rt, Key::Enter);
        assert!(rt.state.new_run.advanced);
        tab_to(&mut rt, "auto-j");
        press(&mut rt, Key::Enter);
        assert!(rt.state.new_run.auto);
        tab_to(&mut rt, "run-name-input");
        // Alt and a digit takes a pack from anywhere in the sheet.
        let mut pack: KeyEvent = Key::Text("2".into()).into();
        pack.mods.alt = true;
        rt.key(pack);
        rt.frame(0.1);
        let fast = rt.state.new_run.catalog.body.packs[1].models.clone();
        assert_eq!(rt.state.new_run.models, fast);
        tab_to(&mut rt, "run-k");
        press(&mut rt, Key::Enter);
        press(&mut rt, Key::Text("7".into()));
        let mut launch: KeyEvent = Key::Enter.into();
        launch.mods.ctrl = true;
        rt.key(launch);
        rt.frame(0.1);
        assert_eq!(rt.state.new_run.spec().k, 7);
        assert!(rt.state.dialog.is_none());
        rt.settle_all();
        rt.frame(0.1);
        press(&mut rt, Key::Text(",".into()));
        assert_eq!(rt.state.dialog, Some(Dialog::Settings));
    }

    #[test]
    fn keyboard_walks_settings_including_conditional_controls() {
        let mut app = App::demo();
        app.fixture = false;
        app.conn = crate::app::Conn::Online {
            version: "test".into(),
        };
        let mut rt = Runtime::new(app, crate::app::view, (960., 640.), Env::new(true, 1.));
        rt.on_key = Some(crate::app::on_key);
        rt.frame(0.);
        press(&mut rt, Key::Text(",".into()));
        rt.settle_all();
        rt.frame(0.1);
        tab_to(&mut rt, "settings-direction");
        press(&mut rt, Key::Enter);
        press(&mut rt, Key::Home);
        press(&mut rt, Key::Right);
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.ws.theme, rune_ui::DirectionTheme::WarmPaper);
        tab_to(&mut rt, "switch");
        tab_to(&mut rt, "switch");
        tab_to(&mut rt, "settings-density-");
        tab_to(&mut rt, "settings-lines");
        for (key, n) in [(Key::End, 200), (Key::Home, 40)] {
            press(&mut rt, key);
            assert_eq!(rt.state.settings.defaults.preview_lines, n);
            assert_eq!(rt.state.traj.preview_lines, n);
        }
        tab_to(&mut rt, "switch");
        tab_to(&mut rt, "settings-axis-");
        tab_to(&mut rt, "settings-scale-");
        tab_to(&mut rt, "settings-engine-");
        tab_to(&mut rt, "settings-harness-");
        tab_to(&mut rt, "settings-model-input");
        tab_to(&mut rt, "settings-attempts");
        tab_to(&mut rt, "settings-concurrency");
        tab_to(&mut rt, "switch");
        press(&mut rt, Key::Text(" ".into()));
        assert!(rt.state.settings.defaults.timeout.is_some());
        tab_to(&mut rt, "settings-timeout");
        tab_to(&mut rt, "switch");
        tab_to(&mut rt, "settings-endpoint-input");
        tab_to(&mut rt, "settings-reconnect");
        tab_to(&mut rt, "settings-poll");
        press(&mut rt, Key::Enter);
        press(&mut rt, Key::Escape);
        assert!(rt.state.dialog.is_none());
        rt.settle_all();
        rt.frame(0.1);
        press(&mut rt, Key::Text("n".into()));
        assert_eq!(rt.state.dialog, Some(Dialog::NewRun));
    }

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
                    // The rare options are the one part of the sheet that may scroll.
                    let fits = advanced || top + height <= y + h;
                    assert!(
                        left >= x && top >= y && left + width <= x + w && fits,
                        "{size:?} {key} {:?} outside {:?}",
                        rect(key),
                        rect("modal-body")
                    );
                }
                if advanced {
                    rt.click("more-options");
                    rt.frame(0.1);
                    assert!(rt.elements().iter().any(|e| {
                        e.text
                            .as_deref()
                            .is_some_and(|t| t.contains("options applied"))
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
            for page in 0..SHORTCUTS.len() {
                rt.update(move |s, _| s.keys_page = page);
                rt.frame(0.1);
                rt.settle_all();
                rt.frame(0.1);
                let groups: Vec<_> = rt
                    .elements()
                    .into_iter()
                    .filter(|e| {
                        !e.exiting
                            && e.key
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
                for group in groups {
                    let [x, y, w, h] = group.rect;
                    assert!(
                        w >= 220. && x + w <= size.0 && y + h <= size.1 - 32.,
                        "page {page}: {:?} at {:?} does not fit {size:?}",
                        group.key,
                        group.rect
                    );
                }
            }
            rt.update(|s, tx| {
                s.close_dialog(tx);
                s.open_new_run(tx);
                s.new_run.demo_matrix();
            });
            rt.frame(0.1);
            rt.settle_all();
            rt.frame(0.1);
            for key in ["new-run-launch", "new-run-cancel", "trial-count"] {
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
