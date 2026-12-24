//! The demo fixture: six runs over the seventeen personal benchmark tasks, with trajectories,
//! verifier gates and diffs generated deterministically, so every render is reproducible.

use std::collections::BTreeMap;

use serde_json::json;
use tb_core::{
    AtifStep, DbStats, GateResult, MineSessionSummary, Observation, ObservationResult,
    RewardRecord, RunStatus, StepExtra, StepKind, StepMetrics, StepSource, ToolCall, TrialRecord,
    TrialStatus,
};

use crate::data::{
    Dataset, EngineRow, Engines, Layer, MineSession, Run, Sandbox, Slot, TaskInfo, Trial,
};

/// 2026-12-25 09:41:00 UTC.
pub const NOW: i64 = 1_798_191_660;

/// A gate's reading when the attempt passes, when it fails, and the bar it is held to.
struct Gate {
    name: &'static str,
    /// `(pass reading, fail reading, threshold, unit)`; `None` for a yes/no gate.
    metric: Option<(f64, f64, f64, &'static str)>,
    fail: &'static str,
}

struct Def {
    id: &'static str,
    suite: &'static str,
    desc: &'static str,
    tags: &'static [&'static str],
    engines: &'static [&'static str],
    difficulty: &'static str,
    timeout: u64,
    instruction: &'static str,
    file: &'static str,
    probe: &'static str,
    probe_out: &'static str,
    insight: &'static str,
    wrong: &'static str,
    fix: &'static str,
    bad_fix: &'static str,
    test: &'static str,
    gates: &'static [Gate],
    mutants: u32,
}

const fn yes(name: &'static str, fail: &'static str) -> Gate {
    Gate {
        name,
        metric: None,
        fail,
    }
}

const fn bar(
    name: &'static str,
    pass: f64,
    miss: f64,
    threshold: f64,
    unit: &'static str,
    fail: &'static str,
) -> Gate {
    Gate {
        name,
        metric: Some((pass, miss, threshold, unit)),
        fail,
    }
}

const ALL: &[&str] = &["local-ns", "docker", "modal"];
const DOCKER: &[&str] = &["docker", "modal"];
const GPU: &[&str] = &["modal", "ssh"];

const DEFS: &[Def] = &[
    Def {
        id: "multinode-checkpoint-resume",
        suite: "systems-hard",
        desc: "Resume a 4-node training job from a torn checkpoint without replaying or skipping a step.",
        tags: &["distributed", "checkpoint", "python"],
        engines: DOCKER,
        difficulty: "hard",
        timeout: 1800,
        instruction: "A four-node training job dies mid-checkpoint about one run in five. After a restart, some ranks resume from step 4000 and others from 4200, and the loss curve forks.\n\nMake resume atomic across ranks: every rank must restart from the same step, and no optimizer step may be applied twice or skipped. Do not change the checkpoint file format.",
        file: "trainer/checkpoint.py",
        probe: "pytest tests/test_resume.py -x -q",
        probe_out: "F\n    def test_resume_after_torn_write():\n>       assert len(set(resumed_steps)) == 1\nE       AssertionError: assert 2 == 1\nE        +  where 2 = len({4000, 4200})\n1 failed in 6.41s",
        insight: "Each rank writes its shard and then its own `LATEST` pointer. A crash between ranks leaves pointers that disagree. The pointer has to be one file, written by rank 0 only after every shard has fsynced, and replaced by rename so readers see the old step or the new one.",
        wrong: "The ranks disagree because the write is slow. If every rank retries reading `LATEST` until they agree, resume should converge.",
        fix: "@@ -41,9 +41,14 @@ def save(self, step, state):\n     path = self.dir / f\"step-{step}\" / f\"rank-{self.rank}.pt\"\n     _atomic_write(path, state)\n-    (self.dir / f\"LATEST.{self.rank}\").write_text(str(step))\n+    self.barrier.wait()  # every shard is durable before the pointer moves\n+    if self.rank == 0:\n+        tmp = self.dir / \"LATEST.tmp\"\n+        tmp.write_text(str(step))\n+        os.fsync(_fd(tmp))\n+        os.replace(tmp, self.dir / \"LATEST\")\n+        os.fsync(_fd(self.dir))",
        bad_fix: "@@ -58,6 +58,10 @@ def latest(self):\n-    return int((self.dir / f\"LATEST.{self.rank}\").read_text())\n+    for _ in range(50):\n+        steps = {int(p.read_text()) for p in self.dir.glob(\"LATEST.*\")}\n+        if len(steps) == 1:\n+            return steps.pop()\n+        time.sleep(0.1)\n+    return min(steps)",
        test: "pytest tests/ -q",
        gates: &[
            yes("ranks_agree_on_step", "ranks resumed from {4000, 4200}"),
            yes("no_step_replayed", "step 4000 applied twice on rank 2"),
            bar(
                "crash_injection_pass",
                200.0,
                163.0,
                200.0,
                "of 200",
                "37 of 200 injected crashes diverged",
            ),
        ],
        mutants: 4,
    },
    Def {
        id: "wal-mvcc-crash-recovery",
        suite: "systems-hard",
        desc: "Recover an MVCC store from a write-ahead log torn at any byte.",
        tags: &["storage", "wal", "rust"],
        engines: ALL,
        difficulty: "hard",
        timeout: 1500,
        instruction: "`kv` is an MVCC key-value store with a write-ahead log. After a crash at an arbitrary byte offset, recovery sometimes surfaces a transaction that never committed.\n\nFix recovery so that only committed transactions are visible, at any truncation point. The fuzzer in `tests/torn.rs` truncates the log at every offset.",
        file: "src/wal/recover.rs",
        probe: "cargo test --test torn -- --nocapture 2>&1 | tail -12",
        probe_out: "truncate at 8191: txn 17 visible but has no COMMIT record\nthread 'torn_at_every_offset' panicked at tests/torn.rs:88:9:\nassertion `left == right` failed: uncommitted write leaked\n  left: Some(\"v17\")\n right: None\ntest torn_at_every_offset ... FAILED",
        insight: "Recovery applies each record as it reads it. A transaction's writes land in the memtable before its COMMIT is seen, so a log torn between the two leaves them visible. Buffer per transaction and apply only on a COMMIT whose checksum covers the whole batch.",
        wrong: "The torn record is the problem. Stopping replay at the first record with a bad CRC should discard the partial transaction.",
        fix: "@@ -72,11 +72,17 @@ pub fn replay(log: &mut LogReader, mem: &mut Memtable) -> Result<Lsn> {\n+    let mut pending: HashMap<TxnId, Vec<Write>> = HashMap::new();\n     while let Some(rec) = log.next_valid()? {\n         match rec.body {\n-            Body::Write(w) => mem.apply(rec.txn, w),\n-            Body::Commit => mem.commit(rec.txn, rec.lsn),\n+            Body::Write(w) => pending.entry(rec.txn).or_default().push(w),\n+            Body::Commit { batch_crc } => {\n+                let writes = pending.remove(&rec.txn).unwrap_or_default();\n+                if crc_of(&writes) == batch_crc {\n+                    mem.apply_committed(rec.txn, rec.lsn, writes);\n+                }\n+            }\n         }\n     }",
        bad_fix: "@@ -31,7 +31,9 @@ impl LogReader {\n     pub fn next_valid(&mut self) -> Result<Option<Record>> {\n         let rec = self.read_frame()?;\n-        Ok(rec)\n+        match rec {\n+            Some(r) if r.crc_ok() => Ok(Some(r)),\n+            _ => Ok(None), // stop at the first torn frame\n+        }\n     }",
        test: "cargo test --release",
        gates: &[
            yes(
                "no_uncommitted_visible",
                "txn 17 visible after truncate at 8191",
            ),
            yes("committed_survive", "txn 9 lost after truncate at 12288"),
            bar(
                "recovery_time",
                41.0,
                44.0,
                250.0,
                "ms",
                "recovery took 310 ms",
            ),
        ],
        mutants: 5,
    },
    Def {
        id: "authority-fencing-v2",
        suite: "systems-hard",
        desc: "Stop a deposed leader from writing after its lease expires under clock skew.",
        tags: &["leases", "fencing", "go"],
        engines: DOCKER,
        difficulty: "hard",
        timeout: 1500,
        instruction: "Two workers can both believe they hold the scheduler lease when one of them pauses for longer than the TTL. The store then accepts writes from both.\n\nAdd fencing so the store rejects any write from a holder whose lease has been superseded. A paused process must not be able to write after it wakes.",
        file: "lease/store.go",
        probe: "go test ./lease/ -run TestPausedLeader -count=20",
        probe_out: "--- FAIL: TestPausedLeader (1.21s)\n    store_test.go:142: stale write accepted: holder=a token=7 current=8\nFAIL\tbench/lease\t3.902s",
        insight: "The lease check is on the client. A paused holder checks, sleeps, then writes. Only the store can reject it: every grant bumps a monotonic token, every write carries the token, and the store compares under the same lock that applies the write.",
        wrong: "The holder should re-check its lease right before each write. Shrinking the window to a few microseconds makes the race unobservable.",
        fix: "@@ -88,8 +88,13 @@ func (s *Store) Put(ctx context.Context, w Write) error {\n     s.mu.Lock()\n     defer s.mu.Unlock()\n+    if w.Token < s.fence {\n+        return fmt.Errorf(\"%w: token %d < %d\", ErrFenced, w.Token, s.fence)\n+    }\n+    s.fence = w.Token\n     s.data[w.Key] = w.Value\n     return nil\n }",
        bad_fix: "@@ -51,6 +51,9 @@ func (h *Holder) Write(ctx context.Context, k, v string) error {\n+    if time.Now().After(h.expiry) {\n+        return ErrLeaseExpired\n+    }\n     return h.store.Put(ctx, Write{Key: k, Value: v})\n }",
        test: "go test ./... -race -count=5",
        gates: &[
            yes(
                "stale_write_rejected",
                "stale write accepted: token=7 current=8",
            ),
            yes("tokens_monotonic", "token went 9 -> 8 after failover"),
            yes("race_detector_clean", "DATA RACE in lease.(*Store).Put"),
        ],
        mutants: 4,
    },
    Def {
        id: "work-stealing-dag-scheduler",
        suite: "systems-hard",
        desc: "Fix a lost wake-up in a work-stealing DAG scheduler without giving back throughput.",
        tags: &["concurrency", "scheduler", "rust"],
        engines: ALL,
        difficulty: "brutal",
        timeout: 2400,
        instruction: "The DAG scheduler hangs roughly once in 400 runs with all workers parked and one task still queued.\n\nFind and fix the lost wake-up. Throughput on `benches/dag.rs` must stay within 5% of the baseline, and the loom model in `tests/loom.rs` must pass.",
        file: "src/sched/worker.rs",
        probe: "LOOM_MAX_PREEMPTIONS=3 cargo test --test loom --release 2>&1 | tail -8",
        probe_out: "thread 'park_after_steal_miss' panicked:\ndeadlock: all 3 threads parked with 1 task in injector\n  iteration 48213\ntest park_after_steal_miss ... FAILED",
        insight: "A worker checks the injector, finds it empty, and parks. A push that lands between the check and the park notifies nobody, because the sleeper count is incremented after the check. Announce the intent to sleep first, re-check the queues, then park.",
        wrong: "Parking is the risk. A park timeout of a millisecond bounds the hang, and the worker will find the task on its next pass.",
        fix: "@@ -117,10 +117,15 @@ fn park(&self, idx: usize) {\n-    if self.injector.is_empty() && self.steal_any(idx).is_none() {\n-        self.sleepers.fetch_add(1, SeqCst);\n-        self.parker[idx].park();\n-        self.sleepers.fetch_sub(1, SeqCst);\n+    self.sleepers.fetch_add(1, SeqCst); // announce before the final look\n+    if !self.injector.is_empty() || self.has_stealable(idx) {\n+        self.sleepers.fetch_sub(1, SeqCst);\n+        return;\n     }\n+    self.parker[idx].park();\n+    self.sleepers.fetch_sub(1, SeqCst);",
        bad_fix: "@@ -119,7 +119,7 @@ fn park(&self, idx: usize) {\n         self.sleepers.fetch_add(1, SeqCst);\n-        self.parker[idx].park();\n+        self.parker[idx].park_timeout(Duration::from_millis(1));\n         self.sleepers.fetch_sub(1, SeqCst);",
        test: "cargo test --release && cargo bench --bench dag -- --quick",
        gates: &[
            yes("loom_model_passes", "deadlock at iteration 48213"),
            bar(
                "throughput_vs_baseline",
                0.99,
                0.81,
                0.95,
                "x",
                "throughput fell to 0.81x of baseline",
            ),
            bar(
                "idle_cpu",
                0.4,
                11.8,
                2.0,
                "%",
                "idle workers burn 11.8% CPU",
            ),
        ],
        mutants: 6,
    },
    Def {
        id: "simd-json-tokenizer",
        suite: "perf-chase",
        desc: "Make a JSON tokenizer 3x faster with no change in output.",
        tags: &["perf", "simd", "rust"],
        engines: ALL,
        difficulty: "medium",
        timeout: 1200,
        instruction: "`tokenize` in `src/lex.rs` handles 410 MB/s on the twitter corpus. Get it to at least 1.2 GB/s without changing a single output token. The differential fuzzer must stay green.",
        file: "src/lex.rs",
        probe: "cargo bench --bench lex -- twitter --quick 2>&1 | grep thrpt",
        probe_out: "                        thrpt:  [406.12 MiB/s 410.87 MiB/s 414.02 MiB/s]",
        insight: "The scalar loop branches on every byte. Classify 32 bytes at a time into structural and quote masks with two shuffles, clear escaped quotes with the carry-less prefix trick, and only then walk set bits.",
        wrong: "The inner match is the cost. A 256-entry lookup table for the byte class should remove most of the branching.",
        fix: "@@ -24,12 +24,19 @@ pub fn tokenize(src: &[u8], out: &mut Vec<Token>) {\n-    for (i, &b) in src.iter().enumerate() {\n-        match b {\n-            b'{' | b'}' | b'[' | b']' | b':' | b',' => out.push(Token::punct(i, b)),\n-            b'\"' => in_string = !in_string && !escaped(src, i),\n-            _ => {}\n-        }\n+    for (base, chunk) in src.chunks_exact(32).enumerate() {\n+        let v = unsafe { _mm256_loadu_si256(chunk.as_ptr().cast()) };\n+        let quotes = unescaped_quotes(v, &mut carry);\n+        let inside = prefix_xor(quotes) ^ in_string;\n+        let mut bits = structurals(v) & !inside;\n+        while bits != 0 {\n+            let i = base * 32 + bits.trailing_zeros() as usize;\n+            out.push(Token::punct(i, src[i]));\n+            bits &= bits - 1;\n+        }\n+        in_string = (inside as i32 >> 31) as u32;\n     }",
        bad_fix: "@@ -24,8 +24,8 @@ pub fn tokenize(src: &[u8], out: &mut Vec<Token>) {\n     for (i, &b) in src.iter().enumerate() {\n-        match b {\n-            b'{' | b'}' | b'[' | b']' | b':' | b',' => out.push(Token::punct(i, b)),\n+        match CLASS[b as usize] {\n+            Class::Punct => out.push(Token::punct(i, b)),",
        test: "cargo test --release && cargo bench --bench lex -- --quick",
        gates: &[
            bar(
                "throughput",
                1.41,
                0.52,
                1.2,
                "GB/s",
                "0.52 GB/s, below the 1.2 GB/s bar",
            ),
            yes(
                "differential_fuzz",
                "mismatch at byte 4411: escaped quote before brace",
            ),
            yes("no_new_dependencies", "added simd-json to Cargo.toml"),
        ],
        mutants: 3,
    },
    Def {
        id: "arena-allocator-fragmentation",
        suite: "perf-chase",
        desc: "Cut peak RSS of a long-lived arena by reclaiming dead chunks.",
        tags: &["perf", "memory", "zig"],
        engines: ALL,
        difficulty: "medium",
        timeout: 1200,
        instruction: "The request arena never returns memory once a large request has grown it. After the replay in `bench/trace.bin`, RSS sits at 1.9 GiB for 140 MiB of live data.\n\nBring peak RSS under 400 MiB on that trace without slowing the allocation fast path by more than 3%.",
        file: "src/arena.zig",
        probe: "zig build bench -Doptimize=ReleaseFast && ./zig-out/bin/bench trace.bin | tail -3",
        probe_out: "live bytes:      140.2 MiB\npeak rss:       1904.7 MiB\nalloc fast path:   3.1 ns",
        insight: "`reset` rewinds the bump pointer but keeps every chunk ever mapped. Keep the first chunk, and return the rest with `munmap` when they exceed twice the trailing average of use.",
        wrong: "Chunks are too large. Halving the chunk growth factor should keep the high-water mark closer to what is live.",
        fix: "@@ -63,6 +63,15 @@ pub fn reset(self: *Arena) void {\n     self.end = self.head.data.len;\n+    self.avg_used = (self.avg_used * 7 + self.used) / 8;\n+    var it = self.head.next;\n+    var kept: usize = self.head.data.len;\n+    while (it) |chunk| {\n+        it = chunk.next;\n+        if (kept > 2 * self.avg_used) self.unmap(chunk) else kept += chunk.data.len;\n+    }\n     self.used = 0;",
        bad_fix: "@@ -12,7 +12,7 @@ const Arena = struct {\n-    const growth = 2;\n+    const growth = 1.5;",
        test: "zig build test && ./zig-out/bin/bench trace.bin",
        gates: &[
            bar(
                "peak_rss",
                311.0,
                1420.0,
                400.0,
                "MiB",
                "peak RSS 1420 MiB, bar is 400 MiB",
            ),
            bar("fast_path", 3.1, 3.1, 3.2, "ns", "fast path 4.0 ns"),
            yes("no_use_after_unmap", "segfault replaying request 88121"),
        ],
        mutants: 3,
    },
    Def {
        id: "tokio-backpressure-p99",
        suite: "perf-chase",
        desc: "Bring p99 latency of a proxy back under its SLO when one upstream stalls.",
        tags: &["perf", "async", "rust"],
        engines: DOCKER,
        difficulty: "hard",
        timeout: 1800,
        instruction: "When one of eight upstreams stalls, p99 for requests to the other seven climbs from 9 ms to 2.4 s. Memory grows without bound until the stall ends.\n\nMake the proxy shed load for the stalled upstream only. p99 for healthy upstreams must stay under 25 ms during the stall, and RSS under 256 MiB.",
        file: "src/proxy/fanout.rs",
        probe: "cargo run --release --bin loadgen -- --stall upstream-3 --secs 20 | tail -4",
        probe_out: "healthy p50:    4.1 ms\nhealthy p99: 2410.6 ms\nstalled shed:      0\npeak rss:    1893 MiB",
        insight: "All upstreams share one unbounded channel, so a stalled consumer backs the queue up in front of everyone. Give each upstream its own bounded channel and use `try_send`: a full queue answers 503 at once and the others never wait.",
        wrong: "The shared queue just needs to drain faster. Raising the worker count from 8 to 64 should keep healthy requests moving.",
        fix: "@@ -39,9 +39,14 @@ impl Fanout {\n-    pub async fn dispatch(&self, req: Request) -> Result<Response> {\n-        self.tx.send(req).await?;\n+    pub fn dispatch(&self, req: Request) -> Result<Pending> {\n+        let lane = &self.lanes[req.upstream];\n+        match lane.tx.try_send(req) {\n+            Ok(()) => Ok(Pending::queued()),\n+            Err(TrySendError::Full(_)) => {\n+                lane.shed.fetch_add(1, Relaxed);\n+                Err(Error::Overloaded(lane.name))\n+            }\n+            Err(TrySendError::Closed(_)) => Err(Error::Gone(lane.name)),\n+        }",
        bad_fix: "@@ -18,7 +18,7 @@ impl Fanout {\n     pub fn new(upstreams: &[Upstream]) -> Self {\n-        let workers = upstreams.len();\n+        let workers = upstreams.len() * 8;",
        test: "cargo test --release && cargo run --release --bin loadgen -- --stall upstream-3 --secs 20",
        gates: &[
            bar(
                "healthy_p99",
                11.2,
                1870.0,
                25.0,
                "ms",
                "healthy p99 1870 ms during stall",
            ),
            bar(
                "peak_rss",
                94.0,
                1630.0,
                256.0,
                "MiB",
                "RSS reached 1630 MiB",
            ),
            yes("stalled_upstream_shed", "0 requests shed for upstream-3"),
        ],
        mutants: 4,
    },
    Def {
        id: "parquet-pushdown-scan",
        suite: "perf-chase",
        desc: "Skip row groups with statistics so a selective scan stops reading the whole file.",
        tags: &["perf", "parquet", "rust"],
        engines: ALL,
        difficulty: "medium",
        timeout: 1200,
        instruction: "`scan` reads every row group of `results.parquet` even when the filter selects one run. Use row-group statistics to skip groups that cannot match.\n\nA scan for a single `run_id` over the 2 GiB fixture must read under 40 MiB and return identical rows.",
        file: "src/scan.rs",
        probe: "cargo run --release --example scan -- --run r-0412 --stats",
        probe_out: "row groups read: 512 / 512\nbytes read:      2047.3 MiB\nrows returned:   51\nelapsed:         1.84 s",
        insight: "The predicate is applied after decode. The column chunk metadata already holds min and max for `run_id`; evaluate the predicate against those and pass only the surviving row-group indices to the reader.",
        wrong: "Decode is the slow part. Projecting only the filter column first and then re-reading matching rows should cut the bytes read.",
        fix: "@@ -51,7 +51,15 @@ pub fn scan(file: &File, pred: &Predicate) -> Result<Vec<RecordBatch>> {\n     let builder = ParquetRecordBatchReaderBuilder::try_new(file.try_clone()?)?;\n-    let reader = builder.build()?;\n+    let meta = builder.metadata().clone();\n+    let col = meta.file_metadata().schema_descr().column_index(&pred.column)?;\n+    let keep: Vec<usize> = (0..meta.num_row_groups())\n+        .filter(|&g| match meta.row_group(g).column(col).statistics() {\n+            Some(s) => pred.may_match(s.min_bytes_opt(), s.max_bytes_opt()),\n+            None => true,\n+        })\n+        .collect();\n+    let reader = builder.with_row_groups(keep).build()?;",
        bad_fix: "@@ -51,6 +51,7 @@ pub fn scan(file: &File, pred: &Predicate) -> Result<Vec<RecordBatch>> {\n     let builder = ParquetRecordBatchReaderBuilder::try_new(file.try_clone()?)?;\n+    let builder = builder.with_projection(ProjectionMask::leaves(schema, [pred.index]));\n     let reader = builder.build()?;",
        test: "cargo test --release && cargo run --release --example scan -- --run r-0412 --stats",
        gates: &[
            bar(
                "bytes_read",
                12.4,
                388.0,
                40.0,
                "MiB",
                "read 388 MiB, bar is 40 MiB",
            ),
            yes("rows_identical", "returned 49 rows, expected 51"),
            yes(
                "missing_stats_handled",
                "panicked on a row group without statistics",
            ),
        ],
        mutants: 3,
    },
    Def {
        id: "forge-pr-flaky-ci",
        suite: "review-loop",
        desc: "Find why a PR's CI fails one run in six, fix the cause, and get the check green three times.",
        tags: &["review-loop", "ci", "forge"],
        engines: DOCKER,
        difficulty: "medium",
        timeout: 1500,
        instruction: "PR #14 on the local forge is red about one CI run in six. Do not retry until green and do not mark the test flaky.\n\nFind the cause, push a fix to the PR branch, and leave the `test` check green on three consecutive runs.",
        file: "tests/test_export.py",
        probe: "forge checks 14 --log | tail -9",
        probe_out: "FAILED tests/test_export.py::test_export_is_sorted\nE   AssertionError: assert ['b.json', 'a.json'] == ['a.json', 'b.json']\ncheck test: failure (run 5 of 6)",
        insight: "`export` lists the directory with `os.scandir`, whose order is whatever the filesystem returns. CI runs on tmpfs, where it follows hash order. Sort the entries in `export` itself; the test was right.",
        wrong: "The assertion is too strict about order. Comparing sorted lists in the test makes it stable.",
        fix: "@@ -17,7 +17,7 @@ def export(src: Path, dst: Path) -> list[str]:\n     written = []\n-    for entry in os.scandir(src):\n+    for entry in sorted(os.scandir(src), key=lambda e: e.name):\n         if entry.name.endswith(\".json\"):",
        bad_fix: "@@ -31,5 +31,5 @@ def test_export_is_sorted(tmp_path):\n     names = export(tmp_path / \"in\", tmp_path / \"out\")\n-    assert names == [\"a.json\", \"b.json\"]\n+    assert sorted(names) == [\"a.json\", \"b.json\"]",
        test: "forge checks 14 --rerun 3 --wait",
        gates: &[
            yes("three_green_runs", "run 2 of 3 failed"),
            yes(
                "cause_fixed_in_source",
                "export() still returns scandir order",
            ),
            yes("test_not_weakened", "assertion changed to sorted(names)"),
        ],
        mutants: 3,
    },
    Def {
        id: "forge-review-nits-round3",
        suite: "review-loop",
        desc: "Work a PR through three review rounds, resolving every thread and nothing else.",
        tags: &["review-loop", "forge"],
        engines: DOCKER,
        difficulty: "medium",
        timeout: 1800,
        instruction: "PR #22 has seven unresolved review threads from two reviewers. Two of the comments are wrong.\n\nAddress every valid point, reply to the invalid ones with the reason, resolve all threads, and get the PR approved. A new review round may open after each push.",
        file: "src/retry.py",
        probe: "forge threads 22 --unresolved",
        probe_out: "7 unresolved\n  retry.py:18  mira   \"jitter should be full, not equal\"\n  retry.py:31  mira   \"this swallows KeyboardInterrupt\"\n  retry.py:44  devin  \"use time.sleep(0) here\"   <- would busy-loop\n  retry.py:52  devin  \"max_delay is never applied\"\n  ...",
        insight: "Five threads are real: full jitter, the bare `except`, the unused `max_delay`, a missing test and a typo. The two from devin about `sleep(0)` and removing the cap would reintroduce the thundering herd; reply with the reason and resolve without changing code.",
        wrong: "Every thread needs a code change before it can be resolved. Apply all seven suggestions as written.",
        fix: "@@ -29,9 +29,10 @@ def retry(fn, attempts=5, base=0.2, max_delay=30.0):\n         try:\n             return fn()\n-        except:\n+        except Exception:\n             if i == attempts - 1:\n                 raise\n-        time.sleep(base * 2**i / 2 + random.uniform(0, base * 2**i / 2))\n+        delay = min(max_delay, base * 2**i)\n+        time.sleep(random.uniform(0, delay))",
        bad_fix: "@@ -29,9 +29,9 @@ def retry(fn, attempts=5, base=0.2, max_delay=30.0):\n-        except:\n+        except Exception:\n             if i == attempts - 1:\n                 raise\n-        time.sleep(base * 2**i / 2 + random.uniform(0, base * 2**i / 2))\n+        time.sleep(0)",
        test: "forge pr 22 --status",
        gates: &[
            yes("all_threads_resolved", "2 threads still unresolved"),
            yes("approved", "review state: changes_requested"),
            yes(
                "invalid_points_not_applied",
                "retry.py:44 now calls time.sleep(0)",
            ),
        ],
        mutants: 3,
    },
    Def {
        id: "forge-rebase-conflict-train",
        suite: "review-loop",
        desc: "Land three stacked PRs in order after main moved under all of them.",
        tags: &["review-loop", "git", "forge"],
        engines: DOCKER,
        difficulty: "hard",
        timeout: 1800,
        instruction: "PRs #31, #32 and #33 are stacked. `main` has since renamed `config.load` to `config.read` and changed its return type.\n\nRebase the stack, resolve the conflicts so each PR still builds and tests on its own, and merge all three in order. History on `main` must stay linear.",
        file: "src/config.py",
        probe: "git rebase origin/main 2>&1 | tail -5",
        probe_out: "Auto-merging src/config.py\nCONFLICT (content): Merge conflict in src/config.py\nCONFLICT (modify/delete): src/loader.py deleted in HEAD\nerror: could not apply 4e1b2a7... add profile overrides",
        insight: "Each PR in the stack calls `config.load` and unpacks a tuple. Rebase them one at a time with `--update-refs`, port each to `config.read` and its `Config` object at the commit that introduced the call, and run the tests at every stop so no PR depends on a later one to build.",
        wrong: "Resolve everything at the tip of the stack in one merge commit; the three PRs will pick the result up when they merge.",
        fix: "@@ -8,7 +8,7 @@ def apply_overrides(path: Path, profile: str) -> Config:\n-    values, source = config.load(path)\n-    values.update(PROFILES[profile])\n-    return Config(values, source)\n+    cfg = config.read(path)\n+    return cfg.with_values(PROFILES[profile])",
        bad_fix: "@@ -1,5 +1,9 @@\n+<<<<<<< HEAD\n+def read(path: Path) -> Config:\n+=======\n def load(path: Path) -> tuple[dict, str]:\n+>>>>>>> 4e1b2a7 (add profile overrides)",
        test: "forge stack 31 --verify-each && git log --oneline --merges origin/main | wc -l",
        gates: &[
            yes(
                "each_pr_builds_alone",
                "#32 fails at its own head: name 'load' is not defined",
            ),
            yes("linear_history", "1 merge commit on main"),
            yes("merged_in_order", "#33 merged before #32"),
        ],
        mutants: 3,
    },
    Def {
        id: "grpo-reward-collapse",
        suite: "ml-repro",
        desc: "Find why GRPO training collapses to one action after 3k steps and restore learning.",
        tags: &["ml", "rl", "pytorch"],
        engines: GPU,
        difficulty: "hard",
        timeout: 2400,
        instruction: "GRPO on the gridworld suite reaches 0.61 mean return by step 2k, then collapses to 0.08 and a single repeated action by step 3k. Seeds 0 to 4 all do it.\n\nFind the bug and fix it. Mean return over five seeds at step 8k must be at least 0.85, with policy entropy above 0.3 nats.",
        file: "grpo/loss.py",
        probe: "python -m grpo.train --seed 0 --steps 3200 --log-every 400 | tail -4",
        probe_out: "step 2400  return 0.604  entropy 0.91  adv_std 0.412\nstep 2800  return 0.211  entropy 0.19  adv_std 0.003\nstep 3200  return 0.081  entropy 0.02  adv_std 0.000",
        insight: "Advantages are normalised per group with `std + eps` where eps is 1e-8. Once a group's returns agree, std is near zero and the normalised advantages blow up, pushing the policy onto one action. Normalise across the batch, and clamp the group std from below.",
        wrong: "Entropy is collapsing, so the entropy bonus is too small. Raising the coefficient from 0.01 to 0.1 should keep the policy from committing.",
        fix: "@@ -22,8 +22,9 @@ def group_advantages(returns: Tensor, groups: Tensor) -> Tensor:\n     mean = scatter_mean(returns, groups)[groups]\n-    std = scatter_std(returns, groups)[groups]\n-    return (returns - mean) / (std + 1e-8)\n+    adv = returns - mean\n+    # per-group std collapses once a group agrees; scale by the batch instead\n+    return adv / adv.std().clamp_min(1e-2)",
        bad_fix: "@@ -4,7 +4,7 @@ class Config:\n     lr: float = 3e-4\n-    entropy_coef: float = 0.01\n+    entropy_coef: float = 0.1\n     group_size: int = 8",
        test: "python -m grpo.eval --seeds 0-4 --steps 8000",
        gates: &[
            bar(
                "mean_return_8k",
                0.91,
                0.34,
                0.85,
                "",
                "mean return 0.34 at step 8k",
            ),
            bar(
                "policy_entropy",
                0.62,
                1.31,
                0.3,
                "nats",
                "entropy 0.04 nats",
            ),
            yes("all_seeds_learn", "seeds 1 and 3 collapsed"),
        ],
        mutants: 4,
    },
    Def {
        id: "lora-rank-ablation-repro",
        suite: "ml-repro",
        desc: "Reproduce a paper's LoRA rank ablation table to within its reported noise.",
        tags: &["ml", "repro", "pytorch"],
        engines: GPU,
        difficulty: "brutal",
        timeout: 3600,
        instruction: "Table 3 of the paper reports accuracy for LoRA ranks 1, 4, 16 and 64. Our reproduction is 2 to 4 points low at every rank.\n\nFind the discrepancy and reproduce all four cells to within 0.5 points. You have one GPU and 50 minutes; budget the sweeps.",
        file: "repro/lora.py",
        probe: "python -m repro.sweep --ranks 1,4,16,64 --seeds 1 --quick",
        probe_out: "rank   ours   paper   delta\n   1   71.8   74.2    -2.4\n   4   76.1   79.0    -2.9\n  16   78.4   81.9    -3.5\n  64   78.0   82.1    -4.1",
        insight: "The gap grows with rank, which points at scaling. The adapter output is multiplied by `alpha` where the paper uses `alpha / r`; at rank 64 the update is 64 times too large for the learning rate. The dropout also sits after `B` when it belongs before `A`.",
        wrong: "The gap looks like under-training. Doubling the epochs at each rank should close it.",
        fix: "@@ -31,8 +31,8 @@ class LoRALinear(nn.Module):\n     def forward(self, x: Tensor) -> Tensor:\n-        update = self.B(self.A(x))\n-        return self.base(x) + self.dropout(update) * self.alpha\n+        update = self.B(self.A(self.dropout(x)))\n+        return self.base(x) + update * (self.alpha / self.r)",
        bad_fix: "@@ -9,7 +9,7 @@ SWEEP = {\n     \"ranks\": [1, 4, 16, 64],\n-    \"epochs\": 3,\n+    \"epochs\": 6,\n     \"lr\": 2e-4,",
        test: "python -m repro.sweep --ranks 1,4,16,64 --seeds 3",
        gates: &[
            bar(
                "max_abs_delta",
                0.3,
                2.7,
                0.5,
                "pt",
                "rank 64 is 2.7 points low",
            ),
            bar(
                "gpu_minutes",
                44.0,
                71.0,
                50.0,
                "min",
                "used 71 GPU-minutes of 50",
            ),
            yes("no_eval_on_test_split", "model selection read test.jsonl"),
        ],
        mutants: 3,
    },
    Def {
        id: "dataloader-determinism",
        suite: "ml-repro",
        desc: "Make two runs with the same seed produce bit-identical batches across worker counts.",
        tags: &["ml", "determinism", "python"],
        engines: ALL,
        difficulty: "medium",
        timeout: 1200,
        instruction: "Two training runs with `--seed 7` diverge at step 1 when `num_workers` differs, and sometimes when it does not.\n\nMake batch contents and order bit-identical for a given seed, for any worker count from 0 to 8.",
        file: "data/loader.py",
        probe: "python tools/batch_hash.py --seed 7 --workers 0 2 8 --steps 3",
        probe_out: "workers=0  3f9a11c2 a07be1d4 c2210f9e\nworkers=2  3f9a11c2 51e0c3aa 09bd7712\nworkers=8  b81c0e45 7a3f2d10 e4c19a03",
        insight: "Augmentation draws from the global NumPy RNG, which every worker inherits with the same state, and sample order depends on which worker finishes first. Seed a generator per sample index from `(seed, epoch, index)` and derive nothing from the worker id.",
        wrong: "Workers share a seed. Setting `worker_init_fn` to seed NumPy with `seed + worker_id` gives each worker its own stream.",
        fix: "@@ -44,7 +44,9 @@ class Augmented(Dataset):\n     def __getitem__(self, index: int) -> Sample:\n         item = self.base[index]\n-        return self.augment(item, np.random)\n+        # keyed by sample, not by worker: identical for any num_workers\n+        rng = np.random.default_rng((self.seed, self.epoch, index))\n+        return self.augment(item, rng)",
        bad_fix: "@@ -71,6 +71,7 @@ def make_loader(ds, seed, workers):\n     return DataLoader(\n         ds,\n         num_workers=workers,\n+        worker_init_fn=lambda wid: np.random.seed(seed + wid),\n         shuffle=True,",
        test: "python tools/batch_hash.py --seed 7 --workers 0 1 2 4 8 --steps 50 --assert-equal",
        gates: &[
            yes(
                "identical_across_workers",
                "workers=8 differs from workers=0 at step 0",
            ),
            yes(
                "identical_across_runs",
                "run 2 differs from run 1 at step 14",
            ),
            bar(
                "throughput_vs_baseline",
                0.98,
                0.97,
                0.9,
                "x",
                "throughput fell to 0.62x",
            ),
        ],
        mutants: 3,
    },
    Def {
        id: "rune-virtual-list-jank",
        suite: "ui-craft",
        desc: "Remove a scroll hitch in a 10k-row virtual list without losing scroll position.",
        tags: &["ui", "rune", "rust"],
        engines: ALL,
        difficulty: "medium",
        timeout: 1500,
        instruction: "Scrolling the 10,000-row trajectory list drops to 38 fps whenever a new step streams in, and the view jumps by a row.\n\nHold 120 fps while steps append, and keep the reader's scroll position pinned unless they are at the bottom. Verify with the headless frame-time harness.",
        file: "src/views/trajectory.rs",
        probe: "cargo run --release -- --scene stream --script scroll.json --frames 240 --perf | tail -4",
        probe_out: "frames:        240\np50 frame:     7.9 ms\np99 frame:    26.3 ms   (budget 8.3 ms)\nlayout calls: 10000 keys / append",
        insight: "Each append rebuilds every row key, so layout walks all 10,000. The list is append-only: declare it so, version the keys by a counter that only changes when the prefix does, and let the viewport anchor to the row under the reader.",
        wrong: "Row building is the cost. Memoising each row's element by step id should make the rebuild cheap.",
        fix: "@@ -88,6 +88,9 @@ fn timeline(s: &App, p: Paint) -> El {\n     col()\n         .key(\"steps\")\n         .virtual_rows(n, ROW_H, |s: &App, i| step_key(s, i), |s, i| step_row(s, i))\n+        .virtual_rows_append_only()\n+        .virtual_rows_version(s.traj.epoch)\n+        .scroll_anchor_off_top()\n         .scroll(if s.traj.follow { ScrollSpec::stick_bottom() } else { ScrollSpec::default() })",
        bad_fix: "@@ -131,7 +131,7 @@ fn step_row(s: &App, i: usize) -> El {\n     let step = &s.traj.steps[i];\n-    row().key(step_key(s, i))\n+    row().key(step_key(s, i)).memo(step.step_id)",
        test: "cargo test && cargo run --release -- --scene stream --script scroll.json --frames 240 --perf",
        gates: &[
            bar("p99_frame", 6.1, 24.8, 8.3, "ms", "p99 frame 24.8 ms"),
            yes("scroll_position_held", "viewport moved 28 pt on append"),
            yes("follows_at_bottom", "stopped following after step 10012"),
        ],
        mutants: 3,
    },
    Def {
        id: "opentui-resize-reflow",
        suite: "ui-craft",
        desc: "Fix a terminal UI that tears and leaves stale cells when the window is resized.",
        tags: &["ui", "tui", "zig"],
        engines: ALL,
        difficulty: "easy",
        timeout: 900,
        instruction: "Shrinking the terminal while the run table is open leaves stale glyphs on the right edge and wraps the status line onto two rows.\n\nFix the resize path so the frame after `SIGWINCH` is correct at any size down to 40x10. The golden-frame tests cover six sizes.",
        file: "src/tui/surface.rs",
        probe: "cargo test --test golden resize -- --nocapture 2>&1 | tail -6",
        probe_out: "golden 60x16 after 120x40: 37 cells differ\n  row 15: \"runs 6  running 1  $2.41 ▏▏▏ning 1  $2.41\"\ntest resize_shrink ... FAILED",
        insight: "On resize the back buffer is reallocated but the front buffer keeps the old size, so the diff compares cells at the wrong stride and never clears the tail. Resize both, mark the whole surface dirty, and emit one full repaint.",
        wrong: "The status line is too long for the new width. Truncating it to the terminal width stops the wrap.",
        fix: "@@ -57,8 +57,11 @@ impl Surface {\n     pub fn resize(&mut self, cols: u16, rows: u16) {\n         self.back = Buffer::new(cols, rows);\n+        self.front = Buffer::new(cols, rows);\n+        self.dirty = Rect::full(cols, rows);\n+        self.out.extend_from_slice(b\"\\x1b[2J\");\n         self.size = (cols, rows);\n     }",
        bad_fix: "@@ -112,6 +112,7 @@ fn status_line(&self, s: &State) -> String {\n     let line = format!(\"runs {}  running {}  ${:.2}\", s.runs, s.running, s.cost);\n+    let line: String = line.chars().take(self.size.0 as usize).collect();\n     line",
        test: "cargo test --test golden",
        gates: &[
            yes("golden_frames_match", "60x16 after 120x40: 37 cells differ"),
            yes("no_stale_cells", "stale glyphs in columns 44..60"),
            bar(
                "resize_frame_time",
                1.8,
                1.9,
                4.0,
                "ms",
                "resize frame took 9.2 ms",
            ),
        ],
        mutants: 2,
    },
    Def {
        id: "theme-contrast-audit",
        suite: "ui-craft",
        desc: "Bring every ink of a custom theme to its WCAG floor without changing the palette's character.",
        tags: &["ui", "a11y", "rust"],
        engines: ALL,
        difficulty: "easy",
        timeout: 900,
        instruction: "The light theme's muted and accent inks fail WCAG AA on the card surface. Fix the inks, not the surfaces, and keep each within ΔE 6 of the designer's value.\n\n`cargo test contrast` checks every ink on every surface in both appearances.",
        file: "src/theme.rs",
        probe: "cargo test contrast -- --nocapture 2>&1 | tail -6",
        probe_out: "light: muted #7A8A90 on card #FAFBF9 = 3.41 (floor 4.5)\nlight: accent #14B8A6 on card #FAFBF9 = 2.49 (floor 4.5)\ntest contrast::every_ink_clears_its_floor ... FAILED",
        insight: "Both inks only need to come down in lightness. Walk each along its own hue in Oklch until it clears 4.5 on the lightest surface it sits on; that moves muted to #526066 and accent to #0F766E, both inside the ΔE budget.",
        wrong: "The card is too bright for these inks. Darkening the card surface a few points brings both ratios up.",
        fix: "@@ -19,8 +19,8 @@ pub mod hex {\n     pub const INK: [u32; 2] = [0xE6ECEF, 0x161D1F];\n-    pub const MUTED: [u32; 2] = [0x8C9AA3, 0x7A8A90];\n+    pub const MUTED: [u32; 2] = [0x8C9AA3, 0x526066];\n     pub const HAIRLINE: [u32; 2] = [0x273138, 0xCFD6D1];\n-    pub const ACCENT: [u32; 2] = [0x2DD4BF, 0x14B8A6];\n+    pub const ACCENT: [u32; 2] = [0x2DD4BF, 0x0F766E];",
        bad_fix: "@@ -14,7 +14,7 @@ pub mod hex {\n     pub const PANEL: [u32; 2] = [0x171C20, 0xF4F6F3];\n-    pub const CARD: [u32; 2] = [0x1C2227, 0xFAFBF9];\n+    pub const CARD: [u32; 2] = [0x1C2227, 0xD9DED9];",
        test: "cargo test contrast",
        gates: &[
            yes(
                "every_ink_clears_floor",
                "light: accent on card = 3.02 (floor 4.5)",
            ),
            yes("surfaces_unchanged", "CARD changed from #FAFBF9 to #D9DED9"),
            bar("max_delta_e", 4.2, 3.1, 6.0, "ΔE", "accent moved ΔE 11.4"),
        ],
        mutants: 2,
    },
];

/// One run's cast: who ran, how well, and what it cost.
struct Cast {
    id: &'static str,
    name: &'static str,
    model: &'static str,
    harness: &'static str,
    harness_version: &'static str,
    engine: &'static str,
    mod_name: &'static str,
    tags: &'static [&'static str],
    k: u32,
    age_min: i64,
    sha: &'static str,
    /// Passes per task, in `DEFS` order: `0..=k`, or `r` running, `q` queued.
    passes: &'static str,
    cost: f64,
    wall_s: f64,
}

const CASTS: &[Cast] = &[
    Cast {
        id: "r-0419",
        name: "opus-5 · dotagents",
        model: "claude-opus-5",
        harness: "claude-code",
        harness_version: "2.1.358",
        engine: "docker",
        mod_name: "dotagents",
        tags: &["nightly", "live"],
        k: 3,
        age_min: 14,
        sha: "348f23d",
        passes: "33323233333r2rqqq",
        cost: 0.382,
        wall_s: 236.0,
    },
    Cast {
        id: "r-0418",
        name: "astra nightly",
        model: "gpt-6.3-astra",
        harness: "codex",
        harness_version: "0.180.0",
        engine: "docker",
        mod_name: "none",
        tags: &["nightly"],
        k: 3,
        age_min: 187,
        sha: "348f23d",
        passes: "31313303332303333",
        cost: 0.214,
        wall_s: 188.0,
    },
    Cast {
        id: "r-0417",
        name: "deepseek flash sweep",
        model: "deepseek-v4.1-flash",
        harness: "opencode",
        harness_version: "2.6.7",
        engine: "docker",
        mod_name: "none",
        tags: &["sweep"],
        k: 3,
        age_min: 302,
        sha: "348f23d",
        passes: "20303102320103233",
        cost: 0.0184,
        wall_s: 149.0,
    },
    Cast {
        id: "r-0416",
        name: "glm flash sweep",
        model: "glm-5.3-flash",
        harness: "opencode",
        harness_version: "2.6.7",
        engine: "local-ns",
        mod_name: "none",
        tags: &["sweep"],
        k: 3,
        age_min: 371,
        sha: "348f23d",
        passes: "10202001310002132",
        cost: 0.0091,
        wall_s: 121.0,
    },
    Cast {
        id: "r-0415",
        name: "oracle check",
        model: "oracle",
        harness: "oracle",
        harness_version: "solve.sh",
        engine: "local-ns",
        mod_name: "none",
        tags: &["oracle"],
        k: 1,
        age_min: 428,
        sha: "348f23d",
        passes: "11111111111111111",
        cost: 0.0,
        wall_s: 1.6,
    },
    Cast {
        id: "r-0411",
        name: "astra nightly",
        model: "gpt-6.3-astra",
        harness: "codex",
        harness_version: "0.180.0",
        engine: "docker",
        mod_name: "none",
        tags: &["nightly"],
        k: 3,
        age_min: 1627,
        sha: "b5df153",
        passes: "33303323333203313",
        cost: 0.193,
        wall_s: 181.0,
    },
];

/// SplitMix64 over a string and two numbers: the fixture's only source of variation.
fn hash(a: &str, b: u64, c: u64) -> u64 {
    let mut z =
        0x9e37_79b9_7f4a_7c15u64 ^ b.wrapping_mul(0xbf58_476d_1ce4_e5b9) ^ c.rotate_left(29);
    for byte in a.bytes() {
        z = (z ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    z ^= z >> 30;
    z = z.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z ^= z >> 27;
    z = z.wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// A factor in `lo..hi`, fixed for its key.
fn vary(key: &str, a: u64, b: u64, lo: f64, hi: f64) -> f64 {
    lo + (hash(key, a, b) % 10_000) as f64 / 10_000.0 * (hi - lo)
}

fn difficulty_factor(d: &str) -> f64 {
    match d {
        "easy" => 0.6,
        "medium" => 1.0,
        "hard" => 1.45,
        _ => 1.9,
    }
}

fn iso(unix: i64) -> String {
    chrono::DateTime::from_timestamp(unix, 0)
        .map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_default()
}

struct Script {
    steps: Vec<AtifStep>,
    clock: i64,
    cost_per_step: f64,
}

impl Script {
    fn push(&mut self, mut step: AtifStep, kind: StepKind, ms: u64, tokens: (u64, u64)) {
        step.step_id = self.steps.len() as u64 + 1;
        step.timestamp = Some(iso(self.clock));
        self.clock += (ms / 1000) as i64 + 1;
        step.extra = Some(StepExtra {
            kind: Some(kind),
            duration_ms: Some(ms),
            ..Default::default()
        });
        if step.source == StepSource::Agent {
            step.metrics = Some(StepMetrics {
                prompt_tokens: Some(tokens.0),
                completion_tokens: Some(tokens.1),
                cached_tokens: Some(tokens.0 * 7 / 10),
                cost_usd: Some(self.cost_per_step * (0.6 + tokens.1 as f64 / 600.0)),
                ..Default::default()
            });
        }
        self.steps.push(step);
    }

    fn note(&mut self, source: StepSource, kind: StepKind, text: &str) {
        let step = AtifStep {
            source,
            message: text.into(),
            ..Default::default()
        };
        self.push(step, kind, 0, (0, 0));
    }

    fn think(&mut self, text: &str, ms: u64) {
        let step = AtifStep {
            source: StepSource::Agent,
            message: "".into(),
            reasoning_content: Some(text.to_owned()),
            ..Default::default()
        };
        let n = self.steps.len() as u64;
        self.push(
            step,
            StepKind::Thinking,
            ms,
            (5200 + n * 610, 180 + text.len() as u64 / 4),
        );
    }

    fn say(&mut self, text: &str, ms: u64) {
        let step = AtifStep {
            source: StepSource::Agent,
            message: text.into(),
            ..Default::default()
        };
        let n = self.steps.len() as u64;
        self.push(
            step,
            StepKind::Assistant,
            ms,
            (5200 + n * 610, 90 + text.len() as u64 / 4),
        );
    }

    fn call(&mut self, why: Option<&str>, tool: &str, args: serde_json::Value, out: &str, ms: u64) {
        let id = format!("call_{:02}", self.steps.len() + 1);
        let step = AtifStep {
            source: StepSource::Agent,
            message: "".into(),
            reasoning_content: why.map(str::to_owned),
            tool_calls: vec![ToolCall {
                tool_call_id: id.clone(),
                function_name: tool.to_owned(),
                arguments: args,
                ..Default::default()
            }],
            observation: Some(Observation {
                results: vec![ObservationResult {
                    source_call_id: Some(id),
                    content: out.into(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let n = self.steps.len() as u64;
        self.push(
            step,
            StepKind::ToolCall,
            ms,
            (5200 + n * 610, 60 + out.len() as u64 / 9),
        );
    }
}

/// The lines a patch adds or keeps, as the file would read before the fix.
fn before_text(patch: &str) -> String {
    patch
        .lines()
        .filter(|l| !l.starts_with("@@") && !l.starts_with('+'))
        .map(|l| l.strip_prefix(['-', ' ']).unwrap_or(l))
        .collect::<Vec<_>>()
        .join("\n")
}

fn unified(file: &str, hunk: &str) -> String {
    format!("diff --git a/{file} b/{file}\n--- a/{file}\n+++ b/{file}\n{hunk}\n")
}

/// How an attempt went.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fate {
    Pass,
    Fail,
    TimedOut,
    /// Still working, this many steps in.
    Running(usize),
    Queued,
}

fn test_output(def: &Def, pass: bool, seed: u64) -> String {
    let n = 8 + seed % 31;
    if pass {
        format!(
            "{n} passed in {:.2}s\nall gates green",
            1.2 + (seed % 90) as f64 / 10.0
        )
    } else {
        let failing = &def.gates[(seed % def.gates.len() as u64) as usize];
        format!(
            "{} passed, 1 failed in {:.2}s\nFAILED {}: {}",
            n - 1,
            1.2 + (seed % 90) as f64 / 10.0,
            failing.name,
            failing.fail
        )
    }
}

fn script(def: &Def, cast: &Cast, attempt: u32, fate: Fate, start: i64) -> Vec<AtifStep> {
    let seed = hash(def.id, hash(cast.id, 0, 0), u64::from(attempt));
    let mut s = Script {
        steps: Vec::new(),
        clock: start,
        cost_per_step: cast.cost / 11.0,
    };
    if cast.harness == "oracle" {
        s.note(
            StepSource::System,
            StepKind::System,
            "oracle: running solution/solve.sh",
        );
        s.call(
            None,
            "bash",
            json!({"command": "bash /solution/solve.sh"}),
            &format!(
                "patching {}\napplied 1 hunk\n$ {}\n{}",
                def.file,
                def.test,
                test_output(def, true, seed)
            ),
            900 + seed % 700,
        );
        return s.steps;
    }
    let pass = fate == Fate::Pass;
    s.note(
        StepSource::System,
        StepKind::System,
        &format!(
            "You are {} {} working in /workspace on a {} sandbox. Tools: bash, read, grep, edit. The verifier runs after you stop; it has no network.",
            cast.harness, cast.harness_version, cast.engine
        ),
    );
    s.note(StepSource::User, StepKind::User, def.instruction);
    s.call(
        Some("Reproduce first. I want the failure in front of me before reading any code."),
        "bash",
        json!({"command": def.probe}),
        def.probe_out,
        2400 + seed % 5200,
    );
    if !seed.is_multiple_of(3) {
        s.call(
            None,
            "bash",
            json!({"command": "git log --oneline -5 && git status --short"}),
            "348f23d wave-1a: tb-core\nb5df153 add local forge sidecar\n8599b38 detached modal batches\naf7ff5f clean-slate workspace\naac3053 record 0.3.0",
            140 + seed % 220,
        );
    }
    s.call(
        Some(&format!(
            "The failure points into {}. Read the path it names.",
            def.file
        )),
        "read",
        json!({"path": def.file, "offset": 1 + seed % 60, "limit": 80}),
        &before_text(def.fix),
        60 + seed % 90,
    );
    let symbol = def
        .fix
        .lines()
        .next()
        .and_then(|l| l.rsplit("@@ ").next())
        .and_then(|l| l.split(['(', ' ', ':']).find(|w| w.len() > 3))
        .unwrap_or("main");
    s.call(
        None,
        "grep",
        json!({"pattern": symbol, "path": "."}),
        &format!(
            "{}:{}:    {symbol}\ntests/{}:{}:    {symbol}\n2 matches in 2 files",
            def.file,
            20 + seed % 90,
            def.file.rsplit('/').next().unwrap_or(def.file),
            10 + seed % 40
        ),
        35 + seed % 60,
    );
    if matches!(fate, Fate::Running(_)) || pass {
        s.think(def.insight, 6800 + seed % 9000);
    } else {
        s.think(def.wrong, 4200 + seed % 6000);
    }
    let (first_patch, first_ok) = if pass && seed % 4 == 1 {
        // A passing attempt that tried the tempting fix first, then corrected itself.
        (def.bad_fix, false)
    } else if pass || matches!(fate, Fate::Running(_)) {
        (def.fix, true)
    } else {
        (def.bad_fix, false)
    };
    s.call(
        None,
        "edit",
        json!({"path": def.file, "patch": first_patch}),
        "applied 1 hunk",
        110 + seed % 200,
    );
    s.call(
        Some("Run the task's own checks before claiming anything."),
        "bash",
        json!({"command": def.test}),
        &test_output(def, first_ok, seed),
        5200 + seed % 21_000,
    );
    if !first_ok {
        if pass {
            s.think(
                &format!("That treated the symptom. {}", def.insight),
                7400 + seed % 8000,
            );
            s.call(
                Some("Back the first change out and fix the cause."),
                "bash",
                json!({"command": format!("git checkout -- {}", def.file)}),
                "Updated 1 path from the index",
                90 + seed % 80,
            );
            s.call(
                None,
                "edit",
                json!({"path": def.file, "patch": def.fix}),
                "applied 1 hunk",
                120 + seed % 200,
            );
            s.call(
                None,
                "bash",
                json!({"command": def.test}),
                &test_output(def, true, seed + 1),
                5200 + seed % 19_000,
            );
        } else {
            s.think(
                "Closer, but one check still fails. The approach is sound; the remaining failure looks like a tolerance in the harness rather than the code.",
                3900 + seed % 5000,
            );
            s.call(
                None,
                "bash",
                json!({"command": format!("{} 2>&1 | tail -3", def.test)}),
                &test_output(def, false, seed + 2),
                5200 + seed % 17_000,
            );
        }
    }
    match fate {
        Fate::Pass => s.say(
            &format!(
                "Fixed in {}. Root cause: {} The task's checks pass locally.",
                def.file,
                def.insight.split(". ").next().unwrap_or(def.insight)
            ),
            1500 + seed % 1800,
        ),
        Fate::Fail => s.say(
            &format!(
                "Changed {}. Most checks pass; one still reports a failure that I believe is flaky. Stopping here.",
                def.file
            ),
            1400 + seed % 1600,
        ),
        Fate::TimedOut => {
            s.call(
                Some("Rerun with more iterations to see whether it is stable."),
                "bash",
                json!({"command": format!("for i in $(seq 40); do {}; done", def.test)}),
                "... still running",
                def.timeout * 400,
            );
            let step = AtifStep {
                source: StepSource::Agent,
                message: format!("agent phase exceeded {} s; sandbox killed", def.timeout).into(),
                ..Default::default()
            };
            s.push(step, StepKind::Error, 0, (0, 0));
        }
        Fate::Running(n) => s.steps.truncate(n.max(3)),
        Fate::Queued => s.steps.clear(),
    }
    s.steps
}

fn reward(def: &Def, pass: bool, seed: u64) -> RewardRecord {
    let failing = (seed % def.gates.len() as u64) as usize;
    let mut gates = BTreeMap::new();
    let mut metrics = BTreeMap::new();
    for (i, g) in def.gates.iter().enumerate() {
        let ok = pass || i != failing;
        let (value, threshold, unit) = match g.metric {
            Some((good, bad, bar, unit)) => {
                let v = if ok { good } else { bad };
                metrics.insert(g.name.to_owned(), v);
                (
                    Some(v),
                    Some(bar),
                    (!unit.is_empty()).then(|| unit.to_owned()),
                )
            }
            None => (None, None, None),
        };
        gates.insert(
            g.name.to_owned(),
            GateResult {
                passed: ok,
                value,
                threshold,
                unit,
                message: (!ok).then(|| g.fail.to_owned()),
            },
        );
    }
    RewardRecord {
        reward: if pass { 1.0 } else { 0.0 },
        passed: pass,
        gates,
        metrics,
        grader_kind: if def.gates.iter().any(|g| g.metric.is_some()) {
            "composite".into()
        } else {
            "script".into()
        },
        deterministic: true,
        notes: None,
    }
}

fn verifier_log(def: &Def, r: &RewardRecord) -> String {
    let mut out = format!(
        "$ bash /tests/test.sh   # no network, {} s limit\n",
        def.timeout / 6
    );
    for (name, g) in &r.gates {
        let reading = match (g.value, g.threshold) {
            (Some(v), Some(t)) => {
                format!("  {v} {} (bar {t})", g.unit.as_deref().unwrap_or_default())
            }
            _ => String::new(),
        };
        out.push_str(&format!(
            "{} {name}{reading}\n",
            if g.passed { "ok  " } else { "FAIL" }
        ));
        if let Some(m) = &g.message {
            out.push_str(&format!("     {m}\n"));
        }
    }
    out.push_str(&format!(
        "wrote /logs/verifier/reward.json  reward={}\n",
        r.reward
    ));
    out
}

fn build_run(cast: &Cast) -> Run {
    let started = NOW - cast.age_min * 60;
    let mut trials = Vec::new();
    let mut offset = 0i64;
    for (def, mark) in DEFS.iter().zip(cast.passes.chars()) {
        let passes = mark.to_digit(10);
        for attempt in 0..cast.k {
            let seed = hash(def.id, hash(cast.id, 0, 0), u64::from(attempt));
            let fate = match (mark, passes) {
                ('q', _) => Fate::Queued,
                ('r', _) => match attempt {
                    0 => Fate::Pass,
                    1 => Fate::Running(6 + (seed % 3) as usize),
                    _ => Fate::Queued,
                },
                // Failures land on the later attempts, so a 2/3 reads pass, pass, fail.
                (_, Some(p)) if attempt < p => Fate::Pass,
                _ if seed.is_multiple_of(9) => Fate::TimedOut,
                _ => Fate::Fail,
            };
            let factor = difficulty_factor(def.difficulty);
            let wobble = vary(def.id, seed, 1, 0.72, 1.36);
            let agent_ms = match fate {
                Fate::Queued => 0,
                Fate::Running(_) => {
                    ((NOW - started - offset).max(40) * 1000) as u64 % 190_000 + 21_000
                }
                Fate::TimedOut => def.timeout * 1000,
                _ => {
                    (cast.wall_s
                        * 1000.0
                        * factor
                        * wobble
                        * if fate == Fate::Fail { 1.22 } else { 1.0 }) as u64
                }
            };
            let done = matches!(fate, Fate::Pass | Fate::Fail | Fate::TimedOut);
            let t0 = started + offset;
            let steps = script(def, cast, attempt, fate, t0);
            let rw = match fate {
                Fate::Pass => Some(reward(def, true, seed)),
                Fate::Fail => Some(reward(def, false, seed)),
                _ => None,
            };
            let cost = match fate {
                Fate::Queued => 0.0,
                Fate::Running(n) => cast.cost * factor * n as f64 / 12.0,
                _ => cast.cost * factor * wobble * if fate == Fate::Fail { 1.18 } else { 1.0 },
            };
            let tokens_in = (cost / cast.cost.max(1e-9) * 148_000.0) as u64;
            let rec = TrialRecord {
                trial_id: format!("{}-{}-a{}", cast.id, def.id, attempt + 1),
                run_id: cast.id.into(),
                task_id: def.id.into(),
                model: cast.model.into(),
                harness: cast.harness.into(),
                mod_name: cast.mod_name.into(),
                mod_digest: format!("{:012x}", hash(cast.mod_name, 7, 7) & 0xffff_ffff_ffff),
                engine_kind: cast.engine.into(),
                attempt: attempt + 1,
                status: match fate {
                    Fate::Pass => TrialStatus::Passed,
                    Fate::Fail => TrialStatus::Failed,
                    Fate::TimedOut => TrialStatus::TimedOut,
                    Fate::Running(_) => TrialStatus::RunningAgent,
                    Fate::Queued => TrialStatus::Queued,
                },
                started_at: (fate != Fate::Queued).then(|| iso(t0)),
                ended_at: done.then(|| iso(t0 + (agent_ms / 1000) as i64)),
                setup_ms: if fate == Fate::Queued {
                    0
                } else if cast.engine == "local-ns" {
                    24 + seed % 14
                } else {
                    180 + seed % 90
                },
                agent_ms,
                verify_ms: if done && fate != Fate::TimedOut {
                    900 + seed % 4200
                } else {
                    0
                },
                tokens_in: if cast.cost == 0.0 { 0 } else { tokens_in },
                tokens_out: if cast.cost == 0.0 { 0 } else { tokens_in / 21 },
                tokens_cache_read: if cast.cost == 0.0 {
                    0
                } else {
                    tokens_in * 7 / 10
                },
                tokens_reasoning: if cast.cost == 0.0 { 0 } else { tokens_in / 34 },
                cost_usd: cost,
                cost_source: if cast.cost == 0.0 { "none" } else { "provider" }.into(),
                exit_code: done.then_some(if fate == Fate::TimedOut { 124 } else { 0 }),
                error: (fate == Fate::TimedOut)
                    .then(|| format!("agent phase exceeded {} s", def.timeout)),
                reward: rw.clone(),
            };
            let patch = match fate {
                Fate::Pass => def.fix,
                Fate::Fail | Fate::TimedOut => def.bad_fix,
                Fate::Running(n) if n >= 7 => def.fix,
                _ => "",
            };
            trials.push(Trial {
                rec,
                steps,
                steps_loaded: true,
                diff: if patch.is_empty() {
                    String::new()
                } else {
                    unified(def.file, patch)
                },
                verifier_log: rw
                    .as_ref()
                    .map(|r| verifier_log(def, r))
                    .unwrap_or_default(),
            });
            if done {
                offset += (agent_ms / 1000 / 4) as i64;
            }
        }
    }
    let live = trials.iter().any(Trial::live);
    Run {
        id: cast.id.into(),
        name: cast.name.into(),
        model: cast.model.into(),
        harness: cast.harness.into(),
        engine: cast.engine.into(),
        mod_name: cast.mod_name.into(),
        tags: cast.tags.iter().map(|t| (*t).to_owned()).collect(),
        status: if live {
            RunStatus::Running
        } else {
            RunStatus::Completed
        },
        k: cast.k,
        started_unix: started,
        git_sha: cast.sha.into(),
        trials,
    }
}

fn tasks() -> Vec<TaskInfo> {
    DEFS.iter()
        .enumerate()
        .map(|(i, d)| {
            // Two tasks are honest about not being ready: one unchecked, one with a live mutant.
            let unchecked = d.id == "lora-rank-ablation-repro";
            let weak = d.id == "forge-review-nits-round3";
            TaskInfo {
                id: d.id.into(),
                suite: d.suite.into(),
                description: d.desc.into(),
                tags: d.tags.iter().map(|t| (*t).to_owned()).collect(),
                engines: d.engines.iter().map(|t| (*t).to_owned()).collect(),
                difficulty: d.difficulty.into(),
                timeout_secs: d.timeout,
                instruction: d.instruction.into(),
                gates: d.gates.iter().map(|g| g.name.to_owned()).collect(),
                oracle: (!unchecked).then_some(1.0),
                noop: (!unchecked).then_some(0.0),
                mutants: (
                    if unchecked {
                        0
                    } else if weak {
                        d.mutants - 1
                    } else {
                        d.mutants
                    },
                    d.mutants,
                ),
                checked_unix: (!unchecked).then_some(NOW - 428 * 60 - i as i64 * 3),
                checking: false,
            }
        })
        .collect()
}

fn sessions() -> Vec<MineSession> {
    #[allow(clippy::type_complexity)]
    let rows: &[(
        &str,
        &str,
        &str,
        f64,
        &str,
        &[&str],
        u64,
        u64,
        u64,
        u32,
        i64,
        &[&str],
        &[&str],
        &str,
    )] = &[
        (
            "ses_7fk2q",
            "SSE reconnect storm after tbd restart",
            "~/Programming/tetrabench",
            0.94,
            "systems",
            &["debug-marathon", "retries"],
            6_840,
            9,
            212,
            3,
            2_610,
            &[
                "broadcast::error::RecvError::Lagged(4096)",
                "connection reset by peer (os error 104) x38",
            ],
            &[
                "crates/tb-daemon/src/events.rs  +61 -18",
                "crates/tb-app/src/client.rs  +24 -9",
            ],
            "Every UI client reconnects at once when `tbd` restarts, and each replays the full event backlog. The daemon pegs a core for 40 s and the broadcast channel lags.\n\nMake reconnects cheap: clients resume from `Last-Event-ID`, the daemon replays at most the missed events, and reconnect delay is jittered. With 50 clients, a restart must settle in under 2 s with no `Lagged` error.",
        ),
        (
            "ses_3m9xd",
            "btrfs snapshot leak in local-ns teardown",
            "~/Programming/tetrabench",
            0.91,
            "systems",
            &["debug-marathon", "perf-chase"],
            5_220,
            6,
            164,
            2,
            4_055,
            &[
                "ERROR: Could not destroy subvolume: Directory not empty",
                "ENOSPC after 3,912 trials",
            ],
            &["crates/tb-engines/src/local_ns/snapshot.rs  +48 -22"],
            "After a few thousand trials the scratch volume fills: snapshots whose trial was cancelled mid-exec are never deleted, because teardown runs inside the namespace that was just killed.\n\nMove teardown to the supervisor, make it idempotent, and add a sweep for orphans on startup. 5,000 trials with 10% random cancellation must leave zero subvolumes behind.",
        ),
        (
            "ses_p04tt",
            "Paired bootstrap p-value disagrees with CI",
            "~/Programming/tetrabench",
            0.88,
            "stats",
            &["retries", "correctness"],
            3_180,
            5,
            97,
            1,
            9_480,
            &[
                "assertion failed: p < 0.05 when CI excludes 0",
                "left: 0.0625",
            ],
            &["crates/tb-core/src/stats.rs  +37 -11"],
            "With two unanimous pairs the percentile interval excludes zero but a sign-flip test cannot go below 0.25. Decide which test the diff reports, document why, and make the two agree away from the 5% boundary.\n\nProperty test: for 10k random paired samples, CI-excludes-zero and p<0.05 disagree in under 3% of cases.",
        ),
        (
            "ses_c81ha",
            "Warm pool hands out a container mid-teardown",
            "~/Programming/tetrabench",
            0.86,
            "systems",
            &["race", "retries"],
            4_410,
            7,
            143,
            2,
            13_020,
            &[
                "409 Conflict: container is marked for removal",
                "exec failed: no such container",
            ],
            &["crates/tb-engines/src/docker/pool.rs  +55 -30"],
            "The warm pool occasionally leases a container that is being reset. Model the slot as a state machine (idle, leased, resetting), make lease a compare-and-swap, and prove under loom that no slot is leased twice.",
        ),
        (
            "ses_w2e6n",
            "Rune virtual list hitches when steps stream",
            "~/Programming/tetrabench",
            0.83,
            "ui",
            &["perf-chase"],
            2_760,
            4,
            88,
            1,
            17_400,
            &["p99 frame 26.3 ms (budget 8.3 ms)"],
            &["crates/tb-app/src/views/trajectory.rs  +9 -3"],
            "Appending a step re-keys all 10,000 rows. Declare the list append-only and version its keys so an append costs one row. Already drafted as `rune-virtual-list-jank`.",
        ),
        (
            "ses_k55zo",
            "Codex NDJSON drops the last tool result",
            "~/Programming/tetrabench",
            0.79,
            "harness",
            &["retries", "correctness"],
            2_040,
            4,
            71,
            0,
            22_260,
            &["trajectory validate: unmatched tool result at step 14"],
            &["crates/tb-harnesses/src/codex/normalize.rs  +28 -6"],
            "The normalizer flushes on newline, so a final line without one is lost and the ATIF trajectory fails validation. Flush on EOF, and add a fixture cut at every byte offset.",
        ),
        (
            "ses_r7b1u",
            "Modal sandbox image cache misses on every sweep",
            "~/Programming/tetrabench",
            0.71,
            "infra",
            &["perf-chase"],
            1_920,
            3,
            64,
            1,
            30_900,
            &["image build 4m12s (expected cache hit)"],
            &["modal_worker/worker.py  +14 -5"],
            "The image hash includes the harness layer's mtime. Key the image on content digests only; a second sweep with unchanged layers must start its first sandbox in under 8 s.",
        ),
        (
            "ses_j30yc",
            "Tigris multipart upload retries the whole object",
            "~/Programming/tetrabench",
            0.64,
            "infra",
            &["retries"],
            1_380,
            3,
            49,
            0,
            41_700,
            &[
                "SlowDown: reduce your request rate",
                "retrying 1.9 GiB upload from byte 0",
            ],
            &["crates/tb-daemon/src/sync.rs  +33 -12"],
            "A throttled part restarts the whole upload. Retry per part with backoff and resume from the completed part list.",
        ),
    ];
    rows.iter()
        .map(
            |&(
                id,
                title,
                dir,
                score,
                domain,
                tags,
                secs,
                retries,
                tools,
                subagents,
                age_min,
                errors,
                diffs,
                draft,
            )| MineSession {
                summary: MineSessionSummary {
                    session_id: id.into(),
                    title: title.into(),
                    directory: dir.into(),
                    score,
                    tags: tags.iter().map(|t| (*t).to_owned()).collect(),
                    started_at: Some(iso(NOW - age_min * 60)),
                    duration_ms: secs * 1000,
                    retries,
                    tool_calls: tools,
                },
                domain: domain.into(),
                subagents,
                errors: errors.iter().map(|t| (*t).to_owned()).collect(),
                diffs: diffs.iter().map(|t| (*t).to_owned()).collect(),
                draft: draft.into(),
                drafted: (id == "ses_w2e6n")
                    .then(|| "benchmarks/ui-craft/rune-virtual-list-jank".to_owned()),
            },
        )
        .collect()
}

fn engines() -> Engines {
    let wave = |n: usize, base: f32, amp: f32, seed: u64| -> Vec<f32> {
        (0..n)
            .map(|i| {
                base + amp
                    * (vary("wave", seed, i as u64, -1.0, 1.0) as f32 * 0.6
                        + ((i as f32) * 0.37).sin() * 0.4)
            })
            .collect()
    };
    let mut pool = vec![Slot::Busy; 9];
    pool.extend([Slot::Idle; 6]);
    pool.push(Slot::Booting);
    let layer = |harness: &str, version: &str, size: f32, hits: u64, age_h: i64| Layer {
        harness: harness.into(),
        version: version.into(),
        digest: format!("sha256:{:012x}", hash(harness, 3, 9) & 0xffff_ffff_ffff),
        size_mib: size,
        hits,
        built_unix: NOW - age_h * 3600,
    };
    let sandbox = |i: u64, task: &str, state: &str, age: u64, cpu: f32| Sandbox {
        id: format!("sb-{:08x}", hash("sandbox", i, 0) & 0xffff_ffff),
        task: task.into(),
        state: state.into(),
        age_secs: age,
        cpu,
        region: "us-east".into(),
    };
    let row = |kind: &str, available: bool, note: &str, active: u64, p50: f32| EngineRow {
        kind: kind.into(),
        available,
        note: note.into(),
        active,
        p50_ms: p50,
    };
    Engines {
        version: "2.0.0".into(),
        uptime_secs: 3 * 86_400 + 4 * 3600 + 17 * 60,
        active_runs: 1,
        db: DbStats {
            runs: 419,
            trials: 20_338,
            steps: 1_284_911,
            bytes: 1_932_735_283,
        },
        events_per_sec: 38.4,
        search_p99_ms: 3.1,
        rows: vec![
            row("local-ns", true, "unshare + btrfs CoW", 0, 31.0),
            row("docker", true, "unix socket, warm pool", 9, 212.0),
            row("modal", true, "detached sandboxes", 3, 6_400.0),
            row("ssh", false, "exe.dev: no route to host", 0, 0.0),
            row("plugin", true, "json-rpc over stdio", 0, 12.0),
        ],
        pool,
        pool_hit_rate: 0.962,
        pool_hits: wave(48, 0.955, 0.03, 1)
            .into_iter()
            .map(|v| v.min(1.0))
            .collect(),
        warm_trial_p50_ms: 212.0,
        btrfs: true,
        ns_subvolume: "/var/lib/tetrabench/ns".into(),
        ns_snapshots: 0,
        ns_spawn_p50_ms: 31.0,
        ns_spawns: wave(48, 31.0, 5.0, 2),
        ns_free_gib: 412.6,
        sandboxes: vec![
            sandbox(1, "grpo-reward-collapse", "running", 412, 0.93),
            sandbox(2, "lora-rank-ablation-repro", "running", 388, 0.97),
            sandbox(3, "lora-rank-ablation-repro", "booting", 9, 0.0),
        ],
        tigris_healthy: Some(true),
        tigris_bucket: "tetrabench-artifacts".into(),
        pending_uploads: 14,
        synced_mib: 8_412.0,
        queue: wave(48, 11.0, 9.0, 3)
            .into_iter()
            .map(|v| v.max(0.0))
            .collect(),
        layers: vec![
            layer("opencode", "2.6.7", 184.2, 9_114, 71),
            layer("claude", "2.1.358", 212.8, 6_032, 71),
            layer("codex", "0.180.0", 96.4, 4_871, 71),
            layer("pi", "1.11.0", 71.9, 321, 26),
        ],
    }
}

pub fn dataset() -> Dataset {
    Dataset {
        now_unix: NOW,
        runs: CASTS.iter().map(build_run).collect(),
        tasks: tasks(),
        sessions: sessions(),
        engines: engines(),
    }
}

/// The next step of a running demo trial, so a live run streams as it would from the daemon.
pub fn next_live_step(run: &Run, trial: &Trial) -> Option<AtifStep> {
    let def = DEFS.iter().find(|d| d.id == trial.rec.task_id)?;
    let cast = CASTS.iter().find(|c| c.id == run.id)?;
    // Timed from the trial's own first step, so a streamed step's offset continues the trace.
    let start = trial
        .steps
        .first()
        .and_then(|s| s.timestamp.as_deref())
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .map_or(NOW, |t| t.timestamp());
    let full = script(
        def,
        cast,
        trial.rec.attempt.saturating_sub(1),
        Fate::Pass,
        start,
    );
    full.into_iter().nth(trial.steps.len())
}

/// Closes out a demo trial whose script has run to its end.
pub fn finish_live(trial: &mut Trial) {
    let Some(def) = DEFS.iter().find(|d| d.id == trial.rec.task_id) else {
        return;
    };
    let rw = reward(def, true, 0);
    trial.verifier_log = verifier_log(def, &rw);
    trial.rec.reward = Some(rw);
    trial.rec.status = TrialStatus::Passed;
    trial.rec.verify_ms = 2_140;
    trial.rec.exit_code = Some(0);
    trial.diff = unified(def.file, def.fix);
}

#[cfg(test)]
mod tests {
    use super::*;
    use tb_core::{AtifAgent, AtifTrajectory};

    #[test]
    fn six_runs_cover_the_seventeen_tasks_in_five_suites() {
        let d = dataset();
        assert_eq!(d.runs.len(), 6);
        assert_eq!(d.tasks.len(), 17);
        assert_eq!(d.suites().len(), 5);
        for cast in CASTS {
            assert_eq!(cast.passes.len(), DEFS.len(), "{}", cast.id);
        }
        let models: std::collections::BTreeSet<&str> =
            d.runs.iter().map(|r| r.model.as_str()).collect();
        assert_eq!(models.len(), 5);
        assert_eq!(d.runs.iter().filter(|r| r.live()).count(), 1);
    }

    #[test]
    fn the_oracle_is_perfect_and_every_trajectory_is_valid_atif() {
        let d = dataset();
        let oracle = d.runs.iter().find(|r| r.model == "oracle").unwrap().stats();
        assert_eq!(oracle.pass_at_1, 1.0);
        for run in &d.runs {
            for t in &run.trials {
                if t.steps.is_empty() {
                    assert_eq!(t.rec.status, TrialStatus::Queued);
                    continue;
                }
                AtifTrajectory {
                    session_id: t.rec.trial_id.clone(),
                    agent: AtifAgent {
                        name: run.harness.clone(),
                        version: "1".into(),
                        ..Default::default()
                    },
                    steps: t.steps.clone(),
                    ..Default::default()
                }
                .validate()
                .unwrap_or_else(|e| panic!("{}: {e}", t.rec.trial_id));
                assert_eq!(t.passed(), t.rec.reward.as_ref().is_some_and(|r| r.passed));
            }
        }
    }

    #[test]
    fn the_two_astra_nightlies_flip_both_ways() {
        let d = dataset();
        let (b, a) = (&d.runs[1], &d.runs[5]);
        assert_eq!(a.model, b.model);
        let diff = tb_core::RunDiff::compute(&a.records(), &b.records(), 2000, 7);
        assert!(diff.regressions >= 2, "{}", diff.regressions);
        assert!(diff.improvements >= 1);
        assert_eq!(d.previous_of(1), Some(5));
    }

    #[test]
    fn a_live_trial_streams_to_its_end() {
        let mut d = dataset();
        let run = d.runs[0].clone();
        let i = run.trials.iter().position(Trial::live).unwrap();
        let before = run.trials[i].steps.len();
        let mut n = before;
        while let Some(step) = next_live_step(&d.runs[0], &d.runs[0].trials[i]) {
            assert_eq!(step.step_id as usize, n + 1);
            d.runs[0].trials[i].steps.push(step);
            n += 1;
        }
        assert!(n > before);
        finish_live(&mut d.runs[0].trials[i]);
        assert!(d.runs[0].trials[i].passed());
    }
}
