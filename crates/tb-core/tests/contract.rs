use std::fs;
use tb_core::*;

#[test]
fn profile_resolution_keeps_auth_out_of_the_run() -> anyhow::Result<()> {
    let cfg: TbConfig = toml::from_str(
        r#"
        [profiles.work]
        engine = "local-ns"
        attempts = 3
        models = ["provider/model"]
        [profiles.work.harnesses.opencode]
        auth = "opa:op://Agents/provider/key"
        "#,
    )?;
    let resolved = cfg.with_profile("work")?;
    let mut spec = RunSpec::from(&resolved.defaults);
    spec.tasks.push("example".into());
    assert_eq!(spec.engine, "local-ns");
    assert_eq!(spec.expand("example")?.len(), 3);
    let snapshot = serde_json::to_string(&spec)?;
    assert!(!snapshot.contains("op://"));
    assert!(!snapshot.contains("auth"));
    Ok(())
}

#[test]
fn finished_matrix_survives_restart_and_export() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let spec: CreateRunRequest = serde_json::from_str(
        r#"{"tasks":["systems/clock"],"mods":["baseline","patched"],"mod_digests":{"patched":"abc"},"k":2}"#,
    )?;
    let mut run = RunRecord {
        run_id: "run-contract".into(),
        spec,
        status: RunStatus::Running,
        ..Default::default()
    };
    let writer = RunWriter::create(root.path(), &run)?;
    let mut rows: Vec<_> = run.spec.expand(&run.run_id)?.collect();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[2].mod_digest, "abc");
    assert!(matches!(
        writer.finish_trial(&rows[0]),
        Err(StoreError::IncompleteTrial(_))
    ));
    for row in &mut rows {
        row.reward = Some(RewardRecord::parse_json(
            r#"{"score":1,"metrics":{"latency_ms":0.12345678901234568}}"#,
        )?);
        row.status = TrialStatus::Passed;
        row.ended_at = Some("2026-01-01T00:01:00Z".into());
        writer.finish_trial(row)?;
    }
    drop(writer);
    let writer = RunWriter::resume(root.path(), &run)?;
    let layout = writer.layout();
    assert_eq!(
        fs::read_to_string(layout.metrics_jsonl())?.lines().count(),
        4
    );
    for row in &rows {
        let trial = layout.trial(&row.trial_id)?;
        assert_eq!(trial.read_record()?, *row);
        assert_eq!(
            Some(RewardRecord::read_json(trial.reward_json())?),
            row.reward
        );
    }
    run.status = RunStatus::Completed;
    writer.update_meta(&run)?;
    assert_eq!(layout.read_run()?, run);
    write_trials_parquet(layout.results_parquet(), &rows)?;
    assert_eq!(read_trials_parquet(layout.results_parquet())?, rows);
    Ok(())
}
