//! Minimal Docker Engine API client over the daemon's Unix socket.

use std::{io, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use bytes::{Buf, Bytes, BytesMut};
use futures_util::Stream;
use http_body_util::{BodyExt, Full, StreamBody, combinators::BoxBody};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Frame, Incoming},
    header,
};
use hyper_util::rt::TokioIo;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::net::UnixStream;

/// Docker 25+. The daemon keeps serving old versions, so pinning avoids drift.
const API: &str = "/v1.44";
const CONTROL_TIMEOUT: Duration = Duration::from_secs(60);

pub(super) type Body = BoxBody<Bytes, io::Error>;

#[derive(Debug, thiserror::Error)]
#[error("docker {status}: {message}")]
pub(super) struct ApiError {
    pub status: StatusCode,
    pub message: String,
}

pub(super) fn has_status(error: &anyhow::Error, status: StatusCode) -> bool {
    error
        .downcast_ref::<ApiError>()
        .is_some_and(|e| e.status == status)
}

#[derive(Clone, Debug)]
pub(super) struct Api {
    socket: Arc<PathBuf>,
}

impl Api {
    pub fn new(socket: PathBuf) -> Self {
        Self {
            socket: Arc::new(socket),
        }
    }

    /// `DOCKER_HOST` value that points the CLI at the same daemon.
    pub fn host(&self) -> String {
        format!("unix://{}", self.socket.display())
    }

    /// Sends one request on its own connection and returns once headers arrive.
    /// Dropping the response body closes the connection.
    pub async fn send(
        &self,
        method: Method,
        path: &str,
        content_type: &str,
        body: Body,
    ) -> Result<Response<Incoming>> {
        let stream = UnixStream::connect(self.socket.as_path())
            .await
            .with_context(|| format!("connect to docker at {}", self.socket.display()))?;
        let (mut sender, connection) =
            hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
        tokio::spawn(async move {
            if let Err(error) = connection.await {
                tracing::trace!(%error, "docker connection closed");
            }
        });
        let request = Request::builder()
            .method(method)
            .uri(format!("{API}{path}"))
            .header(header::HOST, "docker")
            .header(header::CONTENT_TYPE, content_type)
            .body(body)?;
        let response = sender.send_request(request).await?;
        let status = response.status();
        if status.is_success() || status == StatusCode::NOT_MODIFIED {
            return Ok(response);
        }
        let bytes = response.into_body().collect().await?.to_bytes();
        let message = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|v| v["message"].as_str().map(str::to_owned))
            .unwrap_or_else(|| String::from_utf8_lossy(&bytes).into_owned());
        Err(ApiError { status, message }.into())
    }

    /// A short control call with an optional JSON body, returning the raw reply.
    pub async fn call(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Bytes> {
        let payload = body.map_or_else(Vec::new, |v| v.to_string().into_bytes());
        tokio::time::timeout(CONTROL_TIMEOUT, async {
            let response = self
                .send(method, path, "application/json", full(payload))
                .await?;
            Ok(response.into_body().collect().await?.to_bytes())
        })
        .await
        .context("docker API call timed out")?
    }

    pub async fn json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<T> {
        Ok(serde_json::from_slice(
            &self.call(method, path, body).await?,
        )?)
    }

    pub async fn get(&self, path: &str) -> Result<Value> {
        self.json(Method::GET, path, None).await
    }

    /// Force-removes a container and returns only once it is gone.
    pub async fn remove(&self, id: &str) -> Result<()> {
        let path = format!("/containers/{id}?force=1&v=1");
        for _ in 0..600 {
            match self.call(Method::DELETE, &path, None).await {
                Ok(_) => return Ok(()),
                Err(e) if has_status(&e, StatusCode::NOT_FOUND) => return Ok(()),
                // Another caller is already removing it.
                Err(e) if has_status(&e, StatusCode::CONFLICT) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => return Err(e),
            }
        }
        bail!("container {id} is still being removed")
    }
}

pub(super) fn full(data: Vec<u8>) -> Body {
    Full::new(Bytes::from(data))
        .map_err(|never| match never {})
        .boxed()
}

pub(super) fn streaming(
    stream: impl Stream<Item = io::Result<Bytes>> + Send + Sync + 'static,
) -> Body {
    use futures_util::TryStreamExt;
    StreamBody::new(stream.map_ok(Frame::data)).boxed()
}

/// Incremental decoder for Docker's stream framing: `[kind, 0, 0, 0, len_be32]`
/// then `len` bytes. Partial payloads are emitted at once to keep output live.
#[derive(Default)]
pub(super) struct Demux {
    buffer: BytesMut,
    stderr: bool,
    remaining: usize,
}

impl Demux {
    pub fn push(&mut self, data: &[u8]) {
        self.buffer.extend_from_slice(data);
    }

    /// Next available `(is_stderr, payload)`, or `None` until more data arrives.
    pub fn next(&mut self) -> Result<Option<(bool, Bytes)>> {
        while self.remaining == 0 {
            if self.buffer.len() < 8 {
                return Ok(None);
            }
            let mut head = self.buffer.split_to(8);
            let kind = head.get_u8();
            ensure!(kind <= 2, "corrupt docker stream (frame type {kind})");
            head.advance(3);
            self.stderr = kind == 2;
            self.remaining = head.get_u32() as usize;
        }
        if self.buffer.is_empty() {
            return Ok(None);
        }
        let take = self.remaining.min(self.buffer.len());
        self.remaining -= take;
        Ok(Some((self.stderr, self.buffer.split_to(take).freeze())))
    }

    /// Whether the stream stopped on a frame boundary.
    pub fn is_complete(&self) -> bool {
        self.remaining == 0 && self.buffer.is_empty()
    }
}
