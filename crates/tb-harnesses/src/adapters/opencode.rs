//! OpenCode V2: `opencode run --format json`.

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};

use super::{Gateway, Route, env, finish, invocation, push_args, set_config_root};
use crate::registry::{HarnessInvocation, HarnessRunContext};

const CONFIG_CONTENT: &str = "OPENCODE_CONFIG_CONTENT";

pub(super) fn build(ctx: &HarnessRunContext) -> Result<HarnessInvocation> {
    let route = Route::parse(ctx)?;
    let mut run = invocation(ctx, "opencode")?;
    set_config_root(&mut run, ctx, "OPENCODE_CONFIG_DIR")?;

    let mut model = if route.provider.is_empty() {
        route.model.to_owned()
    } else {
        format!("{}/{}", route.provider, route.model)
    };
    if let Some(variant) = route.effort {
        model = format!("{model}#{variant}");
    }
    // --standalone keeps the trial off the shared background service, which
    // would ignore this environment. --title skips the title-generation call.
    push_args(
        &mut run,
        [
            "run",
            "--format",
            "json",
            "--model",
            &model,
            "--auto",
            "--standalone",
            "--title",
            "tetrabench",
        ],
    );
    // Without this, reasoning is left out of the JSON stream too. OpenCode
    // rejects a repeated flag.
    if !ctx.extra_args.iter().any(|arg| arg == "--thinking") {
        push_args(&mut run, ["--thinking"]);
    }

    // OpenRouter is in OpenCode's catalog and reads OPENROUTER_API_KEY itself.
    if route.provider != "openrouter"
        && let Some(gateway) = Gateway::resolve(route, ctx)?
    {
        let config = provider_config(route, &gateway, env(ctx, CONFIG_CONTENT))?;
        run.env.insert(CONFIG_CONTENT.to_owned(), config);
    }
    finish(&mut run, ctx)?;
    Ok(run)
}

/// Adds the gateway to any inline config the caller already supplied.
fn provider_config(route: Route<'_>, gateway: &Gateway, inline: Option<&str>) -> Result<String> {
    let mut config: Map<String, Value> = match inline {
        Some(text) => serde_json::from_str(text)
            .with_context(|| format!("{CONFIG_CONTENT} must be a JSON object"))?,
        None => Map::new(),
    };
    let api_key = match gateway.key_env {
        Some(name) => format!("{{env:{name}}}"),
        None => "no-key".to_owned(),
    };
    config
        .entry("providers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .with_context(|| format!("{CONFIG_CONTENT} `providers` must be an object"))?
        .entry(route.provider)
        .or_insert_with(|| {
            json!({
                "package": "@opencode/ai/providers/openai-compatible",
                "settings": { "baseURL": gateway.base_url, "apiKey": api_key },
                "models": { route.model: {} },
            })
        });
    Ok(Value::Object(config).to_string())
}
