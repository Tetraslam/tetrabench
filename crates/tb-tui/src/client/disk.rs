//! Reads run directories without a daemon.
use super::{Data, MAX_RUNS, Trace, push_error, summarize};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, FixedOffset};
use std::{cmp::Reverse, fs, io, path::Path};
use tb_core::{
    AtifTrajectory, DiscoverOptions, RunLayout, RunRecord, discover_tasks_lenient, read_json,
};

pub(super) fn load(runs_dir: &Path) -> Data {
    let mut data = Data::default();
    let mut broken = Broken::default();
    match runs(runs_dir, &mut broken) {
        Ok(mut runs) => {
            runs.sort_by_cached_key(|(_, run)| Reverse((started(run), run.run_id.clone())));
            runs.truncate(MAX_RUNS);
            for (layout, run) in runs {
                let mut trials = vec![];
                match layout.trials() {
                    Ok(layouts) => {
                        for trial in layouts {
                            // Logs are streamed here before the first record is written.
                            if !trial.trial_json().exists() {
                                continue;
                            }
                            match trial.read_record() {
                                Ok(record) => trials.push(record),
                                Err(error) => broken.add(error),
                            }
                        }
                    }
                    Err(error) => broken.add(error),
                }
                data.runs.push(summarize(&run, &trials));
                data.trials.insert(run.run_id, trials);
            }
        }
        Err(error) => push_error(&mut data.error, format!("{}: {error}", runs_dir.display())),
    }
    if let Some(first) = broken.first {
        push_error(
            &mut data.error,
            format!("{} unreadable run records, first: {first}", broken.count),
        );
    }

    let config = match tb_core::TbConfig::load(std::env::current_dir().ok().as_deref()) {
        Ok(config) => config,
        Err(e) => {
            push_error(&mut data.error, format!("config: {e}"));
            return data;
        }
    };
    let opts = DiscoverOptions::from_config(&config, None);
    data.suite_names = tb_core::discover_suites(&opts)
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.name)
        .collect();
    match discover_tasks_lenient::<&str>(&[], &opts) {
        Ok(found) => {
            data.set_tasks(found.tasks);
            if let Some(first) = found.errors.first() {
                push_error(
                    &mut data.error,
                    format!("{} unreadable tasks, first: {first}", found.errors.len()),
                );
            }
        }
        Err(error) => push_error(&mut data.error, format!("tasks: {error}")),
    }
    data
}

#[derive(Default)]
struct Broken {
    count: usize,
    first: Option<String>,
}

impl Broken {
    fn add(&mut self, error: impl ToString) {
        self.count += 1;
        self.first.get_or_insert_with(|| error.to_string());
    }
}

fn runs(dir: &Path, broken: &mut Broken) -> io::Result<Vec<(RunLayout, RunRecord)>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        // Nothing has been run yet.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
        Err(error) => return Err(error),
    };
    let mut runs = vec![];
    for entry in entries {
        let name = entry?.file_name();
        let Some(layout) = name.to_str().and_then(|id| RunLayout::new(dir, id).ok()) else {
            continue;
        };
        if !layout.run_json().exists() {
            continue;
        }
        match layout.read_run() {
            // Lookups by ID go through the directory name.
            Ok(run) if run.run_id != layout.run_id() => broken.add(format!(
                "{} contains run {}",
                layout.dir().display(),
                run.run_id
            )),
            Ok(run) => runs.push((layout, run)),
            Err(error) => broken.add(error),
        }
    }
    Ok(runs)
}

fn started(run: &RunRecord) -> Option<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(run.started_at.as_deref()?).ok()
}

pub(super) fn trace(runs_dir: &Path, run_id: &str, trial_id: &str) -> Result<Trace> {
    let trial = RunLayout::new(runs_dir, run_id)?.trial(trial_id)?;
    ensure!(
        trial.dir().is_dir(),
        "no trial at {}",
        trial.dir().display()
    );
    // Both files are absent until the agent phase ends.
    let path = trial.trajectory_json();
    let steps = if path.exists() {
        read_json::<AtifTrajectory>(&path)?.steps
    } else {
        vec![]
    };
    let path = trial.diff_patch();
    let diff = match fs::read(&path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    Ok(Trace {
        steps,
        diff,
        agent_log: log_tail(&trial.agent_log()).unwrap_or_default(),
        verifier_log: log_tail(&trial.verifier_log()).unwrap_or_default(),
    })
}

/// Match the daemon's 200-line snapshot, bounding pathological single-line logs.
fn log_tail(path: &Path) -> io::Result<String> {
    use io::{Read, Seek, SeekFrom};
    const LIMIT: u64 = 256 * 1024;
    if !path.symlink_metadata()?.is_file() {
        return Ok(String::new());
    }
    let mut file = fs::File::open(path)?;
    let start = file.metadata()?.len().saturating_sub(LIMIT);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(LIMIT).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<_> = text.lines().rev().take(200).collect();
    lines.reverse();
    Ok(lines.join("\n"))
}

#[cfg(test)]
#[test]
fn log_snapshot_keeps_latest_lines_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.log");
    fs::write(
        &path,
        (0..205).map(|i| format!("{i}\n")).collect::<String>(),
    )
    .unwrap();
    let log = log_tail(&path).unwrap();
    assert_eq!(log.lines().count(), 200);
    assert!(log.starts_with("5\n6\n") && log.ends_with("204"));
}
