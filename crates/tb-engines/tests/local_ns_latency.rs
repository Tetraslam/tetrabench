//! `local-ns` prepare + exec + destroy, as the daemon drives it.
use anyhow::{Result, ensure};
use futures_util::future::try_join_all;
use std::{
    fs,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use tb_core::TaskSpec;
use tb_engines::{EngineRegistry, ExecRequest, SandboxEngine, SandboxPhase, SandboxRequest};

/// SPEC: sandbox spawn + exec + teardown.
const BUDGET: Duration = Duration::from_millis(35);

fn task(dir: &Path, files: usize) -> Result<TaskSpec> {
    let workspace = dir.join("environment/workspace");
    for i in 0..files {
        let sub = workspace.join(format!("d{}", i / 20));
        fs::create_dir_all(&sub)?;
        fs::write(sub.join(format!("f{i}")), format!("{i}\n").repeat(1_000))?;
    }
    Ok(TaskSpec {
        path: dir.into(),
        ..Default::default()
    })
}

/// Durations of prepare, exec, destroy, and the whole.
async fn lifecycle(
    engine: Arc<dyn SandboxEngine>,
    task: TaskSpec,
    phase: SandboxPhase,
) -> Result<[Duration; 4]> {
    let request = SandboxRequest::new("latency", "trial", task, phase);
    let begun = Instant::now();
    let sandbox = engine.prepare(request).await?;
    let prepared = begun.elapsed();
    let output = sandbox.exec(ExecRequest::new(["true"])).await?;
    let ran = begun.elapsed();
    sandbox.destroy().await?;
    let total = begun.elapsed();
    ensure!(output.exit_code == 0, "{output:?}");
    Ok([prepared, ran - prepared, total - ran, total])
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "timing: cargo test --release -p tb-engines --test local_ns_latency -- --ignored --nocapture"]
async fn local_ns_lifecycle_is_under_35_ms() -> Result<()> {
    let engine = EngineRegistry::default().get("local-ns")?;
    ensure!(
        engine
            .health()
            .await?
            .capabilities
            .contains(&"namespaces".into()),
        "namespaces unavailable"
    );
    let mut slow = Vec::new();
    for (name, files, phase, width, rounds) in [
        ("agent", 3, SandboxPhase::Agent, 1, 200),
        ("verifier", 3, SandboxPhase::Verifier, 1, 200),
        ("agent, 500 files", 500, SandboxPhase::Agent, 1, 100),
        ("agent x8", 3, SandboxPhase::Agent, 8, 50),
        ("verifier x8", 3, SandboxPhase::Verifier, 8, 50),
    ] {
        // On the target's filesystem, so that btrfs hosts measure reflinks.
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
        let task = task(dir.path(), files)?;
        let mut samples = Vec::new();
        for _ in 0..rounds {
            let batch =
                (0..width).map(|_| tokio::spawn(lifecycle(engine.clone(), task.clone(), phase)));
            for sample in try_join_all(batch).await? {
                samples.push(sample?);
            }
        }
        println!("{name}:");
        for (i, part) in ["prepare", "exec", "destroy", "total"].iter().enumerate() {
            let mut times: Vec<_> = samples.iter().map(|sample| sample[i]).collect();
            times.sort();
            let at = |percent| times[(times.len() - 1) * percent / 100];
            println!(
                "  {part:8} p50 {:>8.2?}  p95 {:>8.2?}  p99 {:>8.2?}  max {:>8.2?}",
                at(50),
                at(95),
                at(99),
                at(100)
            );
            if *part == "total" && at(50) >= BUDGET {
                slow.push(format!("{name}: median {:?}", at(50)));
            }
        }
    }
    assert!(slow.is_empty(), "over {BUDGET:?}: {slow:#?}");
    Ok(())
}
