use super::*;
use crate::app::HARNESSES;
use crate::picker::DOTAGENTS;

pub(super) fn compact(s: &App) -> bool {
    s.new_run.advanced && s.win.get().1 < 810.
}

pub(super) fn panes(s: &App, p: Paint) -> (El, El) {
    let n = &s.new_run;
    let gap = if compact(s) {
        4.
    } else if s.win.get().1 < 720. {
        10.
    } else {
        16.
    };
    let mut tasks = col()
        .key("targets")
        .gap(gap)
        .child(task_picker(s, p).w_full())
        .child(attempts(n, p));
    let mut settings = col().key("new-run-settings").gap(gap);
    if n.takes_model() {
        settings = settings.child(models(s, p));
    }
    let harnesses = HARNESSES
        .iter()
        .enumerate()
        .map(|(i, &name)| {
            chip(
                p,
                format!("harness-{i}"),
                name,
                None,
                n.harnesses().any(|h| h == i),
            )
            .on_press(move |s: &mut App| s.new_run.toggle_harness(i))
        })
        .collect();
    let engines = ENGINES
        .iter()
        .enumerate()
        .map(|(i, e)| {
            chip(p, format!("engine-{i}"), e, None, n.engine == i)
                .on_press(move |s: &mut App| s.new_run.engine = i)
        })
        .collect();
    settings = settings
        .child(
            choice(
                p,
                "new-run-harness",
                if n.advanced {
                    "Harnesses · select one or more"
                } else {
                    "Harness"
                },
                chips("harness", harnesses),
            )
            .w_full(),
        )
        .child(choice(p, "new-run-engine", "Engine", chips("engine", engines)).w_full());
    if n.harnesses().any(|i| HARNESSES[i] == "custom") {
        settings = settings.child(
            text("Custom runs use the command in tbd’s [harnesses.custom] args.")
                .font(p.meta())
                .color(p.muted())
                .wrap(),
        );
    }
    if n.takes_model() {
        settings = settings.child(mods(n, p, compact(s)));
    } else if n.harnesses().any(|i| HARNESSES[i] == "oracle") {
        settings = settings.child(
            text("Oracle runs the task’s reference solution without a model or mods.")
                .font(p.meta())
                .color(p.muted())
                .wrap(),
        );
    }
    if n.advanced {
        tasks = tasks
            .child(limits(n, p, compact(s)))
            .child(metadata(n, p, compact(s)));
    }
    (tasks, settings)
}

fn attempts(n: &NewRun, p: Paint) -> El {
    let value = n.k.value().round() as u32;
    row()
        .key("new-run-k")
        .center_y()
        .gap(10.)
        .w_full()
        .flex_wrap()
        .child(ui::eyebrow(p, "Attempts"))
        .child(
            n.k.build(p, "run-k", "Attempts per task, 1 to 999", |s: &mut App| {
                &mut s.new_run.k
            })
            .w(64.),
        )
        .child(ui::eyebrow(p, "Presets").ml(4.))
        .child(
            Segmented::new(
                "attempts",
                &ATTEMPTS.map(|v| v.to_string()),
                ATTEMPTS.iter().position(|v| *v == value),
            )
            .label("Attempt presets")
            .compact(true)
            .columns(32.)
            .on_pick(|s: &mut App, i, _| s.new_run.k.set(ATTEMPTS[i].into()))
            .build(p),
        )
}

fn models(s: &App, p: Paint) -> El {
    let n = &s.new_run;
    let selected = n.models();
    let models = NewRun::model_choices(&s.data)
        .into_iter()
        .enumerate()
        .map(|(i, m)| {
            chip(
                p,
                format!("model-chip-{i}"),
                &m,
                None,
                selected.contains(&m),
            )
            .on_press(move |s: &mut App| s.new_run.toggle_model(&m))
        })
        .collect();
    let suggestions = chips("model-chips", models);
    let suggestions = if compact(s) {
        ui::scroller(
            p,
            col()
                .key("model-options")
                .w_full()
                .h(CHIP_H)
                .scroll(ScrollSpec::default())
                .child(suggestions),
        )
    } else {
        suggestions
    };
    col()
        .key("new-run-model-pane")
        .w_full()
        .gap(8.)
        .child(
            TextField::new("new-run-model", &n.model, |s: &mut App| {
                &mut s.new_run.model
            })
            .label(if n.advanced || selected.len() > 1 {
                "Models · comma separated"
            } else {
                "Model"
            })
            .placeholder("provider/model")
            .error(
                n.error
                    .filter(|msg| *msg != crate::picker::NO_TARGET && selected.is_empty()),
            )
            .build(p),
        )
        .child(suggestions)
}

fn flag(p: Paint, key: &str, title: &str, on: bool, access: fn(&mut NewRun) -> &mut bool) -> El {
    interact::focus_ring(ui::tactile(row(), p), p, 0.)
        .focusable(true)
        .keyboard_focus_only()
        .key(key.to_owned())
        .role("checkbox")
        .checked(on)
        .label(title.to_owned())
        .h(30.)
        .gap(7.)
        .center_y()
        .child(tick(p, on))
        .child(text(title.to_owned()).font(p.row_title()).color(p.text()))
        .on_press(move |s: &mut App| {
            let flag = access(&mut s.new_run);
            *flag = !*flag;
        })
}

fn limits(n: &NewRun, p: Paint, compact: bool) -> El {
    let mut workers = row().key("workers").center_y().gap(8.).child(
        flag(
            p,
            "auto-j",
            if compact { "Auto workers" } else { "Auto" },
            n.auto,
            |n| &mut n.auto,
        )
        .help("Use the daemon’s concurrency limit"),
    );
    if !n.auto {
        workers = workers.child(
            n.concurrency
                .build(p, "run-j", "Concurrency, 1 to 256", |s: &mut App| {
                    &mut s.new_run.concurrency
                })
                .w(62.),
        );
    }
    let mut timeout = row().key("timeout").center_y().gap(8.).child(
        flag(
            p,
            "task-default",
            if compact {
                "Task timeout"
            } else {
                "Task default"
            },
            n.task_default,
            |n| &mut n.task_default,
        )
        .help("Use each task’s own timeout"),
    );
    if !n.task_default {
        timeout = timeout.child(
            n.timeout
                .build(
                    p,
                    "run-timeout",
                    "Timeout, 10 to 14400 seconds",
                    |s: &mut App| &mut s.new_run.timeout,
                )
                .w(86.),
        );
    }
    let limits = row().key("limits").w_full().gap(18.).flex_wrap();
    if compact {
        limits.child(workers).child(timeout)
    } else {
        limits
            .child(choice(p, "concurrency", "Concurrency", workers))
            .child(choice(p, "duration", "Timeout", timeout))
    }
}

fn metadata(n: &NewRun, p: Paint, compact: bool) -> El {
    col()
        .key("metadata")
        .gap(if compact { 5. } else { 10. })
        .w_full()
        .child(
            row()
                .key("identity")
                .gap(10.)
                .w_full()
                .child(
                    TextField::new("run-name", &n.name, |s: &mut App| &mut s.new_run.name)
                        .label("Run name")
                        .placeholder("From selection")
                        .build(p)
                        .flex_basis(0.)
                        .grow(1.)
                        .min_w(0.),
                )
                .child(
                    TextField::new("run-profile", &n.profile, |s: &mut App| {
                        &mut s.new_run.profile
                    })
                    .label("Profile · daemon only")
                    .placeholder("Default")
                    .build(p)
                    .flex_basis(0.)
                    .grow(1.)
                    .min_w(0.),
                ),
        )
        .child(
            row()
                .w_full()
                .gap(12.)
                .center_y()
                .child(
                    choice(
                        p,
                        "run-labels",
                        "Tags · Enter to add",
                        n.tags.build(p, "run-tags", "Add a tag", |s: &mut App| {
                            &mut s.new_run.tags
                        }),
                    )
                    .grow(1.)
                    .flex_basis(0.)
                    .min_w(0.),
                )
                .child(flag(p, "run-notify", "Notify on finish", n.notify, |n| {
                    &mut n.notify
                })),
        )
}

fn mods(n: &NewRun, p: Paint, compact: bool) -> El {
    let mut controls = row()
        .key("stack-controls")
        .w_full()
        .center_y()
        .gap(10.)
        .flex_wrap()
        .child(ui::eyebrow(
            p,
            if n.advanced || !n.alternatives.is_empty() {
                "Mod baseline"
            } else {
                "Mods"
            },
        ))
        .child(
            Segmented::new("mod", &MODS, Some(n.mods))
                .label("Mod stack")
                .compact(true)
                .segment_help(1, DOTAGENTS)
                .segment_help(2, "Layer paths with +, base first")
                .on_pick(|s: &mut App, i, tx| {
                    s.new_run.mods = i;
                    s.new_run.mod_error = None;
                    if MODS[i] == "custom" {
                        tx.focus_when_shown(MOD_INPUT, false);
                    }
                })
                .build(p),
        );
    if n.advanced {
        controls = controls.child(
            Button::new("Add alternative")
                .key("add-variant")
                .size(ButtonSize::Small)
                .on_press_tx(|s: &mut App, tx: &mut Tx| {
                    let variants = &mut s.new_run.alternatives;
                    tx.focus_when_shown(format!("stack-{}-input", variants.len()), false);
                    variants.push(rune::TextEdit::new(""));
                })
                .build(p),
        );
    }
    let mut pane = col()
        .key("new-run-mod-pane")
        .w_full()
        .gap(if compact { 5. } else { 9. })
        .child(controls);
    if MODS[n.mods] == "custom" {
        pane = pane.child(
            TextField::new("new-run-mod", &n.mod_path, |s: &mut App| {
                &mut s.new_run.mod_path
            })
            .placeholder("./base+./overlay")
            .build(p),
        );
    }
    if n.advanced {
        for (i, stack) in n.alternatives.iter().enumerate() {
            pane = pane.child(
                row()
                    .key(format!("variant-{i}"))
                    .w_full()
                    .gap(8.)
                    .center_y()
                    .child(ui::eyebrow(p, &format!("Alternative {}", i + 1)))
                    .child(
                        TextField::new(format!("stack-{i}"), stack, move |s: &mut App| {
                            &mut s.new_run.alternatives[i]
                        })
                        .placeholder("none or ./base+./overlay")
                        .build(p)
                        .grow(1.)
                        .flex_basis(0.)
                        .min_w(0.),
                    )
                    .child(
                        Button::new("Remove")
                            .key(format!("remove-stack-{i}"))
                            .size(ButtonSize::Small)
                            .on_press(move |s: &mut App| {
                                s.new_run.alternatives.remove(i);
                                s.new_run.mod_error = None;
                            })
                            .build(p),
                    ),
            );
        }
        if n.mods != 0 || !n.alternatives.is_empty() {
            pane = pane
                .child(
                    row()
                        .key("mod-params")
                        .gap(10.)
                        .w_full()
                        .child(
                            TextField::new("mod-disable", &n.disable, |s: &mut App| {
                                &mut s.new_run.disable
                            })
                            .label("Disable")
                            .placeholder("skill:name, mcp:id")
                            .build(p)
                            .grow(1.)
                            .flex_basis(0.)
                            .min_w(0.),
                        )
                        .child(
                            TextField::new("mod-enable", &n.enable, |s: &mut App| {
                                &mut s.new_run.enable
                            })
                            .label("Enable")
                            .placeholder("plugin:name")
                            .build(p)
                            .grow(1.)
                            .flex_basis(0.)
                            .min_w(0.),
                        ),
                )
                .child(
                    row()
                        .w_full()
                        .gap(12.)
                        .center_y()
                        .child(
                            TextField::new("mod-set", &n.set, |s: &mut App| &mut s.new_run.set)
                                .label("Set on final layer")
                                .placeholder("path=value")
                                .build(p)
                                .flex_basis(0.)
                                .grow(1.)
                                .min_w(0.),
                        )
                        .child(flag(
                            p,
                            "mod-strip",
                            "Strip missing secrets",
                            n.strip,
                            |n| &mut n.strip,
                        )),
                );
        }
    }
    pane.children(
        n.current_mod_error()
            .map(|msg| modal::field_error(p, "mod-error", Some(msg))),
    )
}
