//! Detached Modal batches through the `modal_worker` JSON CLI.
//!
//! The worker owns each trial's sandboxes from start to finish, so this engine only
//! submits, observes, cancels and pulls whole runs. Everything in a [`ModalBatch`] is
//! public. Credentials are referenced by name and resolved by Modal from the
//! `tetrabench-agent` secret.

use crate::traits::{CancelReport, EngineHealth, SandboxEngine, SandboxHandle, SandboxRequest};
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, HashSet},
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{io::AsyncWriteExt, process::Command};

/// The worker app does not exist in the active Modal environment. Retrying cannot help.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotDeployed;

impl std::fmt::Display for NotDeployed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "Modal worker \"tetrabench-worker\" is not deployed — run: \
             uv run --project modal_worker python -m modal_worker.cli deploy",
        )
    }
}

impl std::error::Error for NotDeployed {}

/// Most trials accepted in one submission.
pub const MAX_BATCH: usize = 500;

/// Harnesses the worker has pinned images for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModalHarness {
    #[serde(rename = "opencode")]
    OpenCode,
    ClaudeCode,
    Codex,
    Pi,
    Custom,
    Oracle,
}

/// One trial, in the worker's wire format. All fields are public.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModalTrial {
    pub trial_id: String,
    pub harness: ModalHarness,
    pub argv: Vec<String>,
    /// Relative path to UTF-8 contents.
    pub workspace: BTreeMap<String, String>,
    /// Verifier files, which must include `test.sh`.
    pub tests: BTreeMap<String, String>,
    /// Files placed under the agent's HOME.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub overlay: BTreeMap<String, String>,
    /// Names of keys in the Modal secret, such as `OPENAI_API_KEY`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secret_keys: Vec<String>,
    /// Secret name to its destination, relative to the agent's HOME.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secret_files: BTreeMap<String, String>,
    /// Seconds allowed for each of the agent and verifier phases.
    #[serde(default = "default_timeout")]
    pub timeout: u32,
    /// Defaults to `trial_id` on the worker when empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub task_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mod_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mod_digest: String,
    #[serde(default = "default_attempt")]
    pub attempt: u32,
}

const fn default_timeout() -> u32 {
    900
}

const fn default_attempt() -> u32 {
    1
}

impl ModalTrial {
    pub fn new(
        trial_id: impl Into<String>,
        harness: ModalHarness,
        argv: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            trial_id: trial_id.into(),
            harness,
            argv: argv.into_iter().map(Into::into).collect(),
            workspace: BTreeMap::new(),
            tests: BTreeMap::new(),
            overlay: BTreeMap::new(),
            secret_keys: Vec::new(),
            secret_files: BTreeMap::new(),
            timeout: default_timeout(),
            task_id: String::new(),
            model: String::new(),
            mod_name: String::new(),
            mod_digest: String::new(),
            attempt: default_attempt(),
        }
    }

    fn validate(&self) -> Result<()> {
        ensure!(!self.argv.is_empty(), "argv is empty");
        ensure!(
            !self.argv.iter().any(|arg| has_inline_credential(arg)),
            "argv contains an inline credential; use secret_keys"
        );
        // Rejected names are not echoed: a caller may have passed a value by mistake.
        ensure!(
            self.secret_keys.iter().all(|key| is_secret_name(key)),
            "secret_keys must be names ending in _API_KEY, _TOKEN or _SECRET"
        );
        ensure!(
            self.secret_files
                .keys()
                .all(|key| self.secret_keys.contains(key)),
            "secret_files has a key missing from secret_keys"
        );
        let paths = [&self.workspace, &self.tests, &self.overlay]
            .into_iter()
            .flat_map(BTreeMap::keys)
            .chain(self.secret_files.values());
        for path in paths {
            ensure!(is_public_path(path), "invalid relative path {path:?}");
        }
        ensure!(
            self.tests.contains_key("test.sh"),
            "tests must include test.sh"
        );
        ensure!(
            (1..=36_000).contains(&self.timeout),
            "timeout must be 1 to 36000 seconds"
        );
        ensure!(self.attempt >= 1, "attempt starts at 1");
        Ok(())
    }
}

/// A whole run. Use a fresh `run_id`: the worker rejects a reused one after submission.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModalBatch {
    pub run_id: String,
    pub trials: Vec<ModalTrial>,
}

impl ModalBatch {
    /// Applies the worker's own rules locally, because it only reports exception names.
    pub fn validate(&self) -> Result<()> {
        check_id(&self.run_id)?;
        ensure!(
            (1..=MAX_BATCH).contains(&self.trials.len()),
            "a Modal batch takes 1 to {MAX_BATCH} trials, got {}",
            self.trials.len()
        );
        let mut seen = HashSet::with_capacity(self.trials.len());
        for trial in &self.trials {
            check_id(&trial.trial_id)?;
            ensure!(
                seen.insert(&trial.trial_id),
                "duplicate trial {:?}",
                trial.trial_id
            );
            trial
                .validate()
                .with_context(|| format!("trial {:?}", trial.trial_id))?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModalSubmission {
    pub run_id: String,
    pub call_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModalRunState {
    /// Never seen, or submitted but not started yet.
    Unknown,
    Running,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModalStatus {
    pub run_id: String,
    pub status: ModalRunState,
    #[serde(default)]
    pub total: u64,
    #[serde(default)]
    pub completed: u64,
    /// Trials that errored. A trial that merely scored below 1 is not counted.
    #[serde(default)]
    pub failed: u64,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModalPull {
    pub run_id: String,
    pub path: PathBuf,
    pub files: u64,
}

#[derive(Clone, Debug)]
pub struct ModalReply {
    pub success: bool,
    pub stdout: Vec<u8>,
}

/// Carries one worker CLI invocation.
#[async_trait]
pub trait ModalTransport: Send + Sync {
    /// Checks local prerequisites without contacting Modal.
    async fn check(&self) -> Result<()>;
    async fn call(
        &self,
        args: Vec<OsString>,
        stdin: Vec<u8>,
        timeout: Duration,
    ) -> Result<ModalReply>;
}

/// Runs `uv run --project modal_worker python -m modal_worker.cli` from the repo root.
/// `pull` reads the Modal Volume, or for runs stored in Tigris, inherits `BUCKET_NAME` and
/// the AWS credentials from this process.
#[derive(Clone, Debug)]
pub struct ModalCli {
    root: PathBuf,
    program: PathBuf,
}

impl ModalCli {
    /// `root` is the directory that contains `modal_worker/`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            program: "uv".into(),
        }
    }
}

impl Default for ModalCli {
    fn default() -> Self {
        Self::new(
            std::env::var_os("TB_MODAL_ROOT")
                .unwrap_or_else(|| concat!(env!("CARGO_MANIFEST_DIR"), "/../..").into()),
        )
    }
}

/// Kills uv and its Python child unless disarmed, so an abandoned call cannot act later.
struct ProcessGroup(Option<i32>);

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(pgid) = self.0 {
            // SAFETY: kill takes no pointers, and the group was created for this child.
            unsafe { libc::kill(-pgid, libc::SIGKILL) };
        }
    }
}

#[async_trait]
impl ModalTransport for ModalCli {
    async fn check(&self) -> Result<()> {
        let cli = self.root.join("modal_worker/cli.py");
        ensure!(
            tokio::fs::try_exists(&cli).await?,
            "missing {}",
            cli.display()
        );
        let status = Command::new(&self.program)
            .arg("--version")
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .with_context(|| format!("cannot run {}", self.program.display()))?;
        ensure!(status.success(), "{} is broken", self.program.display());
        Ok(())
    }

    async fn call(
        &self,
        args: Vec<OsString>,
        stdin: Vec<u8>,
        timeout: Duration,
    ) -> Result<ModalReply> {
        let mut child = Command::new(&self.program)
            .args([
                "run",
                "--project",
                "modal_worker",
                "python",
                "-m",
                "modal_worker.cli",
            ])
            .args(args)
            .current_dir(&self.root)
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // SDK diagnostics can contain input data or request headers.
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("cannot run {}", self.program.display()))?;
        let mut group = ProcessGroup(child.id().map(u32::cast_signed));
        let mut pipe = child.stdin.take().context("worker stdin unavailable")?;
        let write = async move {
            // An early exit breaks the pipe; the exit status and stdout explain why.
            let _ = pipe.write_all(&stdin).await;
        };
        let exchange = async { tokio::join!(write, child.wait_with_output()).1 };
        let output = tokio::time::timeout(timeout, exchange)
            .await
            .with_context(|| format!("no reply within {}s", timeout.as_secs()))??;
        group.0 = None;
        Ok(ModalReply {
            success: output.status.success(),
            stdout: output.stdout,
        })
    }
}

/// Detached, batch-only engine. [`SandboxEngine::prepare`] always fails.
#[derive(Clone)]
pub struct ModalEngine {
    transport: Arc<dyn ModalTransport>,
}

impl Default for ModalEngine {
    fn default() -> Self {
        Self::new(ModalCli::default())
    }
}

impl ModalEngine {
    pub fn new(transport: impl ModalTransport + 'static) -> Self {
        Self {
            transport: Arc::new(transport),
        }
    }

    /// Submits every trial in one detached call and returns once Modal has accepted it.
    /// Never retried here: after an error, check [`Self::status`] before resubmitting.
    pub async fn dispatch_batch(&self, batch: &ModalBatch) -> Result<ModalSubmission> {
        batch.validate()?;
        let spec = serde_json::to_vec(batch)?;
        let sent: ModalSubmission = self
            .request("submit", vec!["-".into()], spec, 300)
            .await
            .map_err(|error| {
                if error.is::<NotDeployed>() {
                    return error;
                }
                error.context("the batch may still have been submitted; check its status")
            })?;
        ensure!(
            sent.run_id == batch.run_id,
            "Modal worker answered for another run"
        );
        Ok(sent)
    }

    pub async fn status(&self, run_id: &str) -> Result<ModalStatus> {
        self.run_status("status", run_id, 120).await
    }

    /// Stops the run and terminates its sandboxes. A finished run is left as it is.
    pub async fn cancel(&self, run_id: &str) -> Result<ModalStatus> {
        self.run_status("cancel", run_id, 300).await
    }

    /// Downloads the run's artifacts into `runs_dir/<run_id>`.
    pub async fn pull(&self, run_id: &str, runs_dir: &Path) -> Result<ModalPull> {
        check_id(run_id)?;
        // The worker has a different working directory.
        let dir = std::path::absolute(runs_dir)?;
        let pulled: ModalPull = self
            .request("pull", vec![run_id.into(), dir.into()], Vec::new(), 3600)
            .await?;
        ensure!(
            pulled.run_id == run_id,
            "Modal worker answered for another run"
        );
        Ok(pulled)
    }

    /// Deploys or updates the worker app. Needed once before the first submission.
    pub async fn deploy(&self) -> Result<String> {
        #[derive(Deserialize)]
        struct Deployed {
            app: String,
        }
        let deployed: Deployed = self.request("deploy", vec![], Vec::new(), 900).await?;
        Ok(deployed.app)
    }

    /// Asks Modal whether the worker app is deployed, without starting a container.
    pub async fn probe(&self) -> Result<()> {
        #[derive(Deserialize)]
        struct Health {
            deployed: bool,
            #[serde(default)]
            reason: Option<String>,
        }
        // The first call may also have to create the worker's virtual environment.
        let health: Health = self.request("health", vec![], Vec::new(), 60).await?;
        ensure!(
            health.deployed,
            "Modal worker is unavailable: {}",
            health.reason.as_deref().unwrap_or("unknown")
        );
        Ok(())
    }

    async fn run_status(&self, op: &str, run_id: &str, secs: u64) -> Result<ModalStatus> {
        check_id(run_id)?;
        let status: ModalStatus = self
            .request(op, vec![run_id.into()], Vec::new(), secs)
            .await?;
        ensure!(
            status.run_id == run_id,
            "Modal worker answered for another run"
        );
        Ok(status)
    }

    async fn request<T: DeserializeOwned>(
        &self,
        op: &str,
        args: Vec<OsString>,
        stdin: Vec<u8>,
        secs: u64,
    ) -> Result<T> {
        let args = std::iter::once(op.into()).chain(args).collect();
        let reply = self
            .transport
            .call(args, stdin, Duration::from_secs(secs))
            .await
            .with_context(|| format!("modal {op}"))?;
        // Output is not echoed on a parse failure, since it is not the worker's JSON.
        let value: serde_json::Value = serde_json::from_slice(&reply.stdout)
            .ok()
            .with_context(|| format!("modal {op}: worker returned no JSON"))?;
        // A failed run's summary also has `error` and exits 1, but it is a valid status.
        if value.get("status").is_none() {
            if let Some(error) = value.get("error") {
                // Only these look up the deployed app, and nothing else in them.
                if error == "NotFoundError" && matches!(op, "submit" | "status" | "cancel") {
                    return Err(NotDeployed.into());
                }
                bail!("modal {op} failed: {}", error.as_str().unwrap_or("unknown"));
            }
            ensure!(reply.success, "modal {op}: worker exited with an error");
        }
        serde_json::from_value(value).with_context(|| format!("modal {op}: unexpected reply"))
    }
}

#[async_trait]
impl SandboxEngine for ModalEngine {
    fn kind(&self) -> &'static str {
        "modal"
    }

    /// Local check only: [`Self::probe`] verifies the credentials and the deployed app.
    /// `active` stays 0 because sandboxes are tracked remotely.
    async fn health(&self) -> Result<EngineHealth> {
        let error = self.transport.check().await.err();
        Ok(EngineHealth {
            kind: self.kind().into(),
            available: error.is_none(),
            configured: true,
            error: error.map(|e| format!("{e:#}")),
            capabilities: vec!["detached-batch".into()],
            ..Default::default()
        })
    }

    async fn prepare(&self, _req: SandboxRequest) -> Result<Box<dyn SandboxHandle>> {
        bail!(
            "the modal engine only runs detached batches; use ModalEngine::dispatch_batch, \
             or the docker, local-ns or ssh engine for interactive sandboxes"
        )
    }

    /// Reports the trials that had not finished when the run was cancelled.
    async fn cancel_run(&self, run_id: &str) -> Result<CancelReport> {
        let run = self.cancel(run_id).await?;
        let cancelled = match run.status {
            ModalRunState::Cancelled => run.total.saturating_sub(run.completed),
            _ => 0,
        };
        Ok(CancelReport {
            cancelled,
            errors: Vec::new(),
        })
    }
}

fn check_id(id: &str) -> Result<()> {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    ensure!(
        id.len() <= 63
            && id.bytes().next().is_some_and(word)
            && id.bytes().all(|b| word(b) || b == b'.'),
        "invalid ID {id:?}: use up to 63 letters, digits, '_', '-' or '.', not starting with '.'"
    );
    Ok(())
}

fn is_public_path(path: &str) -> bool {
    !path
        .split('/')
        .any(|part| matches!(part, "" | "." | ".." | ".git"))
}

fn is_secret_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_uppercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && ["_API_KEY", "_TOKEN", "_SECRET"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

fn has_inline_credential(arg: &str) -> bool {
    let arg = arg.to_ascii_lowercase();
    let flag = ["--api-key", "--token", "--password"].iter().any(|flag| {
        arg.match_indices(flag).any(|(at, _)| {
            !arg[at + flag.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '_')
        })
    });
    flag || ["api_key=", "token=", "secret="]
        .iter()
        .any(|key| arg.contains(key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::{os::unix::fs::PermissionsExt, sync::Mutex, time::Instant};

    type Call = (Vec<OsString>, Vec<u8>);

    #[derive(Clone)]
    struct Fake {
        reply: ModalReply,
        calls: Arc<Mutex<Vec<Call>>>,
    }

    impl Fake {
        fn new(success: bool, reply: Value) -> Self {
            Self {
                reply: ModalReply {
                    success,
                    stdout: reply.to_string().into_bytes(),
                },
                calls: Arc::default(),
            }
        }
        fn engine(&self) -> ModalEngine {
            ModalEngine::new(self.clone())
        }
        fn calls(&self) -> Vec<Call> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ModalTransport for Fake {
        async fn check(&self) -> Result<()> {
            ensure!(self.reply.success, "no uv");
            Ok(())
        }
        async fn call(
            &self,
            args: Vec<OsString>,
            stdin: Vec<u8>,
            _timeout: Duration,
        ) -> Result<ModalReply> {
            self.calls.lock().unwrap().push((args, stdin));
            Ok(self.reply.clone())
        }
    }

    fn batch(count: usize) -> ModalBatch {
        let trials = (0..count)
            .map(|i| {
                let mut t = ModalTrial::new(format!("t{i}"), ModalHarness::OpenCode, ["run"]);
                t.tests.insert("test.sh".into(), "true".into());
                t.secret_keys.push("OPENAI_API_KEY".into());
                t.secret_files
                    .insert("OPENAI_API_KEY".into(), ".key".into());
                t
            })
            .collect();
        ModalBatch {
            run_id: "r1".into(),
            trials,
        }
    }

    #[tokio::test]
    async fn dispatches_whole_batch_in_one_call() {
        for count in [50, 500] {
            let fake = Fake::new(true, json!({"run_id": "r1", "call_id": "fc-1"}));
            let sent = fake.engine().dispatch_batch(&batch(count)).await.unwrap();
            assert_eq!(sent.call_id, "fc-1");
            let calls = fake.calls();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].0, ["submit", "-"]);
            let spec: Value = serde_json::from_slice(&calls[0].1).unwrap();
            assert_eq!(spec["trials"].as_array().unwrap().len(), count);
            assert_eq!(
                spec["trials"][0],
                json!({
                    "trial_id": "t0", "harness": "opencode", "argv": ["run"],
                    "workspace": {}, "tests": {"test.sh": "true"},
                    "secret_keys": ["OPENAI_API_KEY"],
                    "secret_files": {"OPENAI_API_KEY": ".key"},
                    "timeout": 900, "attempt": 1,
                })
            );
        }
    }

    #[tokio::test]
    async fn invalid_batches_never_reach_the_worker() {
        let edits: [fn(&mut ModalBatch); 14] = [
            |b| b.trials.clear(),
            |b| *b = batch(MAX_BATCH + 1),
            |b| b.run_id = "../r".into(),
            |b| b.run_id = "r".repeat(64),
            |b| b.trials[1].trial_id = "t0".into(),
            |b| b.trials[0].argv.clear(),
            |b| b.trials[0].argv.push("--api-key".into()),
            |b| b.trials[0].argv.push("OPENAI_API_KEY=x".into()),
            |b| b.trials[0].secret_keys.push("sk-value".into()),
            |b| b.trials[0].secret_keys.clear(),
            |b| b.trials[0].tests.clear(),
            |b| {
                b.trials[0]
                    .workspace
                    .insert(".git/config".into(), "".into());
            },
            |b| {
                b.trials[0].overlay.insert("/etc/x".into(), "".into());
            },
            |b| b.trials[0].timeout = 0,
        ];
        let fake = Fake::new(true, json!({"run_id": "r1", "call_id": "fc-1"}));
        for (i, edit) in edits.iter().enumerate() {
            let mut bad = batch(2);
            edit(&mut bad);
            let error = fake.engine().dispatch_batch(&bad).await.expect_err("edit");
            assert!(!format!("{error:#}").contains("sk-value"), "edit {i}");
        }
        assert!(fake.calls().is_empty());
        assert!(!has_inline_credential("--tokenizer"));
    }

    #[tokio::test]
    async fn failed_run_is_a_status_but_worker_error_is_not() {
        let run = json!({"run_id": "r1", "status": "failed", "total": 2, "error": "S3Error"});
        let status = Fake::new(false, run).engine().status("r1").await.unwrap();
        assert_eq!(status.status, ModalRunState::Failed);
        assert_eq!(status.error.as_deref(), Some("S3Error"));

        let broken = Fake::new(false, json!({"error": "AuthError"})).engine();
        let error = broken.status("r1").await.unwrap_err();
        assert!(error.to_string().contains("AuthError"));
        let error = broken.dispatch_batch(&batch(1)).await.unwrap_err();
        assert!(format!("{error:#}").contains("may still have been submitted"));
        assert!(!broken.health().await.unwrap().available);
    }

    #[tokio::test]
    async fn a_missing_app_is_a_typed_error() {
        let engine = Fake::new(false, json!({"error": "NotFoundError"})).engine();
        for error in [
            engine.dispatch_batch(&batch(1)).await.unwrap_err(),
            engine.status("r1").await.unwrap_err(),
            engine.cancel("r1").await.unwrap_err(),
        ] {
            assert!(error.is::<NotDeployed>());
            assert!(format!("{error:#}").ends_with("modal_worker.cli deploy"));
        }
        // Elsewhere something other than the app is missing.
        let error = engine.pull("r1", Path::new("runs")).await.unwrap_err();
        assert!(!error.is::<NotDeployed>());
        assert!(!engine.deploy().await.unwrap_err().is::<NotDeployed>());
    }

    #[tokio::test]
    async fn probe_reports_the_reason() {
        let fake = Fake::new(true, json!({"deployed": true, "app": "tetrabench-worker"}));
        fake.engine().probe().await.unwrap();
        assert_eq!(fake.calls()[0].0, ["health"]);
        let reply = json!({"deployed": false, "app": "tetrabench-worker", "reason": "AuthError"});
        let error = Fake::new(true, reply).engine().probe().await.unwrap_err();
        assert!(error.to_string().contains("AuthError"));
    }

    #[tokio::test]
    async fn cancel_counts_unfinished_trials() {
        for (state, expected) in [("cancelled", 7), ("completed", 0)] {
            let run = json!({"run_id": "r1", "status": state, "total": 10, "completed": 3});
            let fake = Fake::new(true, run);
            let report = fake.engine().cancel_run("r1").await.unwrap();
            assert_eq!(report.cancelled, expected);
            assert_eq!(fake.calls()[0].0, ["cancel", "r1"]);
        }
    }

    #[tokio::test]
    async fn pull_sends_an_absolute_path_and_deploy_returns_the_app() {
        let fake = Fake::new(true, json!({"run_id": "r1", "path": "/x/r1", "files": 6}));
        let pulled = fake.engine().pull("r1", Path::new("runs")).await.unwrap();
        assert_eq!(pulled.files, 6);
        let args = &fake.calls()[0].0;
        assert_eq!(args[..2], ["pull", "r1"]);
        assert!(Path::new(&args[2]).is_absolute());

        let fake = Fake::new(true, json!({"app": "tetrabench-worker"}));
        assert_eq!(fake.engine().deploy().await.unwrap(), "tetrabench-worker");
        assert_eq!(fake.calls()[0].0, ["deploy"]);
    }

    #[tokio::test]
    async fn interactive_sandboxes_are_rejected() {
        let fake = Fake::new(true, json!({}));
        let error = fake.engine().prepare(SandboxRequest::default()).await.err();
        assert!(error.unwrap().to_string().contains("dispatch_batch"));
        assert!(fake.calls().is_empty());
    }

    fn script(dir: &Path, body: &str) -> ModalCli {
        let program = dir.join("uv");
        std::fs::write(&program, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&program, PermissionsExt::from_mode(0o755)).unwrap();
        ModalCli {
            root: dir.into(),
            program,
        }
    }

    #[tokio::test]
    async fn cli_streams_large_stdin_and_stdout() {
        let dir = tempfile::tempdir().unwrap();
        let cli = script(dir.path(), "echo \"$*\"; cat");
        let input = vec![b'x'; 4 << 20];
        let limit = Duration::from_secs(20);
        let reply = cli.call(vec!["submit".into()], input.clone(), limit).await;
        let stdout = reply.unwrap().stdout;
        let head = b"run --project modal_worker python -m modal_worker.cli submit\n";
        assert!(stdout.starts_with(head));
        assert_eq!(stdout[head.len()..], input);
    }

    #[tokio::test]
    async fn cli_timeout_kills_grandchildren() {
        let dir = tempfile::tempdir().unwrap();
        let cli = script(dir.path(), "(sleep 1; touch survived) & wait");
        let start = Instant::now();
        let reply = cli.call(vec![], vec![], Duration::from_millis(200)).await;
        assert!(reply.is_err());
        assert!(start.elapsed() < Duration::from_millis(900));
        tokio::time::sleep(Duration::from_millis(1300)).await;
        assert!(!dir.path().join("survived").exists());
    }
}
