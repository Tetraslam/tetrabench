use super::*;
use crate::app::HARNESSES;
use crate::picker::DOTAGENTS;

pub(super) fn panes(s: &App, p: Paint) -> (El, El) {
    let n = &s.new_run;
    let gap = if s.win.get().1 < 720. { 10. } else { 16. };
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
        settings = settings.child(mods(n, p));
    }
    if n.advanced {
        tasks = tasks.child(limits(n, p)).child(metadata(n, p));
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
    col()
        .key("new-run-model-pane")
        .w_full()
        .gap(8.)
        .child(
            TextField::new("new-run-model", &n.model, |s: &mut App| {
                &mut s.new_run.model
            })
            .label(if n.advanced {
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
        .child(chips("model-chips", models))
}

fn flag(p: Paint, key: &str, title: &str, on: bool, access: fn(&mut NewRun) -> &mut bool) -> El {
    ui::tactile(row(), p)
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

fn limits(n: &NewRun, p: Paint) -> El {
    let mut workers =
        row()
            .key("workers")
            .center_y()
            .gap(8.)
            .child(flag(p, "auto-j", "Auto", n.auto, |n| &mut n.auto));
    if !n.auto {
        workers = workers.child(
            n.concurrency
                .build(p, "run-j", "Concurrency, 1 to 256", |s: &mut App| {
                    &mut s.new_run.concurrency
                })
                .w(62.),
        );
    }
    let mut timeout = row().key("timeout").center_y().gap(8.).child(flag(
        p,
        "task-default",
        "Task default",
        n.task_default,
        |n| &mut n.task_default,
    ));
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
    row()
        .key("limits")
        .w_full()
        .gap(18.)
        .flex_wrap()
        .child(choice(p, "concurrency", "Concurrency", workers))
        .child(choice(p, "duration", "Timeout", timeout))
}

fn metadata(n: &NewRun, p: Paint) -> El {
    col()
        .key("metadata")
        .gap(10.)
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
            choice(
                p,
                "run-labels",
                "Tags · Enter to add",
                n.tags.build(p, "run-tags", "Add a tag", |s: &mut App| {
                    &mut s.new_run.tags
                }),
            )
            .w_full(),
        )
        .child(flag(
            p,
            "run-notify",
            "Notify when finished",
            n.notify,
            |n| &mut n.notify,
        ))
}

fn mods(n: &NewRun, p: Paint) -> El {
    let mut pane = col().key("new-run-mod-pane").w_full().gap(9.).child(
        row()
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
            ),
    );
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
        pane = pane.child(
            row()
                .key("add-stack")
                .gap(10.)
                .center_y()
                .w_full()
                .child(
                    Button::new("Add alternative")
                        .key("add-variant")
                        .size(ButtonSize::Small)
                        .on_press_tx(|s: &mut App, tx: &mut Tx| {
                            let variants = &mut s.new_run.alternatives;
                            tx.focus_when_shown(format!("stack-{}-input", variants.len()), false);
                            variants.push(rune::TextEdit::new(""));
                        })
                        .build(p),
                )
                .child(
                    text("Join layers with +, base first")
                        .font(p.meta())
                        .color(p.muted())
                        .wrap()
                        .shrink(),
                ),
        );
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
                    TextField::new("mod-set", &n.set, |s: &mut App| &mut s.new_run.set)
                        .label("Set on final layer")
                        .placeholder("path=value")
                        .build(p),
                )
                .child(flag(
                    p,
                    "mod-strip",
                    "Strip missing secrets",
                    n.strip,
                    |n| &mut n.strip,
                ));
        }
    }
    pane.child(modal::field_error(p, "mod-error", n.mod_error))
}
