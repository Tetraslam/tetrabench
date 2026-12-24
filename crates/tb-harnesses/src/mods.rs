//! Trusted, local mod sources. Resolve before entering the task sandbox.
//! `files` maps source paths to destinations relative to the config root (or
//! use a list for identical paths). `secrets` maps environment names to refs.
//! `patches` is a list of `path=value` overrides or a table of typed values.
mod config;
mod secrets;
#[cfg(test)]
mod tests;
pub use secrets::SecretStaging;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tb_core::{BaseDirs, SecretRef, expand_tilde};
use tempfile::TempDir;

use crate::auth::AuthResolver;

#[derive(Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstructionsMode {
    Replace,
    #[default]
    Append,
    Prepend,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HarnessMod {
    pub name: String,
    pub targets: Vec<String>,
    pub config_overlay: Value,
    pub instructions_mode: InstructionsMode,
    pub files: Value,
    pub plugins: Vec<Value>,
    pub mcp: Value,
    pub secrets: BTreeMap<String, SecretRef>,
    pub env: BTreeMap<String, String>,
    pub disable: Vec<String>,
    pub enable: Vec<String>,
    pub patches: Value,
}

#[derive(Clone, Default)]
pub struct ModSource {
    pub path: PathBuf,
    pub disable: Vec<String>,
    pub enable: Vec<String>,
    pub set: Vec<String>,
}

impl FromStr for ModSource {
    type Err = anyhow::Error;
    fn from_str(input: &str) -> Result<Self> {
        let (path, query) = input.split_once('?').unwrap_or((input, ""));
        ensure!(!path.is_empty(), "empty mod source");
        let mut source = Self {
            path: expand_tilde(Path::new(path), &BaseDirs::detect().home),
            ..Self::default()
        };
        for param in query.split('&').filter(|s| !s.is_empty()) {
            let (key, value) = param
                .split_once('=')
                .context("expected mod parameter=value")?;
            match key {
                "disable" => source.disable.push(value.into()),
                "enable" => source.enable.push(value.into()),
                "set" => source.set.push(value.into()),
                _ => bail!("unknown mod parameter; expected disable, enable or set"),
            }
        }
        Ok(source)
    }
}

pub struct ModResolveOptions {
    pub config_root: PathBuf,
    pub secret_root: PathBuf,
    pub auth: AuthResolver,
    pub strip_missing_secrets: bool,
    pub disable: Vec<String>,
    pub enable: Vec<String>,
    pub set: Vec<String>,
}

impl Default for ModResolveOptions {
    fn default() -> Self {
        Self {
            config_root: "/opt/tb-config".into(),
            secret_root: "/run/tb-secrets".into(),
            auth: AuthResolver::default(),
            strip_missing_secrets: false,
            disable: vec![],
            enable: vec![],
            set: vec![],
        }
    }
}

#[derive(Default)]
pub struct ModStack {
    pub sources: Vec<ModSource>,
}

#[derive(Default)]
pub struct ResolvedModBundle {
    pub mod_digest: String,
    pub files: BTreeMap<PathBuf, Vec<u8>>,
    pub executable: BTreeSet<PathBuf>,
    pub env: BTreeMap<String, String>,
    pub secrets: SecretStaging,
}

pub(crate) fn relative(path: &Path) -> Result<()> {
    ensure!(
        path.components().next().is_some()
            && path.components().all(|x| matches!(x, Component::Normal(_))),
        "expected a confined relative path"
    );
    Ok(())
}

impl ResolvedModBundle {
    /// A fresh, privately owned directory. Only expose it after this succeeds.
    pub fn materialize(&self, parent: &Path) -> Result<TempDir> {
        let dir = tempfile::tempdir_in(parent)?;
        for (name, bytes) in &self.files {
            relative(name)?;
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(&path, bytes)?;
            if self.executable.contains(name) {
                fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
            }
        }
        Ok(dir)
    }

    fn copy_tree(&mut self, root: &Path, source: &Path, dest: &Path) -> Result<()> {
        relative(source)?;
        relative(dest)?;
        let path = root.join(source);
        // `source` may be a mistyped manifest value, so it is not repeated here.
        let real = path.canonicalize().context("mod file unavailable")?;
        ensure!(real.starts_with(root), "mod file escapes source");
        let meta = path.symlink_metadata()?;
        ensure!(!meta.is_symlink(), "symlink in mod tree");
        if meta.is_dir() {
            for item in fs::read_dir(path)? {
                let name = item?.file_name();
                if matches!(
                    name.to_str(),
                    Some(".git" | "node_modules" | "__pycache__" | "target")
                ) {
                    continue;
                }
                self.copy_tree(root, &source.join(&name), &dest.join(name))?;
            }
        } else {
            ensure!(meta.is_file(), "expected a regular mod file");
            let name = path.file_name().unwrap().to_string_lossy();
            ensure!(
                !name.starts_with(".env")
                    && !matches!(
                        name.as_ref(),
                        "auth.json" | ".credentials.json" | ".npmrc" | ".netrc"
                    )
                    && !name.starts_with("id_rsa")
                    && !name.starts_with("id_ed25519")
                    && ![".pem", ".p12", "-token", "-api-key"]
                        .iter()
                        .any(|suffix| name.ends_with(suffix)),
                "credential file in mod tree"
            );
            self.executable.remove(dest);
            if meta.permissions().mode() & 0o111 != 0 {
                self.executable.insert(dest.into());
            }
            self.files.insert(dest.into(), fs::read(path)?);
        }
        Ok(())
    }

    fn digest(&mut self, harness: &str, ops: &[Value]) -> Result<()> {
        let mut hash = Sha256::new();
        hash.update(serde_json::to_vec(&(
            harness,
            &self.env,
            &self.executable,
            ops,
        ))?);
        for (path, bytes) in &self.files {
            for field in [path.as_os_str().as_encoded_bytes(), bytes] {
                hash.update((field.len() as u64).to_le_bytes());
                hash.update(field);
            }
        }
        self.mod_digest = hex::encode(hash.finalize());
        Ok(())
    }
}

#[derive(Default)]
struct Composition {
    configs: BTreeMap<String, Value>,
    bundle: ResolvedModBundle,
    plugin_roots: BTreeMap<String, PathBuf>,
    selectors: BTreeMap<String, bool>,
    bindings: BTreeMap<String, SecretRef>,
    ops: Vec<Value>,
}

impl ModStack {
    pub fn parse(sources: &[impl AsRef<str>]) -> Result<Self> {
        Ok(Self {
            sources: sources
                .iter()
                .map(AsRef::as_ref)
                .filter(|s| *s != "none")
                .map(str::parse)
                .collect::<Result<_>>()?,
        })
    }

    pub fn resolve(&self, harness: &str, opts: &ModResolveOptions) -> Result<ResolvedModBundle> {
        let (subdir, primary, instructions) = match harness {
            "opencode" => ("opencode", "opencode.json", "AGENTS.md"),
            "claude-code" => (".claude", "settings.json", "CLAUDE.md"),
            "codex" => (".codex", "config.toml", "AGENTS.md"),
            "pi" => (".pi/agent", "settings.json", "AGENTS.md"),
            _ => bail!("unsupported mod target: {harness}"),
        };
        ensure!(
            opts.config_root.is_absolute() && opts.secret_root.is_absolute(),
            "sandbox mounts must be absolute"
        );
        let mut state = Composition::default();
        for source in &self.sources {
            let base = source
                .path
                .canonicalize()
                .context("mod source unavailable")?;
            let base = if base.is_file() {
                ensure!(base.ends_with("mod.toml"), "expected mod.toml");
                base.parent().unwrap().to_owned()
            } else {
                base
            };
            let root = if base.join(subdir).is_dir() {
                base.join(subdir).canonicalize()?
            } else {
                base.clone()
            };
            ensure!(root.starts_with(&base), "mod root escapes source");
            let manifest = if base.join("mod.toml").exists() {
                base.join("mod.toml")
            } else {
                root.join("mod.toml")
            };
            let layer = if manifest.try_exists()? {
                config::parse_toml(&config::read_text(&manifest, "mod.toml")?, "mod.toml")?
            } else {
                HarnessMod::default()
            };
            if !layer.targets.is_empty() && !layer.targets.iter().any(|x| x == harness) {
                continue;
            }
            let config = state
                .configs
                .entry(primary.into())
                .or_insert_with(|| json!({}));
            // OpenCode reads both spellings, so apply both.
            let jsonc = (harness == "opencode").then_some("opencode.jsonc");
            for name in [primary].into_iter().chain(jsonc) {
                let path = root.join(name);
                if path.try_exists()? {
                    config::merge(config, config::load(&path)?);
                }
            }
            if !layer.config_overlay.is_null() {
                ensure!(
                    layer.config_overlay.is_object(),
                    "config_overlay must be a table"
                );
                config::merge(config, layer.config_overlay);
            }
            if !layer.plugins.is_empty() {
                config::merge(config, json!({"plugins":layer.plugins}));
            }
            if !layer.mcp.is_null() {
                let mcp = match harness {
                    "claude-code" => json!({"mcpServers":layer.mcp}),
                    "codex" => json!({"mcp_servers":layer.mcp}),
                    _ if layer.mcp.get("servers").is_some() => json!({"mcp":layer.mcp}),
                    _ => json!({"mcp":{"servers":layer.mcp}}),
                };
                config::merge(config, mcp);
            }
            config::patches(config, layer.patches, &mut state.ops)?;
            for op in &source.set {
                config::set(config, op, &mut state.ops)?;
            }
            for secondary in match harness {
                "opencode" => &["cli.json"][..],
                "pi" => &["models.json"],
                _ => &[],
            } {
                let path = root.join(secondary);
                if path.try_exists()? {
                    config::merge(
                        state.configs.entry((*secondary).into()).or_default(),
                        config::load(&path)?,
                    );
                }
            }
            for cfg in state.configs.values() {
                for package in config::packages(cfg) {
                    if let Some(local) = package.strip_prefix("./") {
                        relative(Path::new(local))?;
                        if root.join(local).is_dir() {
                            state.plugin_roots.insert(package.into(), root.clone());
                        }
                    }
                }
            }
            for dir in [
                "agents",
                "commands",
                "skills",
                "extensions",
                "prompts",
                "plugins",
                "hooks",
            ] {
                if root.join(dir).try_exists()? {
                    state.bundle.copy_tree(&root, dir.as_ref(), dir.as_ref())?;
                }
            }
            for path in [base.join(instructions), root.join(instructions)]
                .into_iter()
                .enumerate()
                .filter_map(|(i, p)| (i == 0 || root != base).then_some(p))
            {
                if path.try_exists()? {
                    ensure!(
                        path.symlink_metadata()?.is_file(),
                        "expected regular instructions"
                    );
                    let text = fs::read(path)?;
                    let old = state.bundle.files.entry(instructions.into()).or_default();
                    if old.is_empty() {
                        *old = text;
                    } else {
                        match layer.instructions_mode {
                            InstructionsMode::Replace => *old = text,
                            InstructionsMode::Append => {
                                old.push(b'\n');
                                old.extend(text);
                            }
                            InstructionsMode::Prepend => {
                                *old = [text, b"\n".to_vec(), std::mem::take(old)].concat()
                            }
                        }
                    }
                }
            }
            let parent = manifest.parent().unwrap();
            match layer.files {
                Value::Null => {}
                Value::Array(paths) => {
                    for p in paths {
                        let p = p.as_str().context("expected file path")?;
                        state.bundle.copy_tree(parent, p.as_ref(), p.as_ref())?;
                    }
                }
                Value::Object(paths) => {
                    for (src, dest) in paths {
                        state.bundle.copy_tree(
                            parent,
                            src.as_ref(),
                            dest.as_str().context("expected destination")?.as_ref(),
                        )?;
                    }
                }
                _ => bail!("expected file list or table"),
            }
            for (disabled, enabled) in [
                (&layer.disable, &layer.enable),
                (&source.disable, &source.enable),
            ] {
                state.select(disabled, enabled)?;
            }
            for (key, value) in &layer.env {
                SecretRef::Env(key.clone()).validate()?;
                ensure!(
                    !key.to_ascii_uppercase().ends_with("_KEY")
                        && !key.eq_ignore_ascii_case("key")
                        && !config::is_credential(key)
                        && !config::looks_like_token(value),
                    "use secrets for credentials"
                );
            }
            state.bundle.env.extend(layer.env);
            state.bindings.extend(layer.secrets);
        }
        state.select(&opts.disable, &opts.enable)?;
        for op in &opts.set {
            config::set(
                state
                    .configs
                    .entry(primary.into())
                    .or_insert_with(|| json!({})),
                op,
                &mut state.ops,
            )?;
        }
        state.finish(harness, opts)
    }
}
