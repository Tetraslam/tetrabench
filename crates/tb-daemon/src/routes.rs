//! The `/api` HTTP and SSE surface from SPEC section 5.
//!
//! Handlers never touch SQLite or the filesystem on an async worker. IDs reach the disk
//! only through `RunLayout`, which validates them, and through [`files`], which refuses
//! symlinks.

mod files;
mod http;
mod mine;
mod runs;
mod stats;
mod tasks;
mod trials;

use crate::AppState;
use axum::{
    Json, Router,
    extract::State,
    middleware,
    response::sse::{Event, KeepAlive, Sse},
    routing::{get, post},
};
use futures_util::Stream;
use http::{ApiError, ApiResult, Body, Params, blocking};
use std::{convert::Infallible, time::Duration};
use tb_core::{EngineStatusResponse, HealthResponse, SearchHit, SearchQuery};
use tb_core::{SqlRequest, SqlResponse};
use tb_engines::SandboxEngine;
use tokio::sync::broadcast::error::RecvError;

const KEEP_ALIVE: Duration = Duration::from_secs(15);
/// `tb` gives daemon discovery 100 ms before falling back to offline mode.
const POOL_BUDGET: Duration = Duration::from_millis(40);
/// Below the clients' four second request timeout.
const ENGINE_BUDGET: Duration = Duration::from_secs(3);

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/runs", get(runs::list).post(runs::create))
        .route("/api/runs/{id}", get(runs::detail))
        .route("/api/runs/{id}/cancel", post(runs::cancel))
        .route("/api/runs/{id}/resume", post(runs::resume))
        .route("/api/runs/{id}/trials", get(runs::trials))
        .route("/api/diff", get(runs::diff))
        .route("/api/matrix", get(runs::matrix))
        .route("/api/failures/{run_id}", get(runs::failures))
        .route("/api/trials/{trial_id}", get(trials::detail))
        .route("/api/trials/{trial_id}/trajectory", get(trials::trajectory))
        .route("/api/trials/{trial_id}/diff", get(trials::diff))
        .route("/api/trials/{trial_id}/logs", get(trials::logs))
        .route("/api/tasks", get(tasks::list))
        .route("/api/tasks/check", post(tasks::check))
        .route("/api/search", get(search))
        .route("/api/sql", post(sql))
        .route("/api/mine/sessions", get(mine::sessions))
        .route("/api/mine/sessions/{id}", get(mine::session))
        .route("/api/mine/draft", post(mine::draft))
        .route("/api/engines", get(engines))
        .route("/api/events", get(events))
        .layer(axum::Extension(tasks::Indexed::default()))
        .fallback(async || ApiError::not_found("no such endpoint"))
        .method_not_allowed_fallback(async || {
            ApiError::new(
                axum::http::StatusCode::METHOD_NOT_ALLOWED,
                "method not allowed",
            )
        })
        .layer(middleware::from_fn_with_state(
            state.clone(),
            http::local_only,
        ))
        .with_state(state)
}

async fn health(State(state): State<AppState>) -> ApiResult<Json<HealthResponse>> {
    let pool = tokio::time::timeout(POOL_BUDGET, state.engines.docker().health());
    let db = state.db.clone();
    let (pool, db) = tokio::join!(pool, blocking(move || Ok(db.stats()?)));
    Ok(Json(HealthResponse {
        version: env!("CARGO_PKG_VERSION").into(),
        uptime_secs: state.started.elapsed().as_secs(),
        active_runs: state.scheduler.active(),
        pools: pool
            .ok()
            .and_then(Result::ok)
            .and_then(|h| h.pool)
            .into_iter()
            .collect(),
        db: db?,
    }))
}

async fn engines(State(state): State<AppState>) -> Json<EngineStatusResponse> {
    let engines = state.engines.health(ENGINE_BUDGET).await;
    let (tigris_healthy, pending_uploads) = state.sync_status();
    Json(EngineStatusResponse {
        engines: engines.into_iter().map(Into::into).collect(),
        tigris_healthy,
        pending_uploads,
    })
}

async fn search(
    State(state): State<AppState>,
    Params(mut query): Params<SearchQuery>,
) -> ApiResult<Json<Vec<SearchHit>>> {
    query.limit = Some(query.limit.unwrap_or(50).min(1000));
    let hits = blocking(move || state.db.search(&query).map_err(ApiError::bad_query)).await?;
    Ok(Json(hits))
}

async fn sql(
    State(state): State<AppState>,
    Body(mut request): Body<SqlRequest>,
) -> ApiResult<Json<SqlResponse>> {
    request.limit = Some(request.limit.unwrap_or(1000).min(100_000));
    let rows = blocking(move || state.db.sql(&request).map_err(ApiError::bad_query)).await?;
    Ok(Json(rows))
}

async fn events(
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    // Subscribed before the response starts: a client that has seen the headers misses nothing.
    let mut events = state.events.subscribe();
    let shutdown = state.shutdown.clone();
    let stream = async_stream::stream! {
        // Pushes the headers through anything that waits for a first body byte.
        yield Ok(Event::default().comment("connected"));
        loop {
            let received = tokio::select! {
                () = shutdown.cancelled() => break,
                received = events.recv() => received,
            };
            match received {
                Ok(event) => match serde_json::to_string(&event) {
                    Ok(json) => yield Ok(Event::default().event(event.event_name()).data(json)),
                    Err(error) => tracing::error!(%error, "cannot encode an event"),
                },
                // Clients take a fresh snapshot when they reconnect. Carrying on would
                // leave them showing a state they can no longer correct.
                Err(RecvError::Lagged(missed)) => {
                    tracing::warn!(missed, "closing an event stream that fell behind");
                    break;
                }
                Err(RecvError::Closed) => break,
            }
        }
    };
    Sse::new(stream).keep_alive(KeepAlive::new().interval(KEEP_ALIVE).text("keepalive"))
}
