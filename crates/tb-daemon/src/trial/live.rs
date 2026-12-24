//! The agent's output as it happens: `agent.log`, normalized steps, and SSE events.

use std::path::Path;

use anyhow::{Context, Result};
use serde_json::json;
use tb_core::{AtifStep, DaemonEvent, LogStream, TrialLayout, TrialRecord};
use tb_engines::{ExecOutput, ExecRequest, SandboxHandle};
use tb_harnesses::{ParserEvent, StreamParser, TokenUsage, lookup};
use tokio::{fs::File, io::AsyncWriteExt, sync::mpsc};

use super::{INDEX_BYTES, blocking, clip_tail, index, redact::Redactor};
use crate::AppState;

/// Longest log line sent to live viewers. The file keeps all of it.
pub(super) const EVENT_BYTES: usize = 16 << 10;

pub(super) struct Live {
    state: AppState,
    run_id: String,
    trial_id: String,
    log: File,
    parser: Box<dyn StreamParser + Send>,
    redactor: Redactor,
    /// Unfinished line and bytes seen so far, for stdout and stderr.
    streams: [(Vec<u8>, usize); 2],
    started: bool,
}

impl Live {
    pub async fn open(
        state: &AppState,
        trial: &TrialRecord,
        layout: &TrialLayout,
        redactor: Redactor,
    ) -> Result<Self> {
        let mut parser = lookup(&trial.harness)?.create_stream_parser();
        parser.set_model(&trial.model);
        Ok(Self {
            state: state.clone(),
            run_id: trial.run_id.clone(),
            trial_id: trial.trial_id.clone(),
            log: File::create(layout.agent_log())
                .await
                .context("create agent.log")?,
            parser,
            redactor,
            streams: Default::default(),
            started: false,
        })
    }

    pub fn redactor(&self) -> &Redactor {
        &self.redactor
    }

    pub async fn run(
        &mut self,
        sandbox: &dyn SandboxHandle,
        mut exec: ExecRequest,
    ) -> Result<ExecOutput> {
        self.started = true;
        let (sender, mut chunks) = mpsc::channel(256);
        exec.stream = Some(sender);
        let live = &mut *self;
        // Owns the receiver, so that a failed write unblocks the engine's sender.
        let streamed = async move {
            while let Some(chunk) = chunks.recv().await {
                live.push(chunk.stderr, &chunk.data).await?;
            }
            anyhow::Ok(())
        };
        let (output, streamed) = tokio::join!(sandbox.exec(exec), streamed);
        let output = output?;
        streamed.context("write agent.log")?;
        // After a timeout, engines stop streaming but still collect the rest.
        for (stderr, collected) in [(false, &output.stdout), (true, &output.stderr)] {
            let seen = self.streams[usize::from(stderr)].1;
            if let Some(rest) = collected.get(seen..).filter(|rest| !rest.is_empty()) {
                self.push(stderr, rest).await?;
            }
        }
        Ok(output)
    }

    async fn push(&mut self, stderr: bool, data: &[u8]) -> Result<()> {
        let (partial, seen) = &mut self.streams[usize::from(stderr)];
        *seen += data.len();
        let Some(end) = data.iter().rposition(|byte| *byte == b'\n') else {
            partial.extend_from_slice(data);
            return Ok(());
        };
        let mut lines = std::mem::take(partial);
        lines.extend_from_slice(&data[..end]);
        partial.extend_from_slice(&data[end + 1..]);
        self.lines(&lines).await
    }

    /// Whole lines only, so a credential can never straddle two redactions.
    async fn lines(&mut self, lines: &[u8]) -> Result<()> {
        let mut log = String::with_capacity(lines.len() + 1);
        for line in lines.split(|byte| *byte == b'\n') {
            let line = String::from_utf8_lossy(line);
            let line = self.redactor.text(&line);
            self.state.emit(DaemonEvent::TrialLog {
                run_id: self.run_id.clone(),
                trial_id: self.trial_id.clone(),
                stream: LogStream::Agent,
                line: clip(&line, EVENT_BYTES).into(),
            });
            let events = self.parser.parse_line(&line);
            self.publish(events);
            log.push_str(&line);
            log.push('\n');
        }
        self.log.write_all(log.as_bytes()).await?;
        // Log requests read the file while the agent is still running.
        self.log.flush().await?;
        Ok(())
    }

    fn publish(&self, events: Vec<ParserEvent>) {
        for event in events {
            if let ParserEvent::Step(step) = event {
                self.state.emit(DaemonEvent::TrialStep {
                    run_id: self.run_id.clone(),
                    trial_id: self.trial_id.clone(),
                    step,
                });
            }
        }
    }

    /// Writes the trajectory and usage for whatever the agent got done.
    pub async fn finish(
        mut self,
        trial: &mut TrialRecord,
        layout: &TrialLayout,
        scratch: &Path,
    ) -> Result<Vec<AtifStep>> {
        if !self.started {
            return Ok(Vec::new());
        }
        for stream in 0..2 {
            let partial = std::mem::take(&mut self.streams[stream].0);
            if !partial.is_empty() {
                self.lines(&partial).await?;
            }
        }
        let events = self.parser.finish();
        self.publish(events);
        apply(trial, self.parser.usage());

        let extra = scratch.join("extra");
        let (record, layout) = (trial.clone(), layout.clone());
        let state = self.state.clone();
        let (steps, usage) = blocking(move || {
            let log = std::fs::read_to_string(layout.agent_log())?;
            std::fs::create_dir_all(&extra)?;
            // How `finalize` learns the requested model, for pricing.
            std::fs::write(
                extra.join("trial.json"),
                json!({"model": record.model}).to_string(),
            )?;
            let (trajectory, usage) = lookup(&record.harness)?
                .finalize_trajectory(&log, &extra)
                .context("cannot build the trajectory")?;
            layout.write_trajectory(&trajectory)?;
            let indexed = state
                .db
                .index_steps(&record, &trajectory.steps)
                .and_then(|()| {
                    state
                        .db
                        .index_text(&record, "agent.log", clip_tail(&log, INDEX_BYTES))
                });
            if let Err(error) = indexed {
                tracing::warn!(
                    trial = record.trial_id,
                    "trial index update failed: {error:#}"
                );
            }
            Ok((trajectory.steps, usage))
        })
        .await?;
        apply(trial, usage);
        let (state, record) = (self.state, trial.clone());
        index(move || state.db.upsert_trial(&record)).await;
        Ok(steps)
    }
}

fn apply(trial: &mut TrialRecord, usage: TokenUsage) {
    trial.tokens_in = usage.tokens_in;
    trial.tokens_out = usage.tokens_out;
    trial.tokens_cache_read = usage.tokens_cache_read;
    trial.tokens_reasoning = usage.tokens_reasoning;
    trial.cost_usd = usage.cost_usd;
    trial.cost_source = usage.cost_source;
}

pub(super) fn clip(text: &str, limit: usize) -> &str {
    let mut end = limit.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}
