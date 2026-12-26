//! Resolve only the preamble: a later user turn is never the task definition.
use super::content::{self, Voice};
use super::{
    App, Color, El, Paint, Tab, Terms, Trial, Tx, cards, col, current, message_text, page, row,
    set_tab, text, ui,
};
use rune_ui::{Button, ButtonSize, Toast};
use tb_core::{AtifStep, ModelContext, StepSource};

struct Prompt<'a> {
    system: Option<&'a AtifStep>,
    instruction: Option<String>,
    inferred: bool,
}

fn resolve<'a>(s: &App, trial: &'a Trial) -> Prompt<'a> {
    let system = trial
        .steps
        .first()
        .filter(|step| step.source == StepSource::System);
    let user = trial
        .steps
        .get(usize::from(system.is_some()))
        .filter(|step| step.source == StepSource::User);
    let recorded = user.map(message_text).filter(|msg| !msg.is_empty());
    let inferred = recorded.is_none()
        || system.into_iter().chain(user).any(|step| {
            step.fields
                .get("inferred_from_task")
                .and_then(|v| v.as_bool())
                == Some(true)
        });
    let instruction = recorded.or_else(|| {
        s.data
            .tasks
            .iter()
            .find(|t| t.id == trial.rec.task_id)
            .filter(|t| !t.instruction.is_empty())
            .map(|t| t.instruction.clone())
    });
    Prompt {
        system,
        instruction,
        inferred,
    }
}

pub(super) fn copy(s: &mut App, tx: &mut Tx) {
    if let Some(prompt) = current(s).and_then(|(_, t)| resolve(s, t).instruction) {
        tx.copy(prompt);
        s.toast(Toast::new("Copied instruction.md"), tx);
    }
}

pub(super) fn verbatim(p: Paint, src: String) -> El {
    let mut font = ui::sans(p, 14.5, 400.0);
    font.line_height = 22.0;
    text(src)
        .font(font)
        .color(p.text())
        .wrap()
        .w_full()
        .max_w(760.0)
        .selectable(true)
}

pub(super) fn mono(p: Paint, src: String, ink: Color) -> El {
    text(src)
        .font(ui::fig(p, 13.0))
        .color(ink)
        .wrap()
        .w_full()
        .selectable(true)
}

fn well(p: Paint, src: String) -> El {
    ui::well(
        p,
        col()
            .w_full()
            .px(12.0)
            .py(10.0)
            .child(mono(p, src, p.text())),
    )
}

fn mods(p: Paint, ctx: &ModelContext) -> Option<El> {
    let mut body = col().w_full().gap(10.0);
    let mut active = false;
    for (label, value) in [("Mod stack", &ctx.mod_spec), ("Digest", &ctx.mod_digest)] {
        if let Some(value) = value.as_ref().filter(|v| !v.is_empty()) {
            active = true;
            body = body.child(mono(p, format!("{label}: {value}"), p.text()));
        }
    }
    for (label, items) in [
        ("Plugins", &ctx.plugins),
        ("MCP servers", &ctx.mcp_servers),
        ("Skills", &ctx.skills),
        ("Subagents", &ctx.agents),
    ] {
        if items.is_empty() {
            continue;
        }
        active = true;
        let mut pills = row()
            .w_full()
            .flex_wrap()
            .center_y()
            .gap(6.0)
            .child(row().w(96.0).child(ui::word(p, label, p.muted())));
        for name in items {
            pills = pills.child(ui::well(
                p,
                row().px(7.0).py(3.0).shrink().min_w(0.0).child(
                    text(name.clone())
                        .font(ui::fig(p, 12.0))
                        .color(p.text())
                        .wrap()
                        .selectable(true),
                ),
            ));
        }
        body = body.child(pills);
    }
    if let Some(overlay) = &ctx.instructions_overlay {
        active = true;
        body = body
            .child(ui::word(p, "AGENTS.md / CLAUDE.md", p.muted()))
            .child(well(p, overlay.clone()));
    }
    active.then(|| {
        ui::section(
            p,
            "prompt-mods",
            "Harness mod & instructions overlay",
            None,
            body,
        )
    })
}

fn files(p: Paint, ctx: &ModelContext) -> El {
    let n = ctx.workspace_files.len();
    let count = match ctx.workspace_files_total {
        Some(total) if total > n => format!("{n} of {total} recorded"),
        None if n == 0 => "Not recorded".into(),
        _ => format!("{n} files"),
    };
    let mut list = col().w_full();
    if n > 0 {
        list = list.child(well(p, ctx.workspace_files.join("\n")));
    }
    ui::section(
        p,
        "prompt-files",
        "Initial workspace files",
        Some(ui::word(p, &count, p.muted())),
        list,
    )
}

pub(super) fn view(s: &App, p: Paint, trial: &Trial) -> El {
    let prompt = resolve(s, trial);
    let ctx = prompt
        .system
        .and_then(|sys| sys.fields.get("model_context"))
        .and_then(|v| serde_json::from_value::<ModelContext>(v.clone()).ok());
    let (badge, ink) = if prompt.instruction.is_none() {
        ("Prompt unavailable", p.muted())
    } else if prompt.inferred {
        ("From task definition", p.muted())
    } else {
        ("Recorded at launch", p.text())
    };
    let strip = row()
        .w_full()
        .center_y()
        .gap(8.0)
        .child(ui::dot(ink, 6.0))
        .child(ui::word(p, badge, ink))
        .child(rune::el().grow(1.0))
        .child(
            Button::new("Copy prompt")
                .key("copy-prompt")
                .size(ButtonSize::Small)
                .disabled(prompt.instruction.is_none())
                .on_press_tx(copy)
                .build(p),
        );
    let mut head = col().key("prompt-header").w_full().gap(8.0).child(strip);
    if let Some(c) = &ctx {
        let timeout = c
            .timeout_secs
            .map(|v| format!(" · Timeout: {v}s"))
            .unwrap_or_default();
        head = head.child(mono(
            p,
            format!(
                "{} {} · {} · {}\n{} · Network: {}{timeout}",
                c.harness, c.harness_version, c.model, c.engine, c.workdir, c.network
            ),
            p.muted(),
        ));
    } else {
        let rec = &trial.rec;
        head = head.child(mono(
            p,
            format!("{} · {} · {}", rec.harness, rec.model, rec.engine_kind),
            p.muted(),
        ));
    }
    let mut body = col().child(head).child(ui::section(
        p,
        "prompt-task",
        "Task prompt",
        Some(ui::word(p, "instruction.md", p.muted())),
        match prompt.instruction {
            Some(src) => super::content::prose(p, &src, p.text()),
            None => verbatim(
                p,
                "No launch prompt or matching task definition is available.".into(),
            ),
        },
    ));
    if let Some(c) = ctx {
        body = body.children(mods(p, &c)).child(files(p, &c));
        if !c.argv.is_empty() {
            // JSON keeps empty arguments, embedded quotes and whitespace unambiguous.
            body = body.child(ui::section(
                p,
                "prompt-argv",
                "Launch command",
                Some(ui::word(p, "argv", p.muted())),
                well(p, serde_json::json!(c.argv).to_string()),
            ));
        }
    } else {
        let rec = &trial.rec;
        if !matches!(rec.mod_name.as_str(), "" | "none") {
            body = body.children(mods(
                p,
                &ModelContext {
                    mod_spec: Some(rec.mod_name.clone()),
                    mod_digest: Some(rec.mod_digest.clone()),
                    ..Default::default()
                },
            ));
        }
        if let Some(sys) = prompt.system {
            body = body.child(ui::section(
                p,
                "prompt-system",
                "System context",
                None,
                super::content::prose(p, &message_text(sys), p.text()),
            ));
        }
    }
    page(p, trial, Tab::Prompt, body)
}

/// Which of a brief's two recorded steps a row draws. The launch context and the instruction
/// are separate steps, so they are separate rows, cut to meet as one card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Part {
    Whole,
    /// The heading and the launch context; the instruction follows in the next row.
    Top,
    Bottom,
}

fn context(step: &AtifStep) -> Option<ModelContext> {
    serde_json::from_value(step.fields.get("model_context")?.clone()).ok()
}

/// What the attempt was launched with, in a line: `opencode 2.6.7 · docker · 11 starter files`.
fn launch_line(trial: &Trial, ctx: Option<&ModelContext>) -> String {
    let rec = &trial.rec;
    let Some(c) = ctx else {
        let mut parts = vec![
            rec.harness.clone(),
            ui::short_model(&rec.model).to_owned(),
            rec.engine_kind.clone(),
        ];
        if !matches!(rec.mod_name.as_str(), "" | "none") {
            parts.push(format!("mod {}", rec.mod_name));
        }
        parts.retain(|part| !part.is_empty());
        return parts.join(" \u{b7} ");
    };
    let mut parts = vec![
        format!("{} {}", c.harness, c.harness_version)
            .trim()
            .to_owned(),
        ui::short_model(&c.model).to_owned(),
        c.engine.clone(),
    ];
    let files = c.workspace_files_total.unwrap_or(c.workspace_files.len());
    if files > 0 {
        parts.push(format!(
            "{files} starter file{}",
            if files == 1 { "" } else { "s" }
        ));
    }
    if let Some(spec) = c.mod_spec.as_ref().filter(|m| !m.is_empty()) {
        parts.push(format!("mod {spec}"));
    }
    if c.instructions_overlay.is_some() {
        parts.push("instructions overlay".to_owned());
    }
    parts.retain(|part| !part.is_empty());
    parts.join(" \u{b7} ")
}

fn link(p: Paint, key: String, label: &str, help: &str) -> El {
    ui::tactile(
        row()
            .key(key)
            .h(24.0)
            .px(6.0)
            .center_y()
            .role("button")
            .label(label.to_owned())
            .help(help.to_owned()),
        p,
    )
    .child(
        text(label.to_owned())
            .font(ui::sans(p, 12.0, 550.0))
            .color(p.muted())
            .nowrap(),
    )
}

/// The task brief: the instruction as the document it is, under what it was launched with.
pub(super) fn brief(s: &App, p: Paint, trial: &Trial, key: &str, part: Part, terms: &Terms) -> El {
    let prompt = resolve(s, trial);
    let ctx = prompt.system.and_then(context);
    let surf = cards::surf(p);
    let hair = p.hair.max(0.5);
    let rule = || rune::el().w_full().h(hair).fill(surf.line).a11y_hidden();
    let fill = if p.dark() {
        p.spec.bg_panel
    } else {
        p.spec.bg_card
    };
    let mut card = col().key("brief").w_full().fill(fill);
    if part != Part::Bottom {
        let tag = if prompt.instruction.is_none() {
            "Prompt unavailable"
        } else if prompt.inferred {
            "From task definition"
        } else {
            "Recorded at launch"
        };
        card = card
            .child(
                row()
                    .w_full()
                    .h(38.0)
                    .pl(18.0)
                    .pr(10.0)
                    .gap(12.0)
                    .center_y()
                    .child(ui::eyebrow(p, "Task brief").color(p.text()))
                    .child(ui::word(p, tag, p.muted()))
                    .child(rune::el().grow(1.0))
                    .child(
                        link(
                            p,
                            format!("copy-brief-{key}"),
                            "Copy",
                            "Copy instruction.md  C",
                        )
                        .on_press(copy),
                    )
                    .child(
                        link(
                            p,
                            format!("show-prompt-{key}"),
                            "Context [P]",
                            "Open prompt (P)",
                        )
                        .on_press(|s: &mut App| set_tab(s, "prompt")),
                    ),
            )
            .child(rule())
            .child(
                row().key("launch").w_full().px(18.0).py(8.0).child(
                    text(launch_line(trial, ctx.as_ref()))
                        .font(ui::fig(p, 11.5))
                        .color(p.muted())
                        .wrap()
                        .w_full()
                        .selectable(true),
                ),
            );
        // A system message that is not just the launch summary is the model's to read too.
        if let Some(sys) = prompt.system {
            let said = message_text(sys);
            let summary = ctx.as_ref().map(ModelContext::render_summary);
            if !said.trim().is_empty() && ctx.is_none() && summary.as_deref() != Some(&said) {
                card = card.child(rule()).child(
                    col()
                        .w_full()
                        .px(20.0)
                        .py(14.0)
                        .gap(5.0)
                        .child(ui::eyebrow(p, "System"))
                        .child(content::set(p, &said, Voice::thought(p), terms)),
                );
            }
        }
    }
    if part != Part::Top {
        if part == Part::Whole {
            card = card.child(rule());
        }
        card = card.child(
            col()
                .w_full()
                .px(20.0)
                .pt(18.0)
                .pb(10.0)
                .child(match &prompt.instruction {
                    Some(src) => content::set(p, src, Voice::speech(p), terms),
                    None => text("No launch prompt or matching task definition is available.")
                        .font(ui::sans(p, 13.5, 400.0))
                        .color(p.muted())
                        .wrap()
                        .w_full(),
                }),
        );
    } else {
        card = card.child(rule());
    }
    let r = p.round(p.m.radii.lg);
    match part {
        Part::Whole => card.radius(r).clip_rounded(r).border(hair, surf.line),
        Part::Top => card
            .corners([r, r, 0.0, 0.0])
            .border_sides([hair, hair, 0.0, hair], surf.line),
        Part::Bottom => card
            .corners([0.0, 0.0, r, r])
            .border_sides([0.0, hair, hair, hair], surf.line),
    }
}

/// A system turn after the first: context handed to the model mid-run.
pub(super) fn system(p: Paint, message: &str, terms: &Terms) -> El {
    col()
        .w_full()
        .gap(5.0)
        .child(ui::eyebrow(p, "System"))
        .child(content::set(p, message, Voice::thought(p), terms))
}

/// The brief for an attempt whose trace never recorded one, from its task definition.
pub(super) fn fallback(s: &App, p: Paint, trial: &Trial) -> Option<El> {
    let has_system = trial
        .steps
        .first()
        .is_some_and(|step| step.source == StepSource::System);
    if trial
        .steps
        .get(usize::from(has_system))
        .is_some_and(|step| step.source == StepSource::User && !message_text(step).is_empty())
    {
        return None;
    }
    resolve(s, trial).instruction?;
    Some(brief(s, p, trial, "task", Part::Whole, &Terms::parse("")))
}
