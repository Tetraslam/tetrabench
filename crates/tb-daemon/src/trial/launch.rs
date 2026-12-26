//! Turns a trial into an agent process: credentials, harness layer, config, command.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use tb_core::{HarnessConfig, RunRecord, SecretRef, TaskSpec, TrialRecord};
use tb_engines::{ExecRequest, MountSpec};
use tb_harnesses::{
    AgentHarness, AuthResolver, HarnessLayer, HarnessLayerCache, HarnessRunContext,
    ModResolveOptions, Provider, ResolvedModBundle, SecretStaging, SecretString, lookup,
    split_model,
};
use tempfile::TempDir;

use super::{blocking, redact::Redactor, tmpfs, workspace::Place};
use crate::AppState;

/// Under `/run` because `local-ns` shows the host's read-only `/opt`, where nothing
/// can be mounted or created. Mods resolved for the default roots are rewritten.
pub(super) const CONFIG_ROOT: &str = "/run/tb-config";
const SECRET_ROOT: &str = "/run/tb-secrets";
const LAYER_ROOT: &str = "/run/tb-harness";
const INSTRUCTION: &str = "/instruction.md";

pub(super) fn layer_mount(layer: &HarnessLayer) -> MountSpec {
    MountSpec {
        src: layer.rootfs(),
        dst: LAYER_ROOT.into(),
        read_only: true,
        secret: false,
    }
}

/// Holds the only copies of the credentials. Dropping it removes the staged files.
pub(super) struct Launch {
    harness: &'static dyn AgentHarness,
    ctx: HarnessRunContext,
    env: BTreeMap<String, SecretString>,
    login: Option<Login>,
    base_url: Option<String>,
    staged: Option<TempDir>,
    /// Leased, so that pruning cannot remove it while mounted.
    pub layer: Option<HarnessLayer>,
}

/// A native login file, linked from where the harness looks for it.
struct Login {
    file: &'static str,
    value: SecretString,
}

/// What a sandbox has to be given, and the command to run in it.
pub(super) struct AgentCommand {
    pub copies: Vec<(PathBuf, String)>,
    pub exec: ExecRequest,
    pub model: String,
    pub overlay: Option<String>,
}

pub(super) async fn prepare(
    state: &AppState,
    run: &RunRecord,
    trial: &TrialRecord,
    task: &TaskSpec,
    bundle: Option<&ResolvedModBundle>,
) -> Result<Launch> {
    let harness = lookup(&trial.harness)?;
    let profiled;
    let config = match &run.spec.profile {
        Some(name) => {
            profiled = state.config.with_profile(name)?;
            &profiled
        }
        None => &state.config,
    };
    let settings = config
        .harnesses
        .get(harness.name())
        .cloned()
        .unwrap_or_default();
    let ctx = HarnessRunContext {
        model: trial.model.clone(),
        instruction: task.instruction.clone(),
        ..Default::default()
    };
    let cache = HarnessLayerCache::with_root(state.config.paths.cache_dir.join("layers"));
    let layer = async {
        match harness.package() {
            Some(_) => cache.ensure_layer(harness.name(), None).await.map(Some),
            None => Ok(None),
        }
    };
    // Reading 1Password blocks.
    let (mut launch, layer) =
        tokio::try_join!(blocking(move || authorize(harness, ctx, settings)), layer)?;
    launch.layer = layer;

    if let Some(bundle) = bundle {
        launch.ctx.env.extend(bundle.env.clone());
        launch.env.extend(bundle.secrets.env.clone());
    }
    let files = bundle.map(|bundle| &bundle.secrets);
    if launch.login.is_some() || files.is_some_and(|secrets| !secrets.files().is_empty()) {
        let none = SecretStaging::default();
        let dir = files.unwrap_or(&none).stage(&tmpfs()?)?;
        if let Some(login) = &launch.login {
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(dir.path().join(login.file))?
                .write_all(login.value.expose().as_bytes())?;
        }
        launch.staged = Some(dir);
    }
    Ok(launch)
}

fn authorize(
    harness: &'static dyn AgentHarness,
    mut ctx: HarnessRunContext,
    settings: HarnessConfig,
) -> Result<Launch> {
    let resolver = AuthResolver::default();
    let name = harness.name();
    ctx.env = settings.env;
    ctx.extra_args = settings.args.unwrap_or_default();
    let mut secrets = SecretStaging::default();
    let (mut login, mut base_url) = (None, None);

    if name == "custom" {
        ensure!(
            !ctx.extra_args.is_empty(),
            "the custom harness needs `args = [\"<shell command>\"]` under [harnesses.custom]"
        );
        ctx.custom_command = Some(ctx.extra_args.remove(0));
    }
    if name != "oracle" {
        if ctx.model.is_empty() {
            ctx.model = settings.model.unwrap_or_default();
        }
        if let Some(effort) = &settings.reasoning_effort {
            set_effort(name, &mut ctx, effort);
        }
        let known = Provider::from_id(split_model(&ctx.model).0).is_some();
        match &settings.auth {
            Some(profile @ SecretRef::NativeProfile(_)) => {
                let value = resolver.resolve(profile)?;
                let is_file = value.expose().starts_with('{');
                match (name, is_file) {
                    ("claude-code", false) => {
                        secrets.env.insert("CLAUDE_CODE_OAUTH_TOKEN".into(), value);
                    }
                    ("claude-code", true) => {
                        login = Some(Login {
                            file: ".credentials.json",
                            value,
                        });
                    }
                    ("codex" | "pi", true) => {
                        login = Some(Login {
                            file: "auth.json",
                            value,
                        });
                    }
                    _ => bail!("{name} cannot use {profile}; use an env: or opa: key"),
                }
            }
            auth if known => {
                let route =
                    resolver.provider(&ctx.model, auth.as_ref(), settings.base_url.as_deref());
                match route {
                    Ok(route) => {
                        ctx.bind_provider(harness, &route, &mut secrets)?;
                        base_url = Some(route.base_url);
                    }
                    // A custom command may not call the model through us at all.
                    Err(error) if name == "custom" && auth.is_none() => {
                        tracing::debug!("no provider key for the custom harness: {error:#}");
                    }
                    Err(error) => return Err(error),
                }
            }
            Some(_) => bail!("model `{}` has no provider to use `auth` with", ctx.model),
            // A mod can define its own provider and key.
            None => {}
        }
        for (variable, reference) in &settings.secrets {
            secrets
                .env
                .insert(variable.clone(), resolver.resolve(reference)?);
        }
    }
    Ok(Launch {
        harness,
        ctx,
        env: secrets.env,
        login,
        base_url,
        staged: None,
        layer: None,
    })
}

fn set_effort(harness: &str, ctx: &mut HarnessRunContext, effort: &str) {
    let mut args = |list: &[&str]| {
        ctx.extra_args
            .splice(0..0, list.iter().map(|arg| arg.to_string()));
    };
    match harness {
        "opencode" if !ctx.model.contains('#') => {
            ctx.model = format!("{}#{effort}", ctx.model);
        }
        "claude-code" => args(&["--effort", effort]),
        "codex" => args(&["-c", &format!("model_reasoning_effort={effort:?}")]),
        "pi" => args(&["--thinking", effort]),
        "custom" => {
            ctx.env.insert("TB_REASONING_EFFORT".into(), effort.into());
        }
        _ => {}
    }
}

impl Launch {
    pub fn has_credentials(&self) -> bool {
        self.staged.is_some() || !self.env.is_empty()
    }

    pub fn redactor(&self, bundle: Option<&ResolvedModBundle>) -> Redactor {
        let files = bundle.map(|bundle| bundle.secrets.files().values());
        let values = self
            .env
            .values()
            .chain(self.login.as_ref().map(|login| &login.value))
            .chain(files.into_iter().flatten());
        Redactor::with_providers(values.map(SecretString::expose))
    }

    /// Only `local-ns` shares the host's loopback.
    pub fn check_reachable(&self, engine: &str) -> Result<()> {
        let host = self
            .base_url
            .as_deref()
            .and_then(|url| url::Url::parse(url).ok())
            .and_then(|url| url.host_str().map(str::to_owned));
        let loopback = host
            .is_some_and(|host| host == "localhost" || host == "[::1]" || host.starts_with("127."));
        ensure!(
            !loopback || engine == "local-ns",
            "{} listens on this machine's loopback, which {engine} sandboxes cannot reach; use \
             the local-ns engine or a routable base_url",
            self.base_url.as_deref().unwrap_or_default()
        );
        Ok(())
    }

    pub fn secret_mount(&self, engine: &str) -> Result<Option<MountSpec>> {
        let Some(dir) = &self.staged else {
            return Ok(None);
        };
        ensure!(
            engine != "ssh",
            "the ssh engine would copy secret files to the remote disk; bind them as environment \
             variables instead"
        );
        Ok(Some(MountSpec {
            src: dir.path().into(),
            dst: SECRET_ROOT.into(),
            read_only: true,
            secret: true,
        }))
    }

    /// Lays out the files to copy under `staging`. None of them hold credentials.
    pub fn command(
        &self,
        place: &Place,
        task: &TaskSpec,
        bundle: Option<&ResolvedModBundle>,
        staging: &Path,
    ) -> Result<AgentCommand> {
        let inside = |path: &str| format!("{}{path}", place.root);
        let mut ctx = self.ctx.clone();
        ctx.workdir = inside(&place.workdir).into();
        ctx.instruction_file = inside(INSTRUCTION).into();
        ctx.env
            .insert("TB_WORKSPACE".into(), inside(&place.workdir));
        let mut copies = Vec::new();

        if self.harness.name() == "oracle" {
            ctx.env.extend(task.config.solution.env.clone());
            let solution = task.path.join("solution");
            ensure!(
                solution.join("solve.sh").is_file(),
                "the task has no solution/solve.sh"
            );
            copies.push((solution, "/solution".to_owned()));
        } else {
            let file = staging.join("instruction.md");
            write(&file, task.instruction.as_bytes(), false)?;
            copies.push((file, INSTRUCTION.to_owned()));
        }
        if let Some(layer) = &self.layer {
            ctx.binary = Some(inside(&format!("{LAYER_ROOT}/bin/{}", layer.info.binary)).into());
        }
        let has_config = self.harness.package().is_some() || bundle.is_some();
        let config_root = PathBuf::from(inside(CONFIG_ROOT));
        if has_config {
            ctx.config_root = Some(config_root.clone());
        }
        if let Some(bundle) = bundle {
            let roots = [CONFIG_ROOT, SECRET_ROOT].map(inside);
            ctx.config_files = bundle
                .files
                .iter()
                .map(|(path, bytes)| (path.clone(), relocate(bytes, &roots)))
                .collect();
        }

        let mut invocation = self.harness.build_invocation(&ctx)?;
        if self.harness.name() == "oracle" {
            for arg in &mut invocation.argv {
                if arg.starts_with("/solution/") {
                    *arg = inside(arg);
                }
            }
        }
        if has_config {
            let dir = staging.join("config");
            fs::create_dir_all(&dir)?;
            let none = BTreeSet::new();
            let executable = bundle.map_or(&none, |bundle| &bundle.executable);
            for (path, bytes) in &invocation.files {
                let relative = path
                    .strip_prefix(&config_root)
                    .with_context(|| format!("{} is outside the config root", path.display()))?;
                write(&dir.join(relative), bytes, executable.contains(relative))?;
            }
            if let Some(login) = &self.login {
                let link = dir.join(login.file);
                symlink(inside(&format!("{SECRET_ROOT}/{}", login.file)), link)?;
            }
            // Copied, not mounted: harnesses keep their state in this directory.
            copies.push((dir, CONFIG_ROOT.to_owned()));
        } else {
            ensure!(invocation.files.is_empty(), "unexpected harness files");
        }

        let mut exec = ExecRequest::new(invocation.argv);
        exec.workdir = Some(place.workdir.clone());
        exec.env = invocation.env;
        exec.env.extend(
            self.env
                .iter()
                .map(|(name, value)| (name.clone(), value.expose().to_owned())),
        );
        let overlay =
            crate::preamble::overlay(&invocation.files, &config_root, self.harness.name())
                .map(|bytes| String::from_utf8_lossy(bytes).into_owned());
        Ok(AgentCommand {
            copies,
            exec,
            model: ctx.model,
            overlay,
        })
    }
}

/// Mods name absolute sandbox paths. Point them at where this engine puts things.
fn relocate(bytes: &[u8], roots: &[String; 2]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return bytes.to_vec();
    };
    let defaults = ModResolveOptions::default();
    let mut text = text.to_owned();
    for (from, to) in [&defaults.config_root, &defaults.secret_root]
        .into_iter()
        .zip(roots)
    {
        let from = from.to_string_lossy();
        if from != to.as_str() && text.contains(&*from) {
            text = text.replace(&*from, to);
        }
    }
    text.into_bytes()
}

fn write(path: &Path, bytes: &[u8], executable: bool) -> Result<()> {
    fs::create_dir_all(path.parent().context("file has no parent")?)?;
    fs::write(path, bytes)?;
    let mode = if executable { 0o755 } else { 0o644 };
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}
