//! Finds runs and trials by ID, unique ID prefix or path, and loads them from the daemon or disk.
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, de::DeserializeOwned};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap},
    fs, io,
    path::Path,
};
use tb_core::{
    AtifStep, AtifTrajectory, LogStream, RunDetail, RunLayout, RunRecord, RunSummary, RunsQuery,
    TrajectoryResponse, TrialDetail, TrialLayout, TrialRecord, TrialStatus, read_json,
    read_trials_parquet,
};
use urlencoding::encode;

const PAGE: usize = 1000;

/// A run or trial named on the command line.
#[derive(Debug)]
pub(super) struct Found<L> {
    pub id: String,
    /// Where it is on disk, if it is there.
    pub local: Option<L>,
    /// Named by path, so the daemon is not consulted.
    by_path: bool,
}

pub(super) type Run = Found<RunLayout>;
pub(super) type Trial = Found<TrialLayout>;

impl<L> Found<L> {
    fn new(id: String, local: Option<L>, by_path: bool) -> Self {
        Self { id, local, by_path }
    }

    /// Asks the daemon first and falls back to files, which also covers runs it has not indexed.
    async fn load<T>(
        &self,
        ctx: &crate::Context,
        path: &str,
        read: impl FnOnce(&L) -> Result<T>,
    ) -> Result<T>
    where
        T: DeserializeOwned,
    {
        let remote = if self.by_path {
            None
        } else {
            match ctx.daemon().await {
                Some(daemon) => Some(get(daemon, path).await),
                None => None,
            }
        };
        match (remote, &self.local) {
            (Some(Ok(value)), _) => Ok(value),
            (_, Some(local)) => read(local),
            (Some(Err(error)), None) => Err(error),
            (None, None) => bail!("{} is not on disk and tbd is not running", self.id),
        }
    }
}

pub(super) async fn get<T: DeserializeOwned>(daemon: &crate::Daemon, path: &str) -> Result<T> {
    let value = daemon.get(path).await?;
    serde_json::from_value(value).with_context(|| format!("unexpected response from {path}"))
}

// ---------------------------------------------------------------------------
// Lookup
// ---------------------------------------------------------------------------

fn split(dir: &Path) -> Option<(&Path, &str)> {
    Some((dir.parent()?, dir.file_name()?.to_str()?))
}

/// Every run directory under `runs_dir`, in no particular order.
pub(super) fn layouts(runs_dir: &Path) -> Result<Vec<RunLayout>> {
    let entries = match fs::read_dir(runs_dir) {
        Ok(entries) => entries,
        // Nothing has been run yet.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
        Err(error) => return Err(error).with_context(|| format!("read {}", runs_dir.display())),
    };
    let mut found = vec![];
    for entry in entries {
        let name = entry?.file_name();
        if let Some(layout) = name
            .to_str()
            .and_then(|id| RunLayout::new(runs_dir, id).ok())
            && layout.run_json().is_file()
        {
            found.push(layout);
        }
    }
    Ok(found)
}

fn only<T>(mut matches: Vec<T>, kind: &str, prefix: &str) -> Result<Option<T>> {
    ensure!(
        matches.len() < 2,
        "{prefix} matches {} {kind}s, use more of the ID",
        matches.len()
    );
    Ok(matches.pop())
}

pub(super) fn local_run(runs_dir: &Path, name: &str) -> Result<Option<Run>> {
    ensure!(!name.is_empty(), "empty run ID");
    if let Ok(layout) = RunLayout::new(runs_dir, name)
        && layout.run_json().is_file()
    {
        return Ok(Some(Run::new(name.into(), Some(layout), false)));
    }
    let path = Path::new(name);
    if path.join("run.json").is_file() {
        let dir = path.canonicalize()?;
        let (root, id) = split(&dir).with_context(|| format!("not a run directory: {name}"))?;
        return Ok(Some(Run::new(
            id.into(),
            Some(RunLayout::new(root, id)?),
            true,
        )));
    }
    let matches = layouts(runs_dir)?
        .into_iter()
        .filter(|layout| layout.run_id().starts_with(name))
        .collect();
    Ok(only(matches, "run", name)?
        .map(|layout: RunLayout| Run::new(layout.run_id().to_owned(), Some(layout), false)))
}

pub(super) async fn find_run(ctx: &crate::Context, name: &str) -> Result<Run> {
    if let Some(run) = local_run(&ctx.runs_dir, name)? {
        return Ok(run);
    }
    ensure!(
        ctx.daemon().await.is_some(),
        "no run {name} in {}",
        ctx.runs_dir.display()
    );
    Ok(Run::new(name.into(), None, false))
}

pub(super) fn local_trial(runs_dir: &Path, name: &str) -> Result<Option<Trial>> {
    ensure!(!name.is_empty(), "empty trial ID");
    let path = Path::new(name);
    if path.join("trial.json").is_file() {
        let dir = path.canonicalize()?;
        let layout = split(&dir)
            .filter(|(trials, _)| trials.ends_with("trials"))
            .and_then(|(trials, id)| Some((split(trials.parent()?)?, id)))
            .map(|((root, run), id)| RunLayout::new(root, run)?.trial(id))
            .with_context(|| format!("{name} is not inside <run>/trials/"))??;
        return Ok(Some(Trial::on_disk(layout)));
    }
    let runs = layouts(runs_dir)?;
    for run in &runs {
        if let Ok(trial) = run.trial(name)
            && trial.dir().is_dir()
        {
            return Ok(Some(Trial::new(name.into(), Some(trial), false)));
        }
    }
    let mut matches = vec![];
    for run in &runs {
        let trials = run.trials()?;
        matches.extend(
            trials
                .into_iter()
                .filter(|t| t.trial_id().starts_with(name)),
        );
    }
    Ok(only(matches, "trial", name)?
        .map(|trial: TrialLayout| Trial::new(trial.trial_id().to_owned(), Some(trial), false)))
}

pub(super) async fn find_trial(ctx: &crate::Context, name: &str) -> Result<Trial> {
    if let Some(trial) = local_trial(&ctx.runs_dir, name)? {
        return Ok(trial);
    }
    ensure!(
        ctx.daemon().await.is_some(),
        "no trial {name} in {}",
        ctx.runs_dir.display()
    );
    Ok(Trial::new(name.into(), None, false))
}

// ---------------------------------------------------------------------------
// Runs
// ---------------------------------------------------------------------------

impl Run {
    pub(super) async fn record(&self, ctx: &crate::Context) -> Result<RunRecord> {
        let path = format!("/api/runs/{}", encode(&self.id));
        let detail = self.load(ctx, &path, |layout| {
            Ok(RunDetail {
                run: layout.read_run()?,
                ..Default::default()
            })
        });
        Ok(detail.await?.run)
    }

    pub(super) async fn trials(&self, ctx: &crate::Context) -> Result<Vec<TrialRecord>> {
        let path = format!("/api/runs/{}/trials", encode(&self.id));
        self.load(ctx, &path, read_trials).await
    }
}

/// Trial records on disk. A run synced without its trial directories still has the Parquet file.
pub(super) fn read_trials(layout: &RunLayout) -> Result<Vec<TrialRecord>> {
    let mut trials = vec![];
    let mut broken = vec![];
    for trial in layout.trials()? {
        // Logs are streamed here before the first record is written.
        if !trial.trial_json().exists() {
            continue;
        }
        match trial.read_record() {
            Ok(record) => trials.push(record),
            Err(error) => broken.push(error),
        }
    }
    if let Some(first) = broken.first() {
        eprintln!(
            "warning: skipped {} unreadable trials, first: {first}",
            broken.len()
        );
    }
    if trials.is_empty() && broken.is_empty() && layout.results_parquet().is_file() {
        return read_trials_parquet(layout.results_parquet());
    }
    Ok(trials)
}

fn started(run: &RunRecord) -> Option<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(run.started_at.as_deref()?).ok()
}

/// Readable runs, newest first.
pub(super) fn read_runs(runs_dir: &Path) -> Result<Vec<(RunLayout, RunRecord)>> {
    let mut runs = vec![];
    for layout in layouts(runs_dir)? {
        match layout.read_run() {
            Ok(run) => runs.push((layout, run)),
            Err(error) => eprintln!("warning: skipped run: {error}"),
        }
    }
    runs.sort_by_cached_key(|(_, run)| Reverse((started(run), run.run_id.clone())));
    Ok(runs)
}

pub(super) fn list_runs(runs_dir: &Path, query: &RunsQuery) -> Result<Vec<RunSummary>> {
    let has = |values: &[String], wanted: &Option<String>| {
        wanted.as_ref().is_none_or(|wanted| values.contains(wanted))
    };
    read_runs(runs_dir)?
        .into_iter()
        .filter(|(_, run)| {
            query.status.is_none_or(|status| status == run.status)
                && has(&run.spec.tags, &query.tag)
                && has(&run.spec.models, &query.model)
                && has(&run.spec.harnesses, &query.harness)
                && query
                    .q
                    .as_ref()
                    .is_none_or(|q| run.run_id.contains(q) || run.spec.name.contains(q))
        })
        .take(query.limit.unwrap_or(usize::MAX))
        .map(|(layout, run)| summarize(&layout, &run))
        .collect()
}

/// The part of a `metrics.jsonl` row a summary needs.
#[derive(Deserialize)]
struct MetricsRow {
    trial_id: String,
    status: TrialStatus,
    cost_usd: f64,
}

fn summarize(layout: &RunLayout, run: &RunRecord) -> Result<RunSummary> {
    // One file instead of one per trial. Only finished runs have a row for everything.
    let mut rows: HashMap<String, (TrialStatus, f64)> = HashMap::new();
    if run.status.is_terminal()
        && let Ok(text) = fs::read(layout.metrics_jsonl())
    {
        // A retried trial replaces its earlier row. Torn lines are skipped.
        rows.extend(
            text.split(|&b| b == b'\n')
                .filter_map(|line| serde_json::from_slice::<MetricsRow>(line).ok())
                .map(|row| (row.trial_id, (row.status, row.cost_usd))),
        );
    }
    if rows.is_empty() {
        rows.extend(
            read_trials(layout)?
                .into_iter()
                .map(|t| (t.trial_id, (t.status, t.cost_usd))),
        );
    }
    // The matrix size counts trials that have not reached disk yet.
    let planned = run
        .spec
        .expand(&run.run_id)
        .map_or(0, |matrix| matrix.len());
    let count = |test: fn(TrialStatus) -> bool| rows.values().filter(|r| test(r.0)).count() as u64;
    Ok(RunSummary {
        run_id: run.run_id.clone(),
        name: if run.spec.name.is_empty() {
            run.run_id.clone()
        } else {
            run.spec.name.clone()
        },
        status: run.status,
        tags: run.spec.tags.clone(),
        started_at: run.started_at.clone(),
        ended_at: run.ended_at.clone(),
        total: planned.max(rows.len()) as u64,
        finished: count(TrialStatus::is_terminal),
        passed: count(|status| status == TrialStatus::Passed),
        cost_usd: rows.values().map(|row| row.1).sum(),
    })
}

// ---------------------------------------------------------------------------
// Trials
// ---------------------------------------------------------------------------

impl Trial {
    pub(super) fn on_disk(layout: TrialLayout) -> Self {
        Self::new(layout.trial_id().to_owned(), Some(layout), true)
    }

    fn path(&self, rest: &str) -> String {
        format!("/api/trials/{}{rest}", encode(&self.id))
    }

    pub(super) async fn detail(&self, ctx: &crate::Context) -> Result<TrialDetail> {
        self.load(ctx, &self.path(""), |layout| {
            let trial = layout.read_record()?;
            let diff = read_text(&layout.diff_patch())?;
            Ok(TrialDetail {
                cost_breakdown: BTreeMap::from([("agent".to_owned(), trial.cost_usd)]),
                diff_bytes: diff.as_ref().map(|diff| diff.len() as u64),
                files_changed: diff.as_ref().map(|diff| {
                    diff.lines()
                        .filter(|line| line.starts_with("diff --git "))
                        .count() as u64
                }),
                trial,
            })
        })
        .await
    }

    pub(super) async fn preamble(&self, ctx: &crate::Context) -> Result<Vec<AtifStep>> {
        let page = self
            .load(ctx, &self.path("/trajectory?offset=0&limit=2"), |layout| {
                let mut steps = read_steps(layout)?;
                steps.truncate(2);
                Ok(TrajectoryResponse {
                    steps,
                    next_offset: None,
                })
            })
            .await?;
        Ok(page.steps)
    }

    pub(super) async fn steps(&self, ctx: &crate::Context) -> Result<Vec<AtifStep>> {
        let mut steps = vec![];
        let mut offset = 0;
        loop {
            let path = self.path(&format!("/trajectory?offset={offset}&limit={PAGE}"));
            // Continue from disk if the daemon goes away between pages.
            let page = self.load(ctx, &path, |layout| {
                let mut steps = read_steps(layout)?;
                Ok(TrajectoryResponse {
                    steps: steps.split_off(offset.min(steps.len())),
                    next_offset: None,
                })
            });
            let page = page.await?;
            steps.extend(page.steps);
            match page.next_offset {
                Some(next) if next > offset => offset = next,
                _ => return Ok(steps),
            }
        }
    }

    pub(super) async fn diff(&self, ctx: &crate::Context) -> Result<String> {
        self.load(ctx, &self.path("/diff"), |layout| {
            Ok(read_text(&layout.diff_patch())?.unwrap_or_default())
        })
        .await
    }

    pub(super) async fn log(
        &self,
        ctx: &crate::Context,
        stream: LogStream,
        tail: Option<usize>,
    ) -> Result<String> {
        let name = match stream {
            LogStream::Agent => "agent",
            LogStream::Verifier => "verifier",
        };
        let mut path = self.path(&format!("/logs?stream={name}"));
        if let Some(tail) = tail {
            path += &format!("&tail={tail}");
        }
        self.load(ctx, &path, |layout| {
            let file = match stream {
                LogStream::Agent => layout.agent_log(),
                LogStream::Verifier => layout.verifier_log(),
            };
            let text = read_text(&file)?
                .ok_or_else(|| anyhow!("no {name} log for trial {}", layout.trial_id()))?;
            Ok(match tail {
                Some(lines) => last_lines(&text, lines).to_owned(),
                None => text,
            })
        })
        .await
    }
}

/// Steps recorded so far. The file is absent until the agent phase ends.
pub(super) fn read_steps(layout: &TrialLayout) -> Result<Vec<AtifStep>> {
    let path = layout.trajectory_json();
    if !path.exists() {
        return Ok(vec![]);
    }
    Ok(read_json::<AtifTrajectory>(&path)?.steps)
}

/// Lossy text of a file, or `None` if it does not exist.
pub(super) fn read_text(path: &Path) -> Result<Option<String>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

pub(super) fn last_lines(text: &str, lines: usize) -> &str {
    if lines == 0 {
        return "";
    }
    let body = text.strip_suffix('\n').unwrap_or(text);
    match body.rmatch_indices('\n').nth(lines - 1) {
        Some((at, _)) => &text[at + 1..],
        None => text,
    }
}
