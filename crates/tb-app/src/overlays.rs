//! What opens over the window: every key on one sheet, and the sheet a run is launched from.

use rune::{El, Key, KeyEvent, ScrollSpec, Tx, col, el, icon, row, text, text_input};
use rune_ui::color::mix_srgb;
use rune_ui::{
    Button, ButtonSize, ModalPanel, ModalSheet, ModalWidth, Paint, ScrimBounds, Segmented,
    TextField, icons, interact, modal, ornament, surface,
};

use crate::app::{ATTEMPTS, App, Dialog, ENGINES, HARNESSES};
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
const SHEET_W: f32 = 1000.0;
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
        Dialog::Shortcuts => shortcuts(p, s.win.get().1 < 740.0),
        Dialog::NewRun => new_run(s, p),
    };
    ModalSheet::new("dialog", panel)
        .bounds(ScrimBounds::Window)
        // Closing a sheet always gives the keyboard back to the workspace.
        .on_close_tx(|s: &mut App, tx: &mut Tx| {
            s.dialog = None;
            tx.blur();
        })
        .shell(s.theme.shell())
        .sidebar(&s.sidebar)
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
                (&["T"], "Dark or light"),
                (&["["], "Previous direction"),
                (&["]"], "Next direction"),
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
                (&["D"], "Compare with last run"),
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
                (&["[", "]"], "Prev, next rollout"),
                (&[",", "."], "Prev, next attempt"),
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

fn shortcuts(p: Paint, compact: bool) -> El {
    let group_gap = if compact { 8.0 } else { 16.0 };
    let mut body = row()
        .key("shortcut-columns")
        .w_full()
        .px(p.m.row_px)
        .gap(24.0)
        .items_start();
    for (i, groups) in SHORTCUTS.iter().enumerate() {
        let mut column = col()
            .key(format!("column-{i}"))
            .grow(1.0)
            .flex_basis(0.0)
            .min_w(0.0);
        for (g, (title, keys)) in groups.iter().enumerate() {
            column = column.child(
                row()
                    .w_full()
                    .pt(if g == 0 { 0.0 } else { group_gap })
                    .pb(if compact { 2.0 } else { 6.0 })
                    .child(
                        ornament::section_label(p, &format!("label-{g}"), title, 3)
                            .grow(1.0)
                            .shrink()
                            .min_w(0.0),
                    ),
            );
            for (j, (caps, what)) in keys.iter().enumerate() {
                column = column.child(
                    row()
                        .key(format!("key-{g}-{j}"))
                        .w_full()
                        .h(if compact { 20.0 } else { 26.0 })
                        .gap(8.0)
                        .center_y()
                        .child(
                            text(*what)
                                .font(p.row_title())
                                .color(p.text())
                                .truncate()
                                .grow(1.0)
                                .shrink()
                                .min_w(0.0),
                        )
                        .child(ui::keys(p, "caps", caps)),
                );
            }
        }
        body = body.child(column);
    }
    ModalPanel::new("shortcuts-dialog", "Keys", ModalWidth::Wide)
        .close_button(|s: &mut App| s.dialog = None)
        .body(body)
        .build(p)
        .max_w(SHEET_W)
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
    if w < SHEET_SPLIT_W || h < 600.0 {
        4
    } else {
        let custom = !s.new_run.oracle() && MODS[s.new_run.mods] == "custom";
        if h < 720.0 {
            6
        } else {
            7 + usize::from(custom)
        }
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
                .nowrap(),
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
        .on_press(|s: &mut App| s.new_run.toggle_all()),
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
            .on_press(move |s: &mut App| {
                let App { new_run, data, .. } = s;
                new_run.toggle_suite(data, &name);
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
    let base = if under_keys {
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
    let head = row()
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
    col()
        .key("new-run-tasks-pane")
        .gap(14.0)
        .child(head)
        .child(suite_chips(s, p))
        .child(filter_field(s, p))
        .child(pick_list(s, p))
        .child(modal::field_error(p, "new-run-tasks-err", n.error))
}

/// How to run it: the model, the harness, the engine, the attempts and the mods.
fn run_settings(s: &App, p: Paint) -> El {
    let n = &s.new_run;
    let roomy = s.win.get().1 >= 720.0;
    let mut pane = col()
        .key("new-run-settings")
        .gap(if roomy { 22.0 } else { 14.0 });
    if !n.oracle() {
        let current = n.model.text.trim();
        let models = NewRun::model_choices(&s.data)
            .into_iter()
            .enumerate()
            .map(|(i, m)| {
                let on = m == current;
                let pick = m.clone();
                chip(p, format!("model-chip-{i}"), &m, None, on).on_press(move |s: &mut App| {
                    s.new_run.model = rune::TextEdit::new(&pick);
                })
            })
            .collect();
        pane = pane.child(
            col()
                .key("new-run-model-pane")
                .w_full()
                .gap(12.0)
                .child(
                    TextField::new("new-run-model", &n.model, |s: &mut App| {
                        &mut s.new_run.model
                    })
                    .label("Model")
                    .placeholder("provider/model")
                    .build(p),
                )
                .child(chips("model-chips", models)),
        );
    }
    pane = pane
        .child(choice(
            p,
            "new-run-harness",
            "Harness",
            Segmented::new("harness", &HARNESSES, Some(n.harness))
                .label("Harness")
                .compact(!roomy)
                .on_pick(|s: &mut App, i, _tx| s.new_run.harness = i)
                .build(p),
        ))
        .child(
            row()
                .key("new-run-where")
                .w_full()
                .gap(20.0)
                .items_start()
                .child(choice(
                    p,
                    "new-run-engine",
                    "Engine",
                    Segmented::new("engine", &ENGINES, Some(n.engine))
                        .label("Engine")
                        .compact(!roomy)
                        .on_pick(|s: &mut App, i, _tx| s.new_run.engine = i)
                        .build(p),
                ))
                .child(choice(
                    p,
                    "new-run-k",
                    "Attempts",
                    Segmented::new("attempts", &ATTEMPTS.map(|k| k.to_string()), Some(n.k))
                        .label("Attempts per task")
                        .compact(false)
                        .on_pick(|s: &mut App, i, _tx| s.new_run.k = i)
                        .build(p),
                )),
        );
    if !n.oracle() {
        let mut mods = col().key("new-run-mod-pane").w_full().gap(10.0).child(
            Segmented::new("mod", &MODS, Some(n.mods))
                .label("Mod stack")
                .compact(!roomy)
                .segment_help(1, crate::picker::DOTAGENTS)
                .segment_help(2, "A path, or a stack with ablations")
                .on_pick(|s: &mut App, i, tx| {
                    s.new_run.mods = i;
                    s.new_run.mod_error = None;
                    if MODS[i] == "custom" {
                        tx.focus_when_shown(MOD_INPUT, false);
                    }
                })
                .build(p),
        );
        if MODS[n.mods] == "custom" {
            mods = mods.child(
                TextField::new("new-run-mod", &n.mod_path, |s: &mut App| {
                    &mut s.new_run.mod_path
                })
                .placeholder("./mods/lean or ~/dotagents?disable=skill:critique")
                .error(n.mod_error)
                .build(p),
            );
        }
        pane = pane.child(choice(p, "new-run-mod-choice", "Mod", mods).w_full());
    }
    pane
}

/// The command the sheet stands for. It breaks between arguments, never inside one, and a flag
/// keeps its value.
fn command(p: Paint, n: &NewRun) -> El {
    let f = ui::fig(p, 11.5);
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
                    .children(parts),
            )
            .child(
                Button::new("Copy")
                    .key("new-run-copy")
                    .size(ButtonSize::Small)
                    .on_press_tx(|s: &mut App, tx: &mut Tx| {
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
    let (tasks, settings) = (task_picker(s, p), run_settings(s, p));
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
            .gap(40.0)
            .items_start()
            .child(tasks.grow(1.12).flex_basis(0.0).min_w(0.0))
            .child(settings.grow(1.0).flex_basis(0.0).min_w(0.0))
    };
    let fields = col()
        .key("new-run-fields")
        .w_full()
        .px(p.m.row_px)
        .gap(20.0)
        .child(panes)
        .child(command(p, n));
    let lead = row().key("new-run-keys").gap(14.0).center_y().children(
        [
            (&["\u{2191}", "\u{2193}"][..], "move"),
            (&["Space"][..], "toggle"),
            (&["Ctrl", "\u{21b5}"][..], "launch"),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (caps, what))| {
            row()
                .key(format!("k{i}"))
                .gap(5.0)
                .center_y()
                .child(ui::keys(p, "caps", caps))
                .child(text(what).font(p.meta()).color(p.muted()).nowrap())
        }),
    );
    ModalPanel::new("new-run-dialog", "New run", ModalWidth::Wide)
        .body(fields)
        .footer_lead(lead)
        .button(
            Button::new("Cancel")
                .key("new-run-cancel")
                .on_press_tx(|s: &mut App, tx: &mut Tx| {
                    s.dialog = None;
                    tx.blur();
                })
                .build(p),
        )
        .button(ui::primary(
            p,
            Button::new("Launch")
                .key("new-run-launch")
                .disabled(s.offline())
                .on_press_tx(|s: &mut App, tx: &mut Tx| s.launch(tx)),
        ))
        .build(p)
        .max_w(if stacked {
            ModalWidth::Wide.px()
        } else {
            SHEET_W
        })
}
