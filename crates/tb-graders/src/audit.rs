//! Proves that a task's grader can tell right from wrong: the oracle must score 1, and
//! an untouched workspace and every mutant of the oracle must score 0.
//!
//! Each case gets its own agent sandbox, and its workspace is graded by the task's own
//! grader. Task scripts only ever run inside sandboxes. A case that could not be carried
//! out, or whose verifier gave no usable verdict, is an [`AuditStatus::Error`]. It never
//! counts as a rejection.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tb_core::{GateResult, GraderKind, GraderSpec, MutantSpec, RewardRecord, TaskSpec};
use tb_engines::{
    ExecOutput, ExecRequest, SandboxEngine, SandboxHandle, SandboxPhase, SandboxRequest,
};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::{GradeContext, GradeOutcome, GraderRegistry};

const DEFAULT_WORKDIR: &str = "/workspace";
const VERIFIER_ERROR: &str = "verifier_error";
/// How much of a log is kept in the report and in error messages.
const LOG_TAIL: usize = 4096;
const MAX_PARALLEL: usize = 8;

/// `ssh` and unisolated `local-ns` sandboxes live below `$TB_SANDBOX_ROOT`.
const RUN_SCRIPT: &str = r#"export TB_WORKSPACE="${TB_SANDBOX_ROOT:-}$1"
exec bash "${TB_SANDBOX_ROOT:-}$2""#;

/// Without the ceiling, `git apply` skips files silently when the workspace is a
/// subdirectory of some other repository.
const APPLY_PATCH: &str = r#"patch="${TB_SANDBOX_ROOT:-}$1"
if command -v git >/dev/null; then
    export GIT_CEILING_DIRECTORIES="$(dirname "$(pwd -P)")"
    exec git apply --whitespace=nowarn "$patch"
fi
exec patch -p1 --batch --forward -i "$patch""#;

/// Keeps the baseline outside the workspace, whose own repository stays untouched.
const DIFF_BASELINE: &str = r#"set -eu
export GIT_DIR="${TB_SANDBOX_ROOT:-}/tmp/tb-audit.git" GIT_WORK_TREE=.
git init -q
git add -A -- ."#;
const DIFF: &str = r#"set -eu
export GIT_DIR="${TB_SANDBOX_ROOT:-}/tmp/tb-audit.git" GIT_WORK_TREE=.
before=$(git write-tree)
git add -A -- .
git diff --cached --binary --no-ext-diff --no-textconv "$before" -- ."#;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditCaseKind {
    Oracle,
    Noop,
    Mutant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditStatus {
    Passed,
    /// The grader gave a verdict, and it was the wrong one.
    Failed,
    /// There is no trustworthy verdict.
    Error,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuditCase {
    /// `oracle`, `noop`, or `mutant:<id>`.
    pub name: String,
    pub kind: AuditCaseKind,
    pub expected_reward: f64,
    pub status: AuditStatus,
    /// Why the case did not pass.
    pub message: Option<String>,
    pub reward: Option<RewardRecord>,
    pub verifier_exit_code: Option<i32>,
    /// The end of the verifier's log.
    pub verifier_log: String,
    pub duration_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuditReport {
    pub task_id: String,
    pub engine: String,
    /// True when every case passed.
    pub passed: bool,
    /// Oracle, noop, then mutants in the order the task declares them.
    pub cases: Vec<AuditCase>,
    pub duration_ms: u64,
}

pub struct TaskAuditRunner {
    engine: Arc<dyn SandboxEngine>,
}

impl TaskAuditRunner {
    pub fn new(engine: Arc<dyn SandboxEngine>) -> Self {
        Self { engine }
    }

    /// Fails only when the task cannot be audited at all. Problems with a single case
    /// are reported in that case.
    pub async fn run(&self, task: &TaskSpec) -> Result<AuditReport> {
        let started = Instant::now();
        ensure!(
            task.config.steps.is_empty(),
            "auditing multi-step tasks is not supported"
        );
        let spec = task.clone();
        let validation = tokio::task::spawn_blocking(move || spec.validate()).await?;
        if !validation.valid {
            let errors: Vec<_> = validation
                .errors
                .iter()
                .map(|issue| format!("{}: {}", issue.code, issue.message))
                .collect();
            bail!("invalid task {}: {}", task.id, errors.join("; "));
        }
        GraderRegistry::for_task(task)?;

        let run_id = new_run_id();
        let task = Arc::new(task.clone());
        let slots = Arc::new(Semaphore::new(parallelism(&task)));
        let mut cases = Vec::new();
        // Dropping the set, when the caller gives up, aborts every case.
        let mut running = JoinSet::new();
        for (index, work) in CaseWork::all(&task).into_iter().enumerate() {
            // Stands if the case never reports back.
            cases.push(work.case(AuditStatus::Error, "the audit case panicked"));
            let (engine, task, slots) = (self.engine.clone(), task.clone(), slots.clone());
            let ids = (run_id.clone(), format!("{run_id}-{index}"));
            running.spawn(async move {
                let _slot = slots.acquire_owned().await;
                let started = Instant::now();
                let mut case = match execute(&engine, &task, &work, &ids.0, &ids.1).await {
                    Ok(outcome) => judge(&work, outcome),
                    Err(error) => work.case(AuditStatus::Error, format!("{error:#}")),
                };
                case.duration_ms = started.elapsed().as_millis() as u64;
                (index, case)
            });
        }
        while let Some(joined) = running.join_next().await {
            match joined {
                Ok((index, case)) => cases[index] = case,
                Err(error) => tracing::error!(task = task.id, "audit case died: {error}"),
            }
        }

        Ok(AuditReport {
            task_id: task.id.clone(),
            engine: self.engine.kind().into(),
            passed: cases.iter().all(|case| case.status == AuditStatus::Passed),
            cases,
            duration_ms: started.elapsed().as_millis() as u64,
        })
    }
}

enum CaseWork {
    Oracle,
    Noop,
    Mutant(MutantSpec),
}

impl CaseWork {
    fn all(task: &TaskSpec) -> Vec<Self> {
        let mutants = task.config.mutants.iter().cloned().map(Self::Mutant);
        [Self::Oracle, Self::Noop]
            .into_iter()
            .chain(mutants)
            .collect()
    }

    fn case(&self, status: AuditStatus, message: impl Into<String>) -> AuditCase {
        let (name, kind) = match self {
            Self::Oracle => ("oracle".into(), AuditCaseKind::Oracle),
            Self::Noop => ("noop".into(), AuditCaseKind::Noop),
            Self::Mutant(mutant) => (format!("mutant:{}", mutant.id), AuditCaseKind::Mutant),
        };
        AuditCase {
            name,
            kind,
            expected_reward: if kind == AuditCaseKind::Oracle {
                1.0
            } else {
                0.0
            },
            status,
            message: Some(message.into()),
            reward: None,
            verifier_exit_code: None,
            verifier_log: String::new(),
            duration_ms: 0,
        }
    }
}

/// Cases overlap only as far as the CPUs their task asks for allow, so that contention
/// does not decide performance gates.
fn parallelism(task: &TaskSpec) -> usize {
    let available = std::thread::available_parallelism().map_or(1, usize::from);
    let config = &task.config;
    let wanted = [
        Some(&config.environment),
        config.verifier_environment(None),
        config.verifier.environment.as_ref(),
    ]
    .into_iter()
    .flatten()
    .filter_map(|environment| environment.cpus)
    .fold(1.0, f64::max);
    (available / wanted.ceil() as usize).clamp(1, MAX_PARALLEL)
}

fn new_run_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "audit-{}-{}-{}",
        chrono::Utc::now().timestamp_micros(),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

async fn execute(
    engine: &Arc<dyn SandboxEngine>,
    task: &TaskSpec,
    work: &CaseWork,
    run_id: &str,
    trial_id: &str,
) -> Result<GradeOutcome> {
    let scratch = tempfile::tempdir()?;
    let workspace = scratch.path().join("workspace");
    // Never fall back to host execution when local namespaces are unavailable.
    let mut request = SandboxRequest::new(run_id, trial_id, task.clone(), SandboxPhase::Agent);
    request.network = tb_engines::NetworkPolicy::None;
    let sandbox = engine
        .prepare(request)
        .await
        .context("cannot prepare the sandbox")?;
    let produced = produce(
        engine.kind(),
        &*sandbox,
        task,
        work,
        scratch.path(),
        &workspace,
    )
    .await;
    let destroyed = sandbox.destroy().await;
    let diff = produced?;
    destroyed.context("cannot destroy the sandbox")?;

    GraderRegistry::for_task(task)?
        .grade(&GradeContext {
            run_id,
            trial_id,
            task,
            workspace_dir: &workspace,
            diff: &diff,
            engine: engine.clone(),
            timeout_secs: task.config.verifier.timeout_sec.ceil() as u64,
            extra_env: BTreeMap::new(),
        })
        .await
        .context("grading failed")
}

/// Brings the sandbox into the case's state, copies its workspace to `workspace`, and
/// returns the diff if the grader reads it.
async fn produce(
    engine: &str,
    sandbox: &dyn SandboxHandle,
    task: &TaskSpec,
    work: &CaseWork,
    scratch: &Path,
    workspace: &Path,
) -> Result<String> {
    let workdir = workdir(engine, sandbox, task).await?;
    if engine == "ssh" {
        // This engine starts from an empty tree.
        let initial = task.path.join("environment/workspace");
        if initial.is_dir() {
            sandbox.copy_in(&initial, &workdir).await?;
        }
    }
    let wants_diff = reads_diff(&task.config.effective_grader());
    if wants_diff {
        run(sandbox, &workdir, DIFF_BASELINE, &[], &BTreeMap::new())
            .await
            .context("cannot record the initial workspace")?;
    }

    if !matches!(work, CaseWork::Noop) {
        let solution = task.path.join("solution");
        ensure!(
            solution.join("solve.sh").is_file(),
            "the task has no solution/solve.sh"
        );
        sandbox.copy_in(&solution, "/solution").await?;
        let args = [workdir.as_str(), "/solution/solve.sh"];
        run(
            sandbox,
            &workdir,
            RUN_SCRIPT,
            &args,
            &task.config.solution.env,
        )
        .await
        .context("solution/solve.sh failed")?;
    }
    if let CaseWork::Mutant(mutant) = work {
        mutate(sandbox, task, mutant, &workdir, scratch)
            .await
            .context("cannot apply the mutant")?;
    }

    let diff = if wants_diff {
        let output = run(sandbox, &workdir, DIFF, &[], &BTreeMap::new())
            .await
            .context("cannot diff the workspace")?;
        String::from_utf8(output.stdout).context("the diff is not UTF-8")?
    } else {
        String::new()
    };
    sandbox
        .copy_out(&workdir, workspace)
        .await
        .context("cannot copy the workspace out")?;
    ensure!(workspace.is_dir(), "the workspace is not a directory");
    Ok(diff)
}

pub(crate) async fn workdir(
    engine: &str,
    sandbox: &dyn SandboxHandle,
    task: &TaskSpec,
) -> Result<String> {
    let config = &task.config;
    let local = config
        .local_ns
        .as_ref()
        .filter(|_| engine == "local-ns")
        .and_then(|spec| spec.workdir.as_ref());
    if let Some(workdir) = local.or(config.environment.workdir.as_ref()) {
        return Ok(workdir.clone());
    }
    if matches!(engine, "local-ns" | "ssh") {
        return Ok(DEFAULT_WORKDIR.into());
    }
    // The image decides.
    let output = check(sandbox.exec(ExecRequest::new(["pwd"])).await?)?;
    let path = String::from_utf8(output.stdout)?;
    let path = path.trim_end_matches('\n');
    ensure!(
        path.starts_with('/'),
        "unexpected working directory {path:?}"
    );
    let path = if path == "/" { DEFAULT_WORKDIR } else { path };
    Ok(path.into())
}

fn reads_diff(grader: &GraderSpec) -> bool {
    grader.kind == GraderKind::LlmJudge || grader.graders.iter().any(reads_diff)
}

async fn mutate(
    sandbox: &dyn SandboxHandle,
    task: &TaskSpec,
    mutant: &MutantSpec,
    workdir: &str,
    scratch: &Path,
) -> Result<()> {
    let none = BTreeMap::new();
    if let Some(script) = &mutant.script {
        // Scripts use the files next to them, so their whole directory goes along.
        let script: PathBuf = Path::new(script)
            .components()
            .filter(|part| *part != Component::CurDir)
            .collect();
        let top = script.iter().next().context("empty script path")?;
        let top = top.to_str().context("script path is not UTF-8")?;
        sandbox
            .copy_in(&task.path.join(top), &format!("/{top}"))
            .await?;
        let inside = format!("/{}", script.display());
        run(sandbox, workdir, RUN_SCRIPT, &[workdir, &inside], &none).await?;
    } else if let Some(patch) = &mutant.patch {
        let inside = "/tmp/tb-audit.patch";
        sandbox.copy_in(&task.path.join(patch), inside).await?;
        run(sandbox, workdir, APPLY_PATCH, &[inside], &none).await?;
    } else if let (Some(file), Some(old), Some(new)) = (&mutant.file, &mutant.old, &mutant.new) {
        let inside = format!("{}/{file}", workdir.trim_end_matches('/'));
        let copy = scratch.join("mutated");
        sandbox.copy_out(&inside, &copy).await?;
        ensure!(
            copy.symlink_metadata()?.is_file(),
            "{file} is not a regular file"
        );
        let text = std::fs::read_to_string(&copy)?;
        std::fs::write(&copy, replace(&text, old, new, mutant.replace_all, file)?)?;
        sandbox.copy_in(&copy, &inside).await?;
    } else {
        bail!("it declares no change");
    }
    Ok(())
}

fn replace(text: &str, old: &str, new: &str, all: bool, file: &str) -> Result<String> {
    ensure!(
        !old.is_empty() && text.contains(old),
        "{file} does not contain the text to replace after the oracle ran"
    );
    let mutated = if all {
        text.replace(old, new)
    } else {
        text.replacen(old, new, 1)
    };
    ensure!(mutated != text, "the replacement leaves {file} unchanged");
    Ok(mutated)
}

async fn run(
    sandbox: &dyn SandboxHandle,
    workdir: &str,
    script: &str,
    args: &[&str],
    env: &BTreeMap<String, String>,
) -> Result<ExecOutput> {
    let argv = ["sh", "-c", script, "sh"];
    let mut request = ExecRequest::new(argv.iter().chain(args).copied());
    request.workdir = Some(workdir.into());
    request.env = env.clone();
    check(sandbox.exec(request).await?)
}

fn check(output: ExecOutput) -> Result<ExecOutput> {
    if output.exit_code == 0 && !output.timed_out {
        return Ok(output);
    }
    let reason = if output.timed_out {
        "timed out".into()
    } else {
        format!("exited with {}", output.exit_code)
    };
    let mut log = String::from_utf8_lossy(&output.stdout).into_owned();
    log.push_str(&String::from_utf8_lossy(&output.stderr));
    bail!("{reason}: {}", tail(log.trim()));
}

fn tail(log: &str) -> &str {
    let mut start = log.len().saturating_sub(LOG_TAIL);
    while !log.is_char_boundary(start) {
        start += 1;
    }
    &log[start..]
}

fn judge(work: &CaseWork, outcome: GradeOutcome) -> AuditCase {
    let (status, message) = verdict(work, &outcome.reward, outcome.exit_code);
    let mut case = work.case(status, "");
    case.message = message;
    case.verifier_exit_code = Some(outcome.exit_code);
    case.verifier_log = tail(&outcome.verifier_log).into();
    case.reward = Some(outcome.reward);
    case
}

fn verdict(
    work: &CaseWork,
    reward: &RewardRecord,
    exit_code: i32,
) -> (AuditStatus, Option<String>) {
    let error = |message: String| (AuditStatus::Error, Some(message));
    let failed = |message: String| (AuditStatus::Failed, Some(message));

    let broken = reward
        .gates
        .iter()
        .find(|(name, _)| is_gate(name, VERIFIER_ERROR));
    if let Some((_, gate)) = broken {
        let reason = gate.message.as_deref().unwrap_or("no usable output");
        return error(format!("the verifier gave no verdict: {reason}"));
    }
    // Shells and `timeout` use 124 and up for commands that hung, could not start, or
    // were killed.
    if !(0..124).contains(&exit_code) {
        return error(format!("the verifier died with exit code {exit_code}"));
    }
    if !reward.reward.is_finite() {
        return error("the reward is not a finite number".into());
    }

    let score = reward.reward;
    if let CaseWork::Oracle = work {
        return if score == 1.0 && reward.passed {
            (AuditStatus::Passed, None)
        } else {
            failed(format!("expected a passing reward of 1, got {score}"))
        };
    }
    if score != 0.0 || reward.passed {
        return failed(format!("expected a failing reward of 0, got {score}"));
    }
    let mut failures = reward
        .gates
        .iter()
        .filter(|(name, gate)| !gate.passed && !is_summary(reward, name))
        .peekable();
    if failures.peek().is_some() && failures.all(|(_, gate)| is_unmeasured(gate)) {
        return error("the verifier left out the metrics its gates need".into());
    }
    if let CaseWork::Mutant(MutantSpec {
        gate: Some(gate), ..
    }) = work
    {
        let reported: Vec<_> = reward
            .gates
            .iter()
            .filter(|(name, _)| is_gate(name, gate))
            .map(|(_, result)| result)
            .collect();
        if reported.is_empty() {
            return failed(format!("the verifier did not report gate `{gate}`"));
        }
        if !reported
            .iter()
            .any(|result| !result.passed && !is_unmeasured(result))
        {
            return failed(format!("gate `{gate}` did not catch the mutant"));
        }
    }
    (AuditStatus::Passed, None)
}

/// A threshold gate that failed because its metric is missing, not because of its value.
fn is_unmeasured(gate: &GateResult) -> bool {
    !gate.passed && gate.value.is_none() && gate.threshold.is_some()
}

/// Composite graders add a gate per child, which only repeats the child's own gates.
fn is_summary(reward: &RewardRecord, name: &str) -> bool {
    let prefix = format!("{name}.");
    reward.gates.keys().any(|other| other.starts_with(&prefix))
}

/// Composite graders prefix their children's gates.
fn is_gate(name: &str, gate: &str) -> bool {
    name.strip_suffix(gate)
        .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with(['/', '.', ':']))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tb_engines::LocalNsEngine;

    fn write(root: &Path, relative: &str, text: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn reward(score: f64, gates: &[(&str, bool)]) -> RewardRecord {
        RewardRecord {
            reward: score,
            passed: score >= 1.0,
            gates: gates
                .iter()
                .map(|&(name, passed)| {
                    let result = GateResult {
                        passed,
                        ..Default::default()
                    };
                    (name.to_owned(), result)
                })
                .collect(),
            ..Default::default()
        }
    }

    fn mutant(gate: &str) -> CaseWork {
        CaseWork::Mutant(MutantSpec {
            id: "m".into(),
            gate: Some(gate.into()),
            ..Default::default()
        })
    }

    #[test]
    fn only_real_verdicts_count() {
        use AuditStatus::{Error, Failed, Passed};
        let noop = CaseWork::Noop;
        for (work, record, exit_code, expected) in [
            (&CaseWork::Oracle, reward(1.0, &[]), 0, Passed),
            (&CaseWork::Oracle, reward(0.5, &[]), 0, Failed),
            (&noop, reward(0.0, &[]), 0, Passed),
            (&noop, reward(0.0, &[("sum", false)]), 1, Passed),
            (&noop, reward(0.3, &[]), 0, Failed),
            (&noop, reward(1.0, &[]), 0, Failed),
            (&noop, reward(0.0, &[("verifier_error", false)]), 0, Error),
            (&noop, reward(0.0, &[("a/verifier_error", false)]), 0, Error),
            (&noop, reward(f64::NAN, &[]), 0, Error),
            (&noop, reward(0.0, &[]), 124, Error),
            (&noop, reward(0.0, &[]), 127, Error),
            (&noop, reward(0.0, &[]), 137, Error),
            (&noop, reward(0.0, &[]), -1, Error),
            (&mutant("sum"), reward(0.0, &[("sum", false)]), 0, Passed),
            (&mutant("sum"), reward(0.0, &[("a.sum", false)]), 0, Passed),
            (&mutant("sum"), reward(0.0, &[("sum", true)]), 0, Failed),
            (
                &mutant("sum"),
                reward(0.0, &[("checksum", false)]),
                0,
                Failed,
            ),
        ] {
            let (status, message) = verdict(work, &record, exit_code);
            assert_eq!(status, expected, "{record:?} {exit_code} {message:?}");
            assert_eq!(message.is_none(), status == Passed);
        }
    }

    #[test]
    fn missing_metrics_are_not_a_rejection() {
        let unmeasured = GateResult {
            threshold: Some(2.0),
            ..Default::default()
        };
        // As a composite reports it: the child's gate, and a summary of the child.
        let mut record = reward(0.0, &[("bench", false)]);
        record.gates.insert("bench.speedup".into(), unmeasured);
        let status = |record: &RewardRecord, work: &CaseWork| verdict(work, record, 0).0;
        assert_eq!(status(&record, &CaseWork::Noop), AuditStatus::Error);

        // A wrong answer may skip the benchmark, but not for a mutant meant to be slow.
        let wrong = GateResult::default();
        record.gates.insert("bench.correct".into(), wrong);
        assert_eq!(status(&record, &CaseWork::Noop), AuditStatus::Passed);
        assert_eq!(status(&record, &mutant("correct")), AuditStatus::Passed);
        assert_eq!(status(&record, &mutant("speedup")), AuditStatus::Failed);
    }

    #[test]
    fn replacements_must_change_something() {
        assert_eq!(replace("aa", "a", "b", false, "f").unwrap(), "ba");
        assert_eq!(replace("aa", "a", "b", true, "f").unwrap(), "bb");
        assert!(replace("aa", "x", "b", true, "f").is_err());
        assert!(replace("aa", "a", "a", true, "f").is_err());
    }

    #[test]
    fn tail_respects_characters() {
        let log = "é".repeat(LOG_TAIL);
        assert_eq!(tail(&format!("{log}x")).len(), LOG_TAIL - 1);
        assert_eq!(tail("short"), "short");
    }

    /// Needs user namespaces, like every local-ns verifier.
    #[tokio::test(flavor = "multi_thread")]
    async fn audits_a_task_in_local_ns() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("answer");
        let host_marker = temp.path().join("ran-on-host");
        write(
            &dir,
            "task.toml",
            r#"
[environment]
network_mode = "no-network"
[agent]
timeout_sec = 20
[verifier]
timeout_sec = 20

[[mutants]]
id = "replaced"
gate = "answer"
file = "answer.txt"
old = "42"
new = "41"

[[mutants]]
id = "scripted"
gate = "answer"
script = "mutants/scripted.sh"

[[mutants]]
id = "patched"
patch = "mutants/patched.diff"

[[mutants]]
id = "survivor"
file = "answer.txt"
old = "42\n"
new = "42\n\n"

[[mutants]]
id = "wrong-gate"
gate = "present"
file = "answer.txt"
old = "42"
new = "40"

[[mutants]]
id = "stale"
file = "answer.txt"
old = "not there"
new = "x"

[[mutants]]
id = "crashes"
script = "mutants/crashes.sh"

[[mutants]]
id = "malformed"
file = "answer.txt"
old = "42"
new = "malformed"

[[mutants]]
id = "silent"
file = "answer.txt"
old = "42"
new = "silent"
"#,
        );
        write(&dir, "instruction.md", "Write 42 to answer.txt.\n");
        write(&dir, "environment/workspace/answer.txt", "0\n");
        let solve = format!(
            "set -eu\n: 2>/dev/null >'{}' || true\necho 42 >\"$TB_WORKSPACE/answer.txt\"\n",
            host_marker.display()
        );
        write(&dir, "solution/solve.sh", &solve);
        write(&dir, "mutants/lib.sh", "wrong=7\n");
        write(
            &dir,
            "mutants/scripted.sh",
            "set -eu\n. \"$(dirname \"$0\")/lib.sh\"\ngrep -q 42 answer.txt\necho $wrong >answer.txt\n",
        );
        write(&dir, "mutants/crashes.sh", "echo 0 >answer.txt\nexit 3\n");
        write(
            &dir,
            "mutants/patched.diff",
            "--- a/answer.txt\n+++ b/answer.txt\n@@ -1 +1 @@\n-42\n+43\n",
        );
        write(
            &dir,
            "tests/test.sh",
            r#"out="${TB_REWARD_DIR:-/logs/verifier}"
mkdir -p "$out"
answer=$(cat answer.txt)
[ "$answer" != silent ] || exit 0
case $answer in
    42) echo '{"reward":1,"gates":{"present":{"passed":true},"answer":{"passed":true}}}' ;;
    malformed) echo '{"reward":' ;;
    *) echo '{"reward":0,"gates":{"present":{"passed":true},"answer":{"passed":false}}}' ;;
esac >"$out/reward.json"
"#,
        );

        let task = TaskSpec::load(&dir)?;
        let runner = TaskAuditRunner::new(Arc::new(LocalNsEngine::default()));
        let report = runner.run(&task).await?;
        let statuses: Vec<_> = report
            .cases
            .iter()
            .map(|case| (case.name.as_str(), case.status))
            .collect();
        use AuditStatus::{Error, Failed, Passed};
        assert_eq!(
            statuses,
            [
                ("oracle", Passed),
                ("noop", Passed),
                ("mutant:replaced", Passed),
                ("mutant:scripted", Passed),
                ("mutant:patched", Passed),
                ("mutant:survivor", Failed),
                ("mutant:wrong-gate", Failed),
                ("mutant:stale", Error),
                ("mutant:crashes", Error),
                ("mutant:malformed", Error),
                ("mutant:silent", Error),
            ],
            "{report:#?}"
        );
        assert!(!report.passed);
        assert!(!host_marker.exists());
        // The task itself is never modified.
        assert_eq!(
            fs::read_to_string(dir.join("environment/workspace/answer.txt"))?,
            "0\n"
        );
        let json = serde_json::to_string(&report)?;
        assert_eq!(serde_json::from_str::<AuditReport>(&json)?, report);

        let mut good = task.clone();
        good.config.mutants.truncate(3);
        let report = runner.run(&good).await?;
        assert!(report.passed, "{report:#?}");

        // A sandbox that cannot start must not look like a rejected noop.
        let mut unusable = good;
        unusable.config.local_ns = Some(tb_core::LocalNsSpec {
            requires: vec!["tb-no-such-program".into()],
            ..Default::default()
        });
        let report = runner.run(&unusable).await?;
        assert!(!report.passed);
        assert!(report.cases.iter().all(|case| case.status == Error));
        Ok(())
    }
}
