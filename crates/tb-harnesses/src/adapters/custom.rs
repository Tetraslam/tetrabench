//! Custom: a user-supplied shell command with `{instruction_file}`, `{model}`,
//! and `{workdir}` placeholders.
//!
//! Placeholders become references to exported variables, so values are never
//! parsed as shell source.

use anyhow::{Context, Result, ensure};

use super::{invocation, path_str};
use crate::registry::{HarnessInvocation, HarnessRunContext};

const PLACEHOLDERS: [(&str, &str); 3] = [
    ("{instruction_file}", "TB_INSTRUCTION_FILE"),
    ("{model}", "TB_MODEL"),
    ("{workdir}", "TB_WORKDIR"),
];

pub(super) fn build(ctx: &HarnessRunContext) -> Result<HarnessInvocation> {
    let template = ctx
        .custom_command
        .as_deref()
        .filter(|command| !command.trim().is_empty())
        .context("the custom harness needs a command")?;
    // `binary` replaces the shell. Extra args reach the command as "$@".
    let mut run = invocation(ctx, "bash")?;
    run.argv
        .extend(["-c".to_owned(), render(template)?, "tetrabench".to_owned()]);
    run.argv.extend(ctx.extra_args.iter().cloned());
    let values = [
        path_str(&ctx.instruction_file)?,
        &ctx.model,
        path_str(&ctx.workdir)?,
    ];
    for ((_, variable), value) in PLACEHOLDERS.iter().zip(values) {
        run.env.insert((*variable).to_owned(), value.to_owned());
    }
    Ok(run)
}

/// Replaces placeholders with variable references quoted for their context.
/// Other braces are ordinary shell syntax and pass through.
fn render(template: &str) -> Result<String> {
    let mut out = String::with_capacity(template.len() + 32);
    let mut quote = None;
    let mut rest = template;
    while let Some(ch) = rest.chars().next() {
        if let Some((name, variable)) = PLACEHOLDERS.iter().find(|(name, _)| rest.starts_with(name))
        {
            ensure!(
                quote != Some('\''),
                "{name} cannot expand inside single quotes; use double quotes"
            );
            if quote.is_some() {
                out.push_str(&format!("${{{variable}}}"));
            } else {
                out.push_str(&format!("\"${{{variable}}}\""));
            }
            rest = &rest[name.len()..];
            continue;
        }
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
        match (quote, ch) {
            (None | Some('"'), '\\') => {
                if let Some(escaped) = rest.chars().next() {
                    out.push(escaped);
                    rest = &rest[escaped.len_utf8()..];
                }
            }
            (None, '\'' | '"') => quote = Some(ch),
            (Some(open), _) if open == ch => quote = None,
            _ => {}
        }
    }
    Ok(out)
}
