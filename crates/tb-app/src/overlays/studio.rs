//! The new-run sheet's two columns: what to run, and what runs it.
use super::*;
use crate::data::EngineState;
use crate::picker::{CUSTOM_MOD, NO_MODEL};
use tb_core::CatalogPack;

/// The label column of the runtime strip.
const RUNTIME_LABEL_W: f32 = 74.0;
const MODEL_ROW_H: f32 = 28.0;

/// Too short for a roomy sheet: tighter gaps and fewer rows.
pub(super) fn compact(s: &App) -> bool {
    s.win.get().1 < 720.
}

pub(super) fn panes(s: &App, p: Paint) -> (El, El) {
    let n = &s.new_run;
    let gap = if compact(s) { 10. } else { 14. };
    let tasks = col()
        .key("targets")
        .gap(gap)
        .child(task_picker(s, p).w_full())
        .child(attempts(n, p));
    let mut settings = col().key("new-run-settings").gap(gap);
    if n.takes_model() {
        settings = settings.child(models(s, p));
    }
    (tasks, settings.child(runtime(s, p)))
}

/// One crisp row: the presets, and a figure to type any other count into.
fn attempts(n: &NewRun, p: Paint) -> El {
    let value = n.k.value().round() as u32;
    row()
        .key("new-run-k")
        .center_y()
        .gap(12.)
        .w_full()
        .child(ui::eyebrow(p, "Attempts"))
        .child(
            Segmented::new(
                "attempts",
                &ATTEMPTS.map(|v| v.to_string()),
                ATTEMPTS.iter().position(|v| *v == value),
            )
            .label("Attempts per task")
            .compact(true)
            .columns(32.)
            .on_pick(|s: &mut App, i, _| s.new_run.set_attempts(ATTEMPTS[i]))
            .build(p),
        )
        .child(
            n.k.build(p, "run-k", "Attempts per task, 1 to 999", |s: &mut App| {
                &mut s.new_run.k
            })
            .w(64.),
        )
        .child(el().grow(1.))
        .child(ui::word(p, "per task", p.faint()))
}

/// A word in a strip of choices: underlined when chosen, dim when it cannot run here.
fn seg(p: Paint, key: String, name: &str, note: Option<&str>, on: bool, dim: bool) -> El {
    let ink = match (on, dim) {
        (true, _) => p.text(),
        (false, true) => p.faint(),
        (false, false) => p.muted(),
    };
    let mut words = row().gap(5.).center_y().grow(1.).child(
        text(name.to_owned())
            .font(ui::sans(p, 12.5, if on { 550. } else { 400. }))
            .color(ink)
            .nowrap(),
    );
    if let Some(note) = note {
        words = words.child(
            text(note.to_owned())
                .font(ui::fig(p, 10.5))
                .color(p.muted())
                .nowrap(),
        );
    }
    let label = match note {
        Some(note) => format!("{name}, {note}"),
        None => name.to_owned(),
    };
    interact::focus_ring(ui::tactile(col(), p), p, 0.)
        .focusable(true)
        .keyboard_focus_only()
        .focus_selected(on)
        .key(key)
        .role("button")
        .label(label)
        .checked(on)
        .h(CHIP_H)
        .px(5.)
        .radius(p.round(3.))
        .child(words)
        .child(
            el().w_full()
                .h(2.)
                .fill(if on { p.text() } else { p.text().alpha(0.) })
                .a11y_hidden(),
        )
}

/// A labelled line of the runtime strip.
fn runtime_row(p: Paint, key: &str, label: &str, segs: Vec<El>) -> El {
    row()
        .key(key.to_owned())
        .w_full()
        .gap(6.)
        .items_start()
        .child(
            row()
                .w(RUNTIME_LABEL_W)
                .h(CHIP_H)
                .center_y()
                .child(ui::eyebrow(p, label)),
        )
        .child(
            row()
                .key(format!("{key}-choices"))
                .focus_group()
                .no_focus_follows()
                .grow(1.)
                .flex_basis(0.)
                .min_w(0.)
                .flex_wrap()
                .gap(4.)
                .children(segs),
        )
}

/// Harness, engine and mods, each as the daemon found them.
fn runtime(s: &App, p: Paint) -> El {
    let n = &s.new_run;
    let harnesses = n
        .harness_choices()
        .into_iter()
        .map(|h| {
            let on = n.harnesses().any(|x| x == h.id);
            let id = h.id.clone();
            let chip = seg(
                p,
                format!("run-harness-{}", h.id),
                &h.id,
                h.version.as_deref().filter(|_| on && !compact(s)),
                on,
                !h.available,
            )
            .on_press(move |s: &mut App| s.new_run.toggle_harness(&id));
            match (&h.version, h.available, h.takes_model) {
                (Some(v), true, _) => chip.help(format!("{} {v}", h.label)),
                (_, false, _) => chip.help(format!("{} is not installed where tbd runs", h.label)),
                (None, true, false) => chip.help(match h.id.as_str() {
                    "oracle" => "Runs each task\u{2019}s reference solution. No model.",
                    "noop" => "Changes nothing. A sound task scores it 0.",
                    _ => "Runs the command in tbd\u{2019}s [harnesses.custom] args.",
                }),
                (None, true, true) => chip,
            }
        })
        .collect();
    let engines = n
        .engine_choices(&s.data)
        .into_iter()
        .map(|(kind, state)| {
            let on = n.engine == kind;
            let off = matches!(state, EngineState::Down | EngineState::Unconfigured);
            let note = (on && off).then(|| state.word());
            let pick = kind.clone();
            let chip = seg(p, format!("run-engine-{kind}"), &kind, note, on, off)
                .on_press(move |s: &mut App| s.new_run.set_engine(&pick));
            match state {
                EngineState::Unconfigured => chip.help(format!("{kind} is not configured for tbd")),
                EngineState::Down => chip.help(format!("{kind} is down. See Engines.")),
                _ => chip,
            }
        })
        .collect();
    let mut strip = col()
        .key("new-run-runtime")
        .w_full()
        .gap(if compact(s) { 2. } else { 6. })
        .child(runtime_row(
            p,
            "new-run-harness",
            if n.advanced { "Harnesses" } else { "Harness" },
            harnesses,
        ))
        .child(runtime_row(p, "new-run-engine", "Engine", engines));
    if n.takes_model() {
        strip = strip.child(mods(n, p));
    } else {
        let why = if n.harnesses().any(|h| h == "oracle") {
            "Oracle runs each task\u{2019}s reference solution: no model, no mods."
        } else if n.harnesses().any(|h| h == "noop") {
            "No-op changes nothing: no model, no mods. A sound task scores it 0."
        } else {
            "Custom runs the command in tbd\u{2019}s [harnesses.custom] args: no model, no mods."
        };
        strip = strip.child(
            text(why)
                .key("no-model-note")
                .font(ui::sans(p, 12., 400.))
                .color(p.muted())
                .wrap()
                .pt(6.),
        );
    }
    ui::section(p, "runtime", "Runtime", None, strip)
}

/// A pack of models, taken whole with one press.
fn pack(p: Paint, at: usize, pack: &CatalogPack, on: bool) -> El {
    let count = pack.models.len().to_string();
    // "Frontier 4" already says how many.
    let note = (!pack.name.ends_with(&count)).then_some(count);
    let id = pack.id.clone();
    let families = pack.description.clone();
    chip(p, format!("pack-{}", pack.id), &pack.name, note, on)
        .help(if at < 9 {
            format!("{families} \u{b7} Alt+{}", at + 1)
        } else {
            families
        })
        .on_press(move |s: &mut App| s.new_run.toggle_pack(&id))
}

/// A model in the run: its short name, who makes it, and a press to take it out.
fn model_chip(p: Paint, n: &NewRun, at: usize, id: &str) -> El {
    let (label, family) = n.model_label(id);
    let remove = id.to_owned();
    interact::focus_ring(ui::tactile(row(), p), p, 0.)
        .focusable(true)
        .keyboard_focus_only()
        .key(format!("model-chip-{at}"))
        .role("button")
        .label(format!("{label}, {family}, remove"))
        .help(format!("{id} \u{b7} press to remove"))
        .h(CHIP_H)
        .pl(8.)
        .pr(7.)
        .gap(7.)
        .center_y()
        .radius(p.round(4.))
        .fill(mix_srgb(p.spec.bg_card, p.accent(), 0.14))
        .border(p.spec.border_width.max(1.), p.accent().alpha(0.5))
        .child(
            text(label)
                .font(ui::fig(p, 11.5))
                .color(p.text())
                .truncate()
                .min_w(0.)
                .shrink(),
        )
        .child(
            text(family)
                .font(ui::fig(p, 10.5))
                .color(p.muted())
                .nowrap(),
        )
        .child(
            text("\u{d7}")
                .font(ui::sans(p, 13., 400.))
                .color(p.muted())
                .nowrap()
                .a11y_hidden(),
        )
        .on_press(move |s: &mut App| s.new_run.toggle_model(&remove))
}

fn model_filter(s: &App, p: Paint) -> El {
    let n = &s.new_run;
    let total = n.catalog.body.models.len();
    let hint = match total {
        0 => "Type provider/model".to_owned(),
        _ => format!("Filter {total} models or type provider/model\u{2026}"),
    };
    let font = p.row_title();
    let input = surface::caret(text_input(&n.model_filter, font), p, font)
        .key(MODEL_INPUT)
        .single_line()
        .label("Filter models, or type provider/model")
        .placeholder(hint, p.muted())
        .color(p.text())
        .grow(1.0)
        .min_w(0.0)
        .on_edit(|s: &mut App| &mut s.new_run.model_filter)
        .on_input_key(|s: &mut App, ev, tx| on_model_key(s, ev, tx, true));
    surface::control_field(
        row()
            .key("new-run-model-filter")
            .w_full()
            .h(32.0)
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

/// `All`, each maker with models here, and the ones a run has used.
fn family_strip(n: &NewRun, p: Paint) -> Option<El> {
    let families = n.families();
    if families.is_empty() {
        return None;
    }
    let mut segs = vec![
        seg(
            p,
            "family-all".to_owned(),
            "All",
            None,
            n.family.is_none(),
            false,
        )
        .on_press(|s: &mut App| s.new_run.set_family(None)),
    ];
    for f in families {
        let on = n.family.as_deref() == Some(f.as_str());
        let pick = f.clone();
        segs.push(
            seg(p, format!("family-{f}"), &f, None, on, false)
                .on_press(move |s: &mut App| s.new_run.set_family(Some(pick.clone()))),
        );
    }
    Some(
        row()
            .key("model-families")
            .focus_group()
            .no_focus_follows()
            .w_full()
            .flex_wrap()
            .gap(2.)
            .mx(-5.)
            .children(segs),
    )
}

fn model_row(p: Paint, n: &NewRun, id: &str, under_keys: bool) -> El {
    let info = n.model_info(id);
    let on = n.has_model(id);
    let (label, family) = n.model_label(id);
    let base = row()
        .key(format!("model-{id}"))
        .role("checkbox")
        .label(format!("{label}, {family}"))
        .checked(on)
        .w_full()
        .h(MODEL_ROW_H)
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
    let pick = id.to_owned();
    let mut r = base
        .on_press(move |s: &mut App| {
            let typed = s.new_run.typed_model() == Some(pick.as_str());
            s.new_run.toggle_model(&pick);
            if typed {
                s.new_run.model_filter = rune::TextEdit::new("");
            }
        })
        .child(tick(p, on));
    let Some(m) = info else {
        // Not in the catalogue: the id is taken exactly as typed.
        return r
            .child(
                text(id.to_owned())
                    .font(ui::fig(p, 12.0))
                    .color(p.text())
                    .truncate()
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0),
            )
            .child(ui::word(p, "add as typed \u{21b5}", p.muted()));
    };
    r = r
        .child(
            text(label)
                .font(if on {
                    ui::fig_strong(p, 12.0)
                } else {
                    ui::fig(p, 12.0)
                })
                .color(if on || m.ready { p.text() } else { p.muted() })
                .truncate()
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        )
        .child(
            row().w(72.0).child(
                text(family)
                    .font(ui::fig(p, 11.0))
                    .color(p.muted())
                    .truncate(),
            ),
        );
    let stats = match (m.runs, m.pass_rate, m.avg_cost_usd) {
        (0, _, _) => String::new(),
        (_, Some(rate), Some(cost)) => format!("{} \u{b7} {}", ui::pct(rate), ui::usd(cost)),
        (_, Some(rate), None) => ui::pct(rate),
        (n, None, _) => format!("{n} run{}", if n == 1 { "" } else { "s" }),
    };
    r = r.child(
        row()
            .w(92.0)
            .justify_end()
            .child(text(stats).font(ui::fig(p, 11.0)).color(p.muted()).nowrap()),
    );
    let ready = if m.ready {
        ui::dot(p.muted(), 5.0).label("ready")
    } else {
        ui::word(
            p,
            if m.provider == "llama" {
                "offline"
            } else {
                "no key"
            },
            p.faint(),
        )
    };
    r.child(row().w(46.0).justify_end().center_y().child(ready))
}

fn model_list(s: &App, p: Paint) -> El {
    let n = &s.new_run;
    let rows = n.model_rows();
    let h = MODEL_ROW_H * super::model_rows(s) as f32;
    let body = if rows.is_empty() {
        let copy = if n.catalog.body.models.is_empty() && n.catalog.loading {
            "Asking tbd what it can run\u{2026}".to_owned()
        } else if n.catalog.body.models.is_empty() {
            "No models discovered. Type provider/model and press \u{21b5}.".to_owned()
        } else {
            format!(
                "No model matches \u{201c}{}\u{201d}. Type provider/model to add one.",
                n.model_filter.text.trim()
            )
        };
        col()
            .key("no-models")
            .w_full()
            .h(h)
            .px(16.0)
            .center()
            .child(
                text(copy)
                    .font(ui::sans(p, 12.5, 400.0))
                    .color(p.muted())
                    .truncate(),
            )
    } else {
        let at = n.model_cursor.as_ref().map(|_| n.model_cursor_in(&rows));
        let drawn = rows
            .iter()
            .enumerate()
            .map(|(i, id)| model_row(p, n, id, Some(i) == at));
        ui::scroller(
            p,
            interact::focus_ring(col(), p, -2.)
                .key(MODEL_ROWS)
                .focusable(true)
                .keyboard_focus_only()
                .on_key(|s: &mut App, ev, tx| on_model_key(s, ev, tx, false))
                .role("list")
                .label("Models")
                .w_full()
                .h(h)
                .scroll(ScrollSpec::default())
                .child(
                    col()
                        .key("model-rows")
                        .w_full()
                        .instant_changes()
                        .children(drawn),
                ),
        )
    };
    ui::well(p, col().key("new-run-model-list").w_full().child(body))
}

/// Which models: a pack in one press, the chosen ones as chips, and the catalogue to tick.
fn models(s: &App, p: Paint) -> El {
    let n = &s.new_run;
    let c = &n.catalog;
    let status = if c.loading && !c.loaded {
        ui::word(p, "discovering\u{2026}", p.accent())
    } else if !c.loaded {
        ui::word(p, "from run history", p.muted()).help(match &c.fault {
            Some(why) => format!("tbd sent no catalogue: {why}"),
            None => "tbd has not sent its catalogue".to_owned(),
        })
    } else {
        let ready = c.body.providers.iter().filter(|x| x.ready).count();
        let of = c.body.providers.len();
        let providers = match of {
            0 => String::new(),
            _ => format!(" \u{b7} {ready}/{of} providers ready"),
        };
        ui::word(
            p,
            &format!("{} selected{providers}", n.models.len()),
            p.muted(),
        )
        .help(
            c.body
                .providers
                .iter()
                .map(|x| format!("{}: {}", x.label, x.detail))
                .collect::<Vec<_>>()
                .join("\n"),
        )
    };
    let gap = if compact(s) { 6. } else { 8. };
    let mut pane = col().key("new-run-model-pane").w_full().gap(gap);
    if !c.body.packs.is_empty() {
        let packs = c
            .body
            .packs
            .iter()
            .enumerate()
            .map(|(i, x)| pack(p, i, x, n.pack_on(x)))
            .collect();
        pane = pane.child(chips("model-packs", packs));
    }
    pane = pane.child(if n.models.is_empty() {
        let none = n.error == Some(NO_MODEL);
        row().key("model-chips").h(CHIP_H).center_y().child(
            text(if none {
                NO_MODEL
            } else {
                "No models in the run. Take a pack or tick models below."
            })
            .font(ui::sans(p, 12., 400.))
            .color(if none { p.danger() } else { p.muted() })
            .nowrap(),
        )
    } else {
        let chosen = n
            .models
            .iter()
            .enumerate()
            .map(|(i, id)| model_chip(p, n, i, id))
            .collect();
        chips("model-chips", chosen).gap(6.)
    });
    pane = pane
        .child(model_filter(s, p))
        .children(family_strip(n, p))
        .child(model_list(s, p));
    ui::section(p, "models", "Models", Some(status), pane)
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

/// The mod stack every model runs under: none, one tbd found, or a path.
fn mods(n: &NewRun, p: Paint) -> El {
    let mut segs: Vec<El> = n
        .mod_choices()
        .into_iter()
        .map(|m| {
            let on = n.mods == m.name;
            let name = m.name.clone();
            let chip = seg(
                p,
                format!("run-mod-{}", m.name),
                &m.name,
                None,
                on,
                !m.available,
            )
            .on_press(move |s: &mut App| s.new_run.set_mod(&name));
            match (&m.path, m.available) {
                (Some(path), true) => chip.help(path.clone()),
                (Some(path), false) => chip.help(format!("{path} is missing")),
                (None, _) => chip,
            }
        })
        .collect();
    segs.push(
        seg(
            p,
            format!("run-mod-{CUSTOM_MOD}"),
            "+ custom path",
            None,
            n.mods == CUSTOM_MOD,
            false,
        )
        .help("Layer paths with +, base first")
        .on_press(|s: &mut App, tx: &mut Tx| {
            s.new_run.set_mod(CUSTOM_MOD);
            tx.focus_when_shown(MOD_INPUT, false);
        }),
    );
    let label = if n.advanced || !n.alternatives.is_empty() {
        "Mod base"
    } else {
        "Mods"
    };
    let mut pane = col()
        .key("new-run-mod-pane")
        .w_full()
        .gap(6.)
        .child(runtime_row(p, "new-run-mods", label, segs));
    if n.mods == CUSTOM_MOD {
        pane = pane.child(
            TextField::new("new-run-mod", &n.mod_path, |s: &mut App| {
                &mut s.new_run.mod_path
            })
            .placeholder("./base+./overlay")
            .build(p),
        );
    }
    // The ablation fields say their own errors where they are drawn.
    if !n.advanced {
        pane = pane.children(
            n.current_mod_error()
                .map(|msg| modal::field_error(p, "mod-error", Some(msg))),
        );
    }
    pane
}

/// Alternative mod stacks to run against the base, and what to switch inside them.
fn ablation(n: &NewRun, p: Paint) -> El {
    let mut pane = col().key("mod-ablation").w_full().gap(8.).child(
        row()
            .key("stack-controls")
            .w_full()
            .center_y()
            .gap(10.)
            .child(ui::eyebrow(p, "Mod ablation"))
            .child(
                text("Each alternative runs every model again.")
                    .font(ui::sans(p, 12., 400.))
                    .color(p.muted())
                    .truncate()
                    .grow(1.)
                    .shrink()
                    .min_w(0.),
            )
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
            ),
    );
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
    if n.mods != "none" || !n.alternatives.is_empty() {
        let field = |key: &'static str,
                     edit: &rune::TextEdit,
                     label: &str,
                     hint: &str,
                     access: fn(&mut NewRun) -> &mut rune::TextEdit| {
            TextField::new(key, edit, move |s: &mut App| access(&mut s.new_run))
                .label(label.to_owned())
                .placeholder(hint.to_owned())
                .build(p)
                .grow(1.)
                .flex_basis(0.)
                .min_w(0.)
        };
        pane = pane
            .child(
                row()
                    .key("mod-params")
                    .gap(10.)
                    .w_full()
                    .child(field(
                        "mod-disable",
                        &n.disable,
                        "Disable",
                        "skill:name, mcp:id",
                        |n| &mut n.disable,
                    ))
                    .child(field(
                        "mod-enable",
                        &n.enable,
                        "Enable",
                        "plugin:name",
                        |n| &mut n.enable,
                    )),
            )
            .child(
                row()
                    .w_full()
                    .gap(12.)
                    .center_y()
                    .child(field(
                        "mod-set",
                        &n.set,
                        "Set on final layer",
                        "path=value",
                        |n| &mut n.set,
                    ))
                    .child(flag(
                        p,
                        "mod-strip",
                        "Strip missing secrets",
                        n.strip,
                        |n| &mut n.strip,
                    )),
            );
    }
    pane.children(
        n.current_mod_error()
            .map(|msg| modal::field_error(p, "mod-error", Some(msg))),
    )
}

/// Everything a run rarely needs, behind one toggle: limits, identity, the harness and mod
/// matrices, and the command the sheet stands for.
pub(super) fn more(s: &App, p: Paint, stacked: bool) -> El {
    let n = &s.new_run;
    let left = col()
        .key("more-run")
        .gap(12.)
        .child(limits(n, p, false))
        .child(metadata(n, p, false));
    let mut right = col().key("more-matrix").gap(12.);
    if n.takes_model() {
        right = right.child(ablation(n, p));
    }
    right = right.child(
        col()
            .gap(8.)
            .child(ui::eyebrow(p, "Same run from the shell"))
            .child(command(p, n)),
    );
    if stacked {
        col()
            .key("more-options-body")
            .w_full()
            .gap(16.)
            .child(left.w_full())
            .child(right.w_full())
    } else {
        row()
            .key("more-options-body")
            .w_full()
            .gap(28.)
            .items_start()
            .child(left.grow(0.42).flex_basis(0.).min_w(0.))
            .child(right.grow(0.58).flex_basis(0.).min_w(0.))
    }
}
