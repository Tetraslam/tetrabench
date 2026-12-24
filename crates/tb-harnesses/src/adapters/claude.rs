//! Claude Code: `claude -p --output-format stream-json`.

use anyhow::{Result, bail};
use serde_json::json;

use super::{Gateway, Route, finish, invocation, push_args, set_config_root};
use crate::registry::{HarnessInvocation, HarnessRunContext};

pub(super) fn build(ctx: &HarnessRunContext) -> Result<HarnessInvocation> {
    let route = Route::parse(ctx)?;
    let mut run = invocation(ctx, "claude")?;
    set_config_root(&mut run, ctx, "CLAUDE_CONFIG_DIR")?;
    push_args(
        &mut run,
        [
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--dangerously-skip-permissions",
            "--model",
            route.model,
        ],
    );
    if let Some(effort) = route.effort_in(&["low", "medium", "high", "xhigh", "max"])? {
        push_args(&mut run, ["--effort", effort]);
    }
    // Claude Code refuses --dangerously-skip-permissions as root without this.
    run.env
        .entry("IS_SANDBOX".to_owned())
        .or_insert_with(|| "1".to_owned());

    if let Some(gateway) = Gateway::resolve(route, ctx)? {
        // Claude Code appends /v1/messages itself.
        let base_url = gateway.base_url.trim_end_matches("/v1");
        run.env
            .insert("ANTHROPIC_BASE_URL".to_owned(), base_url.to_owned());
        // Either credential outranks a stored Anthropic login, which must not
        // be sent to the gateway.
        run.env
            .insert("ANTHROPIC_API_KEY".to_owned(), String::new());
        if let Some(command) = gateway.key_command() {
            let settings = json!({ "apiKeyHelper": command }).to_string();
            push_args(&mut run, ["--settings", &settings]);
        } else {
            run.env
                .insert("ANTHROPIC_AUTH_TOKEN".to_owned(), "no-key".to_owned());
        }
        // Background and subagent calls otherwise ask for Anthropic model IDs
        // the gateway may not serve.
        for key in [
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
            "ANTHROPIC_DEFAULT_OPUS_MODEL",
            "ANTHROPIC_DEFAULT_FABLE_MODEL",
            "CLAUDE_CODE_SUBAGENT_MODEL",
        ] {
            run.env
                .entry(key.to_owned())
                .or_insert_with(|| route.model.to_owned());
        }
    } else if !matches!(route.provider, "" | "anthropic" | "claude-agent") {
        bail!(
            "Claude Code cannot reach provider `{}`; use anthropic, openrouter, litellm, or llama",
            route.provider
        );
    }
    finish(&mut run, ctx)?;
    Ok(run)
}
