//! Turns a mined session into a task directory that a human then finishes.
//!
//! The draft is built in a sibling staging directory, validated, and renamed into
//! place, so a failure never leaves a partial task at the destination.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{ErrorKind, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context as _, Result, bail, ensure};

use crate::sanitize::sanitize;

pub type DraftedTask = tb_core::MineDraftResponse;

#[derive(Clone, Debug, Default)]
pub struct DraftOptions {
    /// Display name stored in `metadata.name`. Defaults to the output directory's name.
    pub name: Option<String>,
}

const MAX_ID_LEN: usize = 128;
const MAX_NAME_LEN: usize = 64;

const DOCKERFILE: &str = "\
FROM debian:bookworm-slim

RUN apt-get update \\
    && apt-get install -y --no-install-recommends bash ca-certificates git \\
    && rm -rf /var/lib/apt/lists/*

# TODO: install the toolchain this task needs, with pinned versions.

WORKDIR /workspace
COPY workspace/ /workspace/
";

const SOLVE_SH: &str = "\
#!/usr/bin/env bash
set -euo pipefail

# TODO: apply the reference solution to the current directory (the workspace).
# The oracle must score 1.0.
echo 'solution/solve.sh is not implemented' >&2
exit 1
";

const TEST_SH: &str = r#"#!/usr/bin/env bash
set -euo pipefail

out=/logs/verifier
mkdir -p "$out"

# Fail closed: the reward stays 0 unless every check below passes.
printf '%s\n' '{"reward": 0, "passed": false}' > "$out/reward.json"

# TODO: replace with checks of the acceptance criteria. Run from the workspace.
# Chain checks with `&&` or `|| return 1`: `set -e` is off inside this function.
check() {
  echo 'tests/test.sh is not implemented' >&2
  return 1
}

if check; then
  printf '%s\n' '{"reward": 1, "passed": true}' > "$out/reward.json.tmp"
  mv -f "$out/reward.json.tmp" "$out/reward.json"
fi
"#;

/// Drafts a task from `session_id` into `output_dir`, which becomes the task directory.
///
/// `output_dir` must not exist or must be an empty directory, and no component of it
/// may be a symlink.
pub fn draft_task(
    db_path: impl AsRef<Path>,
    session_id: &str,
    output_dir: &Path,
    opts: &DraftOptions,
) -> Result<DraftedTask> {
    ensure!(is_safe_id(session_id), "invalid session id");
    let target = resolve_target(output_dir)?;
    let name = match &opts.name {
        Some(name) => slug(name).context("task name has no usable characters")?,
        None => target
            .file_name()
            .and_then(|name| slug(&name.to_string_lossy()))
            .unwrap_or_else(|| "drafted-task".to_owned()),
    };

    let detail = crate::inspect_session(db_path, session_id)?;
    let mut warnings = vec![
        "tests/test.sh is a scaffold that always scores 0".to_owned(),
        "solution/solve.sh is a scaffold that always fails".to_owned(),
        "environment/workspace is empty; add the starting files".to_owned(),
        "review instruction.md for private details and leaked solutions".to_owned(),
    ];
    // Tool counts and touched paths are inspector diagnostics, not requirements.
    let preview = detail.draft_preview.as_deref().map(|text| {
        sanitize(
            text.split_once("\n## Session evidence\n")
                .map_or(text, |(spec, _)| spec),
        )
    });
    let mut instruction = match preview.as_deref().map(str::trim) {
        Some(preview) if !preview.is_empty() => preview.to_owned(),
        _ => {
            warnings.push("the session has no usable goal; write instruction.md".to_owned());
            "# Goal\n\nTODO: describe the task.\n\n## Acceptance criteria\n\n- TODO".to_owned()
        }
    };
    instruction.push('\n');
    let manifest = manifest(&name, session_id, &detail.session.tags)?;

    let parent = target.parent().context("output directory has no parent")?;
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let mut staging = Staging::create(parent)?;
    let root = staging.path.as_path();
    for dir in ["environment", "environment/workspace", "solution", "tests"] {
        create_dir(&root.join(dir), 0o755)?;
    }
    write_new(root, "task.toml", &manifest, 0o644)?;
    write_new(root, "instruction.md", &instruction, 0o644)?;
    write_new(root, "environment/Dockerfile", DOCKERFILE, 0o644)?;
    // Git drops empty directories, and the Dockerfile copies this one.
    write_new(root, "environment/workspace/.gitkeep", "", 0o644)?;
    write_new(root, "solution/solve.sh", SOLVE_SH, 0o755)?;
    write_new(root, "tests/test.sh", TEST_SH, 0o755)?;

    let validation = tb_core::task::validate_task(root);
    if !validation.valid {
        let errors: Vec<String> = validation.errors.iter().map(ToString::to_string).collect();
        bail!("drafted task is invalid: {}", errors.join("; "));
    }
    warnings.extend(validation.warnings.iter().map(ToString::to_string));

    // Recheck, then let rename(2) arbitrate: it replaces an empty directory but fails
    // on a file, a symlink, or a directory with contents.
    check_target(&target)?;
    fs::rename(root, &target)
        .with_context(|| format!("moving the draft to {}", target.display()))?;
    staging.committed = true;

    Ok(DraftedTask {
        task_dir: target,
        warnings,
    })
}

fn manifest(name: &str, session_id: &str, tags: &[String]) -> Result<String> {
    let mut safe_tags: Vec<String> = Vec::new();
    for tag in std::iter::once("mined").chain(tags.iter().map(String::as_str)) {
        if let Some(tag) = slug(tag)
            && !safe_tags.contains(&tag)
        {
            safe_tags.push(tag);
        }
    }
    // Every value is limited to [A-Za-z0-9_-], for which JSON and TOML syntax agree.
    let tags = serde_json::to_string(&safe_tags)?;
    Ok(format!(
        r#"schema_version = "{version}"

[metadata]
name = "{name}"
tags = {tags}
source_session_id = "{session_id}"

[agent]
timeout_sec = 1800.0

[verifier]
timeout_sec = 300.0

[environment]
build_timeout_sec = 600.0
workdir = "/workspace"

[local_ns]
enabled = true
workspace = "environment/workspace"
workdir = "/workspace"
requires = ["bash"]
"#,
        version = tb_core::task::DEFAULT_SCHEMA_VERSION,
    ))
}

fn is_safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_LEN
        && (id.starts_with("ses_") || sanitize(id) == id)
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// Sanitized lowercase `[a-z0-9-]`, or `None` if nothing is left.
fn slug(text: &str) -> Option<String> {
    let mut slug = String::new();
    for character in sanitize(text).chars() {
        if slug.len() >= MAX_NAME_LEN {
            break;
        }
        if character.is_ascii_alphanumeric() {
            slug.push(character.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.truncate(slug.trim_end_matches('-').len());
    (!slug.is_empty()).then_some(slug)
}

fn resolve_target(output_dir: &Path) -> Result<PathBuf> {
    // Collecting components drops a trailing slash, which would make lstat follow a link.
    let target: PathBuf = std::path::absolute(output_dir)
        .context("resolving the output directory")?
        .components()
        .collect();
    ensure!(
        target.file_name().is_some(),
        "output directory must end in a directory name: {}",
        output_dir.display()
    );
    check_target(&target)?;
    Ok(target)
}

/// Requires `target` to be missing or an empty directory, reached without symlinks.
fn check_target(target: &Path) -> Result<()> {
    for path in target.ancestors() {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_symlink() => {
                bail!("refusing to write through symlink {}", path.display());
            }
            Ok(metadata) if !metadata.is_dir() => {
                bail!("not a directory: {}", path.display());
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("checking {}", path.display()));
            }
        }
    }
    match fs::read_dir(target) {
        Ok(mut entries) => ensure!(
            entries.next().is_none(),
            "refusing to overwrite non-empty directory {}",
            target.display()
        ),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", target.display()));
        }
    }
    Ok(())
}

/// A directory removed on drop unless it was renamed into place.
struct Staging {
    path: PathBuf,
    committed: bool,
}

impl Staging {
    fn create(parent: &Path) -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = parent.join(format!(
            ".tb-draft-{}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_micros(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        create_dir(&path, 0o755)?;
        Ok(Self {
            path,
            committed: false,
        })
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.committed
            && let Err(error) = fs::remove_dir_all(&self.path)
        {
            tracing::warn!(path = %self.path.display(), %error, "could not remove draft staging directory");
        }
    }
}

fn create_dir(path: &Path, mode: u32) -> Result<()> {
    DirBuilder::new()
        .mode(mode)
        .create(path)
        .with_context(|| format!("creating {}", path.display()))
}

fn write_new(root: &Path, relative: &str, contents: &str, mode: u32) -> Result<()> {
    let path = root.join(relative);
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&path)
        .and_then(|mut file| file.write_all(contents.as_bytes()))
        .with_context(|| format!("writing {}", path.display()))
}
