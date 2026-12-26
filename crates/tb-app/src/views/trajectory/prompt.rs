//! Resolve only the preamble: a later user turn is never the task definition.
use super::{
    App, Color, El, Paint, Tab, Trial, Tx, col, current, message_text, page, row, text, ui,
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

pub(super) fn system(p: Paint, step: &AtifStep, message: &str) -> El {
    let mut c = col().w_full().gap(7.0);
    if let Some(ctx) = step
        .fields
        .get("model_context")
        .and_then(|v| serde_json::from_value::<ModelContext>(v.clone()).ok())
    {
        // Forward-compatible records may use non-ASCII identifiers; the ATIF
        // digest summary assumes an ASCII hash when abbreviating it.
        let mut ctx = ctx;
        let digest = ctx.mod_digest.take_if(|d| !d.is_ascii());
        let summary = ctx.render_summary();
        if !message.is_empty() && message != summary {
            c = c.child(super::content::prose(p, message, p.text()));
        }
        let environment = summary
            .split_once("Instructions overlay:\n")
            .map_or(summary.as_str(), |(head, _)| head);
        c = c.child(mono(p, environment.trim_end().to_owned(), p.text()));
        if let Some(digest) = digest.or(ctx.mod_digest) {
            c = c.child(mono(p, format!("Digest: {digest}"), p.muted()));
        }
        if !ctx.argv.is_empty() {
            c = c.child(mono(
                p,
                format!("argv: {}", serde_json::json!(ctx.argv)),
                p.muted(),
            ));
        }
        if let Some(overlay) = ctx.instructions_overlay {
            c = c.child(super::content::prose(p, &overlay, p.text()));
        }
    } else {
        c = c.child(super::content::prose(p, message, p.text()));
    }
    c
}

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
    let prompt = resolve(s, trial);
    Some(
        col()
            .w_full()
            .gap(6.0)
            .child(ui::eyebrow(p, "Task instruction · from task definition"))
            .child(super::content::prose(p, &prompt.instruction?, p.text())),
    )
}
