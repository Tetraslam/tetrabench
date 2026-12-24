//! `tb mod inspect`, `tb harnesses [bake]` and `tb mine scan|inspect|draft`.
//!
//! These run in-process, so they work without the daemon.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use clap::Subcommand;
use serde_json::{Value, json};
use tb_core::{BaseDirs, MineSessionDetail, MineSessionSummary, TbConfig, expand_tilde};
use tb_harnesses::{
    AgentHarness, HarnessLayerCache, LayerStatus, ModResolveOptions, ModSource, ModStack,
    ResolvedModBundle,
};
use tb_mine::{DraftOptions, MineScanFilter};

const VERSION_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Subcommand)]
pub enum Adapters {
    /// Inspect harness mods
    Mod {
        #[command(subcommand)]
        cmd: ModCmd,
    },
    /// List harness pins, cached layers and local installs
    Harnesses {
        #[command(subcommand)]
        cmd: Option<HarnessesCmd>,
    },
    /// Mine benchmark tasks from OpenCode sessions (read-only)
    Mine {
        /// OpenCode database [default: ~/.local/share/opencode/opencode.db]
        #[arg(long, global = true, value_name = "PATH")]
        db: Option<PathBuf>,
        #[command(subcommand)]
        cmd: MineCmd,
    },
}

#[derive(Debug, Subcommand)]
pub enum ModCmd {
    /// Resolve a mod stack and show what a sandbox would get, without secret values
    Inspect {
        /// Mod sources, base first: `PATH[?disable=kind:name&enable=kind:name&set=path=value]`
        #[arg(required = true, value_name = "SOURCE")]
        sources: Vec<String>,
        /// Harness to resolve for
        #[arg(long, default_value = "opencode")]
        harness: String,
        /// Components to drop, e.g. `mcp:linear,skill:critique`
        #[arg(long, value_delimiter = ',', value_name = "KIND:NAME")]
        mod_disable: Vec<String>,
        /// Components to turn on, e.g. `mcp:context7`
        #[arg(long, value_delimiter = ',', value_name = "KIND:NAME")]
        mod_enable: Vec<String>,
        /// Config override; repeat for several
        #[arg(long, value_name = "PATH=VALUE")]
        mod_set: Vec<String>,
        /// Drop components whose secrets cannot be resolved instead of failing
        #[arg(long)]
        mod_strip_missing_secrets: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum HarnessesCmd {
    /// Build harness layers ahead of time
    Bake {
        /// Harnesses to bake, optionally `NAME@VERSION` [default: every pinned harness]
        #[arg(value_name = "HARNESS")]
        harnesses: Vec<String>,
        /// Rehash each layer's tar after baking
        #[arg(long)]
        verify: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum MineCmd {
    /// Rank sessions by how promising they look as tasks
    Scan {
        /// Lowest score to show: a fraction up to 1 (0.7), or 0-100 (70)
        #[arg(long, value_parser = parse_score)]
        min_score: Option<f64>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Text to find in the title or directory
        #[arg(long)]
        query: Option<String>,
        /// Domain tag, e.g. `perf` or `ml-infra`
        #[arg(long)]
        domain: Option<String>,
        /// Only sessions updated in the last N days
        #[arg(long, value_name = "N")]
        since_days: Option<u32>,
    },
    /// Show a session's errors, touched paths and draft instruction
    Inspect { session_id: String },
    /// Write a sanitized task directory from a session
    Draft {
        session_id: String,
        /// Task directory; must be missing or empty [default: benchmarks/mined/<SESSION_ID>]
        #[arg(long, value_name = "DIR")]
        out: Option<PathBuf>,
        /// Task name [default: the directory's name]
        #[arg(long)]
        name: Option<String>,
    },
}

pub async fn run(cmd: Adapters, ctx: &crate::Context) -> Result<Value> {
    match cmd {
        Adapters::Mod {
            cmd:
                ModCmd::Inspect {
                    sources,
                    harness,
                    mod_disable,
                    mod_enable,
                    mod_set,
                    mod_strip_missing_secrets,
                },
        } => {
            let opts = ModResolveOptions {
                strip_missing_secrets: mod_strip_missing_secrets,
                disable: mod_disable,
                enable: mod_enable,
                set: mod_set,
                ..Default::default()
            };
            let report = blocking(move || inspect_mods(&sources, &harness, &opts)).await?;
            if !ctx.json {
                print_mods(&report);
            }
            Ok(report)
        }
        Adapters::Harnesses { cmd: None } => list_harnesses(ctx).await,
        Adapters::Harnesses {
            cmd: Some(HarnessesCmd::Bake { harnesses, verify }),
        } => bake(&harnesses, verify, ctx).await,
        Adapters::Mine { db, cmd } => mine(db, cmd, ctx).await,
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .context("background task failed")?
}

// --- mods ------------------------------------------------------------------

/// Component kind to name to whether it is enabled.
type Components = BTreeMap<&'static str, BTreeMap<String, bool>>;

fn inspect_mods(sources: &[String], harness: &str, opts: &ModResolveOptions) -> Result<Value> {
    let stack = ModStack::parse(sources)?;
    let bundle = stack.resolve(harness, opts)?;
    let files: Vec<Value> = bundle
        .files
        .iter()
        .map(|(path, bytes)| {
            json!({
                "path": path,
                "bytes": bytes.len(),
                "executable": bundle.executable.contains(path),
            })
        })
        .collect();
    // Config contents, override values and env values can all hold credentials
    // that were pasted in by hand, so only their names leave this function.
    let mut report = json!({
        "harness": harness,
        "mod_digest": bundle.mod_digest,
        "config_root": opts.config_root,
        "sources": stack.sources.iter().map(source_json).collect::<Vec<_>>(),
        "disable": opts.disable,
        "enable": opts.enable,
        "set": set_paths(&opts.set),
        "strip_missing_secrets": opts.strip_missing_secrets,
        "components": components(&bundle)?,
        "files": files,
        "env": bundle.env.keys().collect::<Vec<_>>(),
        "secret_env": bundle.secrets.env.keys().collect::<Vec<_>>(),
        "secret_files": bundle.secrets.files().len(),
    });
    let secrets = bundle
        .secrets
        .env
        .values()
        .chain(bundle.secrets.files().values());
    crate::offline::Rewriter::redacting(secrets.map(|secret| secret.expose())).json(&mut report);
    crate::credentials().json(&mut report);
    Ok(report)
}

fn source_json(source: &ModSource) -> Value {
    json!({
        "path": source.path,
        "disable": source.disable,
        "enable": source.enable,
        "set": set_paths(&source.set),
    })
}

/// The dot-paths of `path=value` overrides.
fn set_paths(ops: &[String]) -> Vec<&str> {
    ops.iter()
        .map(|op| op.split_once('=').map_or(op.as_str(), |(path, _)| path))
        .collect()
}

fn components(bundle: &ResolvedModBundle) -> Result<Components> {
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

fn print_mods(report: &Value) {
    let list = |value: &Value| {
        let names: Vec<&str> = value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if names.is_empty() {
            "-".to_owned()
        } else {
            names.join(", ")
        }
    };
    let files = report["files"].as_array().map_or(&[][..], Vec::as_slice);
    let total: u64 = files.iter().filter_map(|file| file["bytes"].as_u64()).sum();
    let mut rows = vec![
        vec!["harness".to_owned(), text(&report["harness"])],
        vec!["mod digest".to_owned(), text(&report["mod_digest"])],
        vec![
            "files".to_owned(),
            format!("{} ({})", files.len(), size(total)),
        ],
        vec!["env".to_owned(), list(&report["env"])],
        vec!["secret env".to_owned(), list(&report["secret_env"])],
        vec![
            "secret files".to_owned(),
            report["secret_files"].to_string(),
        ],
    ];
    for (kind, entries) in report["components"].as_object().into_iter().flatten() {
        let names: Vec<String> = entries
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, on)| match on.as_bool() {
                Some(false) => format!("{name} (disabled)"),
                _ => name.clone(),
            })
            .collect();
        rows.push(vec![kind.clone(), names.join(", ")]);
    }
    crate::table(&["FIELD", "VALUE"], rows);
    if !files.is_empty() {
        println!();
        crate::table(
            &["FILE", "SIZE", "MODE"],
            files
                .iter()
                .map(|file| {
                    let mode = if file["executable"] == true { "x" } else { "-" };
                    vec![
                        text(&file["path"]),
                        size(file["bytes"].as_u64().unwrap_or(0)),
                        mode.to_owned(),
                    ]
                })
                .collect(),
        );
    }
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or("-").to_owned()
}

// --- harnesses -------------------------------------------------------------

fn layer_cache() -> Result<HarnessLayerCache> {
    let cwd = std::env::current_dir().context("cannot read the current directory")?;
    let config = TbConfig::load(Some(&cwd))?;
    Ok(HarnessLayerCache::with_root(
        config.paths.cache_dir.join("layers"),
    ))
}

async fn list_harnesses(ctx: &crate::Context) -> Result<Value> {
    let (layers, installs) = tokio::join!(
        blocking(|| layer_cache()?.inspect_layers()),
        futures_util::future::join_all(tb_harnesses::harnesses().map(local_install)),
    );
    let layers = layers?;

    let mut report = Vec::new();
    let mut rows = Vec::new();
    for (harness, local) in tb_harnesses::harnesses().zip(installs) {
        let pin = harness.default_version();
        let key = format!("{}-{pin}-{}", harness.name(), std::env::consts::ARCH);
        let pinned = layers.iter().find(|layer| layer.key == key);
        let cached: Vec<&LayerStatus> = layers
            .iter()
            .filter(|layer| {
                layer.key == key
                    || layer
                        .info
                        .as_ref()
                        .is_some_and(|info| info.harness == harness.name())
            })
            .collect();
        let layer_state = match pinned {
            _ if harness.package().is_none() => "not needed",
            Some(layer) if layer.info.is_some() => "cached",
            Some(_) => "incomplete",
            None => "missing",
        };
        let matches_pin = local.version.as_deref().map(|version| version == pin);

        rows.push(vec![
            harness.name().to_owned(),
            pin.to_owned(),
            match pinned {
                Some(layer) if layer.info.is_some() => {
                    format!("{layer_state} ({})", size(layer.disk_bytes))
                }
                _ => layer_state.to_owned(),
            },
            match (&local.path, &local.version) {
                (None, _) => "not found".to_owned(),
                (Some(_), Some(version)) if matches_pin == Some(false) => {
                    format!("{version} (differs from pin)")
                }
                (Some(_), Some(version)) => version.clone(),
                (Some(_), None) if harness.package().is_some() => "version unknown".to_owned(),
                (Some(_), None) => "available".to_owned(),
            },
            harness.package().unwrap_or("-").to_owned(),
        ]);
        report.push(json!({
            "name": harness.name(),
            "version": pin,
            "package": harness.package(),
            "binary": harness.binary(),
            "layer": layer_state,
            "cached_layers": cached,
            "local": {
                "available": local.path.is_some(),
                "path": local.path,
                "version": local.version,
                "matches_pin": matches_pin,
            },
        }));
    }
    if !ctx.json {
        crate::table(&["HARNESS", "PIN", "LAYER", "LOCAL", "PACKAGE"], rows);
    }
    Ok(Value::Array(report))
}

struct LocalInstall {
    path: Option<PathBuf>,
    version: Option<String>,
}

async fn local_install(harness: &'static dyn AgentHarness) -> LocalInstall {
    let path = std::env::var_os("PATH").and_then(|dirs| find_binary(harness.binary(), &dirs));
    let version = match &path {
        // `oracle` and `custom` run on bash, which has no pin to compare with.
        Some(path) if harness.package().is_some() => local_version(path).await,
        _ => None,
    };
    LocalInstall { path, version }
}

fn find_binary(name: &str, search_path: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(search_path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|path| {
            path.metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

async fn local_version(binary: &Path) -> Option<String> {
    let output = tokio::process::Command::new(binary)
        .arg("--version")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(VERSION_TIMEOUT, output)
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    // Pi has printed its version on stderr.
    find_version(&String::from_utf8_lossy(&output.stdout))
        .or_else(|| find_version(&String::from_utf8_lossy(&output.stderr)))
}

/// The first `1.2.3`-like token, without a leading `v`.
fn find_version(output: &str) -> Option<String> {
    output
        .split(|c: char| !(c.is_ascii_alphanumeric() || "._+-".contains(c)))
        .map(|token| token.strip_prefix('v').unwrap_or(token))
        .find(|token| token.starts_with(|c: char| c.is_ascii_digit()) && token.contains('.'))
        .map(str::to_owned)
}

async fn bake(requests: &[String], verify: bool, ctx: &crate::Context) -> Result<Value> {
    let targets = bake_targets(requests)?;
    let cache = layer_cache()?;
    if !ctx.json {
        let names: Vec<&str> = targets.iter().map(|(name, _)| *name).collect();
        eprintln!("baking {}", names.join(", "));
    }
    let results = futures_util::future::join_all(targets.iter().map(|(name, version)| {
        let cache = &cache;
        async move {
            let layer = cache.ensure_layer(name, version.as_deref()).await?;
            if verify {
                let layer = layer.clone();
                blocking(move || layer.verify()).await?;
            }
            anyhow::Ok(layer)
        }
    }))
    .await;

    let mut report = Vec::new();
    let mut rows = Vec::new();
    let mut failures = Vec::new();
    for ((name, _), result) in targets.iter().zip(results) {
        match result {
            Ok(layer) => {
                let info = &layer.info;
                rows.push(vec![
                    info.harness.clone(),
                    info.version.clone(),
                    size(info.tar_bytes),
                    info.digest.chars().take(12).collect(),
                    layer.rootfs().display().to_string(),
                ]);
                report.push(json!({
                    "info": info,
                    "rootfs": layer.rootfs(),
                    "tar": layer.tar_path(),
                    "verified": verify,
                }));
            }
            Err(error) => failures.push(format!("{name}: {error:#}")),
        }
    }
    if !ctx.json && !rows.is_empty() {
        crate::table(&["HARNESS", "VERSION", "TAR", "DIGEST", "ROOTFS"], rows);
    }
    if !failures.is_empty() {
        bail!(
            "{} of {} layers failed to bake\n{}",
            failures.len(),
            targets.len(),
            failures.join("\n")
        );
    }
    Ok(Value::Array(report))
}

fn bake_targets(requests: &[String]) -> Result<Vec<(&'static str, Option<String>)>> {
    if requests.is_empty() {
        return Ok(tb_harnesses::harnesses()
            .filter(|harness| harness.package().is_some())
            .map(|harness| (harness.name(), None))
            .collect());
    }
    let mut targets = Vec::new();
    for request in requests {
        let (name, version) = match request.split_once('@') {
            Some((name, version)) => (name, Some(version.to_owned())),
            None => (request.as_str(), None),
        };
        let harness = tb_harnesses::lookup(name)?;
        ensure!(
            harness.package().is_some(),
            "{name} has no layer to bake; it runs on the sandbox's own bash"
        );
        let target = (harness.name(), version);
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    Ok(targets)
}

// --- mining ----------------------------------------------------------------

async fn mine(db: Option<PathBuf>, cmd: MineCmd, ctx: &crate::Context) -> Result<Value> {
    let dirs = BaseDirs::detect();
    let db = match db {
        Some(path) => expand_tilde(&path, &dirs.home),
        None => dirs.data.join("opencode/opencode.db"),
    };
    ensure!(db.is_file(), "no OpenCode database at {}", db.display());

    match cmd {
        MineCmd::Scan {
            min_score,
            limit,
            query,
            domain,
            since_days,
        } => {
            let filter = MineScanFilter {
                min_score,
                query,
                domain,
                limit: Some(limit),
                since_days,
            };
            let sessions = blocking(move || tb_mine::scan_sessions(db, &filter)).await?;
            if !ctx.json {
                if sessions.is_empty() {
                    println!("no matching sessions");
                } else {
                    print_sessions(&sessions);
                }
            }
            Ok(serde_json::to_value(sessions)?)
        }
        MineCmd::Inspect { session_id } => {
            let detail = blocking(move || tb_mine::inspect_session(db, &session_id)).await?;
            if !ctx.json {
                print_session(&detail);
            }
            Ok(serde_json::to_value(detail)?)
        }
        MineCmd::Draft {
            session_id,
            out,
            name,
        } => {
            let out = match out {
                Some(path) => expand_tilde(&path, &dirs.home),
                None => Path::new("benchmarks/mined").join(&session_id),
            };
            let opts = DraftOptions { name };
            let draft = blocking(move || tb_mine::draft_task(db, &session_id, &out, &opts)).await?;
            if !ctx.json {
                println!("drafted {}", draft.task_dir.display());
                for warning in &draft.warnings {
                    println!("  todo: {warning}");
                }
            }
            Ok(serde_json::to_value(draft)?)
        }
    }
}

/// Scores are 0-100 internally; values up to 1 are read as fractions of that.
fn parse_score(input: &str) -> Result<f64, String> {
    let score: f64 = input.parse().map_err(|_| "expected a number".to_owned())?;
    if !(0.0..=100.0).contains(&score) {
        return Err("expected a score from 0 to 100".to_owned());
    }
    Ok(if score <= 1.0 { score * 100.0 } else { score })
}

fn print_sessions(sessions: &[MineSessionSummary]) {
    let rows = sessions
        .iter()
        .map(|session| {
            vec![
                session.session_id.clone(),
                format!("{:.0}", session.score),
                session.retries.to_string(),
                session.tool_calls.to_string(),
                minutes(session.duration_ms),
                session.tags.join(","),
                one_line(&session.title, 60),
            ]
        })
        .collect();
    crate::table(
        &[
            "SESSION", "SCORE", "RETRIES", "TOOLS", "TIME", "TAGS", "TITLE",
        ],
        rows,
    );
}

fn print_session(detail: &MineSessionDetail) {
    print_sessions(std::slice::from_ref(&detail.session));
    println!("\ndirectory: {}", detail.session.directory.display());
    for (heading, items) in [("errors", &detail.errors), ("touched", &detail.diffs)] {
        if !items.is_empty() {
            println!("\n{heading} ({})", items.len());
            for item in items {
                println!("  {}", one_line(item, 160));
            }
        }
    }
    if let Some(preview) = &detail.draft_preview {
        println!("\ndraft instruction\n\n{}", preview.trim_end());
    }
}

// --- formatting ------------------------------------------------------------

/// Collapses whitespace and cuts to `max` characters.
fn one_line(text: &str, max: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= max {
        return line;
    }
    let mut cut: String = line.chars().take(max.saturating_sub(3)).collect();
    cut.push_str("...");
    cut
}

fn minutes(ms: u64) -> String {
    match ms / 60_000 {
        0 => format!("{}s", ms / 1000),
        total @ 1..60 => format!("{total}m"),
        total => format!("{}h{:02}m", total / 60, total % 60),
    }
}

fn size(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{:.1} kB", bytes as f64 / 1e3),
        1_000_000..1_000_000_000 => format!("{:.1} MB", bytes as f64 / 1e6),
        _ => format!("{:.1} GB", bytes as f64 / 1e9),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Debug, Parser)]
    struct Cli {
        #[command(flatten)]
        root: Root,
        #[command(subcommand)]
        cmd: Adapters,
    }

    #[derive(Debug, clap::Args)]
    struct Root {
        #[arg(long, global = true)]
        json: bool,
    }

    #[test]
    fn parses_documented_commands() {
        use clap::CommandFactory as _;
        Cli::command().debug_assert();
        for line in [
            "tb mod inspect ./a ./b --harness codex --mod-disable mcp:x,skill:y --mod-set a.b=1,2",
            "tb harnesses --json",
            "tb harnesses bake opencode@2.6.7 pi --verify",
            "tb mine scan --min-score 0.7 --limit 20 --db /tmp/x.db",
            "tb mine inspect ses_1",
            "tb mine draft ses_1 --out ./benchmarks/mined/my-task",
        ] {
            Cli::try_parse_from(line.split(' ')).unwrap_or_else(|e| panic!("{line}: {e}"));
        }
        assert!(Cli::try_parse_from(["tb", "mod", "inspect"]).is_err());
        let cli = Cli::try_parse_from(["tb", "harnesses", "--json"]).unwrap();
        assert!(cli.root.json);
    }

    #[test]
    fn scores_accept_both_scales() {
        assert_eq!(parse_score("0.5"), Ok(50.0));
        assert_eq!(parse_score("70"), Ok(70.0));
        for bad in ["-1", "101", "NaN", "x"] {
            assert!(parse_score(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn mod_report_has_names_but_no_values() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        std::fs::write(
            root.join("opencode.json"),
            r#"{"mcp":{"servers":{"docs":{"url":"https://x/?k=hunter2"},"off":{"enabled":false}}},
                "plugins":["git+https://bob:hunter2@example.com/p?t=hunter2"]}"#,
        )?;
        std::fs::write(root.join("mod.toml"), "[env]\nPLAIN = \"hunter2\"\n")?;
        std::fs::create_dir_all(root.join("skills/critique"))?;
        std::fs::write(root.join("skills/critique/SKILL.md"), "hunter2")?;

        let source = format!("{}?set=note=hunter2", root.display());
        let opts = ModResolveOptions {
            set: vec!["other.note=hunter2".into()],
            ..Default::default()
        };
        let report = inspect_mods(&[source], "opencode", &opts)?;
        assert!(!report.to_string().contains("hunter2"), "{report}");
        assert_eq!(report["env"], json!(["PLAIN"]));
        assert_eq!(report["set"], json!(["other.note"]));
        assert_eq!(report["sources"][0]["set"], json!(["note"]));
        assert_eq!(
            report["components"],
            json!({
                "mcp": {"docs": true, "off": false},
                "plugin": {"git+https://example.com/p": true},
                "skill": {"critique": true},
            })
        );
        Ok(())
    }

    #[test]
    fn finds_versions_in_vendor_output() {
        for (output, version) in [
            ("2.1.358 (Claude Code)\n", "2.1.358"),
            ("codex-cli 0.180.0\n", "0.180.0"),
            ("opencode v2.6.7", "2.6.7"),
        ] {
            assert_eq!(find_version(output).as_deref(), Some(version));
        }
        assert_eq!(find_version("no version here."), None);
    }

    #[test]
    fn bake_targets_skip_layerless_harnesses() -> Result<()> {
        assert!(bake_targets(&[])?.iter().all(|(name, _)| *name != "oracle"));
        assert!(bake_targets(&["oracle".into()]).is_err());
        assert_eq!(
            bake_targets(&["pi@1.2.3".into(), "pi@1.2.3".into()])?,
            [("pi", Some("1.2.3".to_owned()))]
        );
        Ok(())
    }
}
