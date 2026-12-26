//! Lazy, per-router discovery. Only public identifiers and credential presence
//! cross this boundary, never config tables, command diagnostics or auth values.
use super::http::{ApiResult, Params};
use crate::{AppState, trial::redact::Redactor};
use axum::{Extension, Json, extract::State};
use futures_util::future::join_all;
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};
use tb_core::{
    CatalogDefaults, CatalogHarness, CatalogMod, CatalogModel, CatalogPack, CatalogProvider,
    CatalogResponse, TbConfig, expand_tilde,
};
use tb_harnesses::{AuthResolver, Provider, split_model};
use tokio::{sync::Mutex, task::spawn_blocking, time::timeout};

#[derive(Default, Clone)]
pub struct Cache(Arc<Mutex<Option<(Instant, CatalogResponse)>>>);

#[derive(Deserialize)]
pub struct Query {
    refresh: Option<u8>,
}

pub async fn get(
    State(state): State<AppState>,
    Extension(cache): Extension<Cache>,
    Params(query): Params<Query>,
) -> ApiResult<Json<CatalogResponse>> {
    let requested = Instant::now();
    let mut cache = cache.0.lock().await;
    if let Some((at, data)) = &*cache
        && at.elapsed() < Duration::from_secs(60)
        && (query.refresh != Some(1) || *at >= requested)
    {
        return Ok(Json(data.clone()));
    }
    let db = state.db.clone();
    let index = spawn_blocking(move || {
        let (models, history) = db.catalog_history()?;
        let config = &state.config;
        let defaults = &config.defaults;
        let defaults = CatalogDefaults {
            engine: defaults.engine.as_str().into(),
            harness: defaults.harness.clone(),
            models: defaults
                .models
                .iter()
                .filter(|s| public_id(s))
                .cloned()
                .collect(),
            attempts: defaults.attempts,
            concurrency: defaults.concurrency,
        };
        anyhow::Ok((models, mods(config, history), defaults))
    });
    let (index, local, mut providers, harnesses, listing) = tokio::join!(
        index,
        llama(),
        credentials(),
        harnesses(),
        command("opencode", "models", "5s")
    );
    let (mut history, mut mods, mut defaults) = index??;
    let redactor = Redactor::with_providers([]);
    let safe = |s: &str| matches!(redactor.text(s), std::borrow::Cow::Borrowed(_));
    history.retain(|model| safe(&model.id));
    defaults.models.retain(|id| safe(id));
    mods.retain(|item| item.path.as_deref().is_none_or(safe));
    let local = local.map(|mut ids| {
        ids.retain(|id| safe(id));
        ids
    });
    providers.push(CatalogProvider {
        id: "llama".into(),
        label: "llama.cpp".into(),
        ready: local.is_some(),
        detail: local.as_ref().map_or_else(
            || "Router offline".into(),
            |ids| format!("{} local models", ids.len()),
        ),
    });
    let (models, packs) = merge(
        &providers,
        history,
        &defaults.models,
        &local.unwrap_or_default(),
        &redactor.text(listing.as_deref().unwrap_or_default()),
    );
    let data = CatalogResponse {
        providers,
        models,
        packs,
        harnesses,
        mods,
        defaults,
    };
    *cache = Some((Instant::now(), data.clone()));
    Ok(Json(data))
}

async fn credentials() -> Vec<CatalogProvider> {
    join_all(
        [
            (Provider::OpenRouter, "OpenRouter"),
            (Provider::OpenAi, "OpenAI"),
            (Provider::Anthropic, "Anthropic"),
            (Provider::LiteLlm, "LiteLLM"),
        ]
        .map(|(provider, label)| async move {
            let ready = timeout(
                Duration::from_secs(3),
                spawn_blocking(move || {
                    provider == Provider::LiteLlm
                        && std::env::var("LITELLM_BASE_URL").is_ok_and(|s| !s.trim().is_empty())
                        || matches!(AuthResolver::default().provider_key(provider), Ok(Some(_)))
                }),
            )
            .await
            .is_ok_and(|result| matches!(result, Ok(true)));
            CatalogProvider {
                id: provider.id().into(),
                label: label.into(),
                ready,
                detail: if ready {
                    "Configured"
                } else {
                    "Credentials unavailable"
                }
                .into(),
            }
        }),
    )
    .await
}

async fn llama() -> Option<Vec<String>> {
    #[derive(Deserialize)]
    struct Listing {
        data: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        id: String,
    }
    let listing = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(1500))
        .build()
        .ok()?
        .get(format!("{}/models", Provider::Llama.default_base_url()))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json::<Listing>()
        .await
        .ok()?;
    Some(
        listing
            .data
            .into_iter()
            .map(|entry| entry.id)
            .filter(|id| public_id(id))
            .collect(),
    )
}

// GNU timeout owns the process group, including any binary launched by a shim.
async fn command(bin: &'static str, arg: &'static str, limit: &'static str) -> Option<String> {
    spawn_blocking(move || {
        let output = Command::new("timeout")
            .args(["-s", "KILL", limit, bin, arg])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8(output.stdout).ok())
            .flatten()
    })
    .await
    .ok()
    .flatten()
}

async fn harnesses() -> Vec<CatalogHarness> {
    join_all(
        [
            ("opencode", "OpenCode", "opencode"),
            ("claude-code", "Claude Code", "claude"),
            ("codex", "Codex", "codex"),
            ("pi", "Pi", "pi"),
            ("oracle", "Oracle", ""),
            ("noop", "No-op", ""),
            ("custom", "Custom", ""),
        ]
        .map(|(id, label, bin)| async move {
            let takes_model = !bin.is_empty();
            let output = if takes_model {
                command(bin, "--version", "2s").await
            } else {
                None
            };
            let version = output
                .as_deref()
                .and_then(|s| {
                    s.split_whitespace()
                        .map(|s| s.trim_start_matches('v'))
                        .find(|s| {
                            s.contains('.') && s.bytes().all(|c| c.is_ascii_digit() || c == b'.')
                        })
                })
                .map(str::to_owned);
            CatalogHarness {
                id: id.into(),
                label: label.into(),
                available: !takes_model || output.is_some(),
                version,
                takes_model,
            }
        }),
    )
    .await
}

fn mods(config: &TbConfig, history: Vec<String>) -> Vec<CatalogMod> {
    let home = dirs::home_dir().unwrap_or_default();
    let mut result = vec![CatalogMod {
        name: "none".into(),
        available: true,
        path: None,
    }];
    let mut seen = HashSet::new();
    let configured = config
        .harnesses
        .values()
        .chain(config.profiles.values().flat_map(|p| p.harnesses.values()))
        .flat_map(|h| h.mods.iter().flatten())
        .map(String::as_str);
    for raw in std::iter::once("~/Programming/dotagents")
        .chain(configured)
        .chain(history.iter().map(String::as_str))
    {
        let raw = raw.split('?').next().unwrap_or_default();
        if raw == "none" || !public_id(raw) || raw.contains("://") {
            continue;
        }
        let path = expand_tilde(Path::new(raw), &home);
        if !seen.insert(path.clone()) {
            continue;
        }
        let available = path.is_dir() || (path.ends_with("mod.toml") && path.is_file());
        let Some(name) = path.file_name() else {
            continue;
        };
        result.push(CatalogMod {
            name: name.to_string_lossy().into_owned(),
            path: Some(path.display().to_string()),
            available,
        });
    }
    result
}

fn public_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 512
        && !id.contains("//")
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"/:_~.+-".contains(&c))
        && !id.split('/').any(|s| {
            ["sk-", "sk_", "ghp_", "hf_", "github_pat_"]
                .iter()
                .any(|p| s.starts_with(p))
        })
}

const FRONTIER: [&str; 4] = ["Anthropic", "OpenAI", "Google", "DeepSeek"];

fn family(id: &str) -> &'static str {
    let id = id.to_ascii_lowercase();
    if split_model(&id).0 == "llama" {
        return "Local";
    }
    for (name, tokens) in [
        ("Anthropic", ["anthropic", "claude"]),
        ("OpenAI", ["openai", "gpt-"]),
        ("Google", ["google", "gemini"]),
        ("DeepSeek", ["deepseek", "deep-seek"]),
        ("Qwen", ["qwen", "alibaba"]),
        ("GLM", ["glm", "z-ai"]),
        ("xAI", ["grok", "x-ai"]),
    ] {
        if tokens.iter().any(|t| id.contains(t)) {
            return name;
        }
    }
    "Other"
}

fn fast(id: &str) -> bool {
    id.split(['-', '/', ':', '_'])
        .any(|token| matches!(token, "flash" | "mini" | "haiku" | "lite" | "nano" | "fast"))
}

// Rank current aliases and generations ahead of dated snapshots and variants.
fn rank(id: &str) -> (bool, bool, bool, bool, u32, u32) {
    let mut parts = id
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|s| s.parse::<u32>().ok())
        .filter(|n| *n < 100);
    let flagship = ["opus", "astra", "neon", "pro", "ultra"]
        .iter()
        .any(|t| id.contains(t));
    (
        !id.contains(':'),
        id.contains("latest"),
        flagship,
        !fast(id),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

fn merge(
    providers: &[CatalogProvider],
    history: Vec<CatalogModel>,
    defaults: &[String],
    local: &[String],
    listing: &str,
) -> (Vec<CatalogModel>, Vec<CatalogPack>) {
    let ready = |id: &str| {
        let (provider, native) = split_model(id);
        providers.iter().any(|p| p.ready && p.id == provider)
            && (provider != "llama" || local.iter().any(|name| name == native))
    };
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |mut model: CatalogModel| {
        if !public_id(&model.id) || !seen.insert(model.id.clone()) {
            return;
        }
        let (provider, native) = split_model(&model.id);
        model.label = native.rsplit('/').next().unwrap_or(native).into();
        model.provider = provider.into();
        model.ready = ready(&model.id);
        model.family = family(&model.id).into();
        models.push(model);
    };
    for model in history {
        add(model);
    }
    let mut insert = |id: String, source: &str| {
        add(CatalogModel {
            id,
            source: source.into(),
            ..Default::default()
        })
    };
    for id in defaults {
        insert(id.clone(), "config");
    }
    for id in local {
        insert(format!("llama/{id}"), "llama");
    }
    let mut candidates = listing
        .lines()
        .map(str::trim)
        .filter(|id| id.contains('/') && public_id(id) && ready(id))
        .collect::<Vec<_>>();
    candidates.sort_unstable_by_key(|id| (std::cmp::Reverse(rank(id)), *id));
    // Interleave families so a large provider cannot crowd out smaller ones.
    let mut counts = HashMap::new();
    let mut ordered = Vec::new();
    for id in candidates {
        let n = counts.entry(family(id)).or_insert(0);
        ordered.push((*n, id));
        *n += 1;
    }
    ordered.sort_by_key(|&(n, _)| n);
    for (_, id) in ordered.into_iter().take(120) {
        // Show OpenRouter's shorthand once instead of two identical menu entries.
        let id = id
            .strip_prefix("openrouter/")
            .filter(|id| id.starts_with('~'))
            .unwrap_or(id);
        insert(id.into(), "opencode");
    }
    let mut packs = Vec::new();
    let mut pack = |id: &str, name: &str, description: &str, ids: Vec<String>| {
        if !ids.is_empty() && (id != "recent" || ids.len() >= 2) {
            packs.push(CatalogPack {
                id: id.into(),
                name: name.into(),
                description: description.into(),
                models: ids,
            });
        }
    };
    let available = models.iter().filter(|m| m.ready);
    let best = |families: &[&str], cheap: bool| {
        families
            .iter()
            .filter_map(|family| {
                available
                    .clone()
                    .filter(|m| m.family == *family && (!cheap || fast(&m.id)))
                    .max_by_key(|m| (!fast(&m.id), rank(&m.id)))
                    .map(|m| m.id.clone())
            })
            .collect::<Vec<_>>()
    };
    let frontier = best(&FRONTIER, false);
    pack(
        "frontier",
        &format!("Frontier {}", frontier.len()),
        "One model per frontier family",
        frontier,
    );
    pack(
        "fast",
        "Fast & Cheap",
        "Fast variants across families",
        best(
            &[
                "Anthropic",
                "OpenAI",
                "Google",
                "DeepSeek",
                "Qwen",
                "GLM",
                "xAI",
            ],
            true,
        ),
    );
    pack(
        "local",
        "Local (llama.cpp)",
        "Models served on this machine",
        available
            .clone()
            .filter(|m| m.id.starts_with("llama/"))
            .map(|m| m.id.clone())
            .collect(),
    );
    pack(
        "recent",
        "Recent",
        "Recently used models",
        available
            .filter(|m| m.source == "history")
            .take(4)
            .map(|m| m.id.clone())
            .collect(),
    );
    (models, packs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_are_distinct_live_models_only() {
        let providers = ["openrouter", "llama"].map(|id| CatalogProvider {
            id: id.into(),
            ready: true,
            ..Default::default()
        });
        let history =
            ["llama/missing", "openrouter/openai/gpt-7", "llama/current"].map(|id| CatalogModel {
                id: id.into(),
                runs: 3,
                source: "history".into(),
                ..Default::default()
            });
        let listing = "openrouter/anthropic/claude-opus-6\nopenrouter/google/gemini-flash\n\
                       openrouter/openai/gpt-7\nopenrouter/~deepseek/flash-latest\n\
                       openai/not-ready\nopenrouter/sk-private\nwarning: hello\n";
        let (models, packs) = merge(
            &providers,
            history.into(),
            &["llama/current".into()],
            &["current".into()],
            listing,
        );
        assert_eq!(models.len(), 6);
        assert!(!fast("openrouter/google/gemini-pro-latest"));
        assert!(models.iter().any(|m| m.id == "~deepseek/flash-latest"));
        assert_eq!(models[1].runs, 3);
        assert!(!models[0].ready);
        let pack = |id: &str| &packs.iter().find(|p| p.id == id).unwrap().models;
        assert_eq!(pack("frontier").len(), 4);
        assert_eq!(pack("fast").len(), 2);
        assert_eq!(
            pack("recent"),
            &["openrouter/openai/gpt-7", "llama/current"]
        );
        assert_eq!(pack("local"), &["llama/current"]);
        for id in packs.iter().flat_map(|p| &p.models) {
            assert!(models.iter().any(|m| m.ready && m.id == *id));
        }
        assert!(merge(&[], models, &[], &[], listing).1.is_empty());
    }
}
