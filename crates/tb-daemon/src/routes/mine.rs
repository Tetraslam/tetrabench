//! Mining candidate tasks from the local OpenCode history.

use super::http::{ApiError, ApiResult, Body, Params, blocking};
use crate::AppState;
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use std::path::{Path as FsPath, PathBuf};
use tb_core::{
    DiscoverOptions, MineDraftRequest, MineDraftResponse, MineSessionDetail, MineSessionSummary,
    MineSessionsQuery, default_task_roots, task::TASK_FILE,
};
use tb_mine::{DraftOptions, draft_task, inspect_session, scan_sessions};

/// `$OPENCODE_DB`, which OpenCode itself honours, or its default location.
fn database() -> PathBuf {
    let data = dirs::data_dir().unwrap_or_default().join("opencode");
    // Joining an absolute path replaces the base.
    data.join(std::env::var_os("OPENCODE_DB").unwrap_or_else(|| "opencode.db".into()))
}

fn existing_database() -> ApiResult<PathBuf> {
    let path = database();
    if path.is_file() {
        return Ok(path);
    }
    let message = format!("no OpenCode database at {}", path.display());
    Err(ApiError::not_found(message))
}

pub async fn sessions(
    Params(mut query): Params<MineSessionsQuery>,
) -> ApiResult<Json<Vec<MineSessionSummary>>> {
    query.limit = Some(query.limit.unwrap_or(50).min(1000));
    let sessions = blocking(move || {
        let path = database();
        // Without OpenCode there is no history, which is not an error to browse.
        if !path.is_file() {
            return Ok(Vec::new());
        }
        Ok(scan_sessions(path, &query.into())?)
    });
    Ok(Json(sessions.await?))
}

pub async fn session(Path(id): Path<String>) -> ApiResult<Json<MineSessionDetail>> {
    let detail = blocking(move || Ok(inspect_session(existing_database()?, &id)?)).await?;
    Ok(Json(detail))
}

pub async fn draft(
    State(state): State<AppState>,
    Body(request): Body<MineDraftRequest>,
) -> ApiResult<Json<MineDraftResponse>> {
    let drafted = blocking(move || {
        let database = existing_database()?;
        let target = target(&request, &state.discovery)?;
        let options = DraftOptions { name: request.name };
        // What goes wrong here is mostly the choice of directory, so blame the request.
        draft_task(database, &request.session_id, &target, &options)
            .map_err(|error| ApiError::or(&error, StatusCode::BAD_REQUEST))
    });
    Ok(Json(drafted.await?))
}

/// `output_dir` is the task directory, unless it is evidently a suite: directly below a task
/// root, or already holding something other than a task. Then the task goes inside it.
fn target(request: &MineDraftRequest, discovery: &DiscoverOptions) -> std::io::Result<PathBuf> {
    let cwd = match &discovery.cwd {
        Some(cwd) => cwd.clone(),
        None => std::env::current_dir()?,
    };
    let output = cwd.join(&request.output_dir);
    let roots = if discovery.roots.is_empty() {
        default_task_roots(&cwd)
    } else {
        discovery.roots.iter().map(|root| cwd.join(root)).collect()
    };
    let parent = output.parent().and_then(|dir| dir.canonicalize().ok());
    let below_root = parent.is_some_and(|parent| {
        roots
            .iter()
            .any(|root| root.canonicalize().is_ok_and(|root| root == parent))
    });
    let is_suite = !output.join(TASK_FILE).exists() && (below_root || has_entries(&output));
    Ok(if is_suite {
        let name = request.name.as_deref().unwrap_or(&request.session_id);
        output.join(directory_name(name))
    } else {
        output
    })
}

fn has_entries(dir: &FsPath) -> bool {
    dir.read_dir()
        .is_ok_and(|mut entries| entries.next().is_some())
}

/// A single path component, whatever the name contains.
fn directory_name(name: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
    let name: String = name
        .chars()
        .map(|c| if safe(c) { c } else { '-' })
        .take(64)
        .collect();
    match name.trim_matches('-') {
        "" => "drafted-task".into(),
        name => name.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drafts_land_inside_suites() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let suites = cwd.join("benchmarks");
        std::fs::create_dir_all(suites.join("full/task")).unwrap();
        std::fs::write(suites.join("full/task").join(TASK_FILE), "").unwrap();
        let discovery = DiscoverOptions {
            cwd: Some(cwd.clone()),
            roots: vec!["benchmarks".into()],
            ..Default::default()
        };
        let target = |output: &str, name: Option<&str>| {
            let request = MineDraftRequest {
                session_id: "ses_1".into(),
                output_dir: output.into(),
                name: name.map(Into::into),
            };
            let target = target(&request, &discovery).unwrap();
            target.strip_prefix(&cwd).unwrap().display().to_string()
        };
        assert_eq!(target("benchmarks/mined", None), "benchmarks/mined/ses_1");
        assert_eq!(target("benchmarks/mined/x", None), "benchmarks/mined/x");
        let escaped = target("benchmarks/full", Some("../../up"));
        assert_eq!(escaped, "benchmarks/full/up");
        assert_eq!(target("elsewhere", None), "elsewhere");
        // An existing task is never nested into; the drafter refuses to overwrite it.
        assert_eq!(target("benchmarks/full/task", None), "benchmarks/full/task");
    }
}
