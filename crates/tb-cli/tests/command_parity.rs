//! Every documented command must parse as text, and with `--json` before or after it.
//!
//! Commands really run, but against an empty directory, home and environment, so they can
//! reach no task, credential, service or window. Usage errors are the only exit status 2.
use serde_json::Value;
use std::{
    fs,
    io::Read,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::{TempDir, tempdir};

/// Commands that the skill does not show.
const OTHERS: &[&str] = &[
    "tb watch <run-id>",
    "tb ls --tag nightly --model m --harness codex -q name -n 5",
    "tb trace <trial-id> --step 1",
    "tb trace <trial-id> --diff",
    "tb trace <trial-id> --logs agent --tail 5",
    "tb trace <trial-id> --logs verifier --full",
    "tb diff <run-a> <run-b> --a model=m,mod=none --b harness=codex",
    "tb matrix <run-a> <run-b>",
    "tb export <run-id> --parquet out.parquet",
    "tb export-verifiers <run-id> --out rl --all",
    "tb task ls --tag systems",
    "tb task check <dir> --engine local-ns --jobs 2 --mutants",
    "tb task check <dir> --lint-only",
    "tb task shell <dir> --oracle",
    "tb mod inspect <dir> --harness codex --mod-disable mcp:linear",
    "tb harnesses",
    "tb mine scan --query text --domain perf --since-days 7",
    "tb mine inspect <session-id>",
    "tb engines",
    "tb doctor",
    "tb daemon status",
    "tb daemon start",
    "tb daemon stop",
    "tb ui --demo",
    "tb completions bash",
];

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// `tb` beside stand-ins for the programs that would open a window or control a service.
fn install() -> TempDir {
    let bin = tempdir().unwrap();
    fs::copy(env!("CARGO_BIN_EXE_tb"), bin.path().join("tb")).unwrap();
    script(&bin.path().join("tb-app"), "exit 0");
    script(&bin.path().join("systemctl"), "exit 0");
    bin
}

fn command(bin: &Path, root: &Path, args: &[String]) -> Command {
    // Without a controlling terminal, `tb --json tui` cannot take over the developer's.
    let mut cmd = Command::new("setsid");
    cmd.arg("--wait")
        .arg(bin.join("tb"))
        .arg("--offline")
        .args(args)
        .current_dir(root)
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("HOME", root)
        .env("TB_RUNS_DIR", root.join("runs"))
        .stdin(Stdio::null());
    cmd
}

fn documented() -> Vec<String> {
    let skill = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../skill/tetrabench/SKILL.md");
    let text = fs::read_to_string(skill).unwrap().replace("\\\n", " ");
    let mut shell = false;
    let mut found = vec![];
    for line in text.lines() {
        if line.starts_with("```") {
            shell = line == "```sh";
        } else if shell && line.starts_with("tb ") {
            found.push(line.to_owned());
        }
    }
    found
}

/// Splits on spaces outside double quotes, up to a comment.
fn words(line: &str) -> Vec<String> {
    let mut words = vec![];
    let mut word = String::new();
    let mut quoted = false;
    for c in line.chars().chain([' ']) {
        match c {
            '"' => quoted = !quoted,
            '#' if !quoted && word.is_empty() => break,
            ' ' if !quoted => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            _ => word.push(c),
        }
    }
    assert!(!quoted, "unbalanced quotes: {line}");
    words
}

/// The command as text, with `--json` first and with `--json` last.
fn forms(line: &str) -> [Vec<String>; 3] {
    let mut plain = words(line);
    assert_eq!(plain.remove(0), "tb", "{line}");
    plain.retain(|word| word != "--json");
    let (mut before, mut after) = (plain.clone(), plain.clone());
    before.insert(0, "--json".into());
    after.push("--json".into());
    [plain, before, after]
}

fn describe(out: &Output) -> String {
    format!(
        "{}\n{}{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn documented_commands_parse_in_every_form() {
    let bin = install();
    let skill = documented();
    assert!(skill.len() >= 20, "only {} commands found", skill.len());
    let others = OTHERS.iter().map(|line| line.to_string());
    for line in skill.into_iter().chain(others) {
        for (i, args) in forms(&line).iter().enumerate() {
            // A fresh directory, so that no `run` finds a task that an earlier command made.
            let root = tempdir().unwrap();
            let out = command(bin.path(), root.path(), args).output().unwrap();
            let shown = format!("tb {}: {}", args.join(" "), describe(&out));
            assert!(matches!(out.status.code(), Some(0 | 1)), "{shown}");
            if i > 0 {
                let value: Value = serde_json::from_slice(&out.stdout)
                    .unwrap_or_else(|error| panic!("{error}: {shown}"));
                assert_eq!(value["error"].is_string(), !out.status.success(), "{shown}");
            } else {
                assert_eq!(out.status.success(), !shown.contains("\ntb: "), "{shown}");
            }
            assert!(!root.path().join("runs").exists(), "started a run: {shown}");
        }
    }
}

#[test]
fn usage_errors_are_json_in_both_positions() {
    let bin = install();
    let root = tempdir().unwrap();
    for line in [
        "tb bogus",
        "tb ls --status bogus",
        "tb show",
        "tb trace x --tail 5",
        "tb task",
    ] {
        let [plain, before, after] = forms(line);
        let out = command(bin.path(), root.path(), &plain).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{line}: {}", describe(&out));
        assert!(out.stdout.is_empty() && !out.stderr.is_empty(), "{line}");
        for args in [before, after] {
            let out = command(bin.path(), root.path(), &args).output().unwrap();
            assert_eq!(out.status.code(), Some(2), "{line}: {}", describe(&out));
            let value: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert!(value["error"].is_string(), "{line}");
        }
    }
}

#[test]
fn inspection_agrees_in_every_form() {
    let bin = install();
    let dir = tempdir().unwrap();
    let root = dir.path();
    let run = |args: &[String]| {
        let out = command(bin.path(), root, args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", describe(&out));
        out.stdout
    };
    let json = |line: &str| -> Value { serde_json::from_slice(&run(&forms(line)[1])).unwrap() };
    json("tb task new sample");
    let launch = "tb run sample --engine local-ns --oracle";
    let ids = [json(launch), json(launch)].map(|v| v["run_id"].as_str().unwrap().to_owned());
    let [a, b] = &ids;
    let shown = json(&format!("tb show {a}"));
    let trial = shown["trials"][0]["trial_id"].as_str().unwrap();
    for line in [
        "tb ls --status completed".to_owned(),
        format!("tb show {a}"),
        format!("tb show runs/{a}"),
        format!("tb diff {a} {b}"),
        format!("tb matrix {a} {b}"),
        format!("tb failures {a}"),
        format!("tb trace {trial}"),
        format!("tb trace runs/{a}/trials/{trial} --diff --logs verifier"),
        format!("tb search \"sum.sh\" --run {a}"),
        "tb sql \"SELECT run_id, status, 1.0*passed/NULLIF(finished,0) AS pass_rate FROM runs\""
            .to_owned(),
        "tb task ls".to_owned(),
        "tb task check sample --lint-only".to_owned(),
    ] {
        let [plain, before, after] = forms(&line);
        let text = run(&plain);
        assert!(serde_json::from_slice::<Value>(&text).is_err(), "{line}");
        // An empty answer is a note on stderr.
        assert_eq!(text.is_empty(), line.starts_with("tb failures"), "{line}");
        let [before, after] =
            [before, after].map(|args| serde_json::from_slice::<Value>(&run(&args)).unwrap());
        assert_eq!(before, after, "{line}");
    }
}

/// `tb ... | head` closes the pipe early. That must not panic or hide a failed check.
#[test]
fn closed_pipe_keeps_the_exit_status() {
    let bin = install();
    let dir = tempdir().unwrap();
    fs::create_dir(dir.path().join("broken")).unwrap();
    fs::write(dir.path().join("broken/task.toml"), "x = [").unwrap();
    for (line, code) in [
        ("ls --json", 0),
        ("task ls", 0),
        ("task ls --json", 0),
        ("completions bash", 0),
        ("show missing --json", 1),
        ("bogus --json", 2),
        ("daemon status", 0),
        ("daemon start", 0),
        ("task new fresh", 0),
        ("task check broken --lint-only", 1),
        ("task check broken --lint-only --json", 1),
    ] {
        let args: Vec<_> = line.split(' ').map(str::to_owned).collect();
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let mut child = command(bin.path(), dir.path(), &args)
            .stdout(writer)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stderr = String::new();
        let mut pipe = child.stderr.take().unwrap();
        pipe.read_to_string(&mut stderr).unwrap();
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(code), "{line}: {stderr}");
        assert!(!stderr.contains("panicked"), "{line}: {stderr}");
    }
}
