//! Shared by offline, daemon and detached launches. Never inspect environment values
//! or include configuration bodies other than the instruction overlay.
use anyhow::{Context, Result};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BinaryHeap},
    path::Path,
};
use tb_core::{AtifStep, ModelContext, NetworkMode, TaskSpec, TrialRecord};
use tb_harnesses::ResolvedModBundle;

pub(crate) struct Capture<'a> {
    pub trial: &'a TrialRecord,
    pub task: &'a TaskSpec,
    pub model: &'a str,
    pub workdir: &'a str,
    pub argv: &'a [String],
    pub timeout_secs: Option<u64>,
    pub bundle: Option<&'a ResolvedModBundle>,
    pub overlay: Option<&'a str>,
    pub workspace: Workspace,
}

impl Capture<'_> {
    pub fn steps(self, clean: impl Fn(&str) -> String) -> Result<Vec<AtifStep>> {
        let trial = self.trial;
        let names = self.bundle.map(components).transpose()?.unwrap_or_default();
        let active = |kind: &str| {
            names
                .get(kind)
                .into_iter()
                .flatten()
                .filter(|(_, on)| **on)
                .map(|(name, _)| clean(name))
                .collect()
        };
        let config = &self.task.config;
        let network = match config
            .agent
            .network_mode
            .unwrap_or_else(|| config.environment.network())
        {
            NetworkMode::Public => "public",
            NetworkMode::NoNetwork => "none",
            NetworkMode::Allowlist => "allowlist",
        };
        let digest = self.bundle.map_or(&trial.mod_digest, |b| &b.mod_digest);
        let context = ModelContext {
            harness: clean(&trial.harness),
            harness_version: tb_harnesses::lookup(&trial.harness)
                .map(|h| h.default_version().into())
                .unwrap_or_default(),
            model: clean(self.model),
            engine: clean(&trial.engine_kind),
            workdir: clean(self.workdir),
            network: network.into(),
            timeout_secs: self.timeout_secs,
            argv: self
                .argv
                .iter()
                .map(|arg| {
                    if *arg == self.task.instruction {
                        "<instruction.md>".into()
                    } else {
                        clean(arg)
                    }
                })
                .collect(),
            mod_spec: (!matches!(trial.mod_name.as_str(), "" | "none"))
                .then(|| clean(&trial.mod_name)),
            mod_digest: (!digest.is_empty()).then(|| clean(digest)),
            plugins: active("plugin"),
            mcp_servers: active("mcp"),
            skills: active("skill"),
            agents: active("agent"),
            instructions_overlay: self.overlay.map(&clean),
            workspace_files: self
                .workspace
                .names
                .into_sorted_vec()
                .iter()
                .map(|s| clean(s))
                .collect(),
            workspace_files_total: Some(self.workspace.total),
        };
        Ok(context.into_preamble_steps(&clean(&self.task.instruction), trial.started_at.clone()))
    }
}

pub(crate) fn overlay<'a>(
    files: &'a BTreeMap<std::path::PathBuf, Vec<u8>>,
    root: &Path,
    harness: &str,
) -> Option<&'a [u8]> {
    let name = if harness == "claude-code" {
        "CLAUDE.md"
    } else {
        "AGENTS.md"
    };
    files.get(&root.join(name)).map(Vec::as_slice)
}

/// Retain only the lexicographically first 200 paths, even for large image snapshots.
#[derive(Default)]
pub(crate) struct Workspace {
    names: BinaryHeap<String>,
    total: usize,
}

impl Workspace {
    pub fn add(&mut self, name: String) {
        if name.split('/').any(|part| part == ".git") {
            return;
        }
        self.total += 1;
        self.names.push(name);
        if self.names.len() > 200 {
            self.names.pop();
        }
    }

    pub fn scan(root: &Path) -> Result<Self> {
        let mut files = Self::default();
        let mut dirs = vec![root.to_owned()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir)? {
                let entry = entry?;
                if entry.file_name() == ".git" {
                    continue;
                }
                if entry.file_type()?.is_dir() {
                    dirs.push(entry.path());
                } else {
                    files.add(
                        entry
                            .path()
                            .strip_prefix(root)?
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
            }
        }
        Ok(files)
    }
}

/// Component kind to name to whether it is enabled.
type Components = BTreeMap<&'static str, BTreeMap<String, bool>>;

pub(crate) fn components(bundle: &ResolvedModBundle) -> Result<Components> {
    let mut found = Components::new();
    for (path, bytes) in &bundle.files {
        let config: Value = match path.to_str() {
            Some("opencode.json" | "cli.json" | "settings.json" | "models.json") => {
                serde_json::from_slice(bytes).context("resolved config is not valid JSON")?
            }
            Some("config.toml") => toml::from_str(std::str::from_utf8(bytes)?)
                .map_err(|_| anyhow::anyhow!("resolved config is not valid TOML"))?,
            _ => {
                if let Some((kind, name)) = file_component(path) {
                    found.entry(kind).or_default().insert(name, true);
                }
                continue;
            }
        };
        for (kind, pointer) in [
            ("mcp", "/mcp/servers"),
            ("mcp", "/mcpServers"),
            ("mcp", "/mcp_servers"),
            ("provider", "/providers"),
            ("provider", "/provider"),
            ("agent", "/agents"),
            ("agent", "/agent"),
            ("skill", "/skills"),
            ("command", "/commands"),
            ("command", "/command"),
            ("plugin", "/enabledPlugins"),
        ] {
            let entries = config.pointer(pointer).and_then(Value::as_object);
            for (name, entry) in entries.into_iter().flatten() {
                found
                    .entry(kind)
                    .or_default()
                    .insert(redact_url(name), enabled(entry));
            }
        }
        for key in ["plugins", "plugin"] {
            for entry in config[key].as_array().into_iter().flatten() {
                let package = entry
                    .as_str()
                    .or_else(|| entry["package"].as_str())
                    .or_else(|| entry.get(0)?.as_str());
                if let Some(package) = package {
                    found
                        .entry("plugin")
                        .or_default()
                        .insert(redact_url(package), enabled(entry));
                }
            }
        }
    }
    Ok(found)
}

fn enabled(entry: &Value) -> bool {
    entry.as_bool() != Some(false)
        && entry["enabled"].as_bool() != Some(false)
        && entry["disabled"].as_bool() != Some(true)
        && entry["disable"].as_bool() != Some(true)
}

/// `skills/x/SKILL.md`, `agents/x.md` and `commands/x.md`.
fn file_component(path: &Path) -> Option<(&'static str, String)> {
    let (dir, rest) = path.to_str()?.split_once('/')?;
    match dir {
        "skills" => Some(("skill", rest.strip_suffix("/SKILL.md")?.to_owned())),
        "agents" => Some(("agent", rest.strip_suffix(".md")?.to_owned())),
        "commands" => Some(("command", rest.strip_suffix(".md")?.to_owned())),
        _ => None,
    }
}

/// Drops the userinfo and query of a URL. Other text is returned unchanged.
fn redact_url(text: &str) -> String {
    let Some((scheme, rest)) = text.split_once("://") else {
        return text.to_owned();
    };
    let rest = rest.split_once(['?', '#']).map_or(rest, |(head, _)| head);
    let (authority, path) = match rest.find('/') {
        Some(slash) => rest.split_at(slash),
        None => (rest, ""),
    };
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    format!("{scheme}://{host}{path}")
}
