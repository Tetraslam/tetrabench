//! Rebuild the search index from published records, including imported runs.
use crate::db::Db;
use anyhow::{Result, ensure};
use std::{
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    io::{Read, Seek, SeekFrom},
    os::unix::fs::MetadataExt,
    path::Path,
};
use tb_core::{
    AtifTrajectory, DiscoverOptions, RunLayout, RunStatus, TrialLayout, TrialStatus,
    discover_tasks_lenient, read_json,
};

pub fn index(db: &Db, root: &Path, discovery: &DiscoverOptions) -> Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && let Some(id) = entry.file_name().to_str()
            && let Err(error) = index_run(db, root, id)
        {
            tracing::warn!(run_id = id, %error, "could not index run");
        }
    }
    match discover_tasks_lenient::<String>(&[], discovery) {
        Ok(found) => {
            for task in found.tasks {
                db.index_task(&task)?;
            }
        }
        Err(error) => tracing::warn!(%error, "task discovery unavailable"),
    }
    Ok(())
}

fn index_run(db: &Db, root: &Path, id: &str) -> Result<()> {
    let layout = RunLayout::new(root, id)?;
    if !layout.run_json().symlink_metadata()?.is_file() {
        return Ok(());
    }
    ensure!(!layout.meta_json().is_symlink(), "invalid metadata");
    let mut run = layout.read_run()?;
    ensure!(run.run_id == id, "run ID mismatch");
    // An offline CLI can own a live RunWriter even when tbd just started.
    // Leave files untouched for resume's repair pass under the writer lock.
    let interrupted =
        !run.status.is_terminal() && run.spec.engine != "modal" && !writer_active(&layout)?;
    if interrupted {
        run.status = RunStatus::Failed;
    }
    ensure!(
        !layout.trials_dir().is_symlink(),
        "invalid trials directory"
    );
    let trials = layout.trials()?;
    // Interrupted runs must be reconsidered even if none of their files
    // changed: the metrics lock may have been released in the meantime.
    let fingerprint = if run.status.is_terminal() && !interrupted {
        let stamp = fingerprint(&layout, &trials)?;
        if db.fingerprint(id)?.as_ref() == Some(&stamp) {
            return Ok(());
        }
        Some(stamp)
    } else {
        None
    };
    db.upsert_run(&run)?;
    let mut complete = true;
    for trial in &trials {
        if let Err(error) = index_trial(db, id, trial, interrupted) {
            complete = false;
            tracing::warn!(run_id = id, trial_id = trial.trial_id(), %error, "could not index trial");
        }
    }
    if complete && let Some(stamp) = fingerprint {
        db.mark_indexed(id, &stamp)?;
    }
    Ok(())
}

/// Metadata only: warm starts never read, tokenize or rewrite unchanged logs.
fn fingerprint(layout: &RunLayout, trials: &[TrialLayout]) -> Result<String> {
    let mut hash = DefaultHasher::new();
    let paths = [layout.run_json(), layout.meta_json()]
        .into_iter()
        .chain(trials.iter().flat_map(|trial| {
            [
                trial.trial_json(),
                trial.trajectory_json(),
                trial.agent_log(),
                trial.verifier_log(),
                trial.diff_patch(),
            ]
        }));
    for path in paths {
        path.hash(&mut hash);
        match path.symlink_metadata() {
            Ok(m) => (m.ino(), m.len(), m.ctime(), m.ctime_nsec()).hash(&mut hash),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(format!("{:016x}", hash.finish()))
}

fn writer_active(layout: &RunLayout) -> Result<bool> {
    let path = layout.metrics_jsonl();
    match path.symlink_metadata() {
        Ok(metadata) => ensure!(metadata.is_file(), "invalid metrics file"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    }
    let file = fs::File::open(path)?;
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(fs::TryLockError::WouldBlock) => {
            // A concurrent fork() in this process inherits O_CLOEXEC descriptors briefly
            // until exec(); re-check boundedly so transient fork windows under load
            // never misclassify a dropped writer as still alive.
            for _ in 0..5 {
                std::thread::sleep(std::time::Duration::from_millis(15));
                match file.try_lock_shared() {
                    Ok(()) => return Ok(false),
                    Err(fs::TryLockError::WouldBlock) => continue,
                    Err(fs::TryLockError::Error(error)) => return Err(error.into()),
                }
            }
            Ok(true)
        }
        Err(fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

fn index_trial(db: &Db, run_id: &str, layout: &TrialLayout, interrupted: bool) -> Result<()> {
    if !layout.trial_json().symlink_metadata()?.is_file() {
        return Ok(());
    }
    let mut trial = layout.read_record()?;
    ensure!(
        trial.run_id == run_id && trial.trial_id == layout.trial_id(),
        "trial ID mismatch"
    );
    if !trial.status.is_terminal() && interrupted {
        trial.status = TrialStatus::Errored;
        trial.error = Some("daemon interrupted".into());
    }
    db.upsert_trial(&trial)?;
    for (source, path) in [
        ("agent.log", layout.agent_log()),
        ("verifier.log", layout.verifier_log()),
        ("diff.patch", layout.diff_patch()),
    ] {
        if let Ok(info) = path.symlink_metadata()
            && info.is_file()
        {
            // Match the live index: tail of each log, beginning of the patch.
            const LIMIT: u64 = 4 << 20;
            let mut file = fs::File::open(path)?;
            if source != "diff.patch" && info.len() > LIMIT {
                file.seek(SeekFrom::Start(info.len() - LIMIT))?;
            }
            let mut data = Vec::new();
            file.take(LIMIT).read_to_end(&mut data)?;
            db.index_text(&trial, source, &String::from_utf8_lossy(&data))?;
        }
    }
    let path = layout.trajectory_json();
    if path.symlink_metadata().is_ok_and(|info| info.is_file()) {
        let trajectory: AtifTrajectory = read_json(&path)?;
        db.index_steps(&trial, &trajectory.steps)?;
    }
    Ok(())
}
