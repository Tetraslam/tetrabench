//! `tb task`: list, scaffold, audit, and debug task directories.
//!
//! Everything here works on local files and engines, without the daemon.

use std::collections::BTreeSet;
use std::fs::{self, DirBuilder};
use std::io::IsTerminal;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, bail, ensure};
use clap::{Subcommand, ValueEnum};
use futures_util::{StreamExt, future::BoxFuture, stream};
use serde::Serialize;
use serde_json::{Value, json};
use tb_core::{
    DiscoverOptions, EngineKind, TaskCheckResult, TaskError, TaskSpec, TaskValidation,
    discover_suites, discover_tasks_lenient, validate_task, validate_tasks,
};
use tb_engines::{
    CancelReport, EngineHealth, EngineRegistry, ExecOutput, ExecRequest, SandboxEngine,
    SandboxHandle, SandboxPhase, SandboxRequest,
};
use tb_graders::{AuditCase, AuditCaseKind, AuditReport, AuditStatus, TaskAuditRunner};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::Semaphore;

const DEFAULT_WORKDIR: &str = "/workspace";
/// `PATH` inside `local-ns` sandboxes. Programs elsewhere on the host are hidden there.
const SANDBOX_PATH: [&str; 6] = [
    "/usr/local/sbin",
    "/usr/local/bin",
    "/usr/sbin",
    "/usr/bin",
    "/sbin",
    "/bin",
];
/// The audit runs at most this many cases of one task at once.
const MAX_CASES: usize = 8;
/// Lines of a rejected case's verifier log to print.
const LOG_LINES: usize = 20;

#[derive(Subcommand)]
pub enum Task {
    /// List tasks.
    Ls {
        /// Directories, globs, ids, `@suite`, or `tag:name`. Default: every known task.
        selectors: Vec<String>,
        /// Select a named suite (equivalent to @name).
        #[arg(long, conflicts_with = "selectors")]
        suite: Option<String>,
        /// Keep tasks with any of these tags.
        #[arg(long, value_delimiter = ',')]
        tag: Vec<String>,
    },
    /// Create a small working task to edit.
    New {
        /// Directory to create. Its name becomes the task id.
        path: PathBuf,
        #[arg(long, short, value_enum, default_value_t)]
        template: Template,
        #[arg(long, value_delimiter = ',')]
        tags: Vec<String>,
        #[arg(long)]
        description: Option<String>,
    },
    /// Lint tasks, then prove oracle = 1 and noop = mutants = 0.
    Check {
        /// Directories, globs, ids, `@suite`, or `tag:name`.
        #[arg(default_value = ".")]
        selectors: Vec<String>,
        /// Default: local-ns where the task and host allow it, otherwise docker.
        #[arg(long, value_parser = ["local-ns", "docker", "ssh", "plugin"])]
        engine: Option<String>,
        /// Tasks to audit at once. CPUs limit this too.
        #[arg(long, short, value_parser = clap::value_parser!(u16).range(1..))]
        jobs: Option<u16>,
        /// Validate the files without running anything.
        #[arg(long)]
        lint_only: bool,
        /// Audit the declared mutants. Always on; accepted to be explicit.
        #[arg(long, conflicts_with = "lint_only")]
        mutants: bool,
    },
    /// Open a shell in a task's sandbox, with /tests and /solution copied in.
    Shell {
        /// Task directory, or any selector that matches one task.
        task: String,
        /// Default: local-ns where the task and host allow it, otherwise docker.
        #[arg(long, value_parser = ["local-ns", "docker"])]
        engine: Option<String>,
        /// Run solution/solve.sh first.
        #[arg(long)]
        oracle: bool,
        /// Run this instead of an interactive shell, and exit with its status.
        #[arg(last = true)]
        command: Vec<String>,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum Template {
    /// Plain Harbor task, without Tetrabench extensions.
    #[default]
    Harbor,
    /// Python program with gates and mutants.
    Python,
    /// Cargo project with gates and mutants.
    Rust,
    /// Speedup over a baseline.
    Perf,
    /// Repository history surgery.
    Git,
}

pub async fn run(cmd: Task, ctx: &crate::Context) -> Result<Value> {
    match cmd {
        Task::Ls {
            mut selectors,
            suite,
            tag,
        } => {
            if let Some(name) = suite {
                selectors.push(format!("@{}", name.trim_start_matches('@')));
            }
            list(selectors, tag, ctx).await
        }
        Task::New {
            path,
            template,
            tags,
            description,
        } => {
            let created = scaffold(&path, template, &tags, description.as_deref())?;
            if !ctx.json {
                let shown = path.display();
                println!("created {shown}\nnext: edit it, then run `tb task check {shown}`");
            }
            Ok(created)
        }
        Task::Check {
            selectors,
            engine,
            jobs,
            lint_only,
            mutants: _,
        } => {
            let jobs = jobs.map(usize::from);
            let checked = check(
                selectors,
                DiscoverOptions::from_config(&ctx.config, None),
                engine.as_deref(),
                jobs,
                lint_only,
                ctx.json,
            )
            .await?;
            let failed = checked.iter().filter(|task| !task.passed).count();
            let value = json!({"passed": failed == 0, "tasks": checked});
            if !ctx.json {
                print_checked(&checked, lint_only);
                ensure!(failed == 0, "{failed} of {} tasks failed", checked.len());
            }
            Ok(finish(value, i32::from(failed > 0), ctx.json))
        }
        Task::Shell {
            task,
            engine,
            oracle,
            command,
        } => {
            ensure!(
                !ctx.json || !command.is_empty(),
                "--json needs a command: tb --json task shell {task} -- <command>"
            );
            let spec = find_one(task, DiscoverOptions::from_config(&ctx.config, None)).await?;
            let interactive = command.is_empty();
            let (value, code) = shell(spec, engine.as_deref(), oracle, command).await?;
            if !ctx.json && !interactive {
                print!("{}", value["stdout"].as_str().unwrap_or_default());
                eprint!("{}", value["stderr"].as_str().unwrap_or_default());
            }
            // An interactive shell reports whatever its last command did.
            Ok(finish(value, if interactive { 0 } else { code }, ctx.json))
        }
    }
}

/// Failing verdicts need both a full JSON document and a failing exit status, which
/// returning an error cannot give. Sandboxes are gone by the time this runs.
fn finish(value: Value, code: i32, json: bool) -> Value {
    if code != 0 {
        if json {
            println!("{value}");
        }
        std::process::exit(code);
    }
    value
}

// ---------------------------------------------------------------------------
// ls
// ---------------------------------------------------------------------------

async fn list(selectors: Vec<String>, tags: Vec<String>, ctx: &crate::Context) -> Result<Value> {
    let options = DiscoverOptions {
        tags,
        ..DiscoverOptions::from_config(&ctx.config, None)
    };
    let (found, suites) = tokio::task::spawn_blocking(move || {
        let found = discover_tasks_lenient(&selectors, &options)?;
        let suites = discover_suites(&options)?;
        Ok::<_, TaskError>((found, suites))
    })
    .await??;
    if !ctx.json {
        let mut rows: Vec<_> = found
            .tasks
            .iter()
            .map(|task| {
                vec![
                    suite_name(task, &suites).to_owned(),
                    task.id.clone(),
                    task.difficulty.clone().unwrap_or_else(|| "-".into()),
                    task.tags.join(", "),
                    task.config.mutants.len().to_string(),
                ]
            })
            .collect();
        rows.sort_unstable();
        for i in (1..rows.len()).rev() {
            if rows[i][0] == rows[i - 1][0] {
                rows[i][0].clear();
            }
        }
        let headers = ["SUITE", "TASK", "DIFFICULTY", "TAGS", "MUTANTS"];
        if std::io::stdout().is_terminal() {
            // Keep the last column visible on laptops. Redirected output retains every tag.
            let fixed = 8 + [0, 1, 2, 4]
                .into_iter()
                .map(|i| {
                    rows.iter()
                        .map(|r| r[i].chars().count())
                        .max()
                        .unwrap_or(0)
                        .max(headers[i].len())
                })
                .sum::<usize>();
            let width = crate::terminal_size().0.saturating_sub(fixed).max(4);
            for row in &mut rows {
                if row[3].chars().count() > width {
                    row[3] = row[3].chars().take(width - 1).collect();
                    row[3].push('…');
                }
            }
        }
        crate::table(&headers, rows);
        for error in &found.errors {
            eprintln!("skipped: {}", printable(&error.to_string()));
        }
    }
    let suites: Vec<_> = suites.into_iter().map(|suite| suite.name).collect();
    Ok(json!({"tasks": found.tasks, "suites": suites, "errors": found.errors}))
}

pub(crate) fn suite_name<'a>(task: &TaskSpec, suites: &'a [tb_core::SuiteSpec]) -> &'a str {
    suites
        .iter()
        .find(|s| task.path.starts_with(&s.path))
        .map_or("-", |s| s.name.as_str())
}

/// Task output may hold terminal escapes.
fn printable(text: &str) -> String {
    text.replace(|c: char| c.is_control() && !matches!(c, '\n' | '\t'), "")
}

// ---------------------------------------------------------------------------
// check
// ---------------------------------------------------------------------------

/// The daemon's check result, plus how it was reached.
#[derive(Serialize)]
struct Checked {
    passed: bool,
    #[serde(flatten)]
    result: TaskCheckResult,
    engine: Option<String>,
    /// Why there is no audit, when validation does not say.
    error: Option<String>,
    audit: Option<AuditReport>,
}

impl Checked {
    fn new(validation: TaskValidation) -> Self {
        Self {
            passed: false,
            result: TaskCheckResult {
                task_id: validation.id.clone(),
                validation,
                oracle_reward: None,
                noop_reward: None,
                mutant_rewards: Default::default(),
            },
            engine: None,
            error: None,
            audit: None,
        }
    }

    fn unloadable(error: TaskError) -> Self {
        let message = error.to_string();
        let path = match error {
            TaskError::Io { path, .. }
            | TaskError::Parse { path, .. }
            | TaskError::MissingInstruction { path } => path,
            TaskError::DuplicateId { second, .. } => second,
            TaskError::NotFound { .. }
            | TaskError::SuiteNotFound { .. }
            | TaskError::InvalidGlob { .. } => PathBuf::new(),
        };
        let mut checked = Self::new(validate_task(path));
        if checked.result.validation.valid {
            checked.error = Some(message);
        }
        checked
    }

    fn record(&mut self, report: AuditReport) {
        self.passed = report.passed;
        for case in &report.cases {
            let Some(reward) = case.reward.as_ref().map(|record| record.reward) else {
                continue;
            };
            match case.kind {
                AuditCaseKind::Oracle => self.result.oracle_reward = Some(reward),
                AuditCaseKind::Noop => self.result.noop_reward = Some(reward),
                AuditCaseKind::Mutant => {
                    let id = case.name.strip_prefix("mutant:").unwrap_or(&case.name);
                    self.result.mutant_rewards.insert(id.into(), reward);
                }
            }
        }
        self.audit = Some(report);
    }
}

async fn check(
    selectors: Vec<String>,
    options: DiscoverOptions,
    engine: Option<&str>,
    jobs: Option<usize>,
    lint: bool,
    quiet: bool,
) -> Result<Vec<Checked>> {
    let (tasks, mut checked) = tokio::task::spawn_blocking(move || {
        let found = discover_tasks_lenient(&selectors, &options)?;
        let broken: Vec<_> = found.errors.into_iter().map(Checked::unloadable).collect();
        let validations = validate_tasks(&found.tasks);
        let tasks: Vec<_> = found.tasks.into_iter().zip(validations).collect();
        Ok::<_, TaskError>((tasks, broken))
    })
    .await??;
    ensure!(!tasks.is_empty() || !checked.is_empty(), "no tasks found");

    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    let budget = Semaphore::new(cpus);
    let registry = EngineRegistry::default();
    let started = Mutex::new(Vec::new());
    let progress = !quiet && !lint && tasks.len() > 1;
    let mut signals = Signals::new()?;
    let audits = stream::iter(tasks).map(|(task, validation)| {
        let (budget, registry, started) = (&budget, &registry, &started);
        async move {
            let mut checked = Checked::new(validation);
            if lint || !checked.result.validation.valid {
                checked.passed = checked.result.validation.valid;
                return checked;
            }
            // The runner spreads one task's cases over the CPUs. Sharing them across
            // tasks as well keeps contention from deciding performance gates.
            let weight = cpu_demand(&task).min(cpus) as u32;
            let _permit = budget.acquire_many(weight).await;
            let supported = &checked.result.validation.supported_engines;
            let outcome = async {
                let engine = pick(registry, engine, &task, supported).await?;
                checked.engine = Some(engine.kind().into());
                let engine = Arc::new(Tracked {
                    engine,
                    runs: Mutex::default(),
                });
                started.lock().unwrap().push(engine.clone());
                TaskAuditRunner::new(engine).run(&task).await
            }
            .await;
            match outcome {
                Ok(report) => checked.record(report),
                Err(error) => checked.error = Some(format!("{error:#}")),
            }
            if progress {
                let verdict = if checked.passed { "pass" } else { "FAIL" };
                eprintln!("{verdict} {}", task.id);
            }
            checked
        }
    });
    let interrupted = {
        let audits = audits.buffer_unordered(jobs.unwrap_or(cpus));
        tokio::pin!(audits);
        loop {
            tokio::select! {
                next = audits.next() => match next {
                    Some(task) => checked.push(task),
                    None => break false,
                },
                () = signals.stop() => break true,
            }
        }
    };
    if interrupted {
        eprintln!("interrupted, removing sandboxes");
        let engines = started.into_inner().unwrap();
        futures_util::future::join_all(engines.iter().map(|engine| engine.cancel())).await;
        bail!("interrupted");
    }
    checked.sort_by(|a, b| a.result.validation.path.cmp(&b.result.validation.path));
    Ok(checked)
}

/// CPUs an audit of this task can keep busy.
fn cpu_demand(task: &TaskSpec) -> usize {
    let config = &task.config;
    let per_case = [
        config.environment.cpus,
        config
            .verifier
            .environment
            .as_ref()
            .and_then(|env| env.cpus),
    ]
    .into_iter()
    .flatten()
    .fold(1.0, f64::max)
    .ceil() as usize;
    per_case.saturating_mul((2 + config.mutants.len()).min(MAX_CASES))
}

fn print_checked(checked: &[Checked], lint: bool) {
    let verdict = |task: &Checked| if task.passed { "pass" } else { "FAIL" }.to_owned();
    if lint {
        let rows = checked.iter().map(|task| {
            let validation = &task.result.validation;
            let engines: Vec<_> = validation
                .supported_engines
                .iter()
                .map(|engine| engine.as_str())
                .collect();
            vec![verdict(task), validation.id.clone(), engines.join(",")]
        });
        crate::table(&["RESULT", "TASK", "ENGINES"], rows.collect());
    } else {
        let score = |reward: Option<f64>| reward.map_or("-".into(), |reward| reward.to_string());
        let rows = checked.iter().map(|task| {
            let audit = task.audit.as_ref();
            let mutants: Vec<_> = audit
                .iter()
                .flat_map(|audit| &audit.cases)
                .filter(|case| case.kind == AuditCaseKind::Mutant)
                .collect();
            let caught = mutants
                .iter()
                .filter(|case| case.status == AuditStatus::Passed)
                .count();
            vec![
                verdict(task),
                task.result.task_id.clone(),
                task.engine.clone().unwrap_or_else(|| "-".into()),
                score(task.result.oracle_reward),
                score(task.result.noop_reward),
                audit.map_or("-".into(), |_| format!("{caught}/{}", mutants.len())),
                audit.map_or("-".into(), |audit| {
                    format!("{:.1}s", audit.duration_ms as f64 / 1000.0)
                }),
            ]
        });
        crate::table(
            &[
                "RESULT", "TASK", "ENGINE", "ORACLE", "NOOP", "CAUGHT", "TIME",
            ],
            rows.collect(),
        );
    }
    for task in checked {
        let id = &task.result.task_id;
        let validation = &task.result.validation;
        for issue in &validation.errors {
            println!("\n{id}: error: {}", printable(&issue.to_string()));
        }
        for issue in &validation.warnings {
            println!("\n{id}: warning: {}", printable(&issue.to_string()));
        }
        if let Some(error) = &task.error {
            println!("\n{id}: error: {}", printable(error));
        }
        let cases = task.audit.iter().flat_map(|audit| &audit.cases);
        for case in cases.filter(|case| case.status != AuditStatus::Passed) {
            print_case(id, case);
        }
    }
}

fn print_case(id: &str, case: &AuditCase) {
    let message = case.message.as_deref().unwrap_or("failed");
    println!("\n{id}: {}: {}", case.name, printable(message));
    let log = printable(&case.verifier_log);
    let lines: Vec<_> = log.trim_end().lines().collect();
    for line in &lines[lines.len().saturating_sub(LOG_LINES)..] {
        println!("    {line}");
    }
}

// ---------------------------------------------------------------------------
// Engines
// ---------------------------------------------------------------------------

/// The requested engine, or the fastest one that the task and this host both support.
async fn pick(
    registry: &EngineRegistry,
    wanted: Option<&str>,
    task: &TaskSpec,
    supported: &[EngineKind],
) -> Result<Arc<dyn SandboxEngine>> {
    if let Some(name) = wanted {
        return registry.get(name);
    }
    let mut reasons = Vec::new();
    for kind in [EngineKind::LocalNs, EngineKind::Docker] {
        let name = kind.as_str();
        if !supported.contains(&kind) {
            reasons.push(format!("{name} cannot run this task"));
            continue;
        }
        if kind == EngineKind::LocalNs
            && let Some(program) = missing_program(task)
        {
            reasons.push(format!("{name} has no {program}"));
            continue;
        }
        let engine = registry.resolve(kind)?;
        let health = engine.health().await?;
        // Without namespaces local-ns still runs, but isolates nothing.
        let isolated =
            kind != EngineKind::LocalNs || health.capabilities.iter().any(|c| c == "network-none");
        if health.available && isolated {
            return Ok(engine);
        }
        let error = health.error.unwrap_or_else(|| "unavailable".into());
        reasons.push(format!("{name}: {error}"));
    }
    bail!("no usable engine ({})", reasons.join("; "))
}

/// A program from `local_ns.requires` that sandboxes on this host would not find.
fn missing_program(task: &TaskSpec) -> Option<&str> {
    let spec = task.config.local_ns.as_ref()?;
    if spec.rootfs.is_some() || spec.env.contains_key("PATH") {
        return None;
    }
    let found = |program: &str| {
        SANDBOX_PATH
            .iter()
            .any(|dir| Path::new(dir).join(program).is_file())
    };
    spec.requires
        .iter()
        .map(String::as_str)
        .find(|program| !found(program))
}

/// Remembers the run ids an audit makes up, so that an interrupt can cancel them.
struct Tracked {
    engine: Arc<dyn SandboxEngine>,
    runs: Mutex<BTreeSet<String>>,
}

impl Tracked {
    /// Unlike dropping sandboxes, this waits until they are gone, including ones that
    /// were still starting.
    async fn cancel(&self) {
        let runs = std::mem::take(&mut *self.runs.lock().unwrap());
        for run in runs {
            match self.engine.cancel_run(&run).await {
                Ok(report) => report
                    .errors
                    .iter()
                    .for_each(|error| eprintln!("warning: {error}")),
                Err(error) => eprintln!("warning: cannot clean up {run}: {error:#}"),
            }
        }
    }
}

// Written out because this crate does not depend on `async-trait`.
impl SandboxEngine for Tracked {
    fn kind(&self) -> &'static str {
        self.engine.kind()
    }

    fn health<'a, 'b>(&'a self) -> BoxFuture<'b, Result<EngineHealth>>
    where
        'a: 'b,
        Self: 'b,
    {
        self.engine.health()
    }

    fn prepare<'a, 'b>(
        &'a self,
        request: SandboxRequest,
    ) -> BoxFuture<'b, Result<Box<dyn SandboxHandle>>>
    where
        'a: 'b,
        Self: 'b,
    {
        self.runs.lock().unwrap().insert(request.run_id.clone());
        self.engine.prepare(request)
    }

    fn cancel_run<'a, 'c, 'b>(&'a self, run_id: &'c str) -> BoxFuture<'b, Result<CancelReport>>
    where
        'a: 'b,
        'c: 'b,
        Self: 'b,
    {
        self.engine.cancel_run(run_id)
    }
}

/// Replaces the default handlers, which would exit without removing sandboxes.
struct Signals {
    interrupt: Signal,
    terminate: Signal,
    hangup: Signal,
}

impl Signals {
    fn new() -> Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    async fn stop(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => (),
            _ = self.terminate.recv() => (),
            _ = self.hangup.recv() => (),
        }
    }

    /// Ctrl-C in an interactive shell is for the shell.
    async fn stop_shell(&mut self) {
        tokio::select! {
            _ = self.terminate.recv() => (),
            _ = self.hangup.recv() => (),
        }
    }
}

// ---------------------------------------------------------------------------
// shell
// ---------------------------------------------------------------------------

async fn find_one(selector: String, options: DiscoverOptions) -> Result<TaskSpec> {
    if Path::new(&selector).join(tb_core::TASK_FILE).is_file() {
        return Ok(TaskSpec::load(&selector)?);
    }
    let shown = selector.clone();
    let mut tasks =
        tokio::task::spawn_blocking(move || tb_core::discover_tasks(&[selector], &options))
            .await??;
    ensure!(
        tasks.len() == 1,
        "`{shown}` matches {} tasks, expected one",
        tasks.len()
    );
    Ok(tasks.remove(0))
}

async fn shell(
    task: TaskSpec,
    engine: Option<&str>,
    oracle: bool,
    command: Vec<String>,
) -> Result<(Value, i32)> {
    let interactive = command.is_empty();
    ensure!(
        !interactive || (std::io::stdin().is_terminal() && std::io::stdout().is_terminal()),
        "an interactive shell needs a terminal; pass a command after `--` instead"
    );
    // A broken task is the reason to be here, so problems do not stop the shell.
    let validation = task.validate();
    for issue in &validation.errors {
        eprintln!("warning: {}", printable(&issue.to_string()));
    }
    let registry = EngineRegistry::default();
    let engine = pick(&registry, engine, &task, &validation.supported_engines).await?;
    let run_id = format!("shell-{}", uuid::Uuid::now_v7().simple());

    let mut signals = Signals::new()?;
    let staged = tokio::select! {
        staged = stage(&*engine, &task, &run_id, oracle) => staged,
        () = signals.stop() => Err(anyhow::anyhow!("interrupted")),
    };
    let (sandbox, workdir) = match staged {
        Ok(staged) => staged,
        Err(error) => {
            if let Err(cleanup) = engine.cancel_run(&run_id).await {
                eprintln!("warning: cannot remove the sandbox: {cleanup:#}");
            }
            return Err(error);
        }
    };

    let result = if interactive {
        eprintln!(
            "{} on {}: workspace {workdir}, tests in /tests. Exit to discard the sandbox.",
            task.id,
            engine.kind()
        );
        tokio::select! {
            code = sandbox.interactive_shell(&workdir) => code.map(|exit_code| ExecOutput {
                exit_code,
                ..Default::default()
            }),
            () = signals.stop_shell() => Err(anyhow::anyhow!("interrupted")),
        }
    } else {
        let mut request = ExecRequest::new(command);
        request.workdir = Some(workdir.clone());
        request.env.insert("TB_WORKSPACE".into(), workdir.clone());
        tokio::select! {
            output = sandbox.exec(request) => output,
            () = signals.stop() => Err(anyhow::anyhow!("interrupted")),
        }
    };
    let destroyed = sandbox.destroy().await;
    let output = result?;
    destroyed.context("cannot remove the sandbox")?;
    let value = json!({
        "task_id": task.id,
        "engine": engine.kind(),
        "workdir": workdir,
        "exit_code": output.exit_code,
        "timed_out": output.timed_out,
        "duration_ms": output.duration_ms,
        "stdout": String::from_utf8_lossy(&output.stdout),
        "stderr": String::from_utf8_lossy(&output.stderr),
    });
    // Engines report a killed command as -1.
    let code = match output.exit_code {
        code @ 0..=255 => code,
        _ => 1,
    };
    Ok((value, code))
}

/// Prepares the sandbox and returns it with its workspace path.
async fn stage(
    engine: &dyn SandboxEngine,
    task: &TaskSpec,
    run_id: &str,
    oracle: bool,
) -> Result<(Box<dyn SandboxHandle>, String)> {
    let trial_id = format!("{run_id}-agent");
    let mut request = SandboxRequest::new(run_id, trial_id, task.clone(), SandboxPhase::Agent);
    let env = &mut request.env;
    env.insert("TB_REWARD_DIR".into(), "/logs/verifier".into());
    if let Some(workdir) = declared_workdir(engine.kind(), task) {
        env.insert("TB_WORKSPACE".into(), workdir);
    }
    let sandbox = engine
        .prepare(request)
        .await
        .context("cannot prepare the sandbox")?;
    let workdir = workdir(engine.kind(), &*sandbox, task).await?;
    for name in ["solution", "tests"] {
        let files = task.path.join(name);
        if files.is_dir() {
            sandbox.copy_in(&files, &format!("/{name}")).await?;
        }
    }
    if oracle {
        let mut request = ExecRequest::new(["bash", "/solution/solve.sh"]);
        request.workdir = Some(workdir.clone());
        request.env = task.config.solution.env.clone();
        request.env.insert("TB_WORKSPACE".into(), workdir.clone());
        let output = sandbox.exec(request).await?;
        if output.exit_code != 0 {
            let mut log = String::from_utf8_lossy(&output.stdout).into_owned();
            log.push_str(&String::from_utf8_lossy(&output.stderr));
            eprintln!(
                "warning: solution/solve.sh exited with {}\n{}",
                output.exit_code,
                printable(log.trim_end())
            );
        }
    }
    Ok((sandbox, workdir))
}

fn declared_workdir(engine: &str, task: &TaskSpec) -> Option<String> {
    let config = &task.config;
    let local = config.local_ns.as_ref().filter(|_| engine == "local-ns");
    local
        .and_then(|spec| spec.workdir.clone())
        .or_else(|| config.environment.workdir.clone())
        .or_else(|| (engine == "local-ns").then(|| DEFAULT_WORKDIR.into()))
}

/// Follows the same rules as grading.
async fn workdir(engine: &str, sandbox: &dyn SandboxHandle, task: &TaskSpec) -> Result<String> {
    if let Some(workdir) = declared_workdir(engine, task) {
        return Ok(workdir);
    }
    // The image decides.
    let output = sandbox.exec(ExecRequest::new(["pwd"])).await?;
    let path = String::from_utf8_lossy(&output.stdout);
    let path = path.trim_end_matches('\n');
    ensure!(
        output.exit_code == 0 && path.starts_with('/'),
        "cannot find the image's working directory"
    );
    Ok(if path == "/" { DEFAULT_WORKDIR } else { path }.into())
}

/// A private directory, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(path: PathBuf) -> Result<Self> {
        DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .with_context(|| format!("cannot create {}", path.display()))?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// ---------------------------------------------------------------------------
// new
// ---------------------------------------------------------------------------

/// Writes the template next to `path` and renames it into place, so a task appears
/// complete or not at all, and nothing is overwritten.
fn scaffold(
    path: &Path,
    template: Template,
    tags: &[String],
    description: Option<&str>,
) -> Result<Value> {
    let target = std::path::absolute(path)?;
    let id = target
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|id| is_task_id(id))
        .with_context(|| {
            format!(
                "`{}` must end in a task name of letters, digits, `-`, `_`, or `.`",
                path.display()
            )
        })?;
    let parent = target.parent().context("a task needs a parent directory")?;
    fs::create_dir_all(parent).with_context(|| format!("cannot create {}", parent.display()))?;

    let staging = format!(".{id}.{}", uuid::Uuid::now_v7().simple());
    let staging = Scratch::new(parent.join(staging))?;
    let mut files = vec!["task.toml"];
    write(
        &staging.0,
        "task.toml",
        &manifest(template, tags, description),
    )?;
    for (name, text) in template.files() {
        write(&staging.0, name, text)?;
        files.push(name);
    }
    fs::set_permissions(&staging.0, fs::Permissions::from_mode(0o755))?;
    // Succeeds over an empty directory only.
    fs::rename(&staging.0, &target).with_context(|| {
        format!(
            "cannot create {}: it must not exist yet, or be empty",
            path.display()
        )
    })?;

    let validation = validate_task(&target);
    ensure!(
        validation.valid,
        "the template is broken: {:?}",
        validation.errors
    );
    files.sort_unstable();
    Ok(json!({
        "id": id,
        "path": target,
        "template": template.name(),
        "files": files,
        "validation": validation,
    }))
}

/// Discovery skips hidden directories, and selectors give `@`, `*`, and others a meaning.
fn is_task_id(id: &str) -> bool {
    id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn write(root: &Path, name: &str, text: &str) -> Result<()> {
    let path = root.join(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, text).with_context(|| format!("cannot write {}", path.display()))?;
    if name.ends_with(".sh") {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

fn manifest(template: Template, tags: &[String], description: Option<&str>) -> String {
    let tags: Vec<_> = tags
        .iter()
        .map(|tag| tag.trim())
        .filter(|tag| !tag.is_empty())
        .collect();
    let tags = if tags.is_empty() {
        template.tags().to_vec()
    } else {
        tags
    };
    let tags = toml::Value::from(tags);
    let description = toml::Value::from(description.unwrap_or(template.description()));
    format!(
        "schema_version = \"1.4\"\n\n[metadata]\ndescription = {description}\n\
         difficulty = \"easy\"\ntags = {tags}\n{}",
        template.settings()
    )
}

impl Template {
    fn name(self) -> &'static str {
        match self {
            Self::Harbor => "harbor",
            Self::Python => "python",
            Self::Rust => "rust",
            Self::Perf => "perf",
            Self::Git => "git",
        }
    }

    fn tags(self) -> &'static [&'static str] {
        match self {
            Self::Harbor => &["shell"],
            Self::Python => &["python"],
            Self::Rust => &["rust"],
            Self::Perf => &["python", "perf"],
            Self::Git => &["git"],
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Harbor => "Fix a script that ignores negative numbers.",
            Self::Python => "Fix an interval merger that mishandles nested and touching ranges.",
            Self::Rust => "Drop repeated lines wherever they occur, not only next to each other.",
            Self::Perf => "Make a quadratic pair counter at least 10x faster.",
            Self::Git => "Rebase a conflicting branch without losing either side.",
        }
    }

    /// `task.toml` after `[metadata]`.
    fn settings(self) -> &'static str {
        match self {
            Self::Harbor => HARBOR_TOML,
            Self::Python => PYTHON_TOML,
            Self::Rust => RUST_TOML,
            Self::Perf => PERF_TOML,
            Self::Git => GIT_TOML,
        }
    }

    fn files(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Harbor => HARBOR,
            Self::Python => PYTHON,
            Self::Rust => RUST,
            Self::Perf => PERF,
            Self::Git => GIT,
        }
    }
}

// Every template passes `tb task check` as written, on local-ns and docker.

const PYTHON_DOCKERFILE: &str = "\
FROM python:3.12-slim
WORKDIR /workspace
COPY workspace/ ./
";

const PYTHON_TEST: &str = "\
#!/usr/bin/env bash
# Starts in the workspace. Exits 0 for any verdict; other codes mean the verifier broke.
exec python3 -I /tests/verify.py
";

const HARBOR_TOML: &str = r#"
[agent]
timeout_sec = 600

[verifier]
timeout_sec = 60

[environment]
network_mode = "no-network"
workdir = "/workspace"
cpus = 1
memory_mb = 1024
"#;

const HARBOR: &[(&str, &str)] = &[
    (
        "instruction.md",
        "\
`sum.sh` reads one integer per line from standard input and prints their sum. It gives
wrong totals when some of the numbers are negative.

Fix `sum.sh`. Empty input must print `0`.
",
    ),
    (
        "environment/Dockerfile",
        "\
FROM debian:bookworm-slim
WORKDIR /workspace
COPY workspace/ ./
",
    ),
    (
        "environment/workspace/sum.sh",
        r#"#!/usr/bin/env bash
awk '/^[0-9]+$/ { total += $1 } END { print total + 0 }'
"#,
    ),
    (
        "solution/solve.sh",
        r#"#!/usr/bin/env bash
set -euo pipefail
cat >sum.sh <<'EOF'
#!/usr/bin/env bash
awk '/^-?[0-9]+$/ { total += $1 } END { print total + 0 }'
EOF
"#,
    ),
    (
        "tests/test.sh",
        r#"#!/usr/bin/env bash
# Starts in the workspace. Exits 0 for any verdict; other codes mean the verifier broke.
set -u
out=${TB_REWARD_DIR:-/logs/verifier}
mkdir -p "$out"

reward=1
check() {
    local got
    got=$(printf "$1" | timeout 10 bash ./sum.sh)
    if [ "$got" != "$2" ]; then
        echo "input '$1': expected $2, got $got"
        reward=0
    fi
}
check '1\n2\n' 3
check '5\n-7\n' -2
check '' 0

echo "{\"reward\": $reward}" >"$out/reward.json"
"#,
    ),
];

const PYTHON_TOML: &str = r#"
[agent]
timeout_sec = 600

[verifier]
timeout_sec = 60

[environment]
network_mode = "no-network"
workdir = "/workspace"
cpus = 1
memory_mb = 1024

[local_ns]
requires = ["python3"]

# Each mutant is applied on top of the oracle, and its gate must catch it.
[mutants.nested_shrinks]
description = "A nested range cuts off the range around it."
file = "intervals.py"
old = "max(merged[-1][1], end)"
new = "end"
gate = "nested"

[mutants.touching_split]
description = "Ranges that share an endpoint stay apart."
file = "intervals.py"
old = "start <= merged[-1][1]"
new = "start < merged[-1][1]"
gate = "touching"
"#;

const PYTHON: &[(&str, &str)] = &[
    (
        "instruction.md",
        "\
`python3 intervals.py` reads a JSON list of `[start, end]` integer pairs from standard
input and prints the merged ranges as JSON, sorted by start. Some inputs give wrong output.

Fix `intervals.py`. Ranges that overlap, nest, or share an endpoint become one range.
",
    ),
    ("environment/Dockerfile", PYTHON_DOCKERFILE),
    (
        "environment/workspace/intervals.py",
        r#"import json
import sys


def merge(ranges):
    merged = []
    for start, end in ranges:
        if merged and start < merged[-1][1]:
            merged[-1][1] = end
        else:
            merged.append([start, end])
    return merged


if __name__ == "__main__":
    print(json.dumps(merge(json.load(sys.stdin))))
"#,
    ),
    (
        "solution/solve.sh",
        r#"#!/usr/bin/env bash
set -euo pipefail
cp "$(dirname "$0")/intervals.py" intervals.py
"#,
    ),
    (
        "solution/intervals.py",
        r#"import json
import sys


def merge(ranges):
    merged = []
    for start, end in sorted(ranges):
        if merged and start <= merged[-1][1]:
            merged[-1][1] = max(merged[-1][1], end)
        else:
            merged.append([start, end])
    return merged


if __name__ == "__main__":
    print(json.dumps(merge(json.load(sys.stdin))))
"#,
    ),
    ("tests/test.sh", PYTHON_TEST),
    (
        "tests/verify.py",
        r#""""Runs the program as a child process, so that it cannot reach into the verifier."""

import json
import os
import pathlib
import subprocess
import sys

CASES = {
    "overlap": [([[1, 4], [3, 6], [9, 10]], [[1, 6], [9, 10]]), ([], [])],
    "nested": [([[1, 10], [2, 3], [12, 13]], [[1, 10], [12, 13]])],
    "touching": [([[1, 2], [2, 3], [5, 6]], [[1, 3], [5, 6]])],
    "unsorted": [([[8, 9], [1, 3], [2, 5]], [[1, 5], [8, 9]])],
}


def merged(ranges):
    try:
        done = subprocess.run(
            [sys.executable, "intervals.py"],
            input=json.dumps(ranges),
            capture_output=True,
            text=True,
            timeout=10,
            check=True,
        )
        return json.loads(done.stdout)
    except (subprocess.SubprocessError, ValueError) as error:
        return repr(error)


gates = {}
for name, cases in CASES.items():
    message = None
    for ranges, expected in cases:
        actual = merged(ranges)
        if actual != expected:
            message = f"{ranges}: expected {expected}, got {actual}"
            print(f"{name}: {message}")
    gates[name] = {"passed": message is None, "message": message}

out = pathlib.Path(os.environ.get("TB_REWARD_DIR", "/logs/verifier"))
out.mkdir(parents=True, exist_ok=True)
reward = float(all(gate["passed"] for gate in gates.values()))
(out / "reward.json").write_text(json.dumps({"reward": reward, "gates": gates}))
"#,
    ),
];

const RUST_TOML: &str = r#"
[agent]
timeout_sec = 900

[verifier]
timeout_sec = 180

[environment]
network_mode = "no-network"
workdir = "/workspace"
cpus = 2
memory_mb = 2048

# local-ns only sees system-wide toolchains, not ones in ~/.cargo.
[local_ns]
requires = ["cargo", "cc"]

# Each mutant is applied on top of the oracle, and its gate must catch it.
[mutants.folds_case]
description = "Lines that differ in case count as repeats."
file = "src/main.rs"
old = "line.clone()"
new = "line.to_lowercase()"
gate = "case"

[mutants.ignores_indent]
description = "Lines that differ in indentation count as repeats."
file = "src/main.rs"
old = "line.clone()"
new = "line.trim().to_owned()"
gate = "indent"
"#;

const RUST: &[(&str, &str)] = &[
    (
        "instruction.md",
        "\
The `dedupe` program copies standard input to standard output without repeated lines. It
only notices a repeat when it directly follows the original.

Fix `src/main.rs` so that every line is printed once, where it first occurs. Lines are equal
only when they match exactly. Add no dependencies, and keep the binary's name.
",
    ),
    (
        "environment/Dockerfile",
        "\
FROM rust:1-slim-bookworm
WORKDIR /workspace
COPY workspace/ ./
",
    ),
    (
        "environment/workspace/Cargo.toml",
        r#"[package]
name = "dedupe"
version = "0.1.0"
edition = "2021"

# Keeps cargo from joining a workspace further up.
[workspace]
"#,
    ),
    (
        "environment/workspace/src/main.rs",
        r#"use std::io::{self, BufRead, Write};

fn main() -> io::Result<()> {
    let mut previous = None;
    let mut out = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let line = line?;
        if previous.as_ref() != Some(&line) {
            writeln!(out, "{line}")?;
        }
        previous = Some(line);
    }
    Ok(())
}
"#,
    ),
    (
        "solution/solve.sh",
        r#"#!/usr/bin/env bash
set -euo pipefail
cp "$(dirname "$0")/main.rs" src/main.rs
"#,
    ),
    (
        "solution/main.rs",
        r#"use std::collections::HashSet;
use std::io::{self, BufRead, Write};

fn main() -> io::Result<()> {
    let mut seen = HashSet::new();
    let mut out = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let line = line?;
        if seen.insert(line.clone()) {
            writeln!(out, "{line}")?;
        }
    }
    Ok(())
}
"#,
    ),
    (
        "tests/test.sh",
        r#"#!/usr/bin/env bash
# Starts in the workspace. Exits 0 for any verdict; other codes mean the verifier broke.
set -u
out=${TB_REWARD_DIR:-/logs/verifier}
mkdir -p "$out"

reward=1
gates=
gate() {
    local name=$1 passed=true
    shift
    if ! "$@"; then
        echo "gate $name failed"
        passed=false
        reward=0
    fi
    gates+="${gates:+, }\"$name\": {\"passed\": $passed}"
}

target=$(mktemp -d)
build() { CARGO_TARGET_DIR=$target cargo build --quiet --offline; }
dedupes() { [ "$(printf "$1" | timeout 10 "$target/debug/dedupe")" = "$(printf "$2")" ]; }

gate build build
gate repeats dedupes 'b\na\nb\na\nc\n' 'b\na\nc\n'
gate case dedupes 'x\nX\nx\n' 'x\nX\n'
gate indent dedupes 'x\n  x\nx\n' 'x\n  x\n'

echo "{\"reward\": $reward, \"gates\": {$gates}}" >"$out/reward.json"
"#,
    ),
];

const PERF_TOML: &str = r#"
[agent]
timeout_sec = 900

[verifier]
timeout_sec = 120

[environment]
network_mode = "no-network"
workdir = "/workspace"
cpus = 1
memory_mb = 1024

[local_ns]
requires = ["python3"]

# Checked against `metrics` in reward.json. Measuring against a baseline in the same run
# keeps the threshold meaningful on slower machines.
[perf_gates.speedup]
op = "gte"
threshold = 10.0
unit = "x"

# Cover both ways to fail: fast but wrong, and correct but slow.
[mutants.drops_duplicates]
description = "Fast but wrong: equal numbers are counted once."
file = "pairs.py"
old = "seen[number] += 1"
new = "seen[number] = 1"
gate = "exact"

[mutants.scans_seen]
description = "Correct but slow: every number is compared with all earlier ones."
file = "pairs.py"
old = "total += seen[target - number]"
new = "total += sum(n for other, n in seen.items() if other == target - number)"
gate = "speedup"
"#;

const PERF: &[(&str, &str)] = &[
    (
        "instruction.md",
        "\
`python3 pairs.py` reads integers from standard input: a target, then a list of numbers. It
prints how many pairs of list positions hold numbers that add up to the target.

Use at most 10% of the original CPU time on a list of 6000 numbers, with the same output. Use only
the standard library.
",
    ),
    ("environment/Dockerfile", PYTHON_DOCKERFILE),
    ("environment/workspace/pairs.py", PERF_BASELINE),
    (
        "solution/solve.sh",
        r#"#!/usr/bin/env bash
set -euo pipefail
cp "$(dirname "$0")/pairs.py" pairs.py
"#,
    ),
    (
        "solution/pairs.py",
        r#"import sys
from collections import Counter

target, *numbers = map(int, sys.stdin.read().split())
seen = Counter()
total = 0
for number in numbers:
    total += seen[target - number]
    seen[number] += 1
print(total)
"#,
    ),
    ("tests/test.sh", PYTHON_TEST),
    ("tests/baseline.py", PERF_BASELINE),
    (
        "tests/verify.py",
        r#""""Compares the program with the original on inputs the agent has not seen."""

import json
import os
import pathlib
import random
import resource
import subprocess
import sys

BASELINE = pathlib.Path(__file__).with_name("baseline.py")
CANDIDATE = pathlib.Path("pairs.py")


def cpu_seconds():
    # Parallel audits can deschedule the baseline for longer than the speedup gate.
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return usage.ru_utime + usage.ru_stime


def run(program, data):
    """Returns the output, or None if the program failed, and the seconds it took."""
    started = cpu_seconds()
    try:
        done = subprocess.run(
            [sys.executable, program],
            input=data,
            capture_output=True,
            text=True,
            timeout=20,
            check=True,
        )
        output = done.stdout.strip()
    except (subprocess.SubprocessError, ValueError) as error:
        print(error)
        output = None
    return output, max(cpu_seconds() - started, 1e-6)


def numbers(count, limit):
    values = [random.randrange(-limit, limit) for _ in range(count)]
    return " ".join(map(str, [random.randrange(limit), *values]))


# Small ranges are full of duplicates. The large input is for timing.
small = [numbers(count, limit) for count in (0, 1, 50, 300) for limit in (1, 5, 40)]
large = numbers(6000, 50_000)

exact = all(run(CANDIDATE, data)[0] == run(BASELINE, data)[0] for data in small)
expected, baseline_seconds = run(BASELINE, large)
assert expected is not None, "the baseline failed"
runs = [run(CANDIDATE, large) for _ in range(3)]
exact = exact and all(output == expected for output, _ in runs)
seconds = min(elapsed for _, elapsed in runs)
speedup = baseline_seconds / seconds
print(f"baseline {baseline_seconds:.3f}s, candidate {seconds:.3f}s, {speedup:.1f}x")

out = pathlib.Path(os.environ.get("TB_REWARD_DIR", "/logs/verifier"))
out.mkdir(parents=True, exist_ok=True)
result = {
    "reward": float(exact),
    "gates": {"exact": {"passed": exact}},
    "metrics": {"speedup": speedup, "seconds": seconds},
}
(out / "reward.json").write_text(json.dumps(result))
"#,
    ),
];

const PERF_BASELINE: &str = r#"import sys

target, *numbers = map(int, sys.stdin.read().split())
total = 0
for i in range(len(numbers)):
    for j in range(i):
        if numbers[i] + numbers[j] == target:
            total += 1
print(total)
"#;

const GIT_TOML: &str = r#"
[agent]
timeout_sec = 600

[verifier]
timeout_sec = 60

[environment]
network_mode = "no-network"
workdir = "/workspace"
cpus = 1
memory_mb = 1024

# A repository inside a repository does not survive a commit, so both the Dockerfile and
# this setup build the history from a script.
[local_ns]
requires = ["git"]
setup = ["sh .setup/init.sh && rm -rf .setup"]

# Each mutant is applied on top of the oracle, and its gate must catch it.
[mutants.squashed]
description = "The branch's commits are folded into one."
script = "mutants/squashed.sh"
gate = "commits"

[mutants.reverts_main]
description = "The conflict is resolved by undoing main's change."
script = "mutants/reverts_main.sh"
gate = "content"
"#;

const GIT: &[(&str, &str)] = &[
    (
        "instruction.md",
        "\
This repository has a `feature` branch that conflicts with `main`.

Rebase `feature` onto `main`. Keep the changes from both branches, keep each commit on
`feature` with its message, and leave `main` as it is.
",
    ),
    (
        "environment/Dockerfile",
        "\
FROM debian:bookworm-slim
RUN apt-get update \\
    && apt-get install -y --no-install-recommends git \\
    && rm -rf /var/lib/apt/lists/*
WORKDIR /workspace
COPY workspace/ ./
RUN sh .setup/init.sh && rm -rf .setup
",
    ),
    (
        "environment/workspace/.setup/init.sh",
        r#"#!/bin/sh
set -eu
git init -q -b main
git config user.name Dev
git config user.email dev@example.com

printf 'timeout=10\nretries=1\n' >app.conf
git add app.conf
git commit -q -m 'Initial config'

git checkout -q -b feature
printf 'timeout=10\nretries=3\n' >app.conf
git commit -q -a -m 'Raise retries'
printf 'ttl=60\n' >cache.conf
git add cache.conf
git commit -q -m 'Add cache'

git checkout -q main
printf 'timeout=30\nretries=1\n' >app.conf
git commit -q -a -m 'Raise timeout'
"#,
    ),
    (
        "solution/solve.sh",
        r#"#!/usr/bin/env bash
set -euo pipefail
git checkout -q feature
if ! git rebase main; then
    printf 'timeout=30\nretries=3\n' >app.conf
    git add app.conf
    GIT_EDITOR=true git rebase --continue
fi
"#,
    ),
    (
        "mutants/squashed.sh",
        "\
set -eu
git reset -q --soft main
git commit -q -m 'Raise retries'
",
    ),
    (
        "mutants/reverts_main.sh",
        r"set -eu
printf 'timeout=10\nretries=3\n' >app.conf
git commit -q -a --amend --no-edit
",
    ),
    (
        "tests/test.sh",
        r#"#!/usr/bin/env bash
# Starts in the workspace. Exits 0 for any verdict; other codes mean the verifier broke.
set -u
out=${TB_REWARD_DIR:-/logs/verifier}
mkdir -p "$out"

reward=1
gates=
gate() {
    local name=$1 passed=true
    shift
    if ! "$@"; then
        echo "gate $name failed"
        passed=false
        reward=0
    fi
    gates+="${gates:+, }\"$name\": {\"passed\": $passed}"
}

# Inspect a clone: the agent controls the config and hooks of its own repository.
HOME=$(mktemp -d)
export HOME
git config --global --add safe.directory '*'
git clone -q --bare . "$HOME/repo.git"
repo() { git -C "$HOME/repo.git" "$@"; }

main_untouched() { [ "$(repo log --format=%s main)" = $'Raise timeout\nInitial config' ]; }
linear() {
    local main
    main=$(repo rev-parse -q --verify refs/heads/main) || return
    [ "$(repo merge-base main feature)" = "$main" ] &&
        [ -z "$(repo rev-list --merges main..feature)" ]
}
commits() {
    [ "$(repo log --reverse --format=%s main..feature)" = $'Raise retries\nAdd cache' ]
}
content() {
    [ "$(repo show feature:app.conf)" = $'timeout=30\nretries=3' ] &&
        [ "$(repo show feature:cache.conf)" = 'ttl=60' ]
}

gate main_untouched main_untouched
gate linear linear
gate commits commits
gate content content

echo "{\"reward\": $reward, \"gates\": {$gates}}" >"$out/reward.json"
"#,
    ),
];

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        task: Task,
    }

    fn parse(args: &[&str]) -> Result<Task, clap::Error> {
        Cli::try_parse_from([&["tb"], args].concat()).map(|cli| cli.task)
    }

    fn create(root: &Path, template: Template) -> TaskSpec {
        let path = root.join(template.name());
        scaffold(&path, template, &[], None).unwrap();
        TaskSpec::load(&path).unwrap()
    }

    #[test]
    fn parses_documented_commands() {
        let Task::New { tags, template, .. } =
            parse(&["new", "a/b", "--tags", "systems,rust"]).unwrap()
        else {
            panic!("expected new");
        };
        assert_eq!(tags, ["systems", "rust"]);
        assert_eq!(template, Template::Harbor);

        let Task::Check { selectors, .. } = parse(&["check"]).unwrap() else {
            panic!("expected check");
        };
        assert_eq!(selectors, ["."]);

        let Task::Shell { command, .. } =
            parse(&["shell", "t", "--engine", "docker", "--", "ls", "--json"]).unwrap()
        else {
            panic!("expected shell");
        };
        assert_eq!(command, ["ls", "--json"]);

        assert!(parse(&["check", "t", "--lint-only"]).is_ok());
        assert!(parse(&["check", "t", "--mutants"]).is_ok());

        for bad in [
            &["check", "--jobs", "0"][..],
            &["check", "--lint-only", "--mutants"],
            &["shell", "t", "--engine", "modal"],
            &["new", "t", "--template", "cobol"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn templates_are_clean_and_never_overwrite() {
        let temp = tempfile::tempdir().unwrap();
        for template in Template::value_variants() {
            let task = create(temp.path(), *template);
            let validation = task.validate();
            assert!(validation.valid, "{:?}", validation.errors);
            assert!(validation.warnings.is_empty(), "{:?}", validation.warnings);
            for engine in [EngineKind::LocalNs, EngineKind::Docker] {
                assert!(validation.supported_engines.contains(&engine));
            }
            assert!(scaffold(&task.path, *template, &[], None).is_err());
        }
        // Staging directories are gone.
        let left = fs::read_dir(temp.path()).unwrap().count();
        assert_eq!(left, Template::value_variants().len());

        for bad in [".hidden", "@suite", "a b", ".."] {
            let path = temp.path().join(bad);
            assert!(
                scaffold(&path, Template::Harbor, &[], None).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn metadata_is_escaped() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("quoted");
        let description = "say \"hi\"\n[agent]\ntimeout_sec = 1";
        let tags = ["a\"b".to_owned(), " c ".to_owned(), String::new()];
        scaffold(&path, Template::Python, &tags, Some(description)).unwrap();
        let task = TaskSpec::load(&path).unwrap();
        assert_eq!(task.description, description);
        assert_eq!(task.tags, ["a\"b", "c"]);
        assert_eq!(task.config.agent.timeout_sec, Some(600.0));
    }

    #[test]
    fn broken_tasks_are_reported_as_failures() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("broken");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("task.toml"), "agent = 3").unwrap();
        let error = TaskSpec::load(&path).unwrap_err();
        let checked = Checked::unloadable(error);
        assert!(!checked.passed);
        assert_eq!(checked.result.task_id, "broken");
        assert!(!checked.result.validation.errors.is_empty());
    }

    /// Needs user namespaces, like the engine's own tests.
    #[tokio::test]
    async fn templates_pass_their_own_audit() {
        let temp = tempfile::tempdir().unwrap();
        let mut selectors = Vec::new();
        for template in Template::value_variants() {
            let task = create(temp.path(), *template);
            if missing_program(&task).is_none() {
                selectors.push(task.path.display().to_string());
            }
        }
        let expected = selectors.len();
        let checked = check(
            selectors,
            DiscoverOptions::default(),
            Some("local-ns"),
            None,
            false,
            true,
        )
        .await
        .unwrap();
        assert_eq!(checked.len(), expected);
        for task in &checked {
            let report = serde_json::to_string_pretty(task).unwrap();
            assert!(task.passed, "{report}");
            assert_eq!(task.result.oracle_reward, Some(1.0));
            assert_eq!(task.result.noop_reward, Some(0.0));
        }
    }

    #[tokio::test]
    async fn shell_runs_commands() {
        let temp = tempfile::tempdir().unwrap();
        let task = create(temp.path(), Template::Harbor);
        let script = "bash /tests/test.sh; cat /logs/verifier/reward.json; exit 7";
        let command = ["sh", "-c", script].map(String::from).to_vec();
        let (value, code) = shell(task, Some("local-ns"), true, command).await.unwrap();
        assert_eq!(code, 7);
        assert_eq!(value["stdout"], "{\"reward\": 1}\n", "{value}");
    }
}
