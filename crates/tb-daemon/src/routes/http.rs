//! Extractors, errors and request guards shared by every endpoint.

use crate::AppState;
use axum::{
    Json,
    extract::{FromRequest, FromRequestParts, Query, Request, State},
    http::{HeaderMap, StatusCode, Uri, header, request::Parts, uri::Authority},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::de::DeserializeOwned;
use std::{future::Future, net::IpAddr};
use tb_core::{StoreError, TaskError};
use url::form_urlencoded;

pub type ApiResult<T> = Result<T, ApiError>;

/// Rendered as `{"error": "..."}`.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    /// Uses `fallback` when the error does not itself say whose fault it is.
    pub fn or(error: &anyhow::Error, fallback: StatusCode) -> Self {
        // SQLite's own words for an unknown ID mean little to a client.
        let no_rows = rusqlite::Error::QueryReturnedNoRows.to_string();
        let message = format!("{error:#}").replace(&no_rows, "not found");
        Self::new(status_of(error).unwrap_or(fallback), message)
    }

    /// For SQL and FTS5 text written by the caller, where SQLite's complaint is about them.
    pub fn bad_query(error: anyhow::Error) -> Self {
        Self::bad_request(format!("{error:#}"))
    }
}

impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(error: E) -> Self {
        Self::or(&error.into(), StatusCode::INTERNAL_SERVER_ERROR)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if self.status.is_server_error() {
            tracing::error!(status = self.status.as_u16(), "{}", self.message);
        }
        let body = serde_json::json!({ "error": self.message });
        (self.status, Json(body)).into_response()
    }
}

fn status_of(error: &anyhow::Error) -> Option<StatusCode> {
    for cause in error.chain() {
        if let Some(rusqlite::Error::QueryReturnedNoRows) = cause.downcast_ref() {
            return Some(StatusCode::NOT_FOUND);
        }
        if let Some(error) = cause.downcast_ref::<StoreError>() {
            return Some(match error {
                StoreError::InvalidId { .. } | StoreError::UnsafePath(_) => StatusCode::BAD_REQUEST,
                StoreError::Io { source, .. } if source.kind() == std::io::ErrorKind::NotFound => {
                    StatusCode::NOT_FOUND
                }
                StoreError::RunExists(_)
                | StoreError::RunLocked(_)
                | StoreError::SpecChanged(_)
                | StoreError::IncompleteTrial(_) => StatusCode::CONFLICT,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            });
        }
        if let Some(error) = cause.downcast_ref::<TaskError>() {
            return Some(match error {
                TaskError::NotFound { .. } | TaskError::SuiteNotFound { .. } => {
                    StatusCode::NOT_FOUND
                }
                TaskError::Io { .. } => StatusCode::INTERNAL_SERVER_ERROR,
                _ => StatusCode::BAD_REQUEST,
            });
        }
    }
    // `anyhow!` errors from the index and the miner carry only text.
    error
        .chain()
        .any(|cause| cause.to_string().to_ascii_lowercase().contains("not found"))
        .then_some(StatusCode::NOT_FOUND)
}

/// Runs SQLite, filesystem and CPU-heavy work off the async workers.
pub async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> ApiResult<T> + Send + 'static,
) -> ApiResult<T> {
    tokio::task::spawn_blocking(work).await?
}

/// Finishes `work` even if the client hangs up, so a timeout cannot half-apply a change.
pub async fn detached<T: Send + 'static>(
    work: impl Future<Output = anyhow::Result<T>> + Send + 'static,
    fallback: StatusCode,
) -> ApiResult<T> {
    let done = tokio::spawn(work).await?;
    done.map_err(|error| ApiError::or(&error, fallback))
}

/// A query string in which an empty value (`?status=&limit=`) means "not given".
pub struct Params<T>(pub T);

impl<S: Sync, T: DeserializeOwned> FromRequestParts<S> for Params<T> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> ApiResult<Self> {
        parse_query(parts.uri.query().unwrap_or_default()).map(Self)
    }
}

fn parse_query<T: DeserializeOwned>(query: &str) -> ApiResult<T> {
    let given = form_urlencoded::parse(query.as_bytes()).filter(|(_, value)| !value.is_empty());
    let query = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(given)
        .finish();
    let uri = Uri::try_from(format!("/?{query}"))?;
    match Query::try_from_uri(&uri) {
        Ok(Query(params)) => Ok(params),
        Err(error) => Err(ApiError::bad_request(error.body_text())),
    }
}

/// A JSON body. Requiring the JSON content type also keeps out HTML forms on other sites.
pub struct Body<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for Body<T> {
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> ApiResult<Self> {
        match Json::from_request(request, state).await {
            Ok(Json(body)) => Ok(Self(body)),
            Err(error) => Err(ApiError::new(error.status(), error.body_text())),
        }
    }
}

/// The API has no credentials and can start processes, so web pages must not reach it,
/// whether by a cross-origin request or by rebinding their own domain to 127.0.0.1.
pub async fn local_only(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let loopback = state.config.daemon.bind.ip().is_loopback();
    match check_caller(request.headers(), loopback) {
        Ok(()) => next.run(request).await,
        Err(message) => ApiError::new(StatusCode::FORBIDDEN, message).into_response(),
    }
}

fn check_caller(headers: &HeaderMap, loopback: bool) -> Result<(), &'static str> {
    let host = match headers.get(header::HOST) {
        Some(host) => Some(
            host.to_str()
                .ok()
                .and_then(|host| host.parse::<Authority>().ok())
                .ok_or("invalid Host header")?,
        ),
        None => None,
    };
    if loopback
        && host
            .as_ref()
            .is_some_and(|host| !is_local_name(host.host()))
    {
        return Err("this daemon only answers to local host names");
    }
    let Some(origin) = headers.get(header::ORIGIN) else {
        return Ok(());
    };
    let origin = origin.to_str().ok().and_then(|o| o.parse::<Uri>().ok());
    let Some(origin) = origin.as_ref().and_then(Uri::authority) else {
        return Err("cross-origin requests are not allowed");
    };
    if is_loopback(origin.host()) || host.as_ref() == Some(origin) {
        Ok(())
    } else {
        Err("cross-origin requests are not allowed")
    }
}

/// Public DNS cannot serve these: addresses, `localhost`, and single labels such as the
/// placeholder hosts that Unix socket clients send.
fn is_local_name(host: &str) -> bool {
    address(host).is_some() || !host.contains('.') || host.ends_with(".localhost")
}

fn is_loopback(host: &str) -> bool {
    host == "localhost"
        || host.ends_with(".localhost")
        || address(host).is_some_and(|ip| ip.is_loopback())
}

fn address(host: &str) -> Option<IpAddr> {
    host.trim_matches(['[', ']']).parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tb_core::{RunStatus, RunsQuery, SearchQuery};

    #[test]
    fn empty_parameters_are_absent() {
        let query: RunsQuery = parse_query("status=&tag=a%26b&limit=5&q=").unwrap();
        assert_eq!((query.status, query.limit), (None, Some(5)));
        assert_eq!((query.tag.as_deref(), query.q), (Some("a&b"), None));
        let query: RunsQuery = parse_query("status=running").unwrap();
        assert_eq!(query.status, Some(RunStatus::Running));
        for bad in ["status=nope", "limit=-1"] {
            let error = parse_query::<RunsQuery>(bad).unwrap_err();
            assert_eq!(error.status, StatusCode::BAD_REQUEST);
        }
        assert!(parse_query::<SearchQuery>("q=").is_err());
    }

    #[test]
    fn web_pages_are_kept_out() {
        let check = |host: &str, origin: Option<&str>, loopback| {
            let mut headers = HeaderMap::new();
            headers.insert(header::HOST, host.parse().unwrap());
            if let Some(origin) = origin {
                headers.insert(header::ORIGIN, origin.parse().unwrap());
            }
            check_caller(&headers, loopback).is_ok()
        };
        assert!(check_caller(&HeaderMap::new(), true).is_ok());
        for host in ["127.0.0.1:4740", "localhost:4740", "[::1]:4740", "tbd"] {
            assert!(check(host, None, true), "{host}");
        }
        assert!(check("127.0.0.1:4740", Some("http://localhost:3000"), true));
        assert!(!check("evil.example:4740", None, true));
        assert!(!check("127.0.0.1:4740", Some("https://evil.example"), true));
        assert!(!check("127.0.0.1:4740", Some("null"), true));
        // Bound to a tailnet address, the daemon goes by names it cannot know.
        assert!(check("box.tail.ts.net:4740", None, false));
        assert!(!check(
            "box.tail.ts.net:4740",
            Some("https://evil.example"),
            false
        ));
    }

    #[test]
    fn errors_map_to_statuses() {
        let status = |error: anyhow::Error| ApiError::from(error).status;
        let missing = anyhow::Error::from(rusqlite::Error::QueryReturnedNoRows);
        assert_eq!(status(missing.context("run x")), StatusCode::NOT_FOUND);
        let traversal = tb_core::RunLayout::new("/runs", "../etc").unwrap_err();
        assert_eq!(status(traversal.into()), StatusCode::BAD_REQUEST);
        let other = status(anyhow::anyhow!("disk on fire"));
        assert_eq!(other, StatusCode::INTERNAL_SERVER_ERROR);
    }
}
