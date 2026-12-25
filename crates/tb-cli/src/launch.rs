mod picker;
mod terminal;
use crate::{Context, offline, table};
use anyhow::{Context as _, Result, bail, ensure};
use clap::Args;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs::{self, File},
    os::unix::{fs::DirBuilderExt, process::CommandExt},
    path::Path,
    process::{Command, Stdio},
};
use tb_core::{DiscoverOptions, RunLayout, RunSpec, discover_tasks};
use tb_harnesses::{ModResolveOptions, ModStack, ResolvedModBundle};

#[derive(Args)]
pub struct RunArgs {
    /// Task paths, suite directories, @suite or globs. Defaults to all when filtering by tag.
    targets: Vec<String>,
    #[arg(long,value_parser=["local-ns","docker","modal","ssh","plugin","harbor"])]
    engine: Option<String>,
    #[arg(long,visible_alias="harness",conflicts_with="oracle",value_parser=["opencode","codex","claude-code","pi","oracle","custom"])]
    agent: Option<String>,
    /// Run the task's reference solution.
    #[arg(long)]
    oracle: bool,
    #[arg(long)]
    model: Vec<String>,
    /// Semicolon-separated axes, e.g. 'model=a,b;agent=codex,pi;mod=none,./mods'.
    #[arg(long)]
    matrix: Option<String>,
    /// Compose one stack, base first. Use the mod axis for alternatives.
    #[arg(long = "mod", value_name = "SOURCE")]
    mods: Vec<String>,
    #[arg(long, value_delimiter = ',')]
    mod_disable: Vec<String>,
    #[arg(long, value_delimiter = ',')]
    mod_enable: Vec<String>,
    #[arg(long, value_name = "PATH=VALUE")]
    mod_set: Vec<String>,
    #[arg(long)]
    mod_strip_missing_secrets: bool,
    #[arg(short = 'k', long)]
    attempts: Option<u32>,
    #[arg(short = 'j', long)]
    concurrency: Option<u32>,
    #[arg(long, value_name = "SECONDS")]
    timeout: Option<u64>,
    /// Stop scheduling new trials once reported spend reaches USD (in-process).
    #[arg(long, value_name = "USD")]
    budget: Option<f64>,
    #[arg(long)]
    detach: bool,
    #[arg(long)]
    notify: bool,
    #[arg(long)]
    name: Option<String>,
    /// Label the run. Without targets, select tasks by tag.
    #[arg(long, value_delimiter = ',')]
    tag: Vec<String>,
}

fn axes(spec: &mut RunSpec, expressions: &[String]) -> Result<()> {
    let mut seen = HashSet::new();
    for axis in expressions.iter().flat_map(|s| s.split(';')) {
        let (key, values) = axis.split_once('=').context("expected axis=value,...")?;
        let (key, dest) = match key.trim() {
            "model" => ("model", &mut spec.models),
            "agent" | "harness" => ("agent", &mut spec.harnesses),
            "mod" => ("mod", &mut spec.mods),
            _ => bail!("expected model, agent, harness or mod axis"),
        };
        ensure!(seen.insert(key), "duplicate {key} axis");
        *dest = values.split(',').map(|v| v.trim().to_owned()).collect();
        ensure!(!dest.iter().any(String::is_empty), "empty {key} variant");
    }
    Ok(())
}

fn stack_name(raw: &str, run: &RunArgs) -> Result<String> {
    if raw == "none" {
        return Ok(raw.into());
    }
    let mut parts = Vec::new();
    for layer in raw.split('+') {
        let (path, query) = layer.split_once('?').unwrap_or((layer, ""));
        ensure!(!path.is_empty(), "empty mod source");
        let path = tb_core::expand_tilde(Path::new(path), &tb_core::BaseDirs::detect().home);
        let mut name = path
            .canonicalize()
            .context("mod source unavailable")?
            .to_string_lossy()
            .into_owned();
        name = name
            .replace('%', "%25")
            .replace('+', "%2B")
            .replace('?', "%3F");
        if !query.is_empty() {
            name.push('?');
            name.push_str(query);
        }
        parts.push(name);
    }
    let last = parts.last_mut().context("missing mod source")?;
    for (key, values) in [
        ("disable", &run.mod_disable),
        ("enable", &run.mod_enable),
        ("set", &run.mod_set),
    ] {
        for v in values {
            ensure!(!v.is_empty(), "empty mod parameter");
            last.push(if last.contains('?') { '&' } else { '?' });
            let v = v
                .replace('%', "%25")
                .replace('+', "%2B")
                .replace('&', "%26");
            last.push_str(&format!("{key}={v}"));
        }
    }
    if run.mod_strip_missing_secrets {
        last.push(if last.contains('?') { '&' } else { '?' });
        last.push_str("strip-missing-secrets=true");
    }
    Ok(parts.join("+"))
}

pub fn resolve_mod(name: &str, harness: &str) -> Result<ResolvedModBundle> {
    let mut opts = ModResolveOptions::default();
    let mut sources = Vec::new();
    for layer in name.split('+') {
        let (path, query) = layer.split_once('?').unwrap_or((layer, ""));
        let mut params = Vec::new();
        for p in query.split('&').filter(|p| !p.is_empty()) {
            if let Some(value) = p.strip_prefix("strip-missing-secrets=") {
                opts.strip_missing_secrets |= value.parse::<bool>()?;
            } else {
                params.push(p);
            }
        }
        sources.push(format!("{path}?{}", params.join("&")));
    }
    let mut stack = ModStack::parse(&sources)?;
    for source in &mut stack.sources {
        source.path = urlencoding::decode(source.path.to_str().context("non-UTF8 mod path")?)?
            .as_ref()
            .into();
        for value in source
            .disable
            .iter_mut()
            .chain(&mut source.enable)
            .chain(&mut source.set)
        {
            *value = urlencoding::decode(value)?.into_owned();
        }
    }
    stack.resolve(harness, &opts)
}

impl RunArgs {
    fn plan(&self, mut vary: Vec<String>, ctx: &Context) -> Result<RunSpec> {
        ensure!(
            self.budget.is_none_or(|x| x.is_finite() && x > 0.),
            "budget must be finite and positive"
        );
        let mut spec = RunSpec::from(&ctx.config.defaults);
        let fallback = if vary.is_empty() { "run" } else { "ablation" };
        spec.name = self.name.clone().unwrap_or_else(|| {
            format!("{fallback}-{}", chrono::Utc::now().format("%Y%m%d-%H%M%S"))
        });
        spec.notify = self.notify;
        spec.tags.extend(self.tag.iter().cloned());
        let selectors: Vec<_> = self.targets.iter().filter(|v| *v != "@all").collect();
        let opts = DiscoverOptions {
            tags: if self.targets.is_empty() {
                self.tag.clone()
            } else {
                vec![]
            },
            ..DiscoverOptions::from_config(&ctx.config, None)
        };
        spec.tasks = discover_tasks(&selectors, &opts)?
            .into_iter()
            .map(|t| t.path.to_string_lossy().into_owned())
            .collect();
        ensure!(!spec.tasks.is_empty(), "no matching tasks");
        if let Some(engine) = &self.engine {
            spec.engine = engine.clone();
        }
        if let Some(agent) = &self.agent {
            spec.harnesses = vec![agent.clone()];
        }
        if self.oracle {
            spec.harnesses = vec!["oracle".into()];
            spec.models.clear();
        }
        if !self.model.is_empty() {
            spec.models = self.model.clone();
        }
        spec.k = self.attempts.unwrap_or(spec.k);
        spec.concurrency = self.concurrency.or(spec.concurrency);
        spec.timeout_secs = self.timeout.or(spec.timeout_secs);
        vary.extend(self.matrix.iter().cloned());
        axes(&mut spec, &vary)?;
        ensure!(
            !self.oracle || spec.harnesses == ["oracle"],
            "--oracle conflicts with agent axis"
        );
        for agent in &spec.harnesses {
            tb_harnesses::lookup(agent)?;
        }
        if spec.harnesses.len() == 1
            && let Some(cfg) = ctx.config.harnesses.get(&spec.harnesses[0])
        {
            if spec.models.is_empty() {
                spec.models.extend(cfg.model.clone());
            }
            if self.mods.is_empty()
                && spec.mods.is_empty()
                && let Some(stack) = &cfg.mods
                && !stack.is_empty()
            {
                spec.mods.push(stack.join("+"));
            }
        }
        if !self.mods.is_empty() {
            let base = self.mods.join("+");
            if spec.mods.is_empty() {
                spec.mods.push(base);
            } else {
                for name in &mut spec.mods {
                    *name = if name == "none" {
                        base.clone()
                    } else {
                        format!("{base}+{name}")
                    };
                }
            }
        }
        ensure!(
            !spec.mods.is_empty()
                || (self.mod_disable.is_empty()
                    && self.mod_enable.is_empty()
                    && self.mod_set.is_empty()),
            "mod overrides require a source"
        );
        let mut bindings = Vec::new();
        for name in &mut spec.mods {
            *name = stack_name(name, self)?;
            if name == "none" {
                continue;
            }
            ensure!(
                spec.harnesses
                    .iter()
                    .any(|a| !matches!(a.as_str(), "oracle" | "custom")),
                "mods require a configurable agent"
            );
            // Validate overrides before transmitting or persisting them, especially literal credentials.
            for agent in spec
                .harnesses
                .iter()
                .filter(|a| !matches!(a.as_str(), "oracle" | "custom"))
            {
                let bundle = resolve_mod(name, agent)?;
                bindings.extend(
                    bundle
                        .secrets
                        .env
                        .values()
                        .chain(bundle.secrets.files().values())
                        .cloned(),
                );
                if spec.harnesses.len() == 1 {
                    spec.mod_digests.insert(name.clone(), bundle.mod_digest);
                }
            }
        }
        if !bindings.is_empty() {
            let redact =
                offline::Rewriter::redacting(bindings.iter().map(|secret| secret.expose()));
            ensure!(
                !redact.contains(&serde_json::to_vec(&spec)?),
                "run metadata contains a resolved credential"
            );
        }
        spec.expand("validate")?;
        Ok(spec)
    }
}

pub async fn start(args: RunArgs, vary: Vec<String>, ctx: &Context) -> Result<Value> {
    let spec = args.plan(vary, ctx)?;
    if args.budget.is_none()
        && let Some(d) = ctx.daemon().await
    {
        let accepted = d.post("/api/runs", &serde_json::to_value(&spec)?).await?;
        let id = accepted["run_id"]
            .as_str()
            .context("daemon returned no run_id")?;
        if !ctx.json {
            println!("{id}");
        }
        if args.detach {
            return Ok(accepted);
        }
        let detail = d
            .follow(id, ctx.json, false)
            .await
            .with_context(|| format!("submitted {id}; reconnect with tb watch {id}"))?;
        if !ctx.json {
            summary(&detail);
        }
        return Ok(detail);
    }
    let id = uuid::Uuid::now_v7().to_string();
    if args.detach {
        let mut child = Command::new(std::env::current_exe()?)
            .args(["--offline", "--json", "--runs-dir"])
            .arg(&ctx.runs_dir)
            .arg("worker")
            .arg(&id)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?;
        serde_json::to_writer(
            child.stdin.take().context("worker pipe")?,
            &(spec, args.budget),
        )?;
        // Don't return a run ID until watch/show can actually open it. The child
        // emits only a JSON error if creation failed.
        let layout = RunLayout::new(&ctx.runs_dir, &id)?;
        while !layout.meta_json().try_exists()? {
            if child.try_wait()?.is_some() {
                if layout.meta_json().is_file() {
                    break;
                }
                let result: Value =
                    serde_json::from_reader(child.stdout.take().context("worker response")?)?;
                bail!(
                    "{}",
                    result["error"].as_str().unwrap_or("offline worker failed")
                );
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        if !ctx.json {
            println!("{id}");
        }
        return Ok(json!({"run_id":id,"pid":child.id()}));
    }
    local(ctx, &id, spec, args.budget, false).await
}

pub async fn local(
    ctx: &Context,
    id: &str,
    spec: RunSpec,
    budget: Option<f64>,
    resume: bool,
) -> Result<Value> {
    let layout = RunLayout::new(&ctx.runs_dir, id)?;
    if !resume {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&ctx.runs_dir)?;
        fs::DirBuilder::new().mode(0o700).create(layout.dir())?;
    }
    let guard = File::options()
        .create(!resume)
        .write(true)
        .truncate(false)
        .open(layout.dir().join("offline.lock"))?;
    guard.try_lock().context("run is already active")?;
    if resume {
        let flag = layout.dir().join("cancel.requested");
        if flag.try_exists()? {
            fs::remove_file(flag)?;
        }
    } else if let Some(value) = budget {
        tb_core::atomic_write_json(&layout.dir().join("budget.json"), &value)?;
    }
    let execution = offline::execute(spec, &ctx.runs_dir, ctx.json, id, budget).await;
    if execution.is_err() && !resume && !layout.run_json().exists() {
        // Preflight failed. Remove only the empty reservation we created.
        let _ = fs::remove_file(layout.dir().join("budget.json"));
        let _ = fs::remove_file(layout.dir().join("offline.lock"));
        let _ = fs::remove_dir(layout.dir());
    }
    let result = execution?;
    if !ctx.json {
        summary(&result);
    }
    Ok(result)
}

pub async fn control(ctx: &Context, id: &str, action: &str) -> Result<Value> {
    let layout = RunLayout::new(&ctx.runs_dir, id)?;
    let value = if layout.dir().join("offline.lock").is_file() {
        let run = layout.read_run()?;
        if action == "resume" {
            let path = layout.dir().join("budget.json");
            let budget = if path.try_exists()? {
                Some(tb_core::read_json(&path)?)
            } else {
                None
            };
            return local(ctx, id, run.spec, budget, true).await;
        }
        ensure!(!run.status.is_terminal(), "run already finished");
        tb_core::atomic_write(&layout.dir().join("cancel.requested"), b"")?;
        json!({"run_id":id,"status":"cancelling"})
    } else {
        let d = ctx
            .daemon()
            .await
            .context("no local worker or reachable daemon for this run")?;
        d.post(
            &format!("/api/runs/{}/{action}", urlencoding::encode(id)),
            &json!({}),
        )
        .await?
    };
    if !ctx.json {
        println!("{id}  {}", value["status"].as_str().unwrap_or(action));
    }
    Ok(value)
}
fn summary(detail: &Value) {
    let status = detail["run"]["status"]
        .as_str()
        .or(detail["status"].as_str())
        .unwrap_or("finished");
    println!(
        "{}  {status}",
        detail["run_id"].as_str().unwrap_or_default()
    );
    if let Some(cells) = detail["cells"].as_array()
        && !cells.is_empty()
    {
        table(
            &["MODEL", "AGENT", "MOD", "PASS", "USD", "TIME"],
            cells
                .iter()
                .map(|cell| {
                    let stats = &cell["stats"];
                    vec![
                        cell["model"]
                            .as_str()
                            .filter(|m| !m.is_empty())
                            .unwrap_or("-")
                            .into(),
                        cell["harness"].as_str().unwrap_or_default().into(),
                        cell["mod_digest"]
                            .as_str()
                            .filter(|m| !m.is_empty())
                            .unwrap_or("none")
                            .chars()
                            .take(10)
                            .collect(),
                        format!("{}/{}", stats["passed"], stats["trials"]),
                        format!("{:.4}", stats["cost_usd"].as_f64().unwrap_or_default()),
                        format!(
                            "{:.2}s",
                            stats["duration_ms"].as_u64().unwrap_or_default() as f64 / 1000.
                        ),
                    ]
                })
                .collect(),
        );
    }
    if let Some(n) = detail["unpriced_trials"].as_u64().filter(|n| *n > 0) {
        eprintln!("cost excludes {n} unpriced trials");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn grid_and_stack_wire_format() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let base = tmp.path().join("base");
        let overlay = tmp.path().join("overlay");
        fs::create_dir(&base)?;
        fs::create_dir(&overlay)?;
        let parsed = crate::Cli::try_parse_from([
            "tb",
            "run",
            "@all",
            "--mod-disable",
            "mcp:linear,plugin:./tell",
            "--mod-enable",
            "skill:test",
            "--mod-set",
            "foo=a+b&c",
            "--mod-strip-missing-secrets",
        ])?;
        let crate::Command::Run { run: args, .. } = parsed.command else {
            unreachable!()
        };
        let name = stack_name(&format!("{}+{}", base.display(), overlay.display()), &args)?;
        assert!(name.ends_with("?disable=mcp:linear&disable=plugin:./tell&enable=skill:test&set=foo=a%2Bb%26c&strip-missing-secrets=true"));
        let bundle = resolve_mod(&name, "opencode")?;
        let config = &bundle.files[Path::new("opencode.json")];
        assert_eq!(serde_json::from_slice::<Value>(config)?["foo"], "a+b&c");
        let mut spec = RunSpec {
            tasks: vec!["sample".into()],
            k: 3,
            ..Default::default()
        };
        axes(
            &mut spec,
            &[format!(
                "model=~deepseek/deepseek-flash-latest,openai/gpt-6.3-astra;agent=opencode,codex;mod=none,{name}"
            )],
        )?;
        assert_eq!(spec.expand("run")?.len(), 24);
        assert!(axes(&mut spec, &["agent=codex;harness=opencode".into()]).is_err());
        Ok(())
    }
}
