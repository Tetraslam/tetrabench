//! Codex: `codex exec --json`.
//!
//! For `openai` models the engine must bind the key as `CODEX_API_KEY`; Codex
//! ignores `OPENAI_API_KEY`. Without it, Codex uses the login in `CODEX_HOME`.

use anyhow::{Result, bail};

use super::{Gateway, Route, finish, invocation, push_args, set_config_root};
use crate::registry::{HarnessInvocation, HarnessRunContext};

pub(super) fn build(ctx: &HarnessRunContext) -> Result<HarnessInvocation> {
    let route = Route::parse(ctx)?;
    let mut run = invocation(ctx, "codex")?;
    set_config_root(&mut run, ctx, "CODEX_HOME")?;
    push_args(
        &mut run,
        [
            "exec",
            "--json",
            "--dangerously-bypass-approvals-and-sandbox",
            "--skip-git-repo-check",
            "--model",
            route.model,
        ],
    );
    if let Some(effort) = route.effort {
        push_args(&mut run, ["--effort", effort]);
    }

    if let Some(gateway) = Gateway::resolve(route, ctx)? {
        // Overrides, not a generated config.toml, so a mod's config survives.
        let id = route.provider;
        let mut provider = toml::Table::new();
        provider.insert("name".to_owned(), id.into());
        provider.insert("base_url".to_owned(), gateway.base_url.as_str().into());
        provider.insert("wire_api".to_owned(), "responses".into());
        if let Some(command) = gateway.key_command() {
            provider.insert("auth.command".to_owned(), "sh".into());
            provider.insert(
                "auth.args".to_owned(),
                vec!["-c".to_owned(), command].into(),
            );
        }
        push_args(&mut run, ["-c", &format!("model_provider=\"{id}\"")]);
        for (key, value) in provider {
            push_args(
                &mut run,
                ["-c", &format!("model_providers.{id}.{key}={value}")],
            );
        }
    } else if !matches!(route.provider, "" | "openai" | "openai-codex") {
        bail!(
            "Codex cannot reach provider `{}`; use openai, openrouter, litellm, or llama",
            route.provider
        );
    }
    finish(&mut run, ctx)?;
    Ok(run)
}
