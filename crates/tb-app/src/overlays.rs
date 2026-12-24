//! What opens over the window: every key on one sheet, and the sheet a run is launched from.

use rune::{El, Tx, col, row, text};
use rune_ui::{
    Button, ModalPanel, ModalSheet, ModalWidth, Paint, ScrimBounds, Segmented, TextField, ornament,
};

use crate::app::{ATTEMPTS, App, Dialog, ENGINES, HARNESSES};
use crate::ui;

pub fn mount(s: &App, p: Paint, layer: &mut Vec<El>) {
    let Some(dialog) = s.dialog else { return };
    let panel = match dialog {
        Dialog::Shortcuts => shortcuts(p),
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
            &[(&["O"], "Oracle check"), (&["S"], "Copy shell command")],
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
                (&["\u{21b5}"], "Open what is selected"),
                (&["Esc"], "Back or close"),
                (&["Tab"], "Next tab"),
                (&["/"], "Search or filter"),
            ],
        ),
        (
            "Window",
            &[
                (&["Ctrl", "K"], "Commands"),
                (&["Ctrl", "B"], "Hide the sidebar"),
                (&["T"], "Dark or light"),
                (&["["], "Previous direction"),
                (&["]"], "Next direction"),
                (&["?"], "This sheet"),
            ],
        ),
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
                (&[",", "."], "Prev, next attempt"),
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

fn shortcuts(p: Paint) -> El {
    let mut body = row()
        .key("shortcut-columns")
        .w_full()
        .px(p.m.row_px)
        .gap(32.0)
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
                    .pt(if g == 0 { 0.0 } else { 16.0 })
                    .pb(6.0)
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
                        .h(26.0)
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
}

fn choice(p: Paint, key: &str, label: &str, control: El) -> El {
    row()
        .key(key.to_owned())
        .w_full()
        .gap(12.0)
        .center_y()
        .child(row().w(72.0).child(ui::eyebrow(p, label)))
        .child(control)
}

fn new_run(s: &App, p: Paint) -> El {
    let n = &s.new_run;
    let oracle = HARNESSES[n.harness] == "oracle";
    let mut fields = col()
        .key("new-run-fields")
        .w_full()
        .px(p.m.row_px)
        .gap(14.0)
        .child(
            TextField::new("new-run-tasks", &n.tasks, |s: &mut App| {
                &mut s.new_run.tasks
            })
            .label("Tasks")
            .placeholder("@suite, tag:perf, or ./path/to/task")
            .error(n.error)
            .build(p),
        );
    if !oracle {
        fields = fields.child(
            TextField::new("new-run-model", &n.model, |s: &mut App| {
                &mut s.new_run.model
            })
            .label("Model")
            .placeholder("provider/model")
            .build(p),
        );
    }
    fields = fields
        .child(choice(
            p,
            "new-run-harness",
            "Harness",
            Segmented::new("harness", &HARNESSES, Some(n.harness))
                .label("Harness")
                .compact(true)
                .on_pick(|s: &mut App, i, _tx| s.new_run.harness = i)
                .build(p),
        ))
        .child(choice(
            p,
            "new-run-engine",
            "Engine",
            Segmented::new("engine", &ENGINES, Some(n.engine))
                .label("Engine")
                .compact(true)
                .on_pick(|s: &mut App, i, _tx| s.new_run.engine = i)
                .build(p),
        ))
        .child(choice(
            p,
            "new-run-k",
            "Attempts",
            Segmented::new("attempts", &ATTEMPTS.map(|k| format!("k={k}")), Some(n.k))
                .label("Attempts per task")
                .compact(true)
                .on_pick(|s: &mut App, i, _tx| s.new_run.k = i)
                .build(p),
        ))
        .child(ui::command(p, "new-run-command", &n.command()));
    ModalPanel::new("new-run-dialog", "New run", ModalWidth::Medium)
        .body(fields)
        .footer_lead(ui::keys(p, "launch-keys", &["Ctrl", "\u{21b5}"]))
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
}
