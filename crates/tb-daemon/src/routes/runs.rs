//! Runs, and comparisons between them.

use super::{
    http::{ApiError, ApiResult, Body, Params, blocking, detached},
    stats,
};
use crate::{AppState, scheduler};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use tb_core::{
    CancelRunResponse, CreateRunRequest, CreateRunResponse, DEFAULT_CONFIDENCE, DiffQuery,
    DiffResponse, FailuresResponse, MatrixQuery, MatrixResponse, ResumeRunResponse, RunDetail,
    RunDiff, RunLayout, RunRecord, RunSummary, RunsQuery, TrialRecord, TrialsQuery,
};

const MAX_RUNS: usize = 5000;
const MAX_MATRIX_RUNS: usize = 100;
const BOOTSTRAP_RESAMPLES: usize = 10_000;
/// Fixed, so that asking twice gives the same p-value.
const BOOTSTRAP_SEED: u64 = 0x7e72_abe2;

/// Loads a run, telling apart a malformed ID, an unknown run and one without trials.
fn load(
    state: &AppState,
    id: &str,
    query: &TrialsQuery,
) -> ApiResult<(RunRecord, Vec<TrialRecord>)> {
    let run = find(state, id)?;
    let trials = state.db.trials(id, query)?;
    Ok((run, trials))
}

fn find(state: &AppState, id: &str) -> ApiResult<RunRecord> {
    RunLayout::new(state.config.runs_dir(), id)?;
    Ok(state.db.run(id)?)
}

pub async fn list(
    State(state): State<AppState>,
    Params(mut query): Params<RunsQuery>,
) -> ApiResult<Json<Vec<RunSummary>>> {
    query.limit = Some(query.limit.unwrap_or(200).min(MAX_RUNS));
    Ok(Json(blocking(move || Ok(state.db.runs(&query)?)).await?))
}

pub async fn create(
    State(state): State<AppState>,
    Body(spec): Body<CreateRunRequest>,
) -> ApiResult<Json<CreateRunResponse>> {
    let run_id = detached(scheduler::create_run(state, spec), StatusCode::BAD_REQUEST).await?;
    Ok(Json(CreateRunResponse { run_id }))
}

pub async fn detail(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<RunDetail>> {
    let detail = blocking(move || {
        let (run, trials) = load(&state, &id, &TrialsQuery::default())?;
        Ok(RunDetail {
            stats: stats::run_stats(&run, &trials),
            cells: stats::cells(&run, &trials),
            run,
        })
    });
    Ok(Json(detail.await?))
}

pub async fn cancel(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<CancelRunResponse>> {
    let id = existing(&state, id).await?;
    let work = async move { scheduler::cancel_run(state, &id).await };
    Ok(Json(detached(work, StatusCode::CONFLICT).await?))
}

pub async fn resume(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<ResumeRunResponse>> {
    let id = existing(&state, id).await?;
    let work = async move { scheduler::resume_run(state, &id).await };
    Ok(Json(detached(work, StatusCode::CONFLICT).await?))
}

async fn existing(state: &AppState, id: String) -> ApiResult<String> {
    let state = state.clone();
    blocking(move || find(&state, &id).map(|_| id)).await
}

pub async fn trials(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Params(query): Params<TrialsQuery>,
) -> ApiResult<Json<Vec<TrialRecord>>> {
    let trials = blocking(move || Ok(load(&state, &id, &query)?.1)).await?;
    Ok(Json(trials))
}

pub async fn diff(
    State(state): State<AppState>,
    Params(DiffQuery { a, b, confidence }): Params<DiffQuery>,
) -> ApiResult<Json<DiffResponse>> {
    let confidence = confidence.unwrap_or(DEFAULT_CONFIDENCE);
    if !(0.5..=0.999).contains(&confidence) {
        return Err(ApiError::bad_request(
            "`confidence` takes a level from 0.5 to 0.999",
        ));
    }
    let diff = blocking(move || {
        let all = TrialsQuery::default();
        let (_, a) = load(&state, &a, &all)?;
        let (_, b) = load(&state, &b, &all)?;
        Ok(RunDiff::compute_at(
            &a,
            &b,
            BOOTSTRAP_RESAMPLES,
            BOOTSTRAP_SEED,
            confidence,
        ))
    });
    Ok(Json(diff.await?))
}

pub async fn matrix(
    State(state): State<AppState>,
    Params(MatrixQuery { runs }): Params<MatrixQuery>,
) -> ApiResult<Json<MatrixResponse>> {
    let mut ids: Vec<String> = Vec::new();
    for id in runs.split(',').map(str::trim).filter(|id| !id.is_empty()) {
        if !ids.iter().any(|seen| seen == id) {
            ids.push(id.into());
        }
    }
    if ids.is_empty() || ids.len() > MAX_MATRIX_RUNS {
        let message = format!("`runs` takes 1 to {MAX_MATRIX_RUNS} comma-separated run IDs");
        return Err(ApiError::bad_request(message));
    }
    let matrix = blocking(move || {
        let mut leaderboard = Vec::new();
        for id in &ids {
            let (run, trials) = load(&state, id, &TrialsQuery::default())?;
            leaderboard.extend(stats::cells(&run, &trials));
        }
        let frontier = stats::rank(&mut leaderboard);
        Ok(MatrixResponse {
            leaderboard,
            frontier,
        })
    });
    Ok(Json(matrix.await?))
}

pub async fn failures(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<FailuresResponse>> {
    let clusters = blocking(move || {
        let (_, trials) = load(&state, &id, &TrialsQuery::default())?;
        Ok(tb_core::cluster_failures(&trials))
    });
    Ok(Json(clusters.await?))
}
