//! Read only the launch preamble. A later user turn is not the task prompt.
use super::{Body, Row, State, Wrapped, value_text};
use tb_core::{AtifStep, ModelContext, StepSource, TrialRecord};

pub(super) fn context(step: &AtifStep) -> Option<ModelContext> {
    serde_json::from_value(step.fields.get("model_context")?.clone()).ok()
}

fn fallback(s: &State, t: &TrialRecord) -> ModelContext {
    let mut ctx = ModelContext {
        harness: t.harness.clone(),
        model: t.model.clone(),
        engine: t.engine_kind.clone(),
        mod_spec: (!t.mod_name.is_empty()).then(|| t.mod_name.clone()),
        mod_digest: (!t.mod_digest.is_empty()).then(|| t.mod_digest.clone()),
        ..Default::default()
    };
    if let Some(task) = s.data.task_details.get(&t.task_id) {
        let env = &task.config.environment;
        ctx.workdir = env.workdir.clone().unwrap_or_else(|| "/workspace".into());
        ctx.network = format!(
            "{:?}",
            task.config
                .agent
                .network_mode
                .unwrap_or_else(|| env.network())
        );
        ctx.timeout_secs = task.config.agent.timeout_sec.map(|n| n.ceil() as u64);
    }
    ctx
}

pub(super) fn body(
    s: &State,
    t: &TrialRecord,
    terms: &[String],
    width: usize,
    height: usize,
) -> Body {
    let p = s.palette();
    let steps = &s.trace.steps;
    let system = steps
        .first()
        .filter(|step| step.source == StepSource::System);
    let user = steps
        .get(usize::from(system.is_some()))
        .filter(|step| step.source == StepSource::User);
    let task = s.data.task_details.get(&t.task_id);
    let recorded = user
        .map(|step| value_text(&step.message))
        .filter(|text| !text.is_empty());
    let inferred = [system, user].into_iter().flatten().any(|step| {
        step.fields
            .get("inferred_from_task")
            .and_then(|v| v.as_bool())
            == Some(true)
    });
    let (badge, color) = if inferred || (recorded.is_none() && task.is_some()) {
        ("from task definition", p.muted)
    } else if system.is_some() || recorded.is_some() {
        ("recorded at launch", p.muted)
    } else {
        ("launch input unavailable", p.muted)
    };
    let mut text = Wrapped {
        lines: Vec::new(),
        width: width.max(1),
        filter: terms,
        limit: usize::MAX,
    };
    let ctx = system.and_then(context);
    if ctx.is_none()
        && let Some(step) = system
    {
        text.push(&value_text(&step.message), p.ink);
    }
    let prompt = recorded.or_else(|| {
        task.filter(|t| !t.instruction.is_empty())
            .map(|t| t.instruction.as_str().into())
    });
    sections(
        s,
        &mut text,
        &ctx.unwrap_or_else(|| fallback(s, t)),
        Some(
            prompt
                .as_deref()
                .unwrap_or("No instruction recorded or available from this task."),
        ),
    );
    let room = height.saturating_sub(1);
    let n = text.lines.len();
    let max = n.saturating_sub(room);
    s.timeline.prompt_max.set(max);
    s.timeline.prompt_page.set(room.saturating_sub(1).max(1));
    let start = s.row.min(max);
    let mut header = Row::new(width, p.ink);
    header.put("Model input · ", p.muted).put(badge, color);
    if n > 0 {
        header.right(
            &format!("{}–{} / {n}", start + 1, (start + room).min(n)),
            p.muted,
        );
    }
    let mut lines = vec![header.done()];
    if n == 0 {
        lines.push(
            Row::new(width, p.ink)
                .put("no matching lines · Esc clears search", p.muted)
                .done(),
        );
    }
    lines.extend(
        text.lines
            .into_iter()
            .skip(start)
            .take(room)
            .map(|(line, color)| {
                Row::new(width, p.ink)
                    .put_marked(&line, color, p.accent, terms)
                    .done()
            }),
    );
    (n, n, lines)
}

pub(super) fn sections(s: &State, out: &mut Wrapped<'_>, ctx: &ModelContext, prompt: Option<&str>) {
    let p = s.palette();
    fn known(v: &str) -> &str {
        if v.is_empty() { "unknown" } else { v }
    }
    out.push("Runtime Context", p.ink);
    let harness = format!("{} {}", ctx.harness, ctx.harness_version);
    out.push(
        &format!(
            "Harness: {} · Model: {} · Engine: {}",
            known(harness.trim()),
            known(&ctx.model),
            known(&ctx.engine)
        ),
        p.ink,
    );
    let timeout = ctx
        .timeout_secs
        .map_or_else(|| "unknown".into(), |n| format!("{n}s"));
    out.push(
        &format!(
            "Workdir: {} · Network: {} · Timeout: {timeout}",
            known(&ctx.workdir),
            known(&ctx.network)
        ),
        p.ink,
    );
    if ctx.argv.is_empty() {
        out.push("argv: not recorded", p.muted);
    } else {
        out.push(&format!("argv: {:?}", ctx.argv), p.ink);
    }
    if let Some(prompt) = prompt {
        out.section("Task Prompt (instruction.md)", p.ink);
        out.prose(prompt, p.ink);
    }
    let lists = [
        ("Plugins", &ctx.plugins),
        ("MCP servers", &ctx.mcp_servers),
        ("Skills", &ctx.skills),
        ("Subagents", &ctx.agents),
    ];
    if ctx.mod_spec.is_some()
        || ctx.mod_digest.is_some()
        || ctx.instructions_overlay.is_some()
        || lists.iter().any(|(_, v)| !v.is_empty())
    {
        out.section("Harness Mod & Instructions Overlay", p.ink);
        if let Some(spec) = &ctx.mod_spec {
            out.push(&format!("Mod: {spec}"), p.ink);
        }
        if let Some(digest) = &ctx.mod_digest {
            out.push(&format!("Digest: {digest}"), p.ink);
        }
        for (label, values) in lists {
            if !values.is_empty() {
                out.push(&format!("{label}: {}", values.join(", ")), p.ink);
            }
        }
        if let Some(overlay) = &ctx.instructions_overlay {
            out.push("AGENTS.md / CLAUDE.md", p.muted);
            out.push(overlay, p.ink);
        }
    }
    let count = ctx.workspace_files.len();
    let total = ctx.workspace_files_total.unwrap_or(count).max(count);
    if total == 0 && ctx.workspace_files_total.is_none() {
        out.section("Initial Workspace Files · not recorded", p.muted);
    } else {
        out.section(&format!("Initial Workspace Files ({total})"), p.ink);
        for path in &ctx.workspace_files {
            out.push(path, p.ink);
        }
        if total > count {
            out.push(
                &format!("{} additional paths not recorded", total - count),
                p.muted,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tb_core::{StepKind, TaskSpec};

    fn frame(s: &State, terms: &[String]) -> String {
        body(s, &TrialRecord::default(), terms, 96, 28)
            .2
            .into_iter()
            .map(|line| line.into_iter().map(|(text, _)| text).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn launch_beats_catalog_but_later_turns_do_not() {
        let mut s = State::default();
        s.data.task_details.insert(
            String::new(),
            TaskSpec {
                instruction: "catalog".into(),
                ..Default::default()
            },
        );
        let ctx = ModelContext {
            instructions_overlay: Some("  rule  \n\n    nested".into()),
            workspace_files: vec!["src/lib.rs".into()],
            workspace_files_total: Some(9),
            ..Default::default()
        };
        s.trace.steps = ctx.into_preamble_steps("  launch  \n\n    indented", None);
        let text = frame(&s, &[]);
        assert!(
            text.contains("  launch  \n\n    indented") && text.contains("  rule  \n\n    nested")
        );
        assert!(text.contains("8 additional paths not recorded") && !text.contains("catalog"));
        s.trace.steps[0] = AtifStep::new(1, StepKind::Assistant, "intervening");
        let text = frame(&s, &[]);
        assert!(
            text.contains("from task definition")
                && text.contains("catalog")
                && !text.contains("indented")
        );
    }

    #[test]
    fn search_and_scroll_reach_beyond_compact_limit() {
        let mut s = State::default();
        let token = "界".repeat(120);
        s.trace.steps = vec![AtifStep::new(
            1,
            StepKind::User,
            format!("{}{token}\ntail", "line\n".repeat(4100)),
        )];
        assert!(!frame(&s, &[]).contains("tail"));
        s.row = s.timeline.prompt_max.get();
        assert!(frame(&s, &[]).contains("tail"));
        let result = frame(&s, std::slice::from_ref(&token));
        assert!(result.replace('\n', "").contains(&token));
    }
}
