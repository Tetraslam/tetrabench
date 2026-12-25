use super::*;
use rusqlite::Connection;
use std::{fs, path::Path};
use tb_core::{
    AtifAgent, AtifTrajectory, GateResult, Observation, ObservationResult, RewardRecord, RunSpec,
    RunWriter, StepKind, ToolCall,
};

fn step(id: u64, kind: StepKind, text: &str) -> AtifStep {
    AtifStep::new(id, kind, text)
}

fn call(id: u64, call_id: &str, command: &str, output: &str) -> AtifStep {
    AtifStep {
        tool_calls: vec![ToolCall {
            tool_call_id: call_id.into(),
            function_name: "bash".into(),
            arguments: json!({"command": command}),
            ..Default::default()
        }],
        observation: Some(Observation {
            results: vec![ObservationResult {
                source_call_id: Some(call_id.into()),
                content: output.into(),
                ..Default::default()
            }],
            ..Default::default()
        }),
        ..step(id, StepKind::ToolCall, "")
    }
}

/// Two tasks, two attempts. Task `a` always passes, `b` passes on the second attempt.
fn write_run(root: &Path, id: &str, status: RunStatus) -> Vec<TrialRecord> {
    let run = RunRecord {
        run_id: id.into(),
        spec: RunSpec {
            tasks: vec!["a".into(), "b".into()],
            models: vec!["m".into()],
            harnesses: vec!["codex".into()],
            tags: vec!["nightly".into()],
            k: 2,
            ..Default::default()
        },
        status,
        started_at: Some("2026-01-01T00:00:00Z".into()),
        ended_at: Some("2026-01-01T00:01:30Z".into()),
        ..Default::default()
    };
    let writer = RunWriter::create(root, &run).unwrap();
    let mut trials = vec![];
    for mut trial in run.spec.expand(id).unwrap() {
        let passed = trial.task_id == "a" || trial.attempt == 2;
        trial.status = if passed {
            TrialStatus::Passed
        } else {
            TrialStatus::Failed
        };
        trial.ended_at = Some("2026-01-01T00:01:00Z".into());
        trial.cost_usd = 0.5;
        trial.agent_ms = 1000;
        trial.reward = Some(RewardRecord {
            reward: f64::from(u8::from(passed)),
            passed,
            gates: [(
                "tests".to_owned(),
                GateResult {
                    passed,
                    ..Default::default()
                },
            )]
            .into(),
            ..Default::default()
        });
        let files = writer.layout().trial(&trial.trial_id).unwrap();
        files
            .write_trajectory(&AtifTrajectory {
                session_id: "s".into(),
                agent: AtifAgent {
                    name: "codex".into(),
                    version: "1".into(),
                    ..Default::default()
                },
                steps: vec![
                    step(1, StepKind::User, "fix it"),
                    call(2, "c1", "cargo test", "thread panicked at foo::bar"),
                    step(3, StepKind::Assistant, "done"),
                ],
                ..Default::default()
            })
            .unwrap();
        fs::write(files.agent_log(), "one\ntwo\nthree\n").unwrap();
        writer.finish_trial(&trial).unwrap();
        trials.push(trial);
    }
    trials
}

#[test]
fn finds_runs_and_trials_by_id_prefix_and_path() {
    let dir = tempfile::tempdir().unwrap();
    let trials = write_run(dir.path(), "run-one", RunStatus::Completed);
    write_run(dir.path(), "run-two", RunStatus::Completed);
    let find = |name: &str| source::local_run(dir.path(), name);
    assert_eq!(find("run-one").unwrap().unwrap().id, "run-one");
    assert_eq!(find("run-t").unwrap().unwrap().id, "run-two");
    assert!(find("run-").is_err());
    assert!(find("nope").unwrap().is_none());
    let path = dir.path().join("run-one");
    let elsewhere = Path::new("/nonexistent");
    let by_path = source::local_run(elsewhere, path.to_str().unwrap());
    assert_eq!(by_path.unwrap().unwrap().id, "run-one");

    let id = &trials[0].trial_id;
    let found = source::local_trial(dir.path(), &id[..12]).unwrap().unwrap();
    assert_eq!(&found.id, id);
    let path = path.join("trials").join(id);
    let found = source::local_trial(elsewhere, path.to_str().unwrap());
    assert_eq!(&found.unwrap().unwrap().id, id);
}

#[test]
fn lists_with_filters() {
    let dir = tempfile::tempdir().unwrap();
    write_run(dir.path(), "done", RunStatus::Completed);
    write_run(dir.path(), "live", RunStatus::Running);
    let list = |query: RunsQuery| source::list_runs(dir.path(), &query).unwrap();
    let all = list(RunsQuery::default());
    assert_eq!(all.len(), 2);
    // One summary comes from metrics.jsonl and the other from trial records.
    for run in &all {
        assert_eq!((run.total, run.finished, run.passed), (4, 4, 3));
        assert_eq!(run.cost_usd, 2.0);
    }
    let running = list(RunsQuery {
        status: Some(RunStatus::Running),
        ..Default::default()
    });
    assert_eq!(running[0].run_id, "live");
    let other = RunsQuery {
        model: Some("other".into()),
        ..Default::default()
    };
    assert!(list(other).is_empty());
    assert!(
        source::list_runs(&dir.path().join("none"), &RunsQuery::default())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn statistics_average_over_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let trials = write_run(dir.path(), "r", RunStatus::Completed);
    let cells = cells("r", &trials, 2);
    assert_eq!(cells.len(), 1);
    let stats = &cells[0].api.stats;
    assert_eq!((stats.trials, stats.passed), (4, 3));
    assert!((stats.pass_at_k - 1.0).abs() < 1e-9);
    assert!((stats.pass_pow_k - 0.5).abs() < 1e-9);
    assert_eq!(cells[0].cost_per_trial(), Some(0.5));

    let filter: Filter = "model=m,harness=codex,mod=none".parse().unwrap();
    assert!(filter.matches(&trials[0]));
    assert!(!"model=x".parse::<Filter>().unwrap().matches(&trials[0]));
    assert!("speed=1".parse::<Filter>().is_err());
}

#[test]
fn sql_from_files_is_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let runs = dir.path().join("runs");
    write_run(&runs, "r", RunStatus::Completed);
    let query = |sql: &str| index::sql(&Default::default(), &runs, sql, 3);
    let got = query("SELECT run_id, status, passed, cost_usd FROM runs").unwrap();
    assert_eq!(
        got.rows,
        [vec![json!("r"), json!("completed"), json!(3), json!(2.0)]]
    );
    let got = query("-- why\nSELECT tool_name FROM steps").unwrap();
    assert!(got.truncated && got.rows.len() == 3);
    let got = query("SELECT * FROM runs").unwrap();
    let at = got.columns.iter().position(|name| name == "steps").unwrap();
    assert_eq!(got.rows[0][at], json!(12));
    let got = query("SELECT count(*) FROM gates WHERE NOT passed").unwrap();
    assert_eq!(got.rows, [[json!(1)]]);
    let target = dir.path().join("x.db");
    for bad in [
        "DELETE FROM runs".to_owned(),
        format!("ATTACH '{}' AS x", target.display()),
        format!("VACUUM INTO '{}'", target.display()),
        "SELECT 1; DELETE FROM runs".to_owned(),
        "WITH x AS (SELECT 1) DELETE FROM runs".to_owned(),
        "-- only a comment".to_owned(),
    ] {
        assert!(query(&bad).is_err(), "{bad}");
    }
    assert!(!target.exists());
}

#[test]
fn searches_files_without_an_index() {
    let dir = tempfile::tempdir().unwrap();
    let runs = dir.path().join("runs");
    write_run(&runs, "r", RunStatus::Completed);
    write_run(&runs, "s", RunStatus::Completed);
    let search = |q: &str, run: Option<&str>| {
        let query = SearchQuery {
            q: q.into(),
            run_id: run.map(Into::into),
            limit: Some(50),
        };
        index::search(&Default::default(), &runs, &query)
    };
    let hits = search("foo::bar PANICKED", None).unwrap();
    assert_eq!(hits.len(), 8);
    assert_eq!((hits[0].step_id, &*hits[0].source), (Some(2), "trajectory"));
    assert!(hits[0].snippet.contains("panicked"));
    assert_eq!(search("\"two three\"", Some("r")).unwrap().len(), 4);
    assert!(search("\"three two\"", Some("r")).unwrap().is_empty());
    // An unfinished word matches as a prefix, but only when nothing matches it whole.
    assert_eq!(search("panick", Some("r")).unwrap().len(), 4);
    assert_eq!(search("pan* foo", Some("r")).unwrap().len(), 4);
    assert!(search("pan foo", Some("r")).unwrap().is_empty());
    assert!(search("::", None).is_err());
}

#[test]
fn reads_the_daemon_index_until_runs_are_newer() {
    let dir = tempfile::tempdir().unwrap();
    let runs = dir.path().join("runs");
    write_run(&runs, "r", RunStatus::Completed);
    let conn = Connection::open(dir.path().join("index.sqlite3")).unwrap();
    conn.execute_batch(
        "CREATE TABLE runs(run_id TEXT); INSERT INTO runs VALUES('indexed');
         CREATE TABLE trials(trial_id TEXT);
         CREATE TABLE documents(doc_id INTEGER PRIMARY KEY, trial_id TEXT, run_id TEXT,
             task_id TEXT, step_id INTEGER, source TEXT, chunk INTEGER, scope TEXT, body TEXT);
         INSERT INTO documents VALUES(7, 't', 'r', 'a', 3, 'trajectory', 0, 'r1', 'only in the index');
         INSERT INTO documents VALUES(8, 't', 'r', 'a', 3, 'trajectory', 1, 'r1', 'index again');
         CREATE VIRTUAL TABLE search USING fts5(scope, body, content='documents', content_rowid='doc_id');
         INSERT INTO search(search) VALUES('rebuild');",
    )
    .unwrap();
    drop(conn);
    let query = SearchQuery {
        q: "index".into(),
        run_id: Some("r".into()),
        limit: None,
    };
    let hits = index::search(&Default::default(), &runs, &query).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(
        (hits[0].step_id, hits[0].task_id.as_deref()),
        (Some(3), Some("a"))
    );
    let ids = || {
        index::sql(
            &Default::default(),
            &runs,
            "SELECT run_id FROM runs ORDER BY run_id",
            10,
        )
        .unwrap()
        .rows
    };
    assert_eq!(ids(), [[json!("indexed")]]);

    write_run(&runs, "later", RunStatus::Completed);
    let later = fs::File::open(runs.join("later/meta.json")).unwrap();
    let soon = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
    later.set_modified(soon).unwrap();
    assert_eq!(ids(), [[json!("later")], [json!("r")]]);
    assert!(
        index::search(&Default::default(), &runs, &query)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn rollouts_are_valid_chat() {
    let steps = [
        step(1, StepKind::Thinking, "hmm"),
        step(2, StepKind::Assistant, "looking"),
        call(3, "c1", "ls", "README"),
        step(4, StepKind::Error, "529 overloaded"),
        step(5, StepKind::Assistant, "done"),
    ];
    let (prompt, completion) = verifiers::conversation(&steps, Some("fix it"));
    assert_eq!(prompt, [json!({"role": "user", "content": "fix it"})]);
    assert_eq!(
        completion,
        [
            json!({
                "role": "assistant",
                "content": "looking",
                "reasoning_content": "hmm",
                "tool_calls": [{
                    "id": "c1",
                    "type": "function",
                    "function": {"name": "bash", "arguments": "{\"command\":\"ls\"}"},
                }],
            }),
            json!({"role": "tool", "tool_call_id": "c1", "content": "README"}),
            json!({"role": "assistant", "content": "done"}),
        ]
    );
}

#[test]
fn exports_find_tasks_outside_the_default_roots() {
    let dir = tempfile::tempdir().unwrap();
    let task = |name: &str| {
        let path = dir.path().join(name);
        fs::create_dir(&path).unwrap();
        fs::write(path.join("task.toml"), "").unwrap();
        fs::write(path.join("instruction.md"), "fix it").unwrap();
        path
    };
    let (pinned, listed) = (task("adhoc-pinned"), task("adhoc-listed"));
    let runs = dir.path().join("runs");
    write_run(&runs, "r", RunStatus::Completed);
    let layout = source::local_run(&runs, "r").unwrap().unwrap().local;
    let pins = json!([{"id": "adhoc-pinned", "path": pinned, "digest": "x"}]);
    fs::write(runs.join("r/tasks.json"), pins.to_string()).unwrap();
    let spec = RunSpec {
        tasks: vec![listed.to_str().unwrap().into(), "plain-id".into()],
        ..Default::default()
    };
    let paths = verifiers::recorded_paths(layout.as_ref(), &spec).unwrap();
    for id in ["adhoc-pinned", "adhoc-listed"] {
        assert_eq!(
            verifiers::find_task(id, &paths, &Default::default())
                .unwrap()
                .instruction,
            "fix it"
        );
    }
    assert!(verifiers::find_task("adhoc-missing", &paths, &Default::default()).is_none());
}

#[test]
fn formats() {
    assert_eq!(source::last_lines("a\nb\nc\n", 2), "b\nc\n");
    assert_eq!(source::last_lines("a", 5), "a");
    assert_eq!(source::last_lines("a\n", 0), "");
    assert_eq!(duration(61_000), "1m01s");
    assert_eq!(money(0.0123), "$0.0123");
    assert_eq!(text_of(&json!([{"type": "text", "text": "x"}])), "x");
}
