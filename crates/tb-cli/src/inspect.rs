//! Inspection, comparison and export of runs, through the daemon or straight from disk.
//!
//! Statistics are always computed here from trial records, so both paths give the same numbers.
mod index;
mod source;
#[cfg(test)]
mod tests;
mod verifiers;

use anyhow::{Context as _, Result, bail, ensure};
use clap::{Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{IsTerminal, Read, Write},
    path::PathBuf,
    str::FromStr,
};
use tb_core::{
    AggregateStats, AtifStep, FailureCluster, LogStream, MatrixCell, MatrixResponse, ParetoPoint,
    RunDiff, RunRecord, RunStatus, RunSummary, RunsQuery, SearchHit, SearchQuery, SqlRequest,
    SqlResponse, TaskFlip, TrialRecord, TrialStatus, Verdict, cluster_failures, pareto_frontier,
    pass_at_k, pass_pow_k, wilson_ci_95, write_trials_parquet,
};
use urlencoding::encode;

/// The same as the daemon, so `/api/diff` reports identical intervals.
const RESAMPLES: usize = 10_000;
const SEED: u64 = 0x7e72_abe2;
/// `tb diff --fail-on-regression` status when B regressed. Errors exit 1 and usage 2.
const REGRESSION_EXIT: i32 = 3;
/// Lines shown per block of a trace before `--full` is needed.
const PREVIEW_LINES: usize = 12;

#[derive(Debug, Subcommand)]
pub enum Inspect {
    /// List runs, newest first.
    Ls {
        /// queued, running, completed, failed or cancelled.
        #[arg(long)]
        status: Option<RunStatus>,
        #[arg(long)]
        tag: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        harness: Option<String>,
        /// Match part of the run name or ID.
        #[arg(short, long)]
        query: Option<String>,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// Show a run's pass rates, cost and task matrix.
    Show {
        /// Run ID, unique prefix or directory.
        run: String,
    },
    /// Show a trial's steps, diff or logs.
    Trace {
        /// Trial ID, unique prefix or directory.
        trial: String,
        /// Show the full launch context and instruction.md only.
        #[arg(long, conflicts_with_all = ["step", "diff", "logs"])]
        prompt: bool,
        /// Show one step in full.
        #[arg(long)]
        step: Option<u64>,
        /// Show the workspace diff instead of the steps.
        #[arg(long)]
        diff: bool,
        /// Show a log instead of the steps.
        #[arg(long, value_enum)]
        logs: Option<Log>,
        /// Only the last N log lines.
        #[arg(long, requires = "logs")]
        tail: Option<usize>,
        /// Do not shorten long steps.
        #[arg(long)]
        full: bool,
    },
    /// Compare two runs or models task by task. Deltas are B minus A.
    ///
    /// The verdict is improved or regressed only when the paired interval excludes zero
    /// and the sign-flip test agrees; otherwise it is inconclusive.
    Diff {
        run_a: String,
        run_b: String,
        /// Use only part of run A, e.g. model=gpt-5.4,harness=codex,mod=none.
        #[arg(long, value_name = "FILTER")]
        a: Option<Filter>,
        /// Use only part of run B.
        #[arg(long, value_name = "FILTER")]
        b: Option<Filter>,
        /// Interval level for the pass-rate delta and verdict.
        #[arg(long, default_value_t = tb_core::DEFAULT_CONFIDENCE, value_parser = confidence)]
        confidence: f64,
        /// Exit with status 3 when B regressed, for CI gates.
        #[arg(long)]
        fail_on_regression: bool,
    },
    /// Rank every model, harness and mod across runs and mark the Pareto frontier.
    Matrix {
        #[arg(required = true)]
        runs: Vec<String>,
    },
    /// Group a run's failures by verifier gate or error.
    Failures { run: String },
    /// Search trajectories, logs, instructions and diffs.
    Search {
        /// Words that must all appear. Quote a phrase to match it exactly.
        #[arg(required = true)]
        query: Vec<String>,
        #[arg(long)]
        run: Option<String>,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// Query runs, trials, steps, gates and tasks with read-only SQL.
    Sql {
        /// A SELECT statement, or - to read it from stdin.
        query: String,
        #[arg(short = 'n', long, default_value_t = 1000)]
        limit: usize,
    },
    /// Write a run's trials to a Parquet file.
    Export {
        run: String,
        /// Defaults to <run-id>.parquet in the current directory.
        #[arg(long, value_name = "PATH")]
        parquet: Option<PathBuf>,
    },
    /// Export passing trajectories and their tasks as RL data.
    ///
    /// Writes rollouts.jsonl (chat messages in the Verifiers format), atif/, tasks.jsonl and
    /// tasks/. A suite or task selector exports only the tasks.
    ExportVerifiers {
        /// Run ID, run directory, @suite or task selector.
        target: String,
        /// Must be empty or not exist yet.
        #[arg(short, long)]
        out: PathBuf,
        /// Include graded trials that did not pass.
        #[arg(long)]
        all: bool,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Log {
    Agent,
    Verifier,
}

/// Selects the trials of one matrix cell.
#[derive(Debug, Clone, Default)]
pub struct Filter {
    model: Option<String>,
    harness: Option<String>,
    mods: Option<String>,
}

impl FromStr for Filter {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        let mut filter = Self::default();
        for pair in s.split(',') {
            let (key, value) = pair
                .split_once('=')
                .with_context(|| format!("expected key=value, got {pair:?}"))?;
            let slot = match key.trim() {
                "model" => &mut filter.model,
                "harness" | "agent" => &mut filter.harness,
                "mod" => &mut filter.mods,
                other => bail!("unknown key {other:?}, use model, harness or mod"),
            };
            *slot = Some(value.trim().to_owned());
        }
        Ok(filter)
    }
}

impl Filter {
    fn matches(&self, t: &TrialRecord) -> bool {
        let is = |wanted: &Option<String>, value: &str| wanted.as_ref().is_none_or(|w| w == value);
        is(&self.model, &t.model)
            && is(&self.harness, &t.harness)
            && self.mods.as_ref().is_none_or(|wanted| {
                *wanted == t.mod_name
                    || (wanted == "none" && t.mod_name.is_empty())
                    || (wanted.len() >= 6 && t.mod_digest.starts_with(wanted.as_str()))
            })
    }
}

pub async fn run(cmd: Inspect, ctx: &crate::Context) -> Result<Value> {
    match cmd {
        Inspect::Ls {
            status,
            tag,
            model,
            harness,
            query,
            limit,
        } => {
            let query = RunsQuery {
                status,
                tag,
                model,
                harness,
                q: query,
                limit: Some(limit),
            };
            ls(ctx, &query).await
        }
        Inspect::Show { run } => show(ctx, &run).await,
        Inspect::Trace {
            trial,
            prompt,
            step,
            diff,
            logs,
            tail,
            full,
        } => {
            let view = TraceView {
                prompt,
                step,
                diff,
                logs,
                tail,
                full,
            };
            trace(ctx, &trial, view).await
        }
        Inspect::Diff {
            run_a,
            run_b,
            a,
            b,
            confidence,
            fail_on_regression,
        } => {
            let diff = diff(ctx, [(run_a, a), (run_b, b)], confidence).await?;
            let value = serde_json::to_value(&diff)?;
            if fail_on_regression && diff.verdict == Verdict::Regressed {
                // A gate needs both the full document and a failing status.
                if ctx.json {
                    println!("{value}");
                }
                std::process::exit(REGRESSION_EXIT);
            }
            Ok(value)
        }
        Inspect::Matrix { runs } => matrix(ctx, &runs).await,
        Inspect::Failures { run } => failures(ctx, &run).await,
        Inspect::Search { query, run, limit } => search(ctx, query.join(" "), run, limit).await,
        Inspect::Sql { query, limit } => sql(ctx, query, limit).await,
        Inspect::Export { run, parquet } => export(ctx, &run, parquet).await,
        Inspect::ExportVerifiers { target, out, all } => {
            let done = verifiers::export(ctx, &target, &out, all).await?;
            if !ctx.json {
                let count = |key: &str| done[key].as_array().map_or(0, Vec::len);
                say(&format!(
                    "{} rollouts and {} tasks written to {}",
                    done["rollouts"],
                    done["tasks"],
                    out.display()
                ));
                if count("skipped") > 0 {
                    eprintln!("{} trials had no agent trajectory", count("skipped"));
                }
                if count("missing_tasks") > 0 {
                    eprintln!("tasks not found: {}", done["missing_tasks"]);
                }
            }
            Ok(done)
        }
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

async fn ls(ctx: &crate::Context, query: &RunsQuery) -> Result<Value> {
    let runs: Vec<RunSummary> = match ctx.daemon().await {
        Some(daemon) => {
            let mut path = format!("/api/runs?limit={}", query.limit.unwrap_or(20));
            for (key, value) in [
                ("status", &query.status.map(|status| status.to_string())),
                ("tag", &query.tag),
                ("model", &query.model),
                ("harness", &query.harness),
                ("q", &query.q),
            ] {
                if let Some(value) = value {
                    path += &format!("&{key}={}", encode(value));
                }
            }
            source::get(daemon, &path).await?
        }
        None => source::list_runs(&ctx.runs_dir, query)?,
    };
    if !ctx.json {
        if runs.is_empty() {
            eprintln!("no runs");
        } else {
            let rows = runs.iter().map(|run| {
                vec![
                    run.run_id.clone(),
                    if run.name == run.run_id {
                        "-".into()
                    } else {
                        run.name.clone()
                    },
                    run.status.to_string(),
                    format!("{}/{}", run.passed, run.finished),
                    if run.finished == run.total {
                        "-".into()
                    } else {
                        (run.total.saturating_sub(run.finished)).to_string()
                    },
                    money(run.cost_usd),
                    when(run.started_at.as_deref()),
                    run.tags.join(","),
                ]
            });
            crate::table(
                &[
                    "RUN", "NAME", "STATUS", "PASSED", "LEFT", "COST", "STARTED", "TAGS",
                ],
                rows.collect(),
            );
        }
    }
    Ok(serde_json::to_value(runs)?)
}

async fn show(ctx: &crate::Context, name: &str) -> Result<Value> {
    let found = source::find_run(ctx, name).await?;
    let run = found.record(ctx).await?;
    let trials = found.trials(ctx).await?;
    let k = u64::from(run.spec.k);
    let all: Vec<&TrialRecord> = trials.iter().collect();
    let stats = aggregate(&all, k);
    let pass_at_1 = aggregate(&all, 1).pass_at_k;
    let cells = cells(&run.run_id, &trials, k);
    if !ctx.json {
        show_run(&run, &trials, &stats, pass_at_1, &cells);
    }
    Ok(json!({
        "run": run,
        "stats": stats,
        "pass_at_1": pass_at_1,
        "cells": cells.iter().map(|cell| &cell.api).collect::<Vec<_>>(),
        "trials": trials,
    }))
}

fn show_run(
    run: &RunRecord,
    trials: &[TrialRecord],
    stats: &AggregateStats,
    pass_at_1: f64,
    cells: &[Cell],
) {
    let name = if run.spec.name.is_empty() {
        String::new()
    } else {
        format!("  {}", run.spec.name)
    };
    say(&format!("{}{name}  {}", run.run_id, run.status));
    let planned = run
        .spec
        .expand(&run.run_id)
        .map_or(0, |matrix| matrix.len());
    let finished = trials.iter().filter(|t| t.status.is_terminal()).count();
    let k = run.spec.k;
    let mut facts = vec![
        (
            "trials",
            format!("{finished}/{}", planned.max(trials.len())),
        ),
        (
            "passed",
            if stats.trials == 0 {
                "-".into()
            } else {
                format!("{}  Wilson 95% CI", rate(stats))
            },
        ),
    ];
    if stats.trials > 0 {
        facts.push(("pass@1", percent(pass_at_1)));
    }
    if k > 1 && stats.trials > 0 {
        facts.push(("pass@k", format!("{} (k={k})", percent(stats.pass_at_k))));
        facts.push(("pass^k", format!("{} (k={k})", percent(stats.pass_pow_k))));
    }
    facts.push(("cost", money(stats.cost_usd)));
    facts.push(("trial time", duration(stats.duration_ms)));
    if let Some(ms) = wall_ms(run) {
        facts.push(("wall time", duration(ms)));
    }
    facts.push(("engine", run.spec.engine.clone()));
    if !run.spec.tags.is_empty() {
        facts.push(("tags", run.spec.tags.join(", ")));
    }
    for (label, value) in facts {
        say(&format!("  {label:<11}{value}"));
    }
    if cells.len() > 1 {
        say("");
        let rows = cells.iter().map(|cell| {
            let stats = &cell.api.stats;
            vec![
                cell.label(),
                rate(stats),
                cell.cost_per_trial().map_or("?".into(), money),
                duration(cell.mean_ms() as u64),
            ]
        });
        crate::table(
            &["VARIANT", "PASSED", "COST/TRIAL", "TIME/TRIAL"],
            rows.collect(),
        );
    }
    if trials.is_empty() {
        return;
    }
    say("");
    let tasks: BTreeSet<&str> = trials.iter().map(|t| t.task_id.as_str()).collect();
    let labels: Vec<String> = cells.iter().map(Cell::label).collect();
    let mut headers = vec!["TASK"];
    if cells.len() == 1 {
        headers.push("PASSED");
    } else {
        headers.extend(labels.iter().map(String::as_str));
    }
    let rows = tasks.into_iter().map(|task| {
        let mut row = vec![task.to_owned()];
        row.extend(cells.iter().map(|cell| {
            let here: Vec<_> = trials
                .iter()
                .filter(|t| t.task_id == task && cell.holds(t))
                .collect();
            let scored = here.iter().filter(|t| scored(t)).count();
            let passed = here
                .iter()
                .filter(|t| t.status == TrialStatus::Passed)
                .count();
            match (here.first(), scored) {
                (None, _) => "-".into(),
                (Some(trial), 0) => trial.status.to_string(),
                _ => format!("{passed}/{scored}"),
            }
        }));
        row
    });
    crate::table(&headers, rows.collect());
}

struct TraceView {
    prompt: bool,
    step: Option<u64>,
    diff: bool,
    logs: Option<Log>,
    tail: Option<usize>,
    full: bool,
}

async fn trace(ctx: &crate::Context, name: &str, view: TraceView) -> Result<Value> {
    let found = source::find_trial(ctx, name).await?;
    if view.prompt {
        let steps = found.preamble(ctx).await?;
        let system = steps
            .first()
            .filter(|s| s.source == tb_core::StepSource::System);
        let context = system.and_then(|s| s.fields.get("model_context"));
        let user = steps
            .get(usize::from(system.is_some()))
            .filter(|s| s.source == tb_core::StepSource::User)
            .context("this trajectory has no initial prompt")?;
        let inferred = user
            .fields
            .get("inferred_from_task")
            .is_some_and(|v| v == true);
        if !ctx.json {
            if inferred {
                say("From task definition (inferred)");
            }
            if let Some(context) = context {
                let mut model: tb_core::ModelContext = serde_json::from_value(context.clone())?;
                let overlay = model.instructions_overlay.take();
                say("[system]");
                say(&model.render_summary());
                if let Some(digest) = model.mod_digest {
                    say(&format!("Mod digest: {digest}"));
                }
                if !model.argv.is_empty() {
                    say(&format!("Argv: {}", json!(model.argv)));
                }
                if let Some(text) = overlay {
                    say("Instructions overlay:");
                    say(&text);
                }
            } else if let Some(step) = system {
                show_step(step, usize::MAX);
            }
            say("[prompt] instruction.md");
            say(&text_of(&user.message));
        }
        return Ok(
            json!({"model_context": context, "prompt": user.message, "inferred_from_task": inferred}),
        );
    }
    let detail = found.detail(ctx).await?;
    let mut value = serde_json::to_value(&detail)?;
    if !ctx.json {
        show_trial(&detail.trial);
    }
    if view.step.is_some() || !(view.diff || view.logs.is_some()) {
        let mut steps = found.steps(ctx).await?;
        if let Some(id) = view.step {
            let count = steps.len();
            steps.retain(|step| step.step_id == id);
            ensure!(!steps.is_empty(), "no step {id}, the trial has {count}");
        }
        if !ctx.json {
            let lines = if view.full || view.step.is_some() {
                usize::MAX
            } else {
                PREVIEW_LINES
            };
            steps.iter().for_each(|step| show_step(step, lines));
        }
        value["steps"] = json!(steps);
    }
    if view.diff {
        let diff = match detail.diff_bytes {
            Some(_) => found.diff(ctx).await?,
            None => String::new(),
        };
        if !ctx.json {
            say("");
            say(if diff.is_empty() { "no diff" } else { &diff });
        }
        value["diff"] = json!(diff);
    }
    if let Some(log) = view.logs {
        let stream = match log {
            Log::Agent => LogStream::Agent,
            Log::Verifier => LogStream::Verifier,
        };
        let text = found.log(ctx, stream, view.tail).await?;
        if !ctx.json {
            say("");
            say(&text);
        }
        value["logs"] = json!({"stream": stream, "text": text});
    }
    Ok(value)
}

fn show_trial(t: &TrialRecord) {
    let reward = t
        .reward
        .as_ref()
        .map_or(String::new(), |r| format!("  reward {}", r.reward));
    say(&format!("{}  {}{reward}", t.trial_id, t.status));
    say(&format!("  {} #{}  {}", t.task_id, t.attempt, variant(t)));
    say(&format!(
        "  {}  setup {}, agent {}, verify {}",
        if cost_known(t) {
            money(t.cost_usd)
        } else {
            "cost unknown".into()
        },
        duration(t.setup_ms),
        duration(t.agent_ms),
        duration(t.verify_ms)
    ));
    if let Some(error) = &t.error {
        say(&format!("  error: {error}"));
    }
    let Some(reward) = &t.reward else { return };
    for (name, gate) in &reward.gates {
        let unit = gate.unit.as_deref().unwrap_or_default();
        let mut line = format!("  {} {name}", if gate.passed { "pass" } else { "FAIL" });
        if let Some(value) = gate.value {
            line += &format!("  {value}{unit}");
        }
        if let Some(threshold) = gate.threshold {
            line += &format!(" (threshold {threshold}{unit})");
        }
        if let Some(message) = &gate.message {
            line += &format!("  {message}");
        }
        say(&line);
    }
}

fn show_step(step: &AtifStep, lines: usize) {
    let label = match step.source {
        tb_core::StepSource::System => "[system]".into(),
        tb_core::StepSource::User => "[prompt]".into(),
        tb_core::StepSource::Agent => wire(&step.kind()),
    };
    let mut head = format!("\n#{} {label}", step.step_id);
    if step
        .fields
        .get("inferred_from_task")
        .is_some_and(|v| v == true)
    {
        head += " (from task definition)";
    }
    if let Some(ms) = step.extra.as_ref().and_then(|extra| extra.duration_ms) {
        head += &format!("  {}", duration(ms));
    }
    say(&head);
    let block = |mark: &str, text: &str| {
        let total = text.lines().count();
        for (i, line) in text.lines().take(lines).enumerate() {
            say(&format!("  {} {line}", if i == 0 { mark } else { " " }));
        }
        if total > lines {
            say(&format!("    … {} more lines", total - lines));
        }
    };
    if let Some(reasoning) = &step.reasoning_content {
        block("~", reasoning);
    }
    block(" ", &text_of(&step.message));
    for call in &step.tool_calls {
        // A lone string argument, such as a shell command, reads better unescaped.
        let arguments = match &call.arguments {
            Value::Object(map) if map.len() == 1 => map.values().next().map(text_of),
            _ => None,
        };
        let arguments = arguments.unwrap_or_else(|| text_of(&call.arguments));
        block(">", &format!("{} {arguments}", call.function_name));
    }
    for result in step.observation.iter().flat_map(|o| &o.results) {
        block("<", &text_of(&result.content));
    }
}

fn confidence(text: &str) -> Result<f64, String> {
    match text.parse::<f64>() {
        Ok(level) if (0.5..=0.999).contains(&level) => Ok(level),
        _ => Err("expected a level from 0.5 to 0.999, e.g. 0.95".into()),
    }
}

async fn diff(
    ctx: &crate::Context,
    sides: [(String, Option<Filter>); 2],
    confidence: f64,
) -> Result<RunDiff> {
    let mut picked = vec![];
    for (name, filter) in &sides {
        let run = source::find_run(ctx, name).await?;
        let mut trials = run.trials(ctx).await?;
        if let Some(filter) = filter {
            trials.retain(|t| filter.matches(t));
            ensure!(
                !trials.is_empty(),
                "the filter matches no trials in {}",
                run.id
            );
        }
        let variants = trials.iter().map(variant).collect::<BTreeSet<_>>().len();
        if variants > 1 {
            eprintln!(
                "note: averaging {variants} variants in {}, use --a and --b to pick one",
                run.id
            );
        }
        picked.push((run.id, trials));
    }
    let diff = RunDiff::compute_at(&picked[0].1, &picked[1].1, RESAMPLES, SEED, confidence);
    if !ctx.json {
        show_diff(&diff, &picked[0].0, &picked[1].0);
    }
    Ok(diff)
}

/// A level as a percentage without float noise: `95`, `99.9`.
fn level_percent(level: f64) -> String {
    let text = format!("{:.1}", level * 100.0);
    text.strip_suffix(".0").unwrap_or(&text).to_owned()
}

fn show_diff(diff: &RunDiff, a: &str, b: &str) {
    say(&format!("A  {a}\nB  {b}"));
    let rate = &diff.pass_rate;
    if rate.n_pairs == 0 {
        say("\nno tasks were scored in both runs");
    } else {
        say(&format!(
            "\n  pass rate  {:+.1} points, {}% CI [{:+.1}, {:+.1}], p={:.3}, {} tasks",
            rate.delta * 100.0,
            level_percent(diff.confidence),
            rate.ci95.low * 100.0,
            rate.ci95.high * 100.0,
            rate.p_value,
            rate.n_pairs
        ));
        let reason = match diff.verdict {
            _ if rate.n_pairs < 2 => "one task is not evidence",
            Verdict::Inconclusive => "within resampling noise",
            Verdict::Improved | Verdict::Regressed => "interval and sign-flip test agree",
        };
        say(&format!(
            "  verdict    {} ({reason})",
            diff.verdict.as_str()
        ));
        let sign = |x: f64| if x < 0.0 { "-" } else { "+" };
        say(&format!(
            "  per trial  cost {}{}, time {}{}",
            sign(diff.cost_delta_usd),
            money(diff.cost_delta_usd.abs()),
            sign(diff.wall_delta_ms),
            duration(diff.wall_delta_ms.abs() as u64)
        ));
    }
    for (title, count, flips) in [
        ("REGRESSIONS", diff.regressions, &[TaskFlip::Regression][..]),
        ("IMPROVEMENTS", diff.improvements, &[TaskFlip::Improvement]),
        (
            "UNCHANGED",
            diff.unchanged_pass + diff.unchanged_fail,
            &[TaskFlip::UnchangedPass, TaskFlip::UnchangedFail],
        ),
    ] {
        if count == 0 {
            continue;
        }
        say("");
        let rows = diff.tasks.iter().filter(|t| flips.contains(&t.flip));
        let rows = rows.map(|t| {
            vec![
                t.task_id.clone(),
                format!("{}/{}", t.a.passes, t.a.trials),
                format!("{}/{}", t.b.passes, t.b.trials),
                points(t.b.pass_rate() - t.a.pass_rate()),
                money(t.a.mean_cost_usd),
                money(t.b.mean_cost_usd),
                duration(t.a.mean_wall_ms as u64),
                duration(t.b.mean_wall_ms as u64),
            ]
        });
        let title = format!("{title} ({count})");
        crate::table(
            &[
                &title, "A", "B", "DELTA", "COST A", "COST B", "TIME A", "TIME B",
            ],
            rows.collect(),
        );
    }
    for (side, tasks) in [("A", &diff.only_in_a), ("B", &diff.only_in_b)] {
        if !tasks.is_empty() {
            say(&format!("\nonly in {side}: {}", tasks.join(", ")));
        }
    }
}

/// A pass-rate delta in percentage points; unchanged rates stay blank.
fn points(delta: f64) -> String {
    if delta.abs() < 5e-4 {
        String::new()
    } else {
        format!("{:+.1} pts", delta * 100.0)
    }
}

async fn matrix(ctx: &crate::Context, names: &[String]) -> Result<Value> {
    let mut all = vec![];
    let mut seen = BTreeSet::new();
    for name in names {
        let found = source::find_run(ctx, name).await?;
        if !seen.insert(found.id.clone()) {
            continue;
        }
        let run = found.record(ctx).await?;
        let trials = found.trials(ctx).await?;
        all.extend(cells(&run.run_id, &trials, u64::from(run.spec.k)));
    }
    // Cells with nothing scored would rank as 0%.
    all.retain(|cell| cell.api.stats.trials > 0);
    all.sort_by(|a, b| {
        b.pass_rate()
            .total_cmp(&a.pass_rate())
            .then(a.api.stats.cost_usd.total_cmp(&b.api.stats.cost_usd))
    });
    let points: Vec<ParetoPoint> = all
        .iter()
        .map(|cell| ParetoPoint {
            id: format!("{}:{}", cell.api.run_id, cell.label()),
            accuracy: cell.pass_rate(),
            cost_usd: cell.cost_per_trial(),
            wall_ms: Some(cell.mean_ms()),
        })
        .collect();
    let frontier = pareto_frontier(&points);
    if !ctx.json {
        if all.is_empty() {
            eprintln!("no scored trials");
        } else {
            let rows = all.iter().zip(&points).map(|(cell, point)| {
                vec![
                    if frontier.iter().any(|best| best.id == point.id) {
                        "*".into()
                    } else {
                        String::new()
                    },
                    cell.label(),
                    rate(&cell.api.stats),
                    cell.cost_per_trial().map_or("?".into(), money),
                    duration(cell.mean_ms() as u64),
                    cell.api.run_id.clone(),
                ]
            });
            crate::table(
                &["", "VARIANT", "PASSED", "COST/TRIAL", "TIME/TRIAL", "RUN"],
                rows.collect(),
            );
            say("\n* on the Pareto frontier of pass rate, cost and time");
        }
    }
    Ok(serde_json::to_value(MatrixResponse {
        leaderboard: all.into_iter().map(|cell| cell.api).collect(),
        frontier,
    })?)
}

async fn failures(ctx: &crate::Context, name: &str) -> Result<Value> {
    let trials = source::find_run(ctx, name).await?.trials(ctx).await?;
    let clusters: Vec<FailureCluster> = cluster_failures(&trials);
    if !ctx.json {
        if clusters.is_empty() {
            eprintln!("no failures");
        }
        for (i, cluster) in clusters.iter().enumerate() {
            if i > 0 {
                say("");
            }
            say(&format!("{}x  {}", cluster.count, cluster.signature));
            say(&format!("  tasks  {}", cluster.task_ids.join(", ")));
            if let Some(trial) = cluster.trial_ids.first() {
                say(&format!("  trial  {trial}"));
            }
            if let Some(line) = cluster.example_error.iter().flat_map(|e| e.lines()).next() {
                say(&format!("  error  {line}"));
            }
        }
    }
    Ok(serde_json::to_value(clusters)?)
}

async fn search(
    ctx: &crate::Context,
    q: String,
    run: Option<String>,
    limit: usize,
) -> Result<Value> {
    let run = match run {
        Some(name) => Some(source::find_run(ctx, &name).await?),
        None => None,
    };
    let query = SearchQuery {
        q,
        run_id: run.as_ref().map(|run| run.id.clone()),
        limit: Some(limit),
    };
    // A run named by path may live outside the runs directory.
    let elsewhere = run
        .as_ref()
        .and_then(|run| run.local.as_ref()?.dir().parent())
        .filter(|root| *root != ctx.runs_dir);
    let hits: Vec<SearchHit> = match (elsewhere, ctx.daemon().await) {
        (Some(root), _) => index::search(&ctx.config, root, &query)?,
        (None, Some(daemon)) => {
            let mut path = format!("/api/search?q={}&limit={limit}", encode(&query.q));
            if let Some(id) = &query.run_id {
                path += &format!("&run_id={}", encode(id));
            }
            source::get(daemon, &path).await?
        }
        (None, None) => index::search(&ctx.config, &ctx.runs_dir, &query)?,
    };
    if !ctx.json {
        if hits.is_empty() {
            eprintln!("no matches");
        }
        for hit in &hits {
            let step = hit.step_id.map_or(String::new(), |id| format!(" #{id}"));
            say(&format!(
                "{}  {}  {}{step}\n    {}",
                hit.trial_id.as_deref().unwrap_or("-"),
                hit.task_id.as_deref().unwrap_or("-"),
                hit.source,
                hit.snippet.split_whitespace().collect::<Vec<_>>().join(" ")
            ));
        }
    }
    Ok(serde_json::to_value(hits)?)
}

async fn sql(ctx: &crate::Context, mut query: String, limit: usize) -> Result<Value> {
    if query == "-" {
        query.clear();
        std::io::stdin().read_to_string(&mut query)?;
    }
    let response: SqlResponse = match ctx.daemon().await {
        Some(daemon) => {
            let request = SqlRequest {
                sql: query,
                limit: Some(limit),
            };
            let value = daemon
                .post("/api/sql", &serde_json::to_value(request)?)
                .await?;
            serde_json::from_value(value).context("unexpected response from /api/sql")?
        }
        None => index::sql(&ctx.config, &ctx.runs_dir, &query, limit)?,
    };
    if !ctx.json {
        let headers: Vec<&str> = response.columns.iter().map(String::as_str).collect();
        let cell = |value: &Value| match value {
            Value::Null => String::new(),
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        let rows = response.rows.iter();
        crate::table(
            &headers,
            rows.map(|row| row.iter().map(cell).collect()).collect(),
        );
        if response.truncated {
            eprintln!(
                "stopped at {} rows, use --limit for more",
                response.rows.len()
            );
        }
    }
    Ok(serde_json::to_value(response)?)
}

async fn export(ctx: &crate::Context, name: &str, path: Option<PathBuf>) -> Result<Value> {
    let run = source::find_run(ctx, name).await?;
    let trials = run.trials(ctx).await?;
    let path = path.unwrap_or_else(|| format!("{}.parquet", run.id).into());
    write_trials_parquet(&path, &trials)?;
    if !ctx.json {
        say(&format!(
            "{} trials written to {}",
            trials.len(),
            path.display()
        ));
    }
    Ok(json!({"run_id": run.id, "path": path, "trials": trials.len()}))
}

// ---------------------------------------------------------------------------
// Statistics
// ---------------------------------------------------------------------------

/// Trials that count toward a pass rate, as in [`RunDiff::compute`].
fn scored(t: &TrialRecord) -> bool {
    t.status.is_terminal() && t.status != TrialStatus::Cancelled
}

fn trial_ms(t: &TrialRecord) -> u64 {
    t.setup_ms + t.agent_ms + t.verify_ms
}

fn cost_known(t: &TrialRecord) -> bool {
    t.harness == "oracle" || t.cost_usd > 0.0 || !matches!(t.cost_source.as_str(), "" | "unknown")
}

type CellKey<'a> = (&'a str, &'a str, &'a str, &'a str);

fn cell_key(t: &TrialRecord) -> CellKey<'_> {
    (&t.model, &t.harness, &t.mod_name, &t.mod_digest)
}

fn variant(t: &TrialRecord) -> String {
    label(&t.model, &t.harness, &t.mod_name)
}

fn label(model: &str, harness: &str, mod_name: &str) -> String {
    let mut parts = vec![harness];
    parts.extend(
        [model, mod_name]
            .into_iter()
            .filter(|part| !part.is_empty()),
    );
    parts.join(" ")
}

/// `pass_at_k` and `pass_pow_k` average over tasks. A task with fewer than `k` scored attempts
/// uses the attempts it has. Cost and time include cancelled and unfinished trials.
fn aggregate(trials: &[&TrialRecord], k: u64) -> AggregateStats {
    let mut groups: BTreeMap<(&str, CellKey<'_>), (u64, u64)> = BTreeMap::new();
    for t in trials.iter().filter(|t| scored(t)) {
        let group = groups.entry((&t.task_id, cell_key(t))).or_default();
        group.0 += 1;
        group.1 += u64::from(t.status == TrialStatus::Passed);
    }
    let mean = |estimate: fn(u64, u64, u64) -> Option<f64>| {
        let sum: f64 = groups
            .values()
            .filter_map(|&(n, c)| estimate(n, c, k.min(n)))
            .sum();
        sum / groups.len().max(1) as f64
    };
    let total = groups.values().map(|group| group.0).sum();
    let passed = groups.values().map(|group| group.1).sum();
    let ci = wilson_ci_95(passed, total);
    AggregateStats {
        pass_at_k: mean(pass_at_k),
        pass_pow_k: mean(pass_pow_k),
        wilson_ci: [ci.low, ci.high],
        cost_usd: trials.iter().map(|t| t.cost_usd).sum(),
        duration_ms: trials.iter().map(|t| trial_ms(t)).sum(),
        trials: total,
        passed,
    }
}

/// One model, harness and mod combination within a run.
struct Cell {
    api: MatrixCell,
    mod_name: String,
    count: usize,
    cost_known: bool,
}

impl Cell {
    fn label(&self) -> String {
        label(&self.api.model, &self.api.harness, &self.mod_name)
    }
    fn holds(&self, t: &TrialRecord) -> bool {
        let api = &self.api;
        cell_key(t) == (&api.model, &api.harness, &self.mod_name, &api.mod_digest)
    }
    fn pass_rate(&self) -> f64 {
        self.api.stats.passed as f64 / self.api.stats.trials.max(1) as f64
    }
    fn mean_ms(&self) -> f64 {
        self.api.stats.duration_ms as f64 / self.count as f64
    }
    fn cost_per_trial(&self) -> Option<f64> {
        if self.cost_known {
            Some(self.api.stats.cost_usd / self.count as f64)
        } else {
            None
        }
    }
}

fn cells(run_id: &str, trials: &[TrialRecord], k: u64) -> Vec<Cell> {
    let mut groups: BTreeMap<CellKey<'_>, Vec<&TrialRecord>> = BTreeMap::new();
    // Trials that never ran would dilute the averages.
    for t in trials.iter().filter(|t| t.status != TrialStatus::Queued) {
        groups.entry(cell_key(t)).or_default().push(t);
    }
    groups
        .into_iter()
        .map(|((model, harness, mod_name, mod_digest), trials)| Cell {
            api: MatrixCell {
                run_id: run_id.into(),
                model: model.into(),
                harness: harness.into(),
                mod_digest: mod_digest.into(),
                stats: aggregate(&trials, k),
            },
            mod_name: mod_name.into(),
            count: trials.len(),
            cost_known: trials.iter().all(|t| cost_known(t)),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Text
// ---------------------------------------------------------------------------

/// Prints a block. Agent output can contain escape sequences, so a terminal never sees them.
fn say(text: &str) {
    let mut out = std::io::stdout().lock();
    let text = text.strip_suffix('\n').unwrap_or(text);
    let result = if out.is_terminal() {
        let visible = |c: &char| !c.is_control() || matches!(c, '\n' | '\t');
        writeln!(out, "{}", text.chars().filter(visible).collect::<String>())
    } else {
        writeln!(out, "{text}")
    };
    // The reader, such as `head`, has seen enough.
    if result.is_err() {
        std::process::exit(0);
    }
}

/// The wire name of a unit enum variant.
fn wire(value: &impl Serialize) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(name)) => name,
        _ => String::new(),
    }
}

/// ATIF content as text: a string, or the text of its parts. Other JSON is printed as is.
fn text_of(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Array(parts) if parts.iter().any(|part| part["text"].is_string()) => {
            let texts: Vec<&str> = parts.iter().filter_map(|p| p["text"].as_str()).collect();
            texts.join("\n")
        }
        other => other.to_string(),
    }
}

fn percent(x: f64) -> String {
    format!("{:.1}%", x * 100.0)
}

fn rate(stats: &AggregateStats) -> String {
    if stats.trials == 0 {
        return "-".into();
    }
    let [low, high] = stats.wilson_ci;
    format!(
        "{}/{} {} [{:.0}, {:.0}]",
        stats.passed,
        stats.trials,
        percent(stats.passed as f64 / stats.trials as f64),
        low * 100.0,
        high * 100.0
    )
}

fn money(usd: f64) -> String {
    if usd != 0.0 && usd < 0.1 {
        format!("${usd:.4}")
    } else {
        format!("${usd:.2}")
    }
}

fn duration(ms: u64) -> String {
    match ms {
        0..1_000 => format!("{ms}ms"),
        1_000..60_000 => format!("{:.1}s", ms as f64 / 1000.0),
        60_000..3_600_000 => format!("{}m{:02}s", ms / 60_000, ms / 1000 % 60),
        _ => format!("{}h{:02}m", ms / 3_600_000, ms / 60_000 % 60),
    }
}

fn when(timestamp: Option<&str>) -> String {
    let Some(text) = timestamp else {
        return "-".into();
    };
    chrono::DateTime::parse_from_rfc3339(text).map_or_else(
        |_| text.to_owned(),
        |at| {
            at.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        },
    )
}

fn wall_ms(run: &RunRecord) -> Option<u64> {
    let parse = |at: &Option<String>| chrono::DateTime::parse_from_rfc3339(at.as_deref()?).ok();
    let elapsed = parse(&run.ended_at)? - parse(&run.started_at)?;
    elapsed.num_milliseconds().try_into().ok()
}
