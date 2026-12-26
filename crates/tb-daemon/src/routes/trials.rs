//! One trial and the artifacts in its directory.

use super::{
    files::{self, Text},
    http::{ApiError, ApiResult, Params, blocking},
};
use crate::AppState;
use axum::{
    Json,
    extract::{Path, State},
};
use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::{
    collections::BTreeMap,
    fmt,
    fs::File,
    io::{BufRead, BufReader, Read},
    path::PathBuf,
};
use tb_core::{
    AtifStep, LogStream, LogsQuery, RunLayout, StepSource, TrajectoryQuery, TrajectoryResponse,
    TrialDetail, TrialLayout, TrialRecord,
};

const DEFAULT_STEPS: usize = 1000;
const MAX_STEPS: usize = 5000;

fn find(state: &AppState, id: &str) -> ApiResult<(TrialRecord, TrialLayout)> {
    // The run is not known yet, but the trial ID can be checked before it is looked up.
    RunLayout::new(state.config.runs_dir(), "any")?.trial(id)?;
    let trial = state.db.trial(id)?;
    let layout = RunLayout::new(state.config.runs_dir(), &trial.run_id)?.trial(id)?;
    Ok((trial, layout))
}

fn open(state: &AppState, path: PathBuf) -> ApiResult<Option<File>> {
    files::open(&state.config.runs_dir(), &path)
}

pub async fn detail(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<TrialDetail>> {
    let detail = blocking(move || {
        let (trial, layout) = find(&state, &id)?;
        let mut detail = TrialDetail {
            cost_breakdown: BTreeMap::from([("agent".into(), trial.cost_usd)]),
            trial,
            ..Default::default()
        };
        if let Some(file) = open(&state, layout.diff_patch())? {
            detail.diff_bytes = Some(file.metadata()?.len());
            detail.files_changed = Some(count_files(BufReader::new(file))?);
        }
        Ok(detail)
    });
    Ok(Json(detail.await?))
}

/// Content lines in a patch start with a space, `+`, `-` or `\`, so only headers match.
fn count_files(mut patch: impl BufRead) -> std::io::Result<u64> {
    let mut count = 0;
    let mut line = Vec::new();
    while patch.read_until(b'\n', &mut line)? > 0 {
        count += u64::from(line.starts_with(b"diff --git "));
        line.clear();
    }
    Ok(count)
}

/// The finalized file supersedes any in-flight parser snapshot.
pub async fn trajectory(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Params(query): Params<TrajectoryQuery>,
) -> ApiResult<Json<TrajectoryResponse>> {
    let page = blocking(move || {
        let (trial, layout) = find(&state, &id)?;
        let infer = || inferred(&state, &trial).unwrap_or_default();
        let page = Page {
            infer: &infer,
            offset: query.offset.unwrap_or(0),
            // An empty page would point back at itself.
            limit: query.limit.unwrap_or(DEFAULT_STEPS).clamp(1, MAX_STEPS),
        };
        let mut file = match open(&state, layout.trajectory_json())? {
            Some(file) => file,
            None => {
                if let Some(steps) = state
                    .live_steps
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&id)
                {
                    let start = page.offset.min(steps.len());
                    let end = start.saturating_add(page.limit).min(steps.len());
                    return Ok(TrajectoryResponse {
                        steps: steps[start..end].to_vec(),
                        next_offset: (end < steps.len()).then_some(end),
                    });
                }
                // Finalization may have retired the live entry since the first open.
                let Some(file) = open(&state, layout.trajectory_json())? else {
                    return Ok(TrajectoryResponse::default());
                };
                file
            }
        };
        let mut json = Vec::new();
        file.read_to_end(&mut json)?;
        Ok(page.read(&json)?)
    });
    Ok(Json(page.await?))
}

/// Only infer from trusted discovery roots. An imported trial ID or task path is
/// not authority to open arbitrary local files, resolve mods or stage credentials.
fn inferred(state: &AppState, trial: &TrialRecord) -> Option<Vec<AtifStep>> {
    let tasks = tb_core::discover_tasks_lenient::<String>(&[], &state.discovery).ok()?;
    let task = tasks
        .tasks
        .into_iter()
        .find(|task| task.id == trial.task_id)?;
    let local = task
        .config
        .local_ns
        .as_ref()
        .filter(|_| trial.engine_kind == "local-ns");
    let workdir = local
        .and_then(|s| s.workdir.as_deref())
        .or(task.config.environment.workdir.as_deref())
        .unwrap_or("/workspace");
    let root = task.path.join(
        local
            .and_then(|s| s.workspace.as_deref())
            .unwrap_or("environment/workspace"),
    );
    let workspace = root
        .canonicalize()
        .ok()
        .filter(|path| path.starts_with(&task.path))
        .and_then(|path| crate::preamble::Workspace::scan(&path).ok())
        .unwrap_or_default();
    let timeout_secs = state
        .db
        .run(&trial.run_id)
        .ok()
        .and_then(|run| run.spec.timeout_secs)
        .or_else(|| task.config.agent.timeout_sec.map(|s| s.ceil() as u64));
    let redactor = crate::trial::redact::Redactor::with_providers([]);
    let mut steps = crate::preamble::Capture {
        trial,
        task: &task,
        model: &trial.model,
        workdir,
        argv: &[],
        timeout_secs,
        bundle: None,
        overlay: None,
        workspace,
    }
    .steps(|s| redactor.text(s).into_owned())
    .ok()?;
    for step in &mut steps {
        step.fields.insert("inferred_from_task".into(), true.into());
    }
    Some(steps)
}

pub async fn diff(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult<Text> {
    blocking(move || {
        let (_, layout) = find(&state, &id)?;
        let file = open(&state, layout.diff_patch())?
            .ok_or_else(|| ApiError::not_found("this trial has no diff"))?;
        Ok(Text::new(file, None)?)
    })
    .await
}

pub async fn logs(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Params(query): Params<LogsQuery>,
) -> ApiResult<Text> {
    blocking(move || {
        let (_, layout) = find(&state, &id)?;
        let (path, missing) = match query.stream {
            LogStream::Agent => (layout.agent_log(), "this trial has no agent log"),
            LogStream::Verifier => (layout.verifier_log(), "this trial has no verifier log"),
        };
        let file = open(&state, path)?.ok_or_else(|| ApiError::not_found(missing))?;
        Ok(Text::new(file, query.tail)?)
    })
    .await
}

/// Picks a range of steps out of a trajectory, building only the ones it returns.
#[derive(Clone, Copy)]
struct Page<'a> {
    infer: &'a dyn Fn() -> Vec<AtifStep>,
    offset: usize,
    limit: usize,
}

impl Page<'_> {
    fn read(self, json: &[u8]) -> serde_json::Result<TrajectoryResponse> {
        let mut json = serde_json::Deserializer::from_slice(json);
        let page = json.deserialize_map(self)?;
        json.end()?;
        Ok(page)
    }
}

/// The trajectory object.
impl<'de> Visitor<'de> for Page<'_> {
    type Value = TrajectoryResponse;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an ATIF trajectory")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut page = None;
        while let Some(key) = map.next_key::<String>()? {
            if key == "steps" {
                page = Some(map.next_value_seed(Steps(self))?);
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        page.ok_or_else(|| serde::de::Error::missing_field("steps"))
    }
}

struct Steps<'a>(Page<'a>);

impl<'de> DeserializeSeed<'de> for Steps<'_> {
    type Value = TrajectoryResponse;

    fn deserialize<D: Deserializer<'de>>(self, json: D) -> Result<Self::Value, D::Error> {
        json.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for Steps<'_> {
    type Value = TrajectoryResponse;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an array of ATIF steps")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let Page {
            offset,
            limit,
            infer,
        } = self.0;
        let mut page = TrajectoryResponse::default();
        let first = seq.next_element::<AtifStep>()?;
        let prefix = if first.as_ref().is_none_or(|s| s.source == StepSource::Agent) {
            infer()
        } else {
            Vec::new()
        };
        let renumber = !prefix.is_empty();
        let mut consumed = 0;
        for mut step in prefix.into_iter().chain(first) {
            if consumed >= offset {
                if page.steps.len() == limit {
                    page.next_offset = Some(offset + limit);
                } else {
                    if renumber {
                        step.step_id = consumed as u64 + 1;
                    }
                    page.steps.push(step);
                }
            }
            consumed += 1;
        }
        for _ in consumed..offset {
            if seq.next_element::<IgnoredAny>()?.is_none() {
                return Ok(page);
            }
        }
        while page.steps.len() < limit {
            match seq.next_element::<AtifStep>()? {
                Some(mut step) => {
                    if renumber {
                        step.step_id = (offset + page.steps.len()) as u64 + 1;
                    }
                    page.steps.push(step);
                }
                None => return Ok(page),
            }
        }
        while seq.next_element::<IgnoredAny>()?.is_some() {
            page.next_offset = Some(offset + limit);
        }
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tb_core::{AtifStep, AtifTrajectory, StepKind};

    #[test]
    fn pages_cover_every_step_once() {
        let steps: Vec<_> = (1..=5)
            .map(|id| AtifStep::new(id, StepKind::Assistant, "x"))
            .collect();
        let json = serde_json::to_vec(&AtifTrajectory {
            steps: steps.clone(),
            ..Default::default()
        })
        .unwrap();
        for limit in 1..=6 {
            let (mut offset, mut got) = (0, vec![]);
            loop {
                let page = Page {
                    offset,
                    limit,
                    infer: &Vec::new,
                }
                .read(&json)
                .unwrap();
                got.extend(page.steps);
                match page.next_offset {
                    Some(next) => offset = next,
                    None => break,
                }
            }
            assert_eq!(got, steps, "limit {limit}");
        }
        let past = Page {
            infer: &Vec::new,
            offset: usize::MAX,
            limit: 1,
        };
        assert!(past.read(&json).unwrap().steps.is_empty());
        assert!(past.read(b"{}").is_err());
    }

    #[test]
    fn counts_patch_headers() {
        let patch = "diff --git a/x b/x\n--- a/x\n+++ b/x\n+diff --git a/y b/y\n\
                     diff --git a/z b/z\nGIT binary patch\n";
        assert_eq!(count_files(patch.as_bytes()).unwrap(), 2);
    }
}
