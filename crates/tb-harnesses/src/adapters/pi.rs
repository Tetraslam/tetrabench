//! Pi: `pi --print --mode json`.

use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};

use super::{Gateway, Route, finish, invocation, push_args, set_config_root};
use crate::registry::{HarnessInvocation, HarnessRunContext};

/// Relative to the config root.
const MODELS_FILE: &str = "models.json";

pub(super) fn build(ctx: &HarnessRunContext) -> Result<HarnessInvocation> {
    let route = Route::parse(ctx)?;
    let mut run = invocation(ctx, "pi")?;
    set_config_root(&mut run, ctx, "PI_CODING_AGENT_DIR")?;
    push_args(&mut run, ["--print", "--mode", "json"]);
    if !route.provider.is_empty() {
        push_args(&mut run, ["--provider", route.provider]);
    }
    push_args(&mut run, ["--model", route.model]);

    // OpenRouter is in Pi's catalog and reads OPENROUTER_API_KEY itself.
    if route.provider != "openrouter"
        && let Some(gateway) = Gateway::resolve(route, ctx)?
    {
        // Pi only takes custom endpoints from models.json. Without an isolated
        // root that would mean editing the user's own ~/.pi/agent.
        let root = ctx
            .config_root
            .as_deref()
            .with_context(|| format!("Pi needs an isolated config root for {}", route.provider))?;
        let existing = ctx.config_files.get(Path::new(MODELS_FILE));
        let config = models_config(route, &gateway, existing.map(Vec::as_slice))?;
        run.files.insert(root.join(MODELS_FILE), config);
    }
    finish(&mut run, ctx)?;
    Ok(run)
}

/// Adds the gateway to the `models.json` a mod supplied, if any.
fn models_config(route: Route<'_>, gateway: &Gateway, existing: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut config: Map<String, Value> = match existing {
        Some(bytes) => {
            serde_json::from_slice(bytes).context("models.json must be a JSON object")?
        }
        None => Map::new(),
    };
    // A leading `!` makes Pi run the rest as a command.
    let api_key = match gateway.key_command() {
        Some(command) => format!("!{command}"),
        None => "no-key".to_owned(),
    };
    config
        .entry("providers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("models.json `providers` must be an object")?
        .entry(route.provider)
        .or_insert_with(|| {
            json!({
                "baseUrl": gateway.base_url,
                "api": "openai-completions",
                "apiKey": api_key,
                "models": [{ "id": route.model }],
            })
        });
    Ok(serde_json::to_vec_pretty(&config)?)
}
