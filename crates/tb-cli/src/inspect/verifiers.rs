//! Exports runs and suites as RL data: chat-format rollouts, ATIF trajectories and task directories.
use super::source::{self, Run};
use anyhow::{Context as _, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
};
use tb_core::{
    AtifAgent, AtifStep, AtifTrajectory, DiscoverOptions, RunLayout, RunSpec, StepKind, StepSource,
    TaskSpec, TrialStatus, atomic_write_json, discover_tasks, read_json,
};

pub(super) async fn export(
    ctx: &crate::Context,
    target: &str,
    out: &Path,
    all: bool,
) -> Result<Value> {
    // A run wins over a task selector, except that `@suite` is never a run.
    let run = if target.starts_with('@') {
        None
    } else {
        source::local_run(&ctx.runs_dir, target)?
    };
    if let Some(run) = run {
        return export_run(ctx, &run, out, all).await;
    }
    match discover_tasks(&[target], &DiscoverOptions::from_config(&ctx.config, None)) {
        Ok(tasks) => {
            ensure!(!tasks.is_empty(), "{target} selects no tasks");
            create_out(out)?;
            write_tasks(out, &tasks)?;
            Ok(
                json!({"out": out, "tasks": tasks.len(), "rollouts": 0, "skipped": [], "missing_tasks": []}),
            )
        }
        Err(error) if target.starts_with('@') => Err(error.into()),
        Err(error) => {
            let run = source::find_run(ctx, target)
                .await
                .with_context(|| format!("{target} is neither a run nor tasks ({error})"))?;
            export_run(ctx, &run, out, all).await
        }
    }
}

/// Existing files are never mixed with an export or overwritten by one.
fn create_out(out: &Path) -> Result<()> {
    fs::create_dir_all(out).with_context(|| format!("create {}", out.display()))?;
    ensure!(
        fs::read_dir(out)?.next().is_none(),
        "{} is not empty",
        out.display()
    );
    Ok(())
}

async fn export_run(ctx: &crate::Context, run: &Run, out: &Path, all: bool) -> Result<Value> {
    let trials: Vec<_> = run
        .trials(ctx)
        .await?
        .into_iter()
        .filter(|t| t.status == TrialStatus::Passed || (all && t.reward.is_some()))
        .collect();
    ensure!(
        !trials.is_empty(),
        "run {} has no {} trials to export",
        run.id,
        if all { "graded" } else { "passing" }
    );
    create_out(out)?;

    let record = run.record(ctx).await?;
    let paths = recorded_paths(run.local.as_ref(), &record.spec)?;
    let ids: BTreeSet<&str> = trials.iter().map(|t| t.task_id.as_str()).collect();
    let mut tasks: BTreeMap<&str, TaskSpec> = BTreeMap::new();
    let mut missing = vec![];
    for id in ids {
        match find_task(id, &paths, &ctx.config) {
            Some(task) => {
                tasks.insert(id, task);
            }
            None => missing.push(id),
        }
    }
    let specs: Vec<TaskSpec> = tasks.values().cloned().collect();
    write_tasks(out, &specs)?;

    let atif = out.join("atif");
    fs::create_dir(&atif)?;
    let mut rollouts = BufWriter::new(File::create(out.join("rollouts.jsonl"))?);
    let mut written = 0;
    let mut skipped = vec![];
    for trial in &trials {
        let found = match &run.local {
            Some(layout) => source::Trial::on_disk(layout.trial(&trial.trial_id)?),
            None => source::find_trial(ctx, &trial.trial_id).await?,
        };
        let steps = found.steps(ctx).await?;
        let task = tasks.get(trial.task_id.as_str());
        let instruction = task.map(prompt_text).transpose()?;
        let (prompt, completion) = conversation(&steps, instruction.as_deref());
        // Oracle trials pass without an agent, so there is nothing to learn from.
        if completion.is_empty() {
            skipped.push(&trial.trial_id);
            continue;
        }
        // Keep the original file when there is one, since pages carry only the steps.
        let original = found
            .local
            .as_ref()
            .and_then(|layout| read_json::<AtifTrajectory>(&layout.trajectory_json()).ok());
        let trajectory = original.unwrap_or_else(|| AtifTrajectory {
            session_id: trial.trial_id.clone(),
            agent: AtifAgent {
                name: trial.harness.clone(),
                version: "unknown".into(),
                model_name: Some(trial.model.clone()),
                ..Default::default()
            },
            steps,
            ..Default::default()
        });
        atomic_write_json(&atif.join(format!("{}.json", trial.trial_id)), &trajectory)?;

        let reward = trial.reward.as_ref();
        let row = json!({
            "example_id": tasks.keys().position(|id| *id == trial.task_id),
            "task": trial.task_id,
            "prompt": prompt,
            "completion": completion,
            "answer": "",
            "reward": reward.map(|r| r.reward),
            "metrics": reward.map(|r| &r.metrics),
            "info": {
                "run_id": trial.run_id,
                "trial_id": trial.trial_id,
                "attempt": trial.attempt,
                "model": trial.model,
                "harness": trial.harness,
                "mod": trial.mod_name,
                "mod_digest": trial.mod_digest,
                "passed": trial.status == TrialStatus::Passed,
                "gates": reward.map(|r| &r.gates),
                "grader_kind": reward.map(|r| &r.grader_kind),
                "deterministic": reward.map(|r| r.deterministic),
                "tokens_in": trial.tokens_in,
                "tokens_out": trial.tokens_out,
                "cost_usd": trial.cost_usd,
            },
        });
        serde_json::to_writer(&mut rollouts, &row)?;
        rollouts.write_all(b"\n")?;
        written += 1;
    }
    rollouts.flush()?;
    Ok(json!({
        "out": out,
        "tasks": specs.len(),
        "rollouts": written,
        "skipped": skipped,
        "missing_tasks": missing,
    }))
}

/// The task directories a run used, which may be outside the default roots.
///
/// The daemon records them in `tasks.json`, and in-process runs in the spec itself.
pub(super) fn recorded_paths(local: Option<&RunLayout>, spec: &RunSpec) -> Result<Vec<PathBuf>> {
    #[derive(Deserialize)]
    struct Pin {
        path: PathBuf,
    }
    let mut paths = vec![];
    if let Some(layout) = local {
        let pins = layout.dir().join("tasks.json");
        if pins.is_file() {
            paths.extend(
                read_json::<Vec<Pin>>(&pins)?
                    .into_iter()
                    .map(|pin| pin.path),
            );
        }
    }
    let absolute = spec.tasks.iter().map(PathBuf::from);
    paths.extend(absolute.filter(|path| path.is_absolute()));
    Ok(paths)
}

pub(super) fn find_task(
    id: &str,
    paths: &[PathBuf],
    config: &tb_core::TbConfig,
) -> Option<TaskSpec> {
    let recorded = paths
        .iter()
        .filter_map(|path| TaskSpec::load(path).ok())
        .find(|task| task.id == id);
    recorded.or_else(|| {
        let mut found = discover_tasks(&[id], &DiscoverOptions::from_config(config, None)).ok()?;
        // Several suites may use the same ID, and guessing would mislabel the data.
        (found.len() == 1).then(|| found.remove(0))
    })
}

fn prompt_text(task: &TaskSpec) -> Result<String> {
    if task.config.steps.is_empty() {
        return Ok(task.instruction.clone());
    }
    let steps: Result<Vec<_>, _> = task
        .config
        .steps
        .iter()
        .map(|step| task.step_instruction(&step.name))
        .collect();
    Ok(steps?.join("\n\n"))
}

/// Writes `tasks.jsonl` and copies each task to `tasks/<id>/`. Rows keep the order of `tasks`.
fn write_tasks(out: &Path, tasks: &[TaskSpec]) -> Result<()> {
    let root = out.join("tasks");
    fs::create_dir(&root)?;
    let mut rows = BufWriter::new(File::create(out.join("tasks.jsonl"))?);
    let mut used = BTreeSet::new();
    for (example_id, task) in tasks.iter().enumerate() {
        // Suites may reuse a directory name.
        let mut name = task.id.clone();
        for n in 2.. {
            if used.insert(name.clone()) {
                break;
            }
            name = format!("{}-{n}", task.id);
        }
        copy_dir(&task.path, &root.join(&name))
            .with_context(|| format!("copy {}", task.path.display()))?;
        let row = json!({
            "example_id": example_id,
            "task": task.id,
            "prompt": [{"role": "user", "content": prompt_text(task)?}],
            "answer": "",
            "info": {
                "task_dir": format!("tasks/{name}"),
                "description": task.description,
                "tags": task.tags,
                "difficulty": task.difficulty,
                "category": task.category,
            },
        });
        serde_json::to_writer(&mut rows, &row)?;
        rows.write_all(b"\n")?;
    }
    rows.flush()?;
    Ok(())
}

/// Copies files, directories and symlinks (as links). Sockets and the like are skipped.
fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (kind, to) = (entry.file_type()?, to.join(entry.file_name()));
        if kind.is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(entry.path())?, &to)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

/// Splits a trajectory into the prompt and the completion, as OpenAI chat messages.
///
/// The prompt is everything before the agent first acts. Harnesses that do not echo it get the
/// task's instruction instead.
pub(super) fn conversation(
    steps: &[AtifStep],
    instruction: Option<&str>,
) -> (Vec<Value>, Vec<Value>) {
    let mut prompt = vec![];
    let mut completion: Vec<Value> = vec![];
    // Calls still waiting for a result, oldest first.
    let mut pending: Vec<String> = vec![];
    for step in steps {
        // Harness failures are not something the model said.
        if step.kind() == StepKind::Error {
            continue;
        }
        let text = super::text_of(&step.message);
        let role = match step.source {
            StepSource::System => "system",
            StepSource::User => "user",
            StepSource::Agent => "assistant",
        };
        if step.source != StepSource::Agent {
            if !text.is_empty() {
                let message = json!({"role": role, "content": text});
                if completion.is_empty() {
                    prompt.push(message);
                } else {
                    completion.push(message);
                }
            }
        } else {
            let reasoning = step.reasoning_content.as_deref().unwrap_or_default();
            if !(text.is_empty() && reasoning.is_empty() && step.tool_calls.is_empty()) {
                push_assistant(&mut completion, &text, reasoning, step);
            }
            pending.extend(step.tool_calls.iter().map(|call| call.tool_call_id.clone()));
        }
        for result in step.observation.iter().flat_map(|o| &o.results) {
            let at = match &result.source_call_id {
                Some(id) => pending.iter().position(|call| call == id),
                None => (!pending.is_empty()).then_some(0),
            };
            // A result without its call is invalid in chat format.
            if let Some(at) = at {
                completion.push(json!({
                    "role": "tool",
                    "tool_call_id": pending.remove(at),
                    "content": super::text_of(&result.content),
                }));
            }
        }
    }
    if !prompt.iter().any(|message| message["role"] == "user")
        && let Some(instruction) = instruction
    {
        prompt.push(json!({"role": "user", "content": instruction}));
    }
    (prompt, completion)
}

/// Streams split one model turn into thinking, text and call steps. Put it back together.
fn push_assistant(completion: &mut Vec<Value>, text: &str, reasoning: &str, step: &AtifStep) {
    let calls: Vec<Value> = step
        .tool_calls
        .iter()
        .map(|call| {
            let arguments = match &call.arguments {
                Value::String(raw) => raw.clone(),
                other => other.to_string(),
            };
            json!({
                "id": call.tool_call_id,
                "type": "function",
                "function": {"name": call.function_name, "arguments": arguments},
            })
        })
        .collect();
    let bare_call = text.is_empty() && reasoning.is_empty();
    let continues = completion.last().is_some_and(|last| {
        last["role"] == "assistant" && (last.get("tool_calls").is_none() || bare_call)
    });
    if !continues {
        completion.push(json!({"role": "assistant", "content": ""}));
    }
    let Some(Value::Object(message)) = completion.last_mut() else {
        return;
    };
    for (key, more) in [("content", text), ("reasoning_content", reasoning)] {
        if more.is_empty() {
            continue;
        }
        let value = message.entry(key).or_insert_with(|| json!(""));
        let old = value.as_str().unwrap_or_default();
        *value = if old.is_empty() {
            json!(more)
        } else {
            json!(format!("{old}\n{more}"))
        };
    }
    if !calls.is_empty()
        && let Some(all) = message
            .entry("tool_calls")
            .or_insert_with(|| json!([]))
            .as_array_mut()
    {
        all.extend(calls);
    }
}
