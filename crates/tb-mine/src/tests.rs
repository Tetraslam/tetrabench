use crate::*;
use rusqlite::Connection;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
};

fn fixture() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("opencode.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(r#"
    CREATE TABLE session(id TEXT PRIMARY KEY, parent_id TEXT, title TEXT, directory TEXT, time_created INTEGER, time_updated INTEGER);
    CREATE TABLE session_v2 AS SELECT * FROM session;
    CREATE TABLE message(id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);
    CREATE TABLE part(id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, data TEXT);
    CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,seq INTEGER,time_created INTEGER,data TEXT);
    CREATE TABLE session_part(message_id TEXT,session_id TEXT,ordinal INTEGER,type TEXT,call_id TEXT,time_created INTEGER,data TEXT, PRIMARY KEY(message_id,ordinal));
    CREATE INDEX parts ON session_part(session_id,message_id,ordinal);
    CREATE INDEX legacy_parts ON part(session_id);
    CREATE INDEX legacy_message ON part(message_id,id);
    CREATE INDEX messages ON session_message(session_id,type,seq);
    INSERT INTO session VALUES('old',NULL,'Linux daemon crash','/home/alice/systems',1,1001), ('new',NULL,'pre-migration','/',1,2);
    INSERT INTO message VALUES('u','old',1,'{"role":"user"}'),('a','old',2,'{"role":"assistant"}');
    INSERT INTO part VALUES('1','u','old',1,'{"type":"text","text":"Fix worker crash in /home/alice/src/worker.rs"}'),
      ('2','a','old',2,'{"type":"tool","tool":"edit","state":{"status":"completed","input":{"filePath":"/home/alice/src/worker.rs"}}}'),
      ('3','a','old',3,'{"type":"tool","tool":"bash","state":{"status":"error","error":"error: panic API_KEY=hide_me"}}');
    INSERT INTO session_v2 VALUES('new',NULL,'Optimize GPU latency and retry','/home/alice/inference',1000,unixepoch()*1000),
      ('child','new','Crash failure','/',1,2),('quiet',NULL,NULL,'/tmp',2,3);
    INSERT INTO session_message VALUES('x','new','user',1,1000,'{"text":"Reduce latency for alice@example.com using token=hide_me"}'),
      ('y','new','assistant',2,1001,'{"content":[{"type":"tool","id":"inline","name":"grep","state":{"input":{"pattern":"abc"}}}]}'),
      ('z','new','user',3,1002,'{"text":"Still broken, p99 must stay under 5 ms instead."}'),
      ('other','child','user',1,1000,'{"text":"do not copy this"}');
    INSERT INTO session_part VALUES('y','new',1,'tool','t',1001,'{"name":"read","type":"tool","state":{"input":{"path":"/home/alice/src/lib.rs"}}}'),
      ('y','new',2,'tool','b',1002,'{"name":"bash","type":"tool","state":{"input":{"command":"cargo test"},"status":"error","error":"error: timeout password=hide_me"}}'),
      ('y','new',3,'tool','c',1003,'{"name":"bash","type":"tool","state":{"input":{"command":"cargo test"},"status":"completed"}}');
    "#).unwrap();
    (dir, path)
}

#[test]
fn opens_read_only_and_tolerates_partial_databases() {
    let (_dir, path) = fixture();
    let missing = path.with_extension("missing");
    assert!(db::open(&missing).is_err());
    assert!(!missing.exists());
    let conn = db::open(&path).unwrap();
    for (key, expected) in [("query_only", 1), ("temp_store", 2), ("busy_timeout", 2000)] {
        assert_eq!(
            conn.query_row(&format!("PRAGMA {key}"), [], |r| r.get::<_, i64>(0))
                .unwrap(),
            expected
        );
    }
    assert!(conn.execute("DELETE FROM session", []).is_err());
    let partial = Connection::open(&missing).unwrap();
    assert!(
        scan_sessions(&missing, &Default::default())
            .unwrap()
            .is_empty()
    );
    partial
        .execute_batch("CREATE TABLE session(id TEXT); INSERT INTO session VALUES('solo');")
        .unwrap();
    assert_eq!(
        scan_sessions(&missing, &Default::default()).unwrap().len(),
        1
    );
    assert!(inspect_session(&missing, "missing").is_err());
    assert_eq!(
        inspect_session(&missing, "solo")
            .unwrap()
            .session
            .tool_calls,
        0
    );
}

#[test]
fn skips_unindexed_parts_and_bad_payloads_when_scanning() {
    let (_dir, path) = fixture();
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP INDEX parts;
         UPDATE session_message SET data='{' WHERE id='x';
         INSERT INTO session_part VALUES('y','new',5,'tool','broken',1004,'bad JSON');",
    )
    .unwrap();
    assert!(!db::schemas(&conn).unwrap()[0].indexed_parts);
    let rows = scan_sessions(path, &Default::default()).unwrap();
    assert_eq!(rows[0].session_id, "new");
    assert_eq!(rows[0].tool_calls, 1); // assistant-turn proxy, no part lookup
}

#[test]
fn ranks_roots_and_filters_across_generations() {
    let (_dir, path) = fixture();
    let scan = |filter| scan_sessions(&path, &filter).unwrap();
    let rows = scan(Default::default());
    assert_eq!(
        rows.iter()
            .map(|s| s.session_id.as_str())
            .collect::<Vec<_>>(),
        ["new", "old", "quiet"]
    );
    assert!(rows[0].tags.contains(&"subagents".into()));
    assert_eq!((rows[0].tool_calls, rows[1].tool_calls), (4, 2));
    assert!(!serde_json::to_string(&rows).unwrap().contains("alice"));
    for filter in [
        MineScanFilter {
            query: Some("INFERENCE".into()),
            ..Default::default()
        },
        MineScanFilter {
            limit: Some(1),
            ..Default::default()
        },
        MineScanFilter {
            domain: Some("ml-infra".into()),
            ..Default::default()
        },
        MineScanFilter {
            since_days: Some(1),
            ..Default::default()
        },
        MineScanFilter {
            min_score: Some(rows[0].score - 0.1),
            ..Default::default()
        },
    ] {
        let result = scan(filter);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].session_id, "new");
    }
    assert!(
        scan(MineScanFilter {
            query: Some("%".into()),
            ..Default::default()
        })
        .is_empty()
    );
}

#[test]
fn wal_writer_can_commit_during_a_read_snapshot() {
    let (_dir, path) = fixture();
    let writer = Connection::open(&path).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=0;")
        .unwrap();
    let reader = db::open(&path).unwrap();
    reader
        .execute_batch("BEGIN; SELECT id FROM session LIMIT 1;")
        .unwrap();
    writer
        .execute_batch(
            "BEGIN IMMEDIATE; UPDATE session SET title='Updated' WHERE id='old'; COMMIT;",
        )
        .unwrap();
    let title = || {
        reader
            .query_row("SELECT title FROM session WHERE id='old'", [], |r| {
                r.get::<_, String>(0)
            })
            .unwrap()
    };
    assert_eq!(title(), "Linux daemon crash");
    reader.execute_batch("ROLLBACK;").unwrap();
    assert_eq!(title(), "Updated");
}

#[test]
fn user_rework_breaks_a_metadata_tie() {
    let (_dir, path) = fixture();
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(r#"
        INSERT INTO session_v2 VALUES ('answer',NULL,'Worker','/',1,2),('rework',NULL,'Worker','/',1,2);
        INSERT INTO session_message VALUES ('simple','answer','user',1,1,'{"text":"Describe the worker"}'),
          ('fix','rework','user',1,1,'{"text":"Retry after a deadlock"}');
    "#).unwrap();
    let rows = scan_sessions(
        path,
        &MineScanFilter {
            query: Some("worker".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rows[0].session_id, "rework");
    assert!(rows[0].score > rows[1].score);
    assert_eq!(rows[0].retries, 1);
}

#[test]
fn inspects_only_requested_session_and_redacts_all_surfaces() {
    let (_dir, path) = fixture();
    for (id, tools, file, goal) in [
        ("old", 2, "worker.rs", "Fix worker"),
        ("new", 4, "lib.rs", "Reduce latency"),
    ] {
        let detail = inspect_session(&path, id).unwrap();
        let serialized = serde_json::to_string(&detail).unwrap();
        for private in ["hide_me", "alice", "do not copy this"] {
            assert!(!serialized.contains(private));
        }
        assert_eq!(detail.session.tool_calls, tools);
        assert!(detail.diffs.iter().any(|s| s.contains(file)));
        assert!(!detail.errors.is_empty());
        let preview = detail.draft_preview.unwrap();
        assert!(preview.contains(goal));
        if id == "new" {
            assert!(preview.contains("5 ms"));
            assert!(preview.contains("Correction:"));
            assert!(preview.contains("`bash`: 2"));
            assert!(detail.session.retries > 0);
        }
    }
}

#[test]
fn drafts_validate_and_never_overwrite() {
    let (dir, path) = fixture();
    for id in ["old", "new"] {
        let out = dir.path().join(id);
        if id == "old" {
            fs::create_dir(&out).unwrap();
        }
        let draft = draft_task(&path, id, &out, &Default::default()).unwrap();
        assert_eq!(draft.task_dir, out);
        assert!(tb_core::validate_task(&out).valid);
        assert!(out.join("environment/workspace").is_dir());
        for file in [
            "task.toml",
            "instruction.md",
            "environment/Dockerfile",
            "solution/solve.sh",
            "tests/test.sh",
        ] {
            let contents = fs::read_to_string(out.join(file)).unwrap();
            assert!(!contents.contains("alice") && !contents.contains("hide_me"));
            if file.ends_with(".sh") {
                assert_ne!(
                    fs::metadata(out.join(file)).unwrap().permissions().mode() & 0o111,
                    0
                );
            }
            if file == "task.toml" {
                assert!(contents.contains(&format!("source_session_id = \"{id}\"")));
            }
            if file == "instruction.md" && id == "new" {
                assert!(contents.contains("5 ms"));
                assert!(!contents.contains("Session evidence"));
            }
        }
        assert!(draft_task(&path, id, &out, &Default::default()).is_err());
    }
    let link = dir.path().join("link");
    symlink(dir.path(), &link).unwrap();
    assert!(draft_task(&path, "new", &link.join("unsafe"), &Default::default()).is_err());
    assert!(!dir.path().join("unsafe").exists());
}
