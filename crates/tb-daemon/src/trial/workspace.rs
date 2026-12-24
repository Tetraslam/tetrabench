//! Host-side copies of the agent's workspace, their diff, and declared artifacts.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use tb_core::{ArtifactConfig, TaskSpec, TrialLayout};
use tb_engines::{ExecRequest, SandboxHandle};

use super::{blocking, redact::Redactor};

const DEFAULT_WORKDIR: &str = "/workspace";
/// Beyond this, binary files are listed in the patch but their content is left out.
const MAX_BINARY_DIFF: usize = 32 << 20;
const MAX_ARTIFACT: u64 = 256 << 20;

/// Starts a trial directory over. A retry must not show files of the last attempt.
pub(super) fn reset(layout: &TrialLayout) -> Result<()> {
    layout.create()?;
    for path in [
        layout.trajectory_json(),
        layout.agent_log(),
        layout.verifier_log(),
        layout.diff_patch(),
    ] {
        absent(fs::remove_file(&path)).with_context(|| format!("remove {}", path.display()))?;
    }
    let artifacts = layout.artifacts_dir();
    absent(fs::remove_dir_all(&artifacts)).context("remove old artifacts")
}

fn absent(result: io::Result<()>) -> Result<()> {
    match result {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// Private working space, on the cache filesystem so that `local-ns` copies are reflinks.
pub(super) struct Scratch(PathBuf);

impl Scratch {
    pub fn new(cache: &Path) -> Result<Self> {
        let parent = super::process_dir(&cache.join("trials"))?;
        Ok(Self(tempfile::tempdir_in(parent)?.keep()))
    }
    pub fn path(&self) -> &Path {
        &self.0
    }
    pub fn before(&self) -> PathBuf {
        self.0.join("before")
    }
    pub fn after(&self) -> PathBuf {
        self.0.join("after")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let path = std::mem::take(&mut self.0);
        std::thread::spawn(move || remove(&path));
    }
}

/// Agents leave directories without write permission behind.
pub(super) fn remove(path: &Path) {
    if fs::remove_dir_all(path).is_err() {
        unlock(path);
        if let Err(error) = absent(fs::remove_dir_all(path)) {
            tracing::warn!("cannot remove {}: {error:#}", path.display());
        }
    }
}

fn unlock(dir: &Path) {
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            unlock(&entry.path());
        }
    }
}

/// Where the task lives in a sandbox.
pub(super) struct Place {
    /// Host prefix of sandbox paths on engines without a root of their own (`ssh`).
    pub root: String,
    pub workdir: String,
}

/// Matches how the graders pick the verifier's workspace.
pub(super) async fn locate(
    engine: &str,
    sandbox: &dyn SandboxHandle,
    task: &TaskSpec,
) -> Result<Place> {
    let config = &task.config;
    let local = config
        .local_ns
        .as_ref()
        .filter(|_| engine == "local-ns")
        .and_then(|spec| spec.workdir.as_deref());
    let declared = local.or(config.environment.workdir.as_deref());
    if engine == "local-ns" {
        return Ok(Place {
            root: String::new(),
            workdir: declared.unwrap_or(DEFAULT_WORKDIR).into(),
        });
    }
    let declared = declared.or((engine == "ssh").then_some(DEFAULT_WORKDIR));
    let mut exec = ExecRequest::new([
        "sh",
        "-c",
        r#"dir=${1:-$(pwd)}; [ "$dir" != / ] || dir=$2; root=${TB_SANDBOX_ROOT:-}
mkdir -p -- "$root$dir" && printf '%s\n%s\n' "$root" "$dir""#,
        "sh",
        declared.unwrap_or_default(),
        DEFAULT_WORKDIR,
    ]);
    // Otherwise the image decides.
    exec.workdir = declared.map(|_| "/".into());
    let output = sandbox.exec(exec).await?;
    ensure!(
        output.exit_code == 0,
        "cannot open the workspace: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let text = String::from_utf8(output.stdout)?;
    let (root, workdir) = text
        .trim_end_matches('\n')
        .split_once('\n')
        .context("unexpected workspace probe output")?;
    ensure!(workdir.starts_with('/'), "workdir {workdir:?} is relative");
    if engine == "ssh" {
        // This engine starts from an empty tree.
        let initial = task.path.join("environment/workspace");
        if initial.is_dir() {
            sandbox.copy_in(&initial, workdir).await?;
        }
    }
    Ok(Place {
        root: root.into(),
        workdir: workdir.into(),
    })
}

/// Compares the two snapshots on the host, with a repository the agent never saw. Work
/// the agent committed counts, and its own git config and hooks are not consulted.
pub(super) fn diff(scratch: &Path) -> Result<String> {
    let git = |tree: &str, args: &[&str]| -> Result<Vec<u8>> {
        let output = Command::new("git")
            .args(["-c", "core.fsmonitor=false", "-c", "core.autocrlf=false"])
            .args(args)
            .current_dir(scratch.join(tree))
            .env_clear()
            .envs(std::env::var_os("PATH").map(|path| ("PATH", path)))
            .env("HOME", scratch)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_DIR", scratch.join("diff.git"))
            .env("GIT_WORK_TREE", scratch.join(tree))
            .stdin(Stdio::null())
            .output()
            .context("run git")?;
        ensure!(
            output.status.success(),
            "git {} failed: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(output.stdout)
    };
    git("before", &["init", "-q"])?;
    git("before", &["add", "-A", "--", "."])?;
    let base = String::from_utf8(git("before", &["write-tree"])?)?;
    git("after", &["add", "-A", "--", "."])?;
    let patch = |binary: &[&str]| {
        let base = [base.trim()];
        let args = ["diff", "--cached", "--no-ext-diff", "--no-textconv"];
        git("after", &[&args[..], binary, &base].concat())
    };
    let mut bytes = patch(&["--binary"])?;
    if bytes.len() > MAX_BINARY_DIFF {
        bytes = patch(&[])?;
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Keeps what the task declares, plus Harbor's `/logs/artifacts`. A missing artifact is
/// the agent's omission and does not fail the trial.
pub(super) async fn artifacts(
    sandbox: &dyn SandboxHandle,
    place: &Place,
    task: &TaskSpec,
    layout: &TrialLayout,
    scratch: &Scratch,
    redactor: &Redactor,
) {
    let implicit = ArtifactConfig {
        source: "/logs/artifacts".into(),
        destination: Some(".".into()),
        ..Default::default()
    };
    let declared = task.config.artifacts.iter();
    for (number, artifact) in std::iter::once(&implicit).chain(declared).enumerate() {
        let source = if artifact.source.starts_with('/') {
            artifact.source.clone()
        } else {
            format!("{}/{}", place.workdir, artifact.source)
        };
        let copy = scratch.path().join(format!("artifact-{number}"));
        let kept = async {
            let service = artifact.service.as_deref().unwrap_or("main");
            ensure!(service == "main", "service {service} is not supported");
            sandbox.copy_out(&source, &copy).await?;
            let (artifact, layout) = (artifact.clone(), layout.clone());
            let redactor = redactor.clone();
            blocking(move || keep(&copy, &artifact, &layout, &redactor)).await
        };
        if let Err(error) = kept.await
            && number > 0
        {
            tracing::warn!(
                trial = layout.trial_id(),
                source,
                "artifact not kept: {error:#}"
            );
        }
    }
}

fn keep(
    copy: &Path,
    artifact: &ArtifactConfig,
    layout: &TrialLayout,
    redactor: &Redactor,
) -> Result<()> {
    let target = match &artifact.destination {
        Some(destination) => Path::new(destination),
        None => Path::new(artifact.source.trim_start_matches('/')),
    };
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        let path = if relative.as_os_str().is_empty() {
            copy.to_owned()
        } else {
            copy.join(&relative)
        };
        let name = relative.to_string_lossy();
        let base = relative.file_name().unwrap_or_default().to_string_lossy();
        if artifact
            .exclude
            .iter()
            .any(|pattern| matches(pattern, &name) || matches(pattern, &base))
        {
            continue;
        }
        let info = fs::symlink_metadata(&path)?;
        if info.is_dir() {
            for entry in fs::read_dir(&path)? {
                pending.push(relative.join(entry?.file_name()));
            }
        } else if info.is_file() && info.len() <= MAX_ARTIFACT {
            match redactor.bytes(fs::read(&path)?) {
                Some(bytes) => {
                    // Joining an empty path would append a slash.
                    let target = if name.is_empty() {
                        target.to_owned()
                    } else {
                        target.join(&relative)
                    };
                    layout.write_artifact(target, &bytes)?;
                }
                None => tracing::warn!(%name, "dropped a binary artifact holding a credential"),
            }
        } else {
            // Links would be followed by whoever opens the run directory.
            tracing::warn!(%name, bytes = info.len(), "skipped artifact entry");
        }
    }
    Ok(())
}

/// Shell-style `*`, which also matches `/`.
fn matches(pattern: &str, name: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == name,
        Some((prefix, rest)) => name.strip_prefix(prefix).is_some_and(|tail| {
            rest.is_empty()
                || tail
                    .char_indices()
                    .map(|(at, _)| at)
                    .chain([tail.len()])
                    .any(|at| matches(rest, &tail[at..]))
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcards() {
        for (pattern, name, expected) in [
            ("*.log", "a/b.log", true),
            ("*.log", "b.logs", false),
            ("a*c*e", "abcde", true),
            ("a*c*e", "abde", false),
            ("cache", "cache", true),
            ("cache", "cached", false),
            ("*", "", true),
        ] {
            assert_eq!(matches(pattern, name), expected, "{pattern} {name}");
        }
    }

    #[test]
    fn diff_sees_commits_and_ignores_agent_git_config() -> Result<()> {
        let temp = tempfile::tempdir()?;
        for tree in ["before", "after"] {
            fs::create_dir_all(temp.path().join(tree).join(".git"))?;
            fs::write(temp.path().join(tree).join("kept"), "same\n")?;
        }
        let marker = temp.path().join("ran");
        fs::write(
            temp.path().join("after/.git/config"),
            format!("[core]\n\tfsmonitor = touch {}\n", marker.display()),
        )?;
        fs::write(temp.path().join("before/gone"), "old\n")?;
        fs::write(temp.path().join("after/new"), "new\n")?;
        let patch = diff(temp.path())?;
        assert!(patch.contains("+new") && patch.contains("-old"), "{patch}");
        assert!(!patch.contains("kept") && !patch.contains(".git/"));
        assert!(!marker.exists());
        Ok(())
    }
}
