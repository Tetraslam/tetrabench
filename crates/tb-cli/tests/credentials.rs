use serde_json::Value;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

const KEYS: [(&str, &str); 3] = [
    ("OPENROUTER_API_KEY", "router-canary-353291"),
    ("OPENAI_API_KEY", "openai-canary-581298"),
    ("ANTHROPIC_API_KEY", "anthropic-canary-339926"),
];
const FILE_SECRET: &str = "file-canary-961725";
const OPA_SECRET: &str = "opa-canary-031524";

fn isolated(program: &Path, root: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("TB_RUNS_DIR", root.join("data/tetrabench/runs"))
        .envs(KEYS);
    cmd
}

fn tb(root: &Path) -> Command {
    isolated(Path::new(env!("CARGO_BIN_EXE_tb")), root)
}

fn clean(bytes: &[u8]) {
    for value in KEYS
        .map(|(_, v)| v)
        .into_iter()
        .chain([FILE_SECRET, OPA_SECRET])
    {
        assert!(
            !bytes
                .windows(value.len())
                .any(|part| part == value.as_bytes()),
            "credential leaked"
        );
    }
}

fn check(out: Output, success: bool, json: bool) -> Value {
    clean(&out.stdout);
    clean(&out.stderr);
    assert_eq!(out.status.success(), success, "{out:?}");
    if !json {
        return Value::Null;
    }
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["error"].is_string(), !success);
    result
}

fn private(path: &Path, text: &str, mode: u32) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn dotagents_inspect_exposes_only_binding_metadata() {
    let source = dirs::home_dir().unwrap().join("Programming/dotagents");
    if !source.is_dir() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for name in [
        "context7-api-key",
        "alphaxiv-api-key",
        "zipline-token",
        "firecrawl-api-key",
        "litellm-url",
        "zipline-url",
    ] {
        private(
            &root.join(".config/opencode").join(name),
            FILE_SECRET,
            0o600,
        );
    }
    for json in [true, false] {
        let mut cmd = tb(root);
        cmd.args(["mod", "inspect"]).arg(&source).args([
            "--mod-disable",
            "mcp:linear,mcp:baku,skill:critique",
            "--mod-enable",
            "mcp:context7",
            "--mod-set",
            "experimental.sqlite_fts=false",
            "--mod-strip-missing-secrets",
        ]);
        if json {
            cmd.arg("--json");
        }
        let result = check(cmd.output().unwrap(), true, json);
        if json {
            assert!(result["secret_files"].as_u64().unwrap() > 0);
            assert_eq!(result["components"]["mcp"]["context7"], true);
            assert!(result["components"]["mcp"]["linear"].is_null());
        }
    }
}

#[test]
fn task_shell_errors_are_redacted_before_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    private(&root.join("sample/task.toml"), "", 0o600);
    private(&root.join("sample/instruction.md"), "Write 42.", 0o600);
    private(&root.join("sample/tests/test.sh"), "exit 1", 0o700);
    for json in [true, false] {
        let mut cmd = tb(root);
        if json {
            cmd.arg("--json");
        }
        let out = cmd
            .args([
                "task",
                "shell",
                "sample",
                "--engine",
                "local-ns",
                "--",
                "sh",
                "-c",
                "printf 'router-%s' canary-353291; printf 'openai-%s' canary-581298 >&2; exit 7",
            ])
            .output()
            .unwrap();
        clean(&out.stdout);
        clean(&out.stderr);
        assert_eq!(out.status.code(), Some(7));
        if json {
            let result: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(result["stdout"], "[REDACTED]");
            assert_eq!(result["stderr"], "[REDACTED]");
        } else {
            assert_eq!(out.stdout, b"[REDACTED]");
            assert_eq!(out.stderr, b"[REDACTED]");
        }
    }
}

#[test]
fn resolved_values_cannot_be_reintroduced_as_metadata() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    private(&root.join("key"), FILE_SECRET, 0o600);
    private(
        &root.join("mod/mod.toml"),
        "[secrets]\nTOKEN='file:~/key'\n",
        0o600,
    );
    private(&root.join("sample/task.toml"), "", 0o600);
    private(&root.join("sample/instruction.md"), "Write 42.", 0o600);
    for offline in [true, false] {
        let mut cmd = tb(root);
        cmd.args([
            "--json",
            "run",
            "sample",
            "--harness",
            "opencode",
            "--mod",
            "mod",
            "--name",
            FILE_SECRET,
        ]);
        if offline {
            cmd.arg("--offline");
        }
        let result = check(cmd.output().unwrap(), false, true);
        assert!(result["error"].as_str().unwrap().contains("run metadata"));
        assert!(!root.join("data/tetrabench/runs").exists());
    }
}

#[test]
fn failed_resolution_and_parser_errors_do_not_echo_inputs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    private(&root.join("key"), FILE_SECRET, 0o600);
    private(
        &root.join(".local/bin/opa"),
        &format!("#!/bin/sh\necho {OPA_SECRET}; echo {OPA_SECRET} >&2; exit 2\n"),
        0o700,
    );
    let overlay = root.join("mod/opencode.json");
    for json in [false, true] {
        let invoke = |args: &[&str], success| {
            let mut cmd = tb(root);
            cmd.args(args).env("RUST_BACKTRACE", "full");
            if json {
                cmd.arg("--json");
            }
            check(cmd.output().unwrap(), success, json)
        };
        for (_, key) in KEYS {
            invoke(&["run", "task", "--engine", key], false);
        }
        for (binding, success) in [
            ("{file:~/key}", true),
            ("{file:~/absent}", false),
            ("{opa:op://Agents/Test/credential}", false),
        ] {
            private(
                &overlay,
                &format!(r#"{{"mcp":{{"servers":{{"example":{{"token":"{binding}"}}}}}}}}"#),
                0o600,
            );
            invoke(&["mod", "inspect", "mod"], success);
            invoke(
                &["mod", "inspect", "mod", "--mod-strip-missing-secrets"],
                true,
            );
        }
        for (file, text, harness) in [
            (
                "opencode.json",
                format!(r#"{{"token":"{{file:~/key}}", "note":"{FILE_SECRET}""#),
                "opencode",
            ),
            (
                "config.toml",
                format!("token = '{{file:~/key}}'\nnote = '{FILE_SECRET}"),
                "codex",
            ),
            (
                "mod.toml",
                format!("name = '{{file:~/key}}'\nunknown = '{FILE_SECRET}'"),
                "opencode",
            ),
        ] {
            let file = root.join("mod").join(file);
            private(&file, &text, 0o600);
            invoke(&["mod", "inspect", "mod", "--harness", harness], false);
            fs::remove_file(file).unwrap();
        }
    }
}

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn scan(dir: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        clean(path.as_os_str().as_encoded_bytes());
        if path.is_dir() {
            scan(&path);
        } else {
            clean(&fs::read(path).unwrap());
        }
    }
}

fn run_contract(tbd: Option<&Path>) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    private(&root.join("key"), FILE_SECRET, 0o600);
    private(
        &root.join(".local/bin/opa"),
        &format!("#!/bin/sh\nprintf %s {OPA_SECRET}\n"),
        0o700,
    );
    private(
        &root.join("config/tetrabench/config.toml"),
        r#"
eventsd_url = ""
[harnesses.custom]
args = ['''set -eu
for key in "$OPENAI_API_KEY" "$ANTHROPIC_API_KEY" "$OPENROUTER_API_KEY" "$FILE_KEY" "$OPA_KEY"; do
  test -n "$key"; echo "$key"; echo "$key" >&2; echo "$key" >> output
done
echo 42 > answer''']
[harnesses.custom.secrets]
OPENAI_API_KEY = "env:OPENAI_API_KEY"
OPENROUTER_API_KEY = "env:OPENROUTER_API_KEY"
ANTHROPIC_API_KEY = "env:ANTHROPIC_API_KEY"
FILE_KEY = "file:~/key"
OPA_KEY = "opa:op://Agents/Test/credential"
"#,
        0o600,
    );
    private(&root.join("sample/task.toml"), "", 0o600);
    private(&root.join("sample/instruction.md"), "Write 42.", 0o600);
    private(
        &root.join("sample/tests/test.sh"),
        r#"set -eu
test -z "${OPENAI_API_KEY+x}${OPENROUTER_API_KEY+x}${ANTHROPIC_API_KEY+x}${FILE_KEY+x}${OPA_KEY+x}"
test "$(cat answer)" = 42
test "$(wc -l <output)" = 5
cat output
echo '{"reward":1}' >/logs/verifier/reward.json
"#,
        0o700,
    );
    let socket = root.join("tbd.sock");
    let mut cmd = tb(root);
    let _server = tbd.map(|program| {
        let log = fs::File::create(root.join("daemon.log")).unwrap();
        let mut server = Server(
            isolated(program, root)
                .args(["--bind", "127.0.0.1:0", "--socket"])
                .arg(&socket)
                .arg("--tasks-dir")
                .arg(root.join("sample"))
                .stdout(Stdio::from(log.try_clone().unwrap()))
                .stderr(Stdio::from(log))
                .spawn()
                .unwrap(),
        );
        let start = Instant::now();
        while !fs::read_to_string(root.join("daemon.log"))
            .unwrap()
            .contains("listening")
        {
            assert!(
                server.0.try_wait().unwrap().is_none() && start.elapsed() < Duration::from_secs(5)
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        cmd.args(["--daemon", &format!("unix://{}", socket.display())]);
        server
    });
    if tbd.is_none() {
        cmd.arg("--offline");
    }
    let result = check(
        cmd.args([
            "run",
            "sample",
            "--harness",
            "custom",
            "--engine",
            "local-ns",
            "--json",
        ])
        .output()
        .unwrap(),
        true,
        true,
    );
    let run = root
        .join("data/tetrabench/runs")
        .join(result["run_id"].as_str().unwrap());
    assert_eq!(run.join("offline.lock").exists(), tbd.is_none());
    if tbd.is_some() {
        clean(&fs::read(root.join("daemon.log")).unwrap());
    }
    scan(&run);
    for file in ["run.json", "meta.json", "config.json"] {
        assert!(run.join(file).is_file());
    }
    let trial = fs::read_dir(run.join("trials"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    for file in ["agent.log", "verifier.log", "trajectory.atif.json"] {
        assert!(
            fs::read_to_string(trial.join(file))
                .unwrap()
                .contains("[REDACTED]"),
            "{file}"
        );
    }
    let trial: Value =
        serde_json::from_slice(&fs::read(trial.join("trial.json")).unwrap()).unwrap();
    assert_eq!(trial["status"], "passed", "{trial}");
}

#[test]
fn offline_credentials_are_agent_only() {
    run_contract(None);
}

#[test]
fn daemon_credentials_are_agent_only() {
    // A workspace build supplies the sibling binary; `cargo test -p tb-cli`
    // in a fresh checkout does not build the daemon.
    let daemon = Path::new(env!("CARGO_BIN_EXE_tb")).with_file_name("tbd");
    if daemon.is_file() {
        run_contract(Some(&daemon));
    }
}
