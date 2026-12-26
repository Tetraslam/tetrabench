//! Typed requests against the daemon's `/api`.
use super::{Data, Errors, MAX_RUNS, Trace, or_default};
use anyhow::{Context, Result, bail, ensure};
use futures_util::{StreamExt, stream};
use reqwest::{Client, Response, StatusCode};
use serde::de::DeserializeOwned;
use std::time::Duration;
use tb_core::{
    EngineStatusResponse, MineSessionSummary, RunSummary, TasksResponse, TrajectoryResponse,
    TrialRecord,
};

const TIMEOUT: Duration = Duration::from_secs(10);
/// The first mining pass reads the whole OpenCode database.
const MINE_TIMEOUT: Duration = Duration::from_secs(60);
const PAGE: usize = 1000;

#[derive(Clone)]
pub(super) struct Daemon {
    client: Client,
    base: String,
}

impl Daemon {
    pub(super) fn new(url: &str) -> Result<Self> {
        let client = Client::builder()
            // Environment proxies cannot reach a loopback daemon.
            .no_proxy()
            .connect_timeout(Duration::from_secs(2))
            .tcp_keepalive(Duration::from_secs(15))
            .build()?;
        Ok(Self {
            client,
            base: url.trim_end_matches('/').to_owned(),
        })
    }

    pub(super) async fn launch(&self, spec: &tb_core::RunSpec) -> Result<String> {
        let response = self
            .client
            .post(format!("{}/api/runs", self.base))
            .timeout(TIMEOUT)
            .json(spec)
            .send()
            .await?;
        let accepted: tb_core::CreateRunResponse = ok(response).await?.json().await?;
        ensure!(
            !accepted.run_id.trim().is_empty(),
            "daemon returned no run_id"
        );
        Ok(accepted.run_id)
    }

    pub(super) async fn resume(&self, id: &str) -> Result<tb_core::ResumeRunResponse> {
        let response = self
            .client
            .post(format!(
                "{}/api/runs/{}/resume",
                self.base,
                urlencoding::encode(id)
            ))
            .timeout(TIMEOUT)
            .send()
            .await?;
        let summary: tb_core::ResumeRunResponse = ok(response).await?.json().await?;
        ensure!(summary.run_id == id, "unexpected run ID in resume response");
        Ok(summary)
    }

    /// Opens the event stream. Only the response headers are subject to a timeout.
    pub(super) async fn events(&self) -> Result<Response> {
        let request = self
            .client
            .get(format!("{}/api/events", self.base))
            .header("accept", "text/event-stream");
        let response = tokio::time::timeout(TIMEOUT, request.send())
            .await
            .context("timed out")??;
        Ok(response.error_for_status()?)
    }

    async fn send(&self, path: &str, timeout: Duration) -> Result<Response> {
        let request = self.client.get(format!("{}{path}", self.base));
        Ok(request.timeout(timeout).send().await?)
    }

    async fn get<T: DeserializeOwned>(&self, path: &str, timeout: Duration) -> Result<T> {
        let response = ok(self.send(path, timeout).await?).await?;
        let bytes = response.bytes().await?;
        serde_json::from_slice(&bytes).with_context(|| format!("decode {path}"))
    }

    /// Fails only if the run list does. Other failures are reported in `Data::error`.
    pub(super) async fn load(&self) -> Result<Data> {
        let runs: Vec<RunSummary> = self
            .get(&format!("/api/runs?limit={MAX_RUNS}"), TIMEOUT)
            .await?;
        let errors = Errors::default();
        let ids: Vec<String> = runs.iter().map(|run| run.run_id.clone()).collect();
        let trials = stream::iter(ids)
            .map(|id| async {
                let path = format!("/api/runs/{}/trials", urlencoding::encode(&id));
                let trials: Vec<TrialRecord> =
                    or_default("trials", &errors, self.get(&path, TIMEOUT)).await;
                (id, trials)
            })
            .buffer_unordered(16)
            .collect();
        let (trials, tasks, engines) = tokio::join!(
            trials,
            or_default(
                "tasks",
                &errors,
                self.get::<TasksResponse>("/api/tasks", TIMEOUT)
            ),
            or_default(
                "engines",
                &errors,
                self.get::<EngineStatusResponse>("/api/engines", TIMEOUT)
            ),
        );
        let errors = errors.into_inner().unwrap_or_else(|e| e.into_inner());
        let error = errors.into_values().reduce(|a, b| format!("{a}; {b}"));
        let mut data = Data {
            runs,
            trials,
            engines: engines.engines,
            suite_names: tasks.suites,
            error,
            ..Default::default()
        };
        data.set_tasks(tasks.tasks);
        Ok(data)
    }

    pub(super) async fn sessions(
        &self,
        query: &tb_core::MineSessionsQuery,
    ) -> Result<Vec<MineSessionSummary>> {
        let response = self
            .client
            .get(format!("{}/api/mine/sessions", self.base))
            .query(query)
            .timeout(MINE_TIMEOUT)
            .send()
            .await?;
        Ok(ok(response).await?.json().await?)
    }

    pub(super) async fn draft(&self, request: &tb_core::MineDraftRequest) -> Result<String> {
        let response = self
            .client
            .post(format!("{}/api/mine/draft", self.base))
            .json(request)
            .timeout(MINE_TIMEOUT)
            .send()
            .await?;
        let draft: tb_core::MineDraftResponse = ok(response).await?.json().await?;
        let mut text = format!("Drafted {}", draft.task_dir.display());
        if let Some(warning) = draft.warnings.first() {
            text.push_str(&format!(" · {warning}"));
        }
        Ok(text)
    }

    pub(super) async fn check(&self, request: &tb_core::CheckTasksRequest) -> Result<String> {
        // The daemon owns sandbox timeouts. Disconnecting cancels audits in progress.
        let response = self
            .client
            .post(format!("{}/api/tasks/check", self.base))
            .json(request)
            .send()
            .await?;
        let results: tb_core::CheckTasksResponse = ok(response).await?.json().await?;
        let [task] = results.as_slice() else {
            bail!("expected one task, got {}", results.len());
        };
        if let Some(issue) = task.validation.errors.first() {
            return Ok(format!("{} · {}", task.task_id, issue));
        }
        ensure!(task.validation.valid, "{} failed validation", task.task_id);
        let mut text = format!("{} · lint OK", task.task_id);
        for (label, requested, score) in [
            ("oracle", request.oracle, task.oracle_reward),
            ("noop", request.noop, task.noop_reward),
        ] {
            if requested {
                let value = score.map_or_else(|| "missing".into(), |v| v.to_string());
                text.push_str(&format!(" · {label} {value}"));
            }
        }
        if !task.mutant_rewards.is_empty() {
            let rejected = task.mutant_rewards.values().filter(|&&v| v == 0.).count();
            text.push_str(&format!(
                " · {rejected}/{} mutants rejected",
                task.mutant_rewards.len()
            ));
        }
        Ok(text)
    }

    pub(super) async fn trace(&self, trial_id: &str) -> Result<Trace> {
        let base = format!("/api/trials/{}", urlencoding::encode(trial_id));
        let (steps, diff, agent_log, verifier_log) = tokio::join!(
            self.steps(&base),
            self.artifact(&base, "diff"),
            self.artifact(&base, "logs?stream=agent&tail=200"),
            self.artifact(&base, "logs?stream=verifier&tail=200"),
        );
        Ok(Trace {
            steps: steps?,
            diff: diff?,
            agent_log: agent_log.unwrap_or_default(),
            verifier_log: verifier_log.unwrap_or_default(),
        })
    }

    async fn steps(&self, base: &str) -> Result<Vec<tb_core::AtifStep>> {
        let mut steps = vec![];
        let mut offset = 0;
        loop {
            let path = format!("{base}/trajectory?offset={offset}&limit={PAGE}");
            let page: TrajectoryResponse = self.get(&path, TIMEOUT).await?;
            steps.extend(page.steps);
            let Some(next) = page.next_offset else {
                return Ok(steps);
            };
            ensure!(next > offset, "trajectory page did not advance");
            offset = next;
        }
    }

    async fn artifact(&self, base: &str, path: &str) -> Result<String> {
        let response = self.send(&format!("{base}/{path}"), TIMEOUT).await?;
        // Nothing has been changed yet; an unknown trial also fails in `steps`.
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(String::new());
        }
        Ok(ok(response).await?.text().await?)
    }
}

async fn ok(response: Response) -> Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let path = response.url().path().to_owned();
    let body = response.text().await.unwrap_or_default();
    let body: String = body.trim().chars().take(200).collect();
    bail!("{path}: {status} {body}")
}
