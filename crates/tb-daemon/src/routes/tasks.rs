//! Task discovery and grader audits.

use super::http::{ApiError, ApiResult, Body, Params, blocking};
use crate::AppState;
use axum::{Extension, Json, extract::State, http::StatusCode};
use futures_util::{StreamExt, stream};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};
use tb_core::{
    CheckTasksRequest, CheckTasksResponse, EngineKind, TaskCheckResult, TaskError, TaskSpec,
    TaskValidation, TasksQuery, TasksResponse, ValidationIssue, discover_suites,
    discover_tasks_lenient, validate_task, validate_tasks,
};
use tb_engines::SandboxEngine;
use tb_graders::{AuditCaseKind, AuditStatus, TaskAuditRunner};

/// The tasks search already knows, so that listing them again writes nothing.
#[derive(Clone, Default)]
pub struct Indexed(Arc<Mutex<HashMap<PathBuf, TaskSpec>>>);

impl Indexed {
    fn update(&self, state: &AppState, tasks: &[TaskSpec]) {
        let mut known = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        for task in tasks {
            if known.get(&task.path) == Some(task) {
                continue;
            }
            match state.db.index_task(task) {
                Ok(()) => {
                    known.insert(task.path.clone(), task.clone());
                }
                Err(error) => tracing::warn!(task = task.id, "cannot index: {error:#}"),
            }
        }
    }
}

pub async fn list(
    State(state): State<AppState>,
    Extension(indexed): Extension<Indexed>,
    Params(query): Params<TasksQuery>,
) -> ApiResult<Json<TasksResponse>> {
    let response = blocking(move || {
        let suite = query
            .suite
            .map(|suite| format!("@{}", suite.trim_start_matches('@')));
        let found = discover_tasks_lenient(suite.as_slice(), &state.discovery)?;
        for error in &found.errors {
            tracing::warn!("skipping a task: {error}");
        }
        let mut tasks = found.tasks;
        indexed.update(&state, &tasks);
        if let Some(tag) = &query.tag {
            tasks.retain(|task| task.tags.iter().any(|t| t.eq_ignore_ascii_case(tag)));
        }
        if let Some(text) = &query.q {
            let text = text.to_lowercase();
            tasks.retain(|task| mentions(task, &text));
        }
        // One broken suite.toml must not take the task list down with it.
        let mut suites = discover_suites(&state.discovery).unwrap_or_else(|error| {
            tracing::warn!("cannot list suites: {error}");
            Vec::new()
        });
        let names: HashMap<_, _> = suites
            .iter()
            .map(|suite| (suite.path.as_path(), suite.name.as_str()))
            .collect();
        let suite_name =
            |task: &TaskSpec| task.path.ancestors().skip(1).find_map(|dir| names.get(dir));
        tasks.sort_by(|a, b| {
            suite_name(a)
                .cmp(&suite_name(b))
                .then_with(|| a.id.cmp(&b.id))
        });
        suites.dedup_by(|a, b| a.name == b.name);
        Ok(TasksResponse {
            tasks,
            suites: suites.into_iter().map(|suite| suite.name).collect(),
        })
    });
    Ok(Json(response.await?))
}

fn mentions(task: &TaskSpec, lowercase: &str) -> bool {
    [&task.id, &task.name, &task.description, &task.instruction]
        .into_iter()
        .chain(&task.tags)
        .any(|text| text.to_lowercase().contains(lowercase))
}

/// Always lints. `oracle` also runs the mutants, which are edits of the oracle's result.
/// Hanging up, or stopping the daemon, abandons the audits still running.
pub async fn check(
    State(state): State<AppState>,
    Body(request): Body<CheckTasksRequest>,
) -> ApiResult<Json<CheckTasksResponse>> {
    let engine = match &request.engine {
        Some(name) => Some(
            state
                .engines
                .get(name)
                .map_err(|error| ApiError::bad_request(error.to_string()))?,
        ),
        None => None,
    };
    let discovery = state.discovery.clone();
    let selectors = request.tasks;
    let (linted, broken) = blocking(move || {
        let found = discover_tasks_lenient(&selectors, &discovery)?;
        let validations = validate_tasks(&found.tasks);
        let linted: Vec<_> = found.tasks.into_iter().zip(validations).collect();
        let broken: Vec<_> = found.errors.iter().map(unloadable).collect();
        Ok((linted, broken))
    })
    .await?;

    let (oracle, noop) = (request.oracle, request.noop);
    let audits = linted.into_iter().map(|(mut task, validation)| {
        let (state, engine) = (&state, engine.clone());
        async move {
            let mut result = unchecked(task.id.clone(), validation);
            if (oracle || noop) && result.validation.valid {
                if !oracle {
                    task.config.mutants.clear();
                }
                match engine.map_or_else(|| pick_engine(state, &result.validation), Ok) {
                    Ok(engine) => audit(engine, &task, oracle, noop, &mut result).await,
                    Err(error) => fail(&mut result.validation, "audit_error", error.to_string()),
                }
            }
            result
        }
    });
    // Each audit already spreads its cases over the CPUs its task leaves free. Stacking
    // many of them would let contention decide performance gates.
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    let audits = stream::iter(audits)
        .buffered((cpus / 8).clamp(1, 4))
        .collect::<Vec<_>>();
    let mut results = tokio::select! {
        results = audits => results,
        () = state.shutdown.cancelled() => {
            let message = "the daemon is shutting down";
            return Err(ApiError::new(StatusCode::SERVICE_UNAVAILABLE, message));
        }
    };
    results.extend(broken);
    Ok(Json(results))
}

/// The configured engine if it can hold the task, else a local one that can.
fn pick_engine(
    state: &AppState,
    validation: &TaskValidation,
) -> anyhow::Result<Arc<dyn SandboxEngine>> {
    let default = state.config.defaults.engine;
    let kind = [default, EngineKind::LocalNs, EngineKind::Docker]
        .into_iter()
        // Modal only runs detached batches.
        .filter(|kind| *kind != EngineKind::Modal)
        .find(|kind| validation.supported_engines.contains(kind));
    state.engines.resolve(kind.unwrap_or(default))
}

async fn audit(
    engine: Arc<dyn SandboxEngine>,
    task: &TaskSpec,
    oracle: bool,
    noop: bool,
    result: &mut TaskCheckResult,
) {
    let report = match TaskAuditRunner::new(engine).run(task).await {
        Ok(report) => report,
        Err(error) => return fail(&mut result.validation, "audit_error", format!("{error:#}")),
    };
    for case in report.cases {
        let wanted = match case.kind {
            AuditCaseKind::Oracle | AuditCaseKind::Mutant => oracle,
            AuditCaseKind::Noop => noop,
        };
        if !wanted {
            continue;
        }
        // Without a verdict there is no score, and the caller has to be told why. A wrong
        // verdict speaks through its reward.
        if case.status == AuditStatus::Error {
            let message = case.message.as_deref().unwrap_or("no verdict");
            let message = format!("{}: {message}", case.name);
            fail(&mut result.validation, "audit_error", message);
            continue;
        }
        let reward = case.reward.map(|reward| reward.reward);
        match case.kind {
            AuditCaseKind::Oracle => result.oracle_reward = reward,
            AuditCaseKind::Noop => result.noop_reward = reward,
            AuditCaseKind::Mutant => {
                let id = case.name.strip_prefix("mutant:").unwrap_or(&case.name);
                result
                    .mutant_rewards
                    .extend(reward.map(|reward| (id.to_owned(), reward)));
            }
        }
    }
}

fn unchecked(task_id: String, validation: TaskValidation) -> TaskCheckResult {
    TaskCheckResult {
        task_id,
        validation,
        oracle_reward: None,
        noop_reward: None,
        mutant_rewards: BTreeMap::new(),
    }
}

fn fail(validation: &mut TaskValidation, code: &str, message: String) {
    validation.valid = false;
    validation.errors.push(ValidationIssue {
        code: code.into(),
        field: None,
        message,
    });
}

/// Reports a task that discovery could not load as a failed lint.
fn unloadable(error: &TaskError) -> TaskCheckResult {
    let path = match error {
        TaskError::Io { path, .. }
        | TaskError::Parse { path, .. }
        | TaskError::MissingInstruction { path } => path.as_path(),
        TaskError::DuplicateId { second, .. } => second.as_path(),
        _ => Path::new(""),
    };
    let mut validation = validate_task(path);
    if validation.valid {
        let code = match error {
            TaskError::DuplicateId { .. } => "duplicate_id",
            _ => "unloadable",
        };
        fail(&mut validation, code, error.to_string());
    }
    unchecked(validation.id.clone(), validation)
}
