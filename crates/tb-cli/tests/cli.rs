use serde_json::Value;
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};
use tempfile::tempdir;

fn tb(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tb"));
    cmd.current_dir(root)
        .env("TB_RUNS_DIR", root.join("runs"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env_remove("TB_DAEMON");
    cmd
}
fn json(cmd: &mut Command) -> Value {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{cmd:?}: {} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{cmd:?}: {e}: {}", String::from_utf8_lossy(&out.stdout)))
}
#[test]
fn cold_start() {
    for arg in ["--version", "--help"] {
        let mut times = Vec::new();
        for _ in 0..11 {
            let start = Instant::now();
            let out = Command::new(env!("CARGO_BIN_EXE_tb"))
                .arg(arg)
                .output()
                .unwrap();
            times.push(start.elapsed());
            assert!(out.status.success() && !out.stdout.is_empty());
        }
        times.sort();
        eprintln!("tb {arg} median {:?}", times[5]);
        // Debug builds include parser assertions. Enforce the shipping target in release.
        if !cfg!(debug_assertions) {
            assert!(times[5] < Duration::from_millis(8), "{times:?}");
        }
    }
}
#[test]
fn global_flags_and_alias() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let ls = json(tb(root).args(["--offline", "--json", "ls"]));
    assert_eq!(ls, json(tb(root).args(["ls", "--json", "--offline"])));
    assert_eq!(
        ls,
        json(
            Command::new(env!("CARGO_BIN_EXE_tetrabench"))
                .current_dir(root)
                .env("TB_RUNS_DIR", root.join("runs"))
                .args(["ls", "--offline", "--json"])
        )
    );
    for shell in ["bash", "fish", "zsh"] {
        let result = json(tb(root).args(["completions", shell, "--json"]));
        assert!(result["script"].as_str().unwrap().contains("ablate"));
    }
    let out = tb(root)
        .args(["run", "--engine", "unknown", "--json"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(serde_json::from_slice::<Value>(&out.stdout).unwrap()["error"].is_string());
}
#[test]
fn local_namespace_round_trip() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    json(tb(root).args(["task", "new", "sample", "--json"]));
    let audit = json(tb(root).args(["task", "check", "sample", "--engine", "local-ns", "--json"]));
    assert_eq!(audit["passed"], true, "{audit}");
    assert_eq!(audit["tasks"][0]["oracle_reward"].as_f64(), Some(1.0));
    assert_eq!(audit["tasks"][0]["noop_reward"].as_f64(), Some(0.0));
    let launch = || {
        json(tb(root).args([
            "run",
            "sample",
            "--offline",
            "--engine",
            "local-ns",
            "--oracle",
            "--json",
        ]))
    };
    let a = launch();
    let b = launch();
    let id = a["run_id"].as_str().unwrap();
    let run = root.join("runs").join(id);
    for f in [
        "run.json",
        "config.json",
        "meta.json",
        "metrics.jsonl",
        "results.parquet",
    ] {
        assert!(run.join(f).is_file(), "{f}");
    }
    let trial = fs::read_dir(run.join("trials"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    for f in [
        "trial.json",
        "reward.json",
        "trajectory.atif.json",
        "agent.log",
        "verifier.log",
        "diff.patch",
    ] {
        assert!(trial.join(f).is_file(), "{f}");
    }
    let reward: Value =
        serde_json::from_slice(&fs::read(trial.join("reward.json")).unwrap()).unwrap();
    assert_eq!(reward["reward"].as_f64(), Some(1.0));
    let trial_path = trial.to_str().unwrap();
    let instruction = fs::read_to_string(root.join("sample/instruction.md")).unwrap();
    let launch = json(tb(root).args(["trace", trial_path, "--offline", "--prompt", "--json"]));
    assert_eq!(launch["prompt"], instruction);
    assert_eq!(launch["model_context"]["engine"], "local-ns");
    assert_eq!(launch["model_context"]["harness"], "oracle");
    for prompt in [true, false] {
        let mut cmd = tb(root);
        cmd.args(["trace", trial_path, "--offline"]);
        if prompt {
            cmd.arg("--prompt");
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(
            text.contains("[system]") && text.contains("[prompt]"),
            "{text}"
        );
        if prompt {
            assert!(text.contains(&instruction), "{text}");
        }
    }
    let show = json(tb(root).args(["show", id, "--offline", "--json"]));
    assert_eq!(show["stats"]["passed"], 1, "{show}");
    let diff = json(tb(root).args([
        "--json",
        "diff",
        id,
        b["run_id"].as_str().unwrap(),
        "--offline",
    ]));
    assert_eq!(diff["unchanged_pass"], 1, "{diff}");
    json(tb(root).args([
        "export",
        id,
        "--parquet",
        "out.parquet",
        "--offline",
        "--json",
    ]));
    let bytes = fs::read(root.join("out.parquet")).unwrap();
    assert!(bytes.starts_with(b"PAR1") && bytes.ends_with(b"PAR1"));
}
#[test]
fn dotagents_if_present() {
    let path = dirs::home_dir().unwrap().join("Programming/dotagents");
    if !path.is_dir() {
        return;
    }
    let out = json(
        Command::new(env!("CARGO_BIN_EXE_tb"))
            .args(["mod", "inspect"])
            .arg(path)
            .args([
                "--mod-disable",
                "mcp:linear,plugin:./tell",
                "--mod-strip-missing-secrets",
                "--json",
            ]),
    );
    assert_eq!(out["mod_digest"].as_str().unwrap().len(), 64);
}
#[test]
fn live_mine_if_present() {
    if !dirs::data_dir()
        .unwrap()
        .join("opencode/opencode.db")
        .is_file()
    {
        return;
    }
    let rows = json(
        Command::new(env!("CARGO_BIN_EXE_tb")).args(["mine", "scan", "--limit", "5", "--json"]),
    );
    assert!(rows.as_array().unwrap().len() <= 5);
}

// One HTTP transaction per connection keeps the fixture independent of keep-alive timing.
fn fake_daemon(listener: TcpListener, events: bool) {
    let mut requests = vec!["GET /api/health", "POST /api/runs"];
    if events {
        requests.extend([
            "GET /api/events",
            "GET /api/runs/test",
            "GET /api/runs/test",
        ]);
    }
    for (i, path) in requests.into_iter().enumerate() {
        let (mut tcp, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(&tcp);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with(path), "{line}");
        let mut size = 0;
        loop {
            line.clear();
            reader.read_line(&mut line).unwrap();
            if line.trim().is_empty() {
                break;
            }
            if let Some(s) = line.to_lowercase().strip_prefix("content-length:") {
                size = s.trim().parse().unwrap();
            }
        }
        if i == 1 {
            let mut data = vec![0; size];
            reader.read_exact(&mut data).unwrap();
            let spec: tb_core::RunSpec = serde_json::from_slice(&data).unwrap();
            assert_eq!(spec.expand("test").unwrap().len(), 8);
            assert!(Path::new(&spec.tasks[0]).is_absolute());
        }
        let body = match i {
            0 => r#"{"version":"2"}"#,
            1 => r#"{"run_id":"test"}"#,
            2 => {
                "data: {\"event\":\"run.finished\",\"data\":{\"run_id\":\"another\"}}\r\n\r\ndata: {\"event\":\"run.finished\",\"data\":{\"run_id\":\"test\"}}\n\n"
            }
            3 => r#"{"run":{"status":"running"}}"#,
            _ => r#"{"run":{"status":"completed"}}"#,
        };
        write!(
            tcp,
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    }
}
#[test]
fn submit_once_and_follow_or_detach() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    json(tb(root).args(["task", "new", "sample", "--json"]));
    for (events, detach) in [(true, false), (false, true), (false, false)] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || fake_daemon(listener, events));
        let mut cmd = tb(root);
        cmd.args([
            "ablate",
            "sample",
            "--vary",
            "model=one,two",
            "--vary",
            "agent=opencode,codex",
            "-k",
            "2",
            "--daemon",
            &url,
            "--json",
        ]);
        if detach {
            cmd.arg("--detach");
        }
        if events || detach {
            let value = json(&mut cmd);
            assert_eq!(value["run_id"], "test");
            if events {
                assert_eq!(value["run"]["status"], "completed");
            }
        } else {
            // The server stopped after accepting our POST. Never launch a duplicate.
            let out = cmd.output().unwrap();
            assert!(!out.status.success());
            let err: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert!(err["error"].as_str().unwrap().contains("tb watch test"));
        }
        server.join().unwrap();
        assert!(!root.join("runs").exists());
    }
}

#[test]
fn detached_run_is_watchable_on_return() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    json(tb(root).args([
        "task",
        "new",
        "benchmarks/checks/sample",
        "--tags",
        "smoke",
        "--json",
    ]));
    let accepted = json(tb(root).args([
        "run",
        "@checks",
        "--offline",
        "--engine",
        "local-ns",
        "--oracle",
        "--detach",
        "--json",
    ]));
    let id = accepted["run_id"].as_str().unwrap();
    let out = tb(root)
        .args(["--offline", "watch", id, "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let messages: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(messages.first().unwrap()["event"], "trial.finished");
    assert_eq!(messages.last().unwrap()["status"], "completed");
}

#[test]
fn bad_mod_does_not_persist_or_print_a_literal_secret() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    json(tb(root).args(["task", "new", "sample", "--json"]));
    fs::create_dir(root.join("base")).unwrap();
    let out = tb(root)
        .args([
            "run",
            "sample",
            "--offline",
            "--agent",
            "opencode",
            "--mod",
            "base",
            "--mod-set",
            "api_key=do-not-persist-this",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(!String::from_utf8_lossy(&out.stdout).contains("do-not-persist-this"));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("do-not-persist-this"));
    assert!(!root.join("runs").exists());
}

#[test]
fn unix_socket_status_and_offline_override() {
    use std::os::unix::net::UnixListener;
    let dir = tempdir().unwrap();
    let root = dir.path();
    let socket = root.join("tetrabench.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(&stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("GET /api/health "));
        loop {
            line.clear();
            reader.read_line(&mut line).unwrap();
            if line.trim().is_empty() {
                break;
            }
        }
        let body = r#"{"version":"socket"}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });
    let offline = json(tb(root).env("XDG_RUNTIME_DIR", root).args([
        "daemon",
        "status",
        "--offline",
        "--json",
    ]));
    assert_eq!(offline["running"], false);
    let status = json(
        tb(root)
            .env("XDG_RUNTIME_DIR", root)
            .args(["--json", "daemon", "status"]),
    );
    assert_eq!(status["health"]["version"], "socket");
    server.join().unwrap();
}
