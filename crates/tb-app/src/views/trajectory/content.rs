//! What one step says, set in three voices: quiet thinking beside a guide rule, the model's own
//! words on the open page, and each tool call as a card.

use super::cards::{self, Ctx};
use super::prompt::{self, Part};
use super::*;
use rune_kit::{Markdown, MarkdownStyle};

/// The widest a line of prose runs. Cards take the whole measure; sentences do not.
const PROSE: f32 = 680.0;

/// How a block of markdown is set.
#[derive(Clone, Copy)]
pub(super) struct Voice {
    pub ink: Color,
    pub size: f32,
    pub leading: f32,
    pub measure: f32,
}

impl Voice {
    /// What the model says: full contrast, the largest text on the page.
    pub(super) fn speech(p: Paint) -> Self {
        Self {
            ink: p.text(),
            size: 15.0,
            leading: 24.0,
            measure: PROSE,
        }
    }

    /// What the model thinks: the same face a step quieter and smaller.
    pub(super) fn thought(p: Paint) -> Self {
        Self {
            ink: rune_ui::color::mix_srgb(p.text(), p.muted(), 0.5),
            size: 14.0,
            leading: 22.0,
            measure: 640.0,
        }
    }
}

pub(super) fn prose(p: Paint, src: &str, ink: Color) -> El {
    set(
        p,
        src,
        Voice {
            ink,
            ..Voice::speech(p)
        },
        &Terms::parse(""),
    )
}

/// Markdown in `voice`, with the query's words lit. Markdown lays its own text out, so the
/// marks are given as ranges of the source rather than found in what is drawn.
pub(super) fn set(p: Paint, src: &str, voice: Voice, terms: &Terms) -> El {
    let mut body = ui::sans(p, voice.size, 400.0);
    body.line_height = voice.leading;
    let well = cards::surf(p);
    let mut style = MarkdownStyle::from_kit(p.k)
        .text(voice.ink)
        .link(voice.ink)
        .body_font(body)
        .paragraph_margin(0.0, 10.0)
        .list(18.0, 4.0)
        .inline_code_bg(p.text().alpha(if p.dark() { 0.09 } else { 0.07 }))
        .inline_code_text(voice.ink)
        .inline_code_font(0.9, 450.0)
        .inline_code_pad(4.0)
        .code_block_font(ui::fig(p, 12.5))
        .code_block(well.well, well.line)
        .code_block_radius(p.round(p.m.radii.md))
        .code_block_padding(12.0, 9.0)
        .code_margin(4.0, 12.0)
        .quote(p.spec.border_strong, 2.0, 12.0, p.muted())
        .diff(p.accent().alpha(0.11), p.danger().alpha(0.11))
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
            .heading_margin(level, 14.0, 6.0);
    }
    let lit = rune_kit::markdown::Highlight::new()
        .bg(p.text())
        .fg(p.spec.bg_window)
        .radius(1.0);
    let found = match terms.is_empty() {
        true => Vec::new(),
        false => terms.ranges(src),
    };
    Markdown::new(src)
        .highlights(found.into_iter().map(|at| (at, lit.clone())))
        .selectable(true)
        .copy_source(true)
        .scroll_wide(false)
        .render(&style)
        .w_full()
        .max_w(voice.measure)
}

pub(super) fn is_open(state: &State, i: usize, step: &AtifStep) -> bool {
    state.display(i).unwrap_or_else(|| {
        !step.observation.iter().flat_map(|o| &o.results).any(|res| {
            let long = |src: &str| src.lines().nth(cards::limit(state)).is_some();
            res.content
                .as_str()
                .map_or_else(|| long(&data::value_text(&res.content)), long)
        })
    })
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

/// Reasoning: a guide rule down the left edge, a quiet stamp, then the prose a step back.
fn thought(p: Paint, step: &AtifStep, src: &str, live: bool, terms: &Terms) -> El {
    let label = thought_label(step, live);
    let thinking = live && label.starts_with("Thinking");
    let mut stamp = row().gap(7.0).center_y().h(18.0);
    if thinking {
        stamp = stamp.child(ui::live_dot(p.accent(), 5.0));
    }
    stamp = stamp.child(
        text(label)
            .font(ui::sans(p, 12.0, 550.0))
            .color(if thinking { p.accent() } else { p.muted() })
            .nowrap(),
    );
    col()
        .key("reasoning")
        .w_full()
        .pl(14.0)
        .gap(4.0)
        .border_sides(
            [0.0, 0.0, 0.0, 2.0],
            if thinking {
                p.accent()
            } else {
                p.spec.border_strong
            },
        )
        .child(stamp)
        .child(set(p, src, Voice::thought(p), terms))
}

/// Whether step `i` opens the attempt: the launch context, or the instruction right after it.
pub(super) fn preamble(trial: &Trial, i: usize) -> Option<Part> {
    let step = trial.steps.get(i)?;
    let said = |step: &AtifStep| !message_text(step).trim().is_empty();
    match (i, step.kind()) {
        (0, StepKind::System) => Some(
            match trial
                .steps
                .get(1)
                .is_some_and(|next| next.kind() == StepKind::User && said(next))
            {
                true => Part::Top,
                false => Part::Whole,
            },
        ),
        (0, StepKind::User) if said(step) => Some(Part::Whole),
        (1, StepKind::User) if said(step) && trial.steps[0].kind() == StepKind::System => {
            Some(Part::Bottom)
        }
        _ => None,
    }
}

/// [`preamble`] as this view draws it: filtered or folded, the two halves may not sit
/// together, so each closes its own card.
pub(super) fn part(s: &App, trial: &Trial, i: usize) -> Option<Part> {
    let part = preamble(trial, i)?;
    let folded = |i: usize| s.traj.display(i) == Some(false);
    if folded(i) {
        return None;
    }
    Some(match part {
        Part::Top if s.traj.trace != Trace::All || folded(1) => Part::Whole,
        Part::Bottom if s.traj.trace != Trace::All || folded(0) => Part::Whole,
        part => part,
    })
}

pub(super) fn step_body(s: &App, p: Paint, trial: &Trial, i: usize, terms: &Terms) -> El {
    let step = &trial.steps[i];
    let state = &s.traj;
    let mut c = col().gap(12.0);
    if state.display(i) == Some(false) {
        return c.child(cards::folded(p, step));
    }
    if let Some(part) = part(s, trial, i) {
        return c.child(prompt::brief(s, p, trial, &i.to_string(), part, terms));
    }

    if let Some(r) = step
        .reasoning_content
        .as_deref()
        .filter(|r| !r.trim().is_empty())
    {
        let live = trial.rec.status == TrialStatus::RunningAgent && i + 1 == trial.steps.len();
        c = c.child(thought(p, step, r, live, terms));
    }
    let message = message_text(step);
    if step.kind() == StepKind::System {
        c = c.child(prompt::system(p, &message, terms));
    } else if !message.trim().is_empty()
        && step.reasoning_content.as_deref().map(str::trim) != Some(message.trim())
    {
        // The model's own words need no label: they are the only full-contrast prose here.
        let title = match step.kind() {
            StepKind::User => Some(("User", p.muted())),
            StepKind::Error => Some(("Error", p.danger())),
            StepKind::ToolResult => Some(("Result", p.muted())),
            _ => None,
        };
        let mut said = col().key("said").w_full().gap(5.0);
        if let Some((title, ink)) = title {
            said = said.child(ui::eyebrow(p, title).color(ink));
        }
        c = c.child(said.child(set(
            p,
            &message,
            Voice {
                ink: if step.kind() == StepKind::Error {
                    p.danger()
                } else {
                    p.text()
                },
                ..Voice::speech(p)
            },
            terms,
        )));
    }
    let results = step.observation.as_ref().map_or(&[][..], |o| &o.results);
    let cx = Ctx {
        s,
        p,
        i,
        step,
        terms,
    };
    let mut drawn = vec![false; results.len()];
    for (n, call) in step.tool_calls.iter().enumerate() {
        let mut answers = Vec::new();
        for (r, res) in results.iter().enumerate() {
            if !drawn[r] && res.source_call_id.as_deref() == Some(&call.tool_call_id) {
                drawn[r] = true;
                answers.push((r, res));
            }
        }
        c = c.child(cards::call(&cx, n, call, &answers));
    }
    for (r, res) in results.iter().enumerate().filter(|(r, _)| !drawn[*r]) {
        c = c.child(cards::orphan(&cx, r, res));
    }
    c
}
