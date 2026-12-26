use super::*;
use rune_kit::{Markdown, MarkdownStyle};

pub(super) fn prose(p: Paint, src: &str, ink: Color) -> El {
    let mut body = ui::sans(p, 14.5, 400.0);
    body.line_height = 22.0;
    let mut style = MarkdownStyle::from_kit(p.k)
        .text(ink)
        .link(ink)
        .body_font(body)
        .paragraph_margin(0.0, 9.0)
        .code_block_font(ui::fig(p, 13.0))
        .code_block(p.spec.bg_panel, p.spec.border)
        .code_block_radius(2.0)
        .quote(p.spec.border_strong, 1.0, 12.0, p.muted())
        .diff(p.spec.bg_panel, p.spec.bg_panel)
        .diff_text(p.text(), p.muted())
        .diff_hunk(p.muted());
    for level in 1..=6 {
        style = style
            .heading_font(
                level,
                ui::title(
                    p,
                    match level {
                        1 => 18.0,
                        2 => 16.5,
                        _ => 15.0,
                    },
                ),
            )
            .heading_margin(level, 12.0, 6.0);
    }
    Markdown::new(src)
        .selectable(true)
        .copy_source(true)
        .scroll_wide(false)
        .render(&style)
        .w_full()
        .max_w(MEASURE)
}

fn limit(state: &State) -> usize {
    state.preview_lines.clamp(40, 200)
}

pub(super) fn is_open(state: &State, i: usize, step: &AtifStep) -> bool {
    state.display(i).unwrap_or_else(|| {
        !step.observation.iter().flat_map(|o| &o.results).any(|res| {
            let long = |src: &str| src.lines().nth(limit(state)).is_some();
            res.content
                .as_str()
                .map_or_else(|| long(&data::value_text(&res.content)), long)
        })
    })
}

fn rule(p: Paint) -> El {
    el().pin(Some(-10.0), Some(0.0), None, Some(0.0))
        .w(1.0)
        .fill(p.spec.border_strong)
        .inert()
        .a11y_hidden()
}

fn preamble(p: Paint, i: usize, title: &str) -> El {
    row()
        .w_full()
        .center_y()
        .gap(12.0)
        .child(ui::eyebrow(p, title))
        .child(
            ui::tactile(
                row()
                    .key(format!("show-prompt-{i}"))
                    .h(22.0)
                    .center_y()
                    .role("button")
                    .label("Open prompt"),
                p,
            )
            .child(ui::word(p, "Prompt →", p.muted()))
            .help("Open prompt (P)")
            .on_press(|s: &mut App| set_tab(s, "prompt")),
        )
}

fn tool_title(step: &AtifStep, call: &ToolCall, n: usize) -> String {
    let mut title = call.function_name.clone();
    if n == 0 {
        if let Some(ms) = data::step_duration_ms(step).filter(|&ms| ms > 0) {
            title.push_str(&format!(" · {}", ui::dur(ms).replace(" s", "s")));
        }
        if let Some(usd) = step
            .metrics
            .as_ref()
            .and_then(|m| m.cost_usd)
            .filter(|&v| v > 0.0)
        {
            title.push_str(" · ");
            title.push_str(&if usd < 0.001 {
                "<$0.001".to_owned()
            } else {
                ui::usd(usd)
            });
        }
    }
    title
}

fn output(p: Paint, key: &str, src: &str, state: &State) -> El {
    let body = text(src.to_owned())
        .font(ui::fig(p, 13.0))
        .color(p.text())
        .selectable(true);
    col()
        .child(rule(p))
        .key(key.to_owned())
        .w_full()
        .child(if state.wrap {
            body.wrap().w_full()
        } else {
            col()
                .key("output-x")
                .w_full()
                .scroll_x()
                .child(body.nowrap())
        })
}

fn observation(
    p: Paint,
    i: usize,
    r: usize,
    res: &tb_core::ObservationResult,
    state: &State,
    terms: &Terms,
) -> El {
    let src = if res.content.is_null() || res.content.as_str() == Some("") {
        res.content.to_string()
    } else {
        data::value_text(&res.content)
    };
    let total = src.lines().count();
    let max = limit(state);
    let folded = total > max && !state.display(i).unwrap_or(false);
    let preview;
    let shown = if folded {
        let cut = excerpt(&src, terms, max);
        preview = cut
            .as_deref()
            .unwrap_or(&src)
            .lines()
            .take(max + usize::from(cut.is_some()))
            .collect::<Vec<_>>()
            .join("\n");
        &preview
    } else {
        &src
    };
    let mut header = row()
        .w_full()
        .center_y()
        .gap(12.0)
        .child(ui::eyebrow(p, "Observation"));
    if folded {
        let label = format!("Show all {total} lines");
        header = header.child(
            ui::tactile(
                row()
                    .key(format!("show-all-{i}-{r}"))
                    .role("button")
                    .label(label.clone())
                    .h(25.0)
                    .center_y(),
                p,
            )
            .child(ui::word(p, &label, p.text()))
            .help("Show all lines  Enter")
            .on_press(move |s: &mut App, tx: &mut Tx| {
                select(s, i, tx);
                toggle_output(s, tx);
            }),
        );
    }
    col()
        .w_full()
        .gap(5.0)
        .child(ui::hrule(p))
        .child(header)
        .child(output(p, &format!("out-{r}"), shown, state))
}

fn thought_label(step: &AtifStep, live: bool) -> String {
    let duration = step
        .fields
        .get("reasoning_duration_ms")
        .or_else(|| step.extra.as_ref()?.fields.get("reasoning_duration_ms"))
        .and_then(|ms| ms.as_u64())
        .or_else(|| {
            (step.kind() == StepKind::Thinking
                && step.tool_calls.is_empty()
                && step.observation.is_none())
            .then(|| data::step_duration_ms(step))
            .flatten()
        });
    match duration {
        Some(ms) if ms > 0 => format!("Thought · {:.1}s", ms as f64 / 1000.0),
        _ if live && step.kind() == StepKind::Thinking => "Thinking…".into(),
        _ => "Thought".into(),
    }
}

pub(super) fn step_body(s: &App, p: Paint, trial: &Trial, i: usize, terms: &Terms) -> El {
    let step = &trial.steps[i];
    let state = &s.traj;
    let mut c = col().gap(9.0);
    if state.display(i) == Some(false) {
        return c
            .child(
                text(log_line(step))
                    .font(ui::fig(p, 12.5))
                    .color(p.muted())
                    .truncate()
                    .w_full(),
            )
            .child(ui::word(p, "Show full step  ↵", p.muted()));
    }

    if let Some(r) = step
        .reasoning_content
        .as_deref()
        .filter(|r| !r.trim().is_empty())
    {
        let live = trial.rec.status == TrialStatus::RunningAgent && i + 1 == trial.steps.len();
        let label = thought_label(step, live);
        let ink = rune_ui::color::mix_srgb(p.text(), p.muted(), 0.24);
        c = c.child(
            col()
                .key("reasoning")
                .w_full()
                .child(rule(p))
                .gap(6.0)
                .child(text(label).font(ui::sans(p, 13.0, 550.0)).color(p.muted()))
                .child(prose(p, r, ink)),
        );
    }
    let message = message_text(step);
    if step.kind() == StepKind::System {
        c = c
            .child(preamble(p, i, "System context"))
            .child(prompt::system(p, step, &message));
    } else if !message.trim().is_empty()
        && step.reasoning_content.as_deref().map(str::trim) != Some(message.trim())
    {
        if step.kind() == StepKind::User
            && (i == 0 || i == 1 && trial.steps[0].kind() == StepKind::System)
        {
            c = c.child(preamble(p, i, "Task instruction"));
        } else {
            let title = match step.kind() {
                StepKind::User => "User",
                StepKind::Error => "Error",
                StepKind::ToolResult => "Observation",
                _ => "Assistant",
            };
            c = c.child(ui::eyebrow(p, title));
        }
        c = c.child(prose(
            p,
            &message,
            if step.kind() == StepKind::Error {
                p.danger()
            } else {
                p.text()
            },
        ));
    }
    if i == 0 && step.kind() == StepKind::System {
        c = c.children(prompt::fallback(s, p, trial));
    }
    let results = step.observation.as_ref().map_or(&[][..], |o| &o.results);
    let mut drawn = vec![false; results.len()];
    for (n, call) in step.tool_calls.iter().enumerate() {
        c = c.child(
            text(tool_title(step, call, n))
                .key(format!("call-{n}"))
                .font(ui::fig_strong(p, 13.0))
                .color(p.text())
                .wrap()
                .w_full()
                .selectable(true),
        );
        let args = data::call_args(&call.arguments);
        c = c.child(output(
            p,
            &format!("args-{n}"),
            if args.is_empty() { "{}" } else { &args },
            state,
        ));
        for (r, res) in results.iter().enumerate() {
            if !drawn[r] && res.source_call_id.as_deref() == Some(&call.tool_call_id) {
                drawn[r] = true;
                c = c.child(observation(p, i, r, res, state, terms));
            }
        }
    }
    for (r, res) in results.iter().enumerate().filter(|(r, _)| !drawn[*r]) {
        c = c.child(observation(p, i, r, res, state, terms));
    }
    c
}
