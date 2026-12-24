//! Turns a [`HarnessRunContext`] into the exact process each agent CLI needs.
//!
//! The engine binds credentials at spawn, under [`Provider::key_env`]. Nothing
//! built here contains one: argv, env, and files only name the variable.

mod claude;
mod codex;
mod custom;
mod opencode;
mod oracle;
mod pi;

use std::path::Path;

use anyhow::{Context, Result, bail, ensure};

use crate::auth::{Provider, split_model};
use crate::registry::{HarnessInvocation, HarnessRunContext};

/// Linux rejects any single argv entry of 128 KiB or more (`MAX_ARG_STRLEN`).
const MAX_ARG_BYTES: usize = 128 * 1024 - 1;

pub(crate) fn build(name: &str, ctx: &HarnessRunContext) -> Result<HarnessInvocation> {
    match name {
        "opencode" => opencode::build(ctx),
        "claude" | "claude-code" => claude::build(ctx),
        "codex" => codex::build(ctx),
        "pi" => pi::build(ctx),
        "custom" => custom::build(ctx),
        "oracle" => oracle::build(ctx),
        _ => bail!(
            "unknown harness `{name}` (expected opencode, claude, codex, pi, custom, or oracle)"
        ),
    }
    .with_context(|| format!("building `{name}` invocation"))
}

/// Provider, provider-native model ID, and the reasoning effort named by a
/// `#variant` suffix. `provider` is empty for bare IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Route<'a> {
    provider: &'a str,
    model: &'a str,
    effort: Option<&'a str>,
}

impl<'a> Route<'a> {
    fn parse(ctx: &'a HarnessRunContext) -> Result<Self> {
        let (provider, model) = split_model(&ctx.model);
        let (model, effort) = match model.split_once('#') {
            Some((model, effort)) => (model, Some(effort)),
            None => (model, None),
        };
        ensure!(!model.trim().is_empty(), "a model is required");
        ensure!(effort != Some(""), "empty `#` variant in `{}`", ctx.model);
        Ok(Self {
            provider,
            model,
            effort,
        })
    }

    /// The effort, if any, checked against `levels`. Claude Code and Pi only
    /// warn about a level they do not know, then run at their default.
    fn effort_in(&self, levels: &[&str]) -> Result<Option<&'a str>> {
        if let Some(effort) = self.effort {
            ensure!(
                levels.contains(&effort),
                "unknown effort `{effort}` (expected {})",
                levels.join(", ")
            );
        }
        Ok(self.effort)
    }
}

/// An endpoint the agent CLIs need to be told about.
#[derive(Debug, PartialEq, Eq)]
struct Gateway {
    /// Ends in `/v1`.
    base_url: String,
    key_env: Option<&'static str>,
}

impl Gateway {
    /// `None` for providers that are not gateways.
    fn resolve(route: Route<'_>, ctx: &HarnessRunContext) -> Result<Option<Self>> {
        let Some(provider) = Provider::from_id(route.provider) else {
            return Ok(None);
        };
        let base_url = match provider {
            Provider::Anthropic | Provider::OpenAi => return Ok(None),
            Provider::OpenRouter => provider.default_base_url(),
            Provider::Llama => {
                env(ctx, "LLAMA_BASE_URL").unwrap_or_else(|| provider.default_base_url())
            }
            Provider::LiteLlm => {
                env(ctx, "LITELLM_BASE_URL").context("litellm models need LITELLM_BASE_URL")?
            }
        };
        Ok(Some(Self {
            base_url: v1_url(base_url),
            key_env: provider.key_env(),
        }))
    }

    /// Shell command printing the key at run time. `None` for keyless
    /// providers. A proxy may also run without a key, but the CLIs reject an
    /// empty one.
    fn key_command(&self) -> Option<String> {
        self.key_env
            .map(|name| format!("printf %s \"${{{name}:-no-key}}\""))
    }
}

fn v1_url(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    if url.ends_with("/v1") {
        url.to_owned()
    } else {
        format!("{url}/v1")
    }
}

/// Non-empty variable from the trial environment.
fn env<'a>(ctx: &'a HarnessRunContext, key: &str) -> Option<&'a str> {
    ctx.env
        .get(key)
        .map(String::as_str)
        .filter(|value| !value.is_empty())
}

fn path_str(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("path is not UTF-8: {}", path.display()))
}

/// Inline instruction, or a pointer to the instruction file when the text is
/// missing or too large for one argv entry.
fn prompt(ctx: &HarnessRunContext) -> Result<String> {
    ensure!(
        !ctx.instruction.contains('\0'),
        "instruction contains a NUL byte"
    );
    if !ctx.instruction.trim().is_empty() && ctx.instruction.len() < MAX_ARG_BYTES {
        return Ok(ctx.instruction.clone());
    }
    ensure!(
        !ctx.instruction_file.as_os_str().is_empty(),
        "instruction is empty or too large for argv, and no instruction file is set"
    );
    Ok(format!(
        "Read the task instructions in {} and complete them.",
        path_str(&ctx.instruction_file)?
    ))
}

/// Starts an invocation with `binary` (or `default`) and the trial environment.
fn invocation(ctx: &HarnessRunContext, default: &str) -> Result<HarnessInvocation> {
    let program = match &ctx.binary {
        Some(binary) => path_str(binary)?,
        None => default,
    };
    Ok(HarnessInvocation {
        argv: vec![program.to_owned()],
        env: ctx.env.clone(),
        files: Default::default(),
        workdir: ctx.workdir.clone(),
    })
}

/// Points the CLI's config directory variable at the isolated config root.
fn set_config_root(
    invocation: &mut HarnessInvocation,
    ctx: &HarnessRunContext,
    variable: &str,
) -> Result<()> {
    if let Some(root) = &ctx.config_root {
        invocation
            .env
            .insert(variable.to_owned(), path_str(root)?.to_owned());
    }
    Ok(())
}

fn push_args<const N: usize>(invocation: &mut HarnessInvocation, args: [&str; N]) {
    invocation.argv.extend(args.map(str::to_owned));
}

/// Appends user args, then the prompt behind `--` so a leading dash is safe.
fn finish(invocation: &mut HarnessInvocation, ctx: &HarnessRunContext) -> Result<()> {
    invocation.argv.extend(ctx.extra_args.iter().cloned());
    invocation.argv.push("--".to_owned());
    invocation.argv.push(prompt(ctx)?);
    Ok(())
}

#[cfg(test)]
mod tests;
