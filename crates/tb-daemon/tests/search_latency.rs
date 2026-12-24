//! p99 of each kind of search over 100k steps, directly and through `GET /api/search`.
//! One p99 over a mix of queries would hide a slow kind.
use anyhow::{Result, ensure};
use std::time::{Duration, Instant};
use tb_core::*;
use tb_daemon::{Daemon, db::Db, router};
use tokio::net::TcpListener;

const TRIALS: usize = 50;
const STEPS: usize = 2_000;
const ROUNDS: usize = 200;
/// SPEC: SQLite FTS5 search over 100k indexed steps.
const BUDGET: Duration = Duration::from_millis(5);

const QUERIES: [(&str, Option<&str>); 18] = [
    // Rare, common, and both.
    ("needle7", None),
    ("cargo", None),
    ("cargo test error", None),
    ("cargo needle7", None),
    ("\"cargo test\"", None),
    ("w17 w42", None),
    ("w9000", None),
    // Two common words that never meet, so every match is walked.
    ("evenly oddly", None),
    ("evenly oddly", Some("run3")),
    ("\"test cargo\"", None),
    ("cargo test error w1 w2 w3 w4 w5", None),
    // Prefixes, and the last word retried as one.
    ("nee*", None),
    ("car", None),
    ("cargo needl", None),
    // Within a run.
    ("cargo", Some("run3")),
    ("cargo needle7 w1", Some("run7")),
    ("absent", Some("run3")),
    ("absent", None),
];

fn fill(db: &Db) -> Result<()> {
    let mut seed = 1u64;
    let mut word = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let x = (seed >> 33) as f64 / (1u64 << 31) as f64;
        // Log-uniform, which is Zipf's law.
        format!("w{}", 10_000f64.powf(x) as u32)
    };
    for i in 0..TRIALS {
        let run_id = format!("run{}", i % 10);
        if i < 10 {
            db.upsert_run(&RunRecord {
                run_id: run_id.clone(),
                ..Default::default()
            })?;
        }
        let trial = TrialRecord {
            trial_id: format!("trial{i}"),
            run_id,
            task_id: "task".into(),
            ..Default::default()
        };
        db.upsert_trial(&trial)?;
        let steps: Vec<_> = (0..STEPS)
            .map(|step| {
                let parity = ["evenly", "oddly"][step % 2];
                let needle = (i * STEPS + step) % 1_000;
                let mut text = format!("cargo test error {parity} needle{needle}");
                for _ in 0..80 {
                    text.push(' ');
                    text.push_str(&word());
                }
                AtifStep::new(step as u64 + 1, StepKind::Assistant, text)
            })
            .collect();
        db.index_steps(&trial, &steps)?;
    }
    ensure!(db.stats()?.steps == (TRIALS * STEPS) as u64);
    Ok(())
}

fn report(kind: &str, (q, run): (&str, Option<&str>), mut times: Vec<Duration>) -> bool {
    times.sort();
    let at = |percent| times[(times.len() - 1) * percent / 100];
    println!(
        "{kind:4} {q:32} {:5} p50 {:>9.1?}  p99 {:>9.1?}  max {:>9.1?}",
        run.unwrap_or("-"),
        at(50),
        at(99),
        at(100)
    );
    at(99) < BUDGET
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "timing: cargo test --release -p tb-daemon --test search_latency -- --ignored --nocapture"]
async fn each_search_over_100k_steps_is_under_5_ms_p99() -> Result<()> {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let mut config = TbConfig::default();
    config.eventsd_url.clear();
    config.paths.data_dir = dir.path().join("data");
    config.paths.cache_dir = dir.path().join("cache");
    let state = Daemon::open(
        config,
        DiscoverOptions {
            roots: vec![dir.path().into()],
            ..Default::default()
        },
    )?;
    let begun = Instant::now();
    fill(&state.db)?;
    println!("indexed in {:.1?}", begun.elapsed());

    let tcp = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/api/search", tcp.local_addr()?);
    let app = router(state.clone());
    tokio::spawn(async move { axum::serve(tcp, app).await });
    let client = reqwest::Client::builder().no_proxy().build()?;

    let mut slow = Vec::new();
    for query in QUERIES {
        let (q, run_id) = query;
        let search = SearchQuery {
            q: q.into(),
            run_id: run_id.map(Into::into),
            limit: None,
        };
        let found = state.db.search(&search)?;
        let missing = ["absent", "evenly oddly", "\"test cargo\""].contains(&q);
        assert_eq!(found.is_empty(), missing, "{q}");
        let mut direct = Vec::new();
        let mut http = Vec::new();
        for _ in 0..ROUNDS {
            let begun = Instant::now();
            state.db.search(&search)?;
            direct.push(begun.elapsed());

            let begun = Instant::now();
            let response = client.get(&url).query(&search).send().await?;
            let hits: Vec<SearchHit> = response.error_for_status()?.json().await?;
            http.push(begun.elapsed());
            // The endpoint's default limit is higher.
            assert!(hits.len() >= found.len());
        }
        for (kind, times) in [("db", direct), ("http", http)] {
            if !report(kind, query, times) {
                slow.push(format!("{kind} {q} {run_id:?}"));
            }
        }
    }
    assert!(slow.is_empty(), "p99 over {BUDGET:?}: {slow:#?}");
    Ok(())
}
