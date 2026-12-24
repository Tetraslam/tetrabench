//! Follows `/api/events`, reconnecting with backoff.
use super::http::Daemon;
use anyhow::{Result, ensure};
use futures_util::StreamExt;
use std::time::Duration;
use tb_core::DaemonEvent;
use tokio::sync::mpsc::Sender;

const MIN_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(5);
const MAX_EVENT: usize = 32 << 20;

pub(super) enum Message {
    /// Sent when the state changes, and once for the first attempt.
    Connected(bool),
    Event(DaemonEvent),
}

/// Runs until the receiver is dropped.
pub(super) async fn follow(daemon: Daemon, tx: Sender<Message>) {
    let mut backoff = MIN_BACKOFF;
    let mut known = None;
    loop {
        match daemon.events().await {
            Ok(response) => {
                known = Some(true);
                if tx.send(Message::Connected(true)).await.is_err() {
                    return;
                }
                let mut chunks = response.bytes_stream();
                let mut decoder = Decoder::default();
                while let Some(Ok(chunk)) = chunks.next().await {
                    let events = match decoder.push(&chunk) {
                        Ok(events) => events,
                        Err(error) => {
                            tracing::warn!(%error, "dropping event stream");
                            break;
                        }
                    };
                    for data in events {
                        // A newer daemon may send events this build does not know.
                        match serde_json::from_str(&data) {
                            Ok(event) => {
                                // A stream that delivers is healthy; one that only opens is not.
                                backoff = MIN_BACKOFF;
                                if tx.send(Message::Event(event)).await.is_err() {
                                    return;
                                }
                            }
                            Err(error) => tracing::debug!(%error, "skipping event"),
                        }
                    }
                }
            }
            Err(error) => tracing::debug!(error = %format!("{error:#}"), "event stream"),
        }
        if known != Some(false) {
            known = Some(false);
            if tx.send(Message::Connected(false)).await.is_err() {
                return;
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// Splits a `text/event-stream` body into event data. Event names are ignored
/// because the JSON envelope repeats them.
#[derive(Default)]
pub(super) struct Decoder {
    /// Bytes of an unfinished line.
    line: Vec<u8>,
    data: Option<String>,
}

impl Decoder {
    pub(super) fn push(&mut self, mut chunk: &[u8]) -> Result<Vec<String>> {
        let mut events = vec![];
        while let Some(end) = chunk.iter().position(|&b| b == b'\n') {
            self.line.extend_from_slice(&chunk[..end]);
            chunk = &chunk[end + 1..];
            let line = std::mem::take(&mut self.line);
            let line = line.strip_suffix(b"\r").unwrap_or(&line);
            if line.is_empty() {
                events.extend(self.data.take());
            } else if let Some(value) = line.strip_prefix(b"data:") {
                let value = String::from_utf8_lossy(value.strip_prefix(b" ").unwrap_or(value));
                match &mut self.data {
                    Some(data) => {
                        data.push('\n');
                        data.push_str(&value);
                    }
                    None => self.data = Some(value.into_owned()),
                }
            }
            self.check()?;
        }
        self.line.extend_from_slice(chunk);
        self.check()?;
        Ok(events)
    }

    fn check(&self) -> Result<()> {
        let size = self.line.len() + self.data.as_ref().map_or(0, String::len);
        ensure!(size <= MAX_EVENT, "event exceeds {MAX_EVENT} bytes");
        Ok(())
    }
}
