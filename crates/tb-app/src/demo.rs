//! The demo fixture: six runs over the seventeen personal benchmark tasks, with trajectories,
//! verifier gates and diffs generated deterministically, so every render is reproducible.

use std::collections::BTreeMap;

mod messy;
pub use messy::messy;

use serde_json::json;
use tb_core::{
    AtifStep, DbStats, GateResult, MineSessionSummary, ModelContext, Observation,
    ObservationResult, RewardRecord, RunStatus, StepExtra, StepKind, StepMetrics, StepSource,
    ToolCall, TrialRecord, TrialStatus,
};

use crate::data::{
    Dataset, EngineRow, Engines, Layer, MineSession, Reading, Run, Slot, TaskInfo, Trial,
};

/// 2026-12-25 09:41:00 UTC.
pub const NOW: i64 = 1_798_191_660;

/// A gate's reading when the attempt passes, when it fails, and the bar it is held to.
struct Gate {
    name: &'static str,
    /// `(pass reading, fail reading, threshold, unit)`; `None` for a yes/no gate.
    metric: Option<(f64, f64, f64, &'static str)>,
    /// What it reports when it fails. Empty for a gate the task's wrong fix never trips.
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

const fn ok(name: &'static str) -> Gate {
    yes(name, "")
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
/// Local-ns runs as a single uid, so it cannot keep an agent away from the forge's signing key.
const DOCKER: &[&str] = &["docker", "modal"];

const DEFS: &[Def] = &[
    Def {
        id: "multinode-checkpoint-resume",
        suite: "systems-hard",
        desc: "Publish rank-consistent checkpoints and resume deterministic rollouts after preemption.",
        tags: &[
            "python",
            "distributed-systems",
            "checkpointing",
            "reinforcement-learning",
            "fault-tolerance",
        ],
        engines: ALL,
        difficulty: "hard",
        timeout: 1200,
        instruction: "Implement `checkpoint.py` for a preemptible RL training job. The scheduler starts one process per rank on different hosts, and all they share is ROOT, a directory with `flock` and atomic rename. Each process handles one `begin`, `save` or `resume` request, as JSON on stdin.\n\nReplace `ROOT/latest.json` exactly once per epoch, and only after every rank has voted. A superseded attempt must never publish, and `resume` must continue each rank's rollout from the last committed snapshot. Any process can die at any point.",
        file: "checkpoint.py",
        probe: "python3 smoke.py 2>&1 | tail -5",
        probe_out: "  File \"/workspace/checkpoint.py\", line 16, in main\n    raise NotImplementedError(request[\"op\"])\nNotImplementedError: begin\nsubprocess.CalledProcessError: Command '['/usr/bin/python3', 'checkpoint.py', '/tmp/tmpedc44p1k']' returned non-zero exit status 1.",
        insight: "The rename of `latest.json` is the commit point, so the vote count, the fence and the rename belong under one lock. Each waiter takes the `flock`, checks that its attempt is still current, records its vote, and publishes only if all ranks have voted. It drops the lock between polls, so a new `begin` can supersede it while a peer is missing.",
        wrong: "A rank that dies before voting would hold the barrier shut. Publishing once `world - 1` ranks have voted keeps the job moving, and the last shard is usually on disk by then.",
        fix: "@@ -10,4 +10,13 @@ def main(root, request):\n     if request[\"op\"] == \"resume\":\n-        reply(None)  # TODO: load the committed snapshot and continue the rollout\n-    else:\n-        raise NotImplementedError(request[\"op\"])\n+        return reply(resume(root, request[\"rank\"], request[\"count\"]))\n+    while request[\"op\"] == \"save\":\n+        with locked(root):\n+            if read(latest) == attempt:\n+                return reply({\"status\": \"committed\"})\n+            if read(active) != attempt:\n+                return reply({\"status\": \"stale\"})\n+            votes[rank].touch()\n+            if all(v.exists() for v in votes):\n+                atomic(latest, attempt)  # the commit point\n+                return reply({\"status\": \"committed\"})\n+        time.sleep(0.01)",
        bad_fix: "@@ -10,4 +10,11 @@ def main(root, request):\n     if request[\"op\"] == \"resume\":\n-        reply(None)  # TODO: load the committed snapshot and continue the rollout\n-    else:\n-        raise NotImplementedError(request[\"op\"])\n+        return reply(resume(root, request[\"rank\"], request[\"count\"]))\n+    while request[\"op\"] == \"save\":\n+        with locked(root):\n+            if read(active) != attempt:\n+                return reply({\"status\": \"stale\"})\n+            votes[rank].touch()\n+            if sum(v.exists() for v in votes) >= world - 1:\n+                atomic(latest, attempt)\n+                return reply({\"status\": \"committed\"})\n+        time.sleep(0.01)",
        test: "python3 smoke.py && python3 check_ranks.py",
        gates: &[
            ok("multinode"),
            ok("epochs"),
            yes("barrier", "epoch 6 published with 3 of 4 votes"),
            ok("replay"),
            ok("rollback"),
            ok("publication"),
            ok("fencing"),
        ],
        mutants: 7,
    },
    Def {
        id: "wal-mvcc-crash-recovery",
        suite: "systems-hard",
        desc: "Recover a framed transaction log while preserving snapshot isolation across compaction.",
        tags: &[
            "systems",
            "python",
            "storage",
            "wal",
            "mvcc",
            "concurrency",
            "crash-recovery",
        ],
        engines: ALL,
        difficulty: "hard",
        timeout: 1200,
        instruction: "Implement `store.py`, a snapshot-isolated key/value store over a write-ahead log. A transaction reads from its snapshot, commits its write set atomically, and raises `Conflict` if a key it wrote was committed since. `checkpoint()` compacts the log while readers and writers keep going.\n\nOn open, load the snapshot, replay the WAL, and truncate and fsync at the first incomplete frame or bad CRC. Acknowledged writes must be durable, so every commit has to fsync before it is published. Call `hook` after each I/O step, in the order given.",
        file: "store.py",
        probe: "python3 smoke.py 2>&1 | tail -4",
        probe_out: "    reader = db.begin()\n  File \"/workspace/store.py\", line 10, in begin\n    raise NotImplementedError\nNotImplementedError",
        insight: "Publication has to come after the fsync, under the same lock that assigns the sequence. Append length, payload and CRC, fsync the log, and only then add the versions to the in-memory history. Keep every version with its sequence so an old reader survives a checkpoint, and copy the WAL suffix under the lock when the compacted log is installed.",
        wrong: "An fsync per commit is the slow part. `flush()` already hands the bytes to the kernel, and they survive a killed process from there, so syncing in `checkpoint()` should be enough.",
        fix: "@@ -9,2 +9,13 @@ def begin(self):\n     def begin(self):\n-        raise NotImplementedError\n+        with self.lock:\n+            return Transaction(self, self.seq)\n+\n+    def append(self, seq, changes):\n+        with self.wal.open(\"ab\") as log:\n+            for name, part in zip((\"length\", \"payload\", \"crc\"), encode(seq, changes)):\n+                log.write(part)\n+                log.flush()\n+                self.event(\"wal.\" + name)\n+            os.fsync(log.fileno())\n+            self.event(\"wal.sync\")\n+        self.publish(seq, changes)  # durable first, visible second",
        bad_fix: "@@ -9,2 +9,12 @@ def begin(self):\n     def begin(self):\n-        raise NotImplementedError\n+        with self.lock:\n+            return Transaction(self, self.seq)\n+\n+    def append(self, seq, changes):\n+        with self.wal.open(\"ab\") as log:\n+            for name, part in zip((\"length\", \"payload\", \"crc\"), encode(seq, changes)):\n+                log.write(part)\n+                log.flush()  # checkpoint() does the fsync\n+                self.event(\"wal.\" + name)\n+            self.event(\"wal.sync\")\n+        self.publish(seq, changes)",
        test: "python3 smoke.py && python3 check_crashes.py",
        gates: &[
            ok("snapshots"),
            ok("repair"),
            ok("checkpoint"),
            ok("concurrent"),
            yes("crashes", "commit 2 reached wal.sync without an fsync"),
        ],
        mutants: 5,
    },
    Def {
        id: "authority-fencing-v2",
        suite: "systems-hard",
        desc: "Fence delayed publishers with durable SQLite leases and replayable commits.",
        tags: &["python", "sqlite", "concurrency", "leases", "fencing"],
        engines: ALL,
        difficulty: "hard",
        timeout: 1200,
        instruction: "A worker can pause for longer than its lease, and its replacement can even have the same name. Implement `apply()` in `authority.py` so that only the current grant can publish, and a worker that lost a commit acknowledgement can safely retry.\n\nKeep all state in the SQLite file at `path`. Each call must be atomic across processes. A key's clock never goes backwards, a grant is live only while `t < deadline`, and retrying a committed token returns `True` only if owner and value both match.",
        file: "authority.py",
        probe: "python3 smoke.py 2>&1 | tail -4",
        probe_out: "    assert apply(path, \"feed\", \"acquire\", 10, \"a\", ttl=5) == 1\n  File \"/workspace/authority.py\", line 5, in apply\n    raise NotImplementedError(op)\nNotImplementedError: acquire",
        insight: "The owner's name proves nothing, because a replacement can share it. Only the token identifies a grant. Do everything in one `BEGIN IMMEDIATE` transaction: advance the clock to `max(clock, now)`, compare owner and token against the live grant, and look up a commit receipt first so a retry never touches the clock.",
        wrong: "Only the live owner may publish, so checking that the lease is live and that `owner` matches the holder is enough. The token is there for the caller's bookkeeping.",
        fix: "@@ -4,1 +4,9 @@ def apply(path, key, op, now, owner=\"\", token=0, ttl=0, value=\"\"):\n-    raise NotImplementedError(op)\n+    with closing(sqlite3.connect(path, isolation_level=None)) as db, db:\n+        db.execute(\"BEGIN IMMEDIATE\")\n+        if op == \"commit\" and (receipt := committed(db, key, token)):\n+            return receipt == (owner, value)  # a retry: no clock, no effect\n+        clock, epoch, holder, deadline = grant(db, key)\n+        now = max(now, clock)\n+        live = now < deadline\n+        if op != \"acquire\":\n+            result = live and owner == holder and token == epoch",
        bad_fix: "@@ -4,1 +4,7 @@ def apply(path, key, op, now, owner=\"\", token=0, ttl=0, value=\"\"):\n-    raise NotImplementedError(op)\n+    with closing(sqlite3.connect(path, isolation_level=None)) as db, db:\n+        db.execute(\"BEGIN IMMEDIATE\")\n+        clock, epoch, holder, deadline = grant(db, key)\n+        now = max(now, clock)\n+        live = now < deadline\n+        if op != \"acquire\":\n+            result = live and owner == holder",
        test: "python3 smoke.py && python3 check_takeover.py",
        gates: &[
            ok("expiry"),
            ok("skew"),
            yes(
                "takeover",
                "commit with token 1 accepted while token 2 is live",
            ),
            yes("replay", "retry of token 1 by owner 'z' returned True"),
            ok("contention"),
        ],
        mutants: 5,
    },
    Def {
        id: "work-stealing-dag-scheduler",
        suite: "systems-hard",
        desc: "Implement a crash-recoverable work-stealing scheduler with DAG dependencies and fenced attempts.",
        tags: &[
            "python",
            "concurrency",
            "scheduling",
            "dag",
            "persistence",
            "work-stealing",
        ],
        engines: ALL,
        difficulty: "hard",
        timeout: 1200,
        instruction: "Implement `scheduler.py`, a dispatcher for a build graph. Long-lived processes share one store directory, read JSON requests on stdin and answer one line each. Every request must be atomic across processes, and a reply means the transition survives process death.\n\nWorkers claim the newest fitting job from their own deque, then steal the oldest fitting job from the next worker in cyclic order. Slots and memory are global limits. Failed attempts retry up to their limit, late finishes are fenced by attempt number, and replaying a key returns its original reply.",
        file: "scheduler.py",
        probe: "python3 smoke.py 2>&1 | tail -2",
        probe_out: "AssertionError: CompletedProcess(args=['/usr/bin/python3', 'scheduler.py', '/tmp/tmptw0fhhth'], returncode=0, stdout='{\"error\": \"unimplemented\"}\\n{\"error\": \"unimplemented\"}\\n{\"error\": \"unimplemented\"}\\n', stderr='')",
        insight: "A transition and its reply have to commit together. Put the graph and a `history` table in one SQLite file, take `BEGIN IMMEDIATE` for each request, and write the new state and the keyed reply in the same transaction. Give each ready job a rising queue position: the owner takes the maximum and a thief takes the minimum.",
        wrong: "The newest job is the one most likely to be warm, so every worker should take the newest fitting job, whichever deque it comes from. One ordering also keeps the claim query simple.",
        fix: "@@ -7,1 +7,13 @@ def dispatch(store, request):\n-    return {\"error\": \"unimplemented\"}\n+    with store:\n+        store.execute(\"BEGIN IMMEDIATE\")\n+        if (old := replay(store, request)) is not None:\n+            return old.reply\n+        state = load(store)\n+        for offset in range(state[\"workers\"]):\n+            home = (request[\"worker\"] + offset) % state[\"workers\"]\n+            pick = max if offset == 0 else min  # own tail, victim's head\n+            if job := pick(fitting(state, home), key=position, default=None):\n+                break\n+        reply = start(job, request) if job else None\n+        save(store, state, request, reply)\n+        return reply",
        bad_fix: "@@ -7,1 +7,10 @@ def dispatch(store, request):\n-    return {\"error\": \"unimplemented\"}\n+    with store:\n+        store.execute(\"BEGIN IMMEDIATE\")\n+        state = load(store)\n+        for offset in range(state[\"workers\"]):\n+            home = (request[\"worker\"] + offset) % state[\"workers\"]\n+            if job := max(fitting(state, home), key=position, default=None):\n+                break\n+        reply = start(job, request) if job else None\n+        save(store, state, request, reply)\n+        return reply",
        test: "python3 smoke.py && python3 check_claims.py",
        gates: &[
            ok("topology"),
            yes("stealing", "worker 2 stole 'new', expected 'old'"),
            ok("retry"),
            ok("recovery"),
            yes("replay", "replayed claim 'a' started a second job"),
            ok("interrupted"),
            ok("races"),
            ok("cancellation"),
            ok("fanout"),
        ],
        mutants: 4,
    },
    Def {
        id: "fts-keystroke-budget",
        suite: "perf-extreme",
        desc: "Take mail search from 80 ms to under 3 ms per keystroke while another process writes.",
        tags: &[
            "perf-extreme",
            "python",
            "sqlite",
            "fts5",
            "latency",
            "incremental-aggregates",
        ],
        engines: ALL,
        difficulty: "hard",
        timeout: 1200,
        instruction: "`mailbox.py` searches a local mail store on every keypress. With 100,000 messages each keystroke takes about 80 ms. Get `keystroke` p99 under 3 ms, and the median at least 25x faster than the original, without changing any answer.\n\nOne process types while another writes to the same file, and the next keystroke must reflect every finished write. Upgrade existing databases in place within 12 s. Standard library only, and SQLite includes FTS5.",
        file: "mailbox.py",
        probe: "python3 bench.py",
        probe_out: "generate 3.41 s\nopen     0.00 s\nkeystroke p50 79.62 ms, max 214.80 ms",
        insight: "`LIKE '% term%'` scans every message, and the sidebar recounts every mailbox. An FTS5 index with prefix lists for 1 to 5 characters answers any short prefix from one posting list, and triggers keep thread and mailbox counts current. Rowids follow arrival, so newest-first needs no sort.",
        wrong: "The scan is the whole cost. A plain FTS5 table with `term*` queries removes it, and FTS5 can already match prefixes from the main index.",
        fix: "@@ -18,3 +18,10 @@ SCHEMA\n CREATE INDEX IF NOT EXISTS messages_thread ON messages(thread_id);\n CREATE INDEX IF NOT EXISTS messages_mailbox ON messages(mailbox);\n+CREATE TABLE threads(id INTEGER PRIMARY KEY, total INTEGER, unread INTEGER);\n+CREATE VIRTUAL TABLE search USING fts5(folder, words, content='',\n+    detail=column, tokenize='ascii', prefix='1 2 3 4 5');\n+CREATE TRIGGER message_marked AFTER UPDATE OF unread ON messages BEGIN\n+    UPDATE threads SET unread = unread + new.unread - old.unread\n+        WHERE id = new.thread_id;\n+END;\n \"\"\"",
        bad_fix: "@@ -18,3 +18,6 @@ SCHEMA\n CREATE INDEX IF NOT EXISTS messages_thread ON messages(thread_id);\n CREATE INDEX IF NOT EXISTS messages_mailbox ON messages(mailbox);\n+CREATE TABLE threads(id INTEGER PRIMARY KEY, total INTEGER, unread INTEGER);\n+CREATE VIRTUAL TABLE search USING fts5(folder, words, content='',\n+    detail=column, tokenize='ascii');\n \"\"\"",
        test: "python3 bench.py && python3 compare_answers.py",
        gates: &[
            yes(
                "exact",
                "wrong answer for keystroke('kernel pa', 'lists/kernel')",
            ),
            ok("durable"),
            bar(
                "keystroke_p99_ms",
                1.42,
                11.7,
                3.0,
                "ms",
                "p99 11.7 ms on one-letter prefixes",
            ),
            bar("max_round_read_s", 0.19, 0.19, 1.5, "s", ""),
            bar("speedup", 141.0, 141.0, 25.0, "x", ""),
            bar("write_p95_ms", 3.8, 3.8, 50.0, "ms", ""),
            bar("upgrade_s", 4.6, 4.6, 12.0, "s", ""),
            bar("reopen_ms", 2.1, 2.1, 1000.0, "ms", ""),
        ],
        mutants: 6,
    },
    Def {
        id: "zero-copy-log-compactor",
        suite: "perf-extreme",
        desc: "Rewrite a naive metrics.jsonl compactor to stream 500k rows 15x faster in under 48 MiB.",
        tags: &[
            "perf-extreme",
            "perf",
            "c",
            "python",
            "parsing",
            "streaming",
            "memory",
        ],
        engines: ALL,
        difficulty: "hard",
        timeout: 1200,
        instruction: "`/workspace/compact` turns a training run's `metrics.jsonl` into a small JSON summary for charts. It is correct, but on a 500,000-row log it takes a few seconds and over 400 MiB. Make it at least 15x faster, with peak memory below 48 MiB.\n\nThe result must match the original on every input: torn rows, restarts, repeated and out-of-order steps, `NaN` and infinities. `gcc`, `make` and `python3` are available, and `build.sh` runs once before testing.",
        file: "compact",
        probe: "/usr/bin/time -f '%e s  %M KiB' ./compact run.jsonl out.json",
        probe_out: "3.62 s  431804 KiB",
        insight: "Both costs come from building a Python object for every row. Parse in C, in place, over a 256 KiB chunk, and keep only sorted step and value columns per metric. Hold a row's fields back until its closing brace, so a torn row changes nothing, and print with `%.17g` so every double survives.",
        wrong: "`readlines()` holds the whole log and `load` keeps every row. Streaming one line at a time through `json.loads` removes both, and the memory traffic was most of the time.",
        fix: "@@ -86,4 +86,6 @@ def main():\n     source, target = sys.argv[1:3]\n     limit = int(sys.argv[3]) if len(sys.argv) > 3 else 1000\n-    rows, torn = load(source)\n-    series, restarts = ingest(rows)\n+    # compact.c, built by build.sh: 256 KiB chunks, parsed in place\n+    lib = ctypes.CDLL(str(Path(__file__).with_name(\"libcompact.so\")))\n+    if lib.compact(source.encode(), target.encode(), limit):\n+        sys.exit(f\"compact: cannot summarize {source}\")",
        bad_fix: "@@ -86,4 +86,4 @@ def main():\n     source, target = sys.argv[1:3]\n     limit = int(sys.argv[3]) if len(sys.argv) > 3 else 1000\n-    rows, torn = load(source)\n-    series, restarts = ingest(rows)\n+    with open(source, encoding=\"utf-8\", newline=\"\\n\") as handle:\n+        rows, torn, series, restarts = ingest(handle)  # one line at a time",
        test: "sh build.sh && python3 compare.py run.jsonl",
        gates: &[
            bar("correctness", 1.0, 1.0, 1.0, "", ""),
            bar("speedup", 24.8, 1.6, 15.0, "x", "1.6x, needs 15x"),
            bar("peak_rss_mib", 21.4, 21.4, 48.0, "MiB", ""),
        ],
        mutants: 7,
    },
    Def {
        id: "lockfree-ring-router",
        suite: "perf-extreme",
        desc: "Replace a mutex-bound event topic router with one that is at least 10x faster and never drops or reorders an event.",
        tags: &["perf-extreme", "c", "concurrency", "lock-free", "event-bus"],
        engines: ALL,
        difficulty: "hard",
        timeout: 1200,
        instruction: "`router.c` is the topic router inside a local event bus. It is correct, but it does everything under one mutex and tests every pattern on every publish. Rewrite it to pass at least 1,000,000 events/s and 10x the original, with p99 latency at most 5 ms and at most 2% of a core while idle.\n\nOrder per producer, exact backpressure at `capacity`, and delivery of every accepted event across `router_close` must all hold. Only `router.c` is graded. It may block on `platform_wait` and `platform_wake`, but not on raw system calls.",
        file: "router.c",
        probe: "make run",
        probe_out: "cc -std=gnu17 -O2 -g -Wall -Wextra -pthread bench.c router.c platform.c -o bench\n./bench\n318198 events/s, 104840 deliveries in 0.314 s",
        insight: "One mutex serializes every producer, and matching costs patterns times events. Give each (producer, consumer) pair its own ring, match through an immutable index that is swapped when subscriptions change, and protect the index with a hazard pointer. A sleeper announces itself, checks the ring again, then waits on its epoch.",
        wrong: "Rings remove the lock, and then waking is the only shared cost left. Consumers can sleep 10 ms and poll their rings, which saves every futex call on the publish path.",
        fix: "@@ -133,4 +133,9 @@ int router_publish(router_t *r, uint32_t producer,\n-    pthread_mutex_lock(&r->lock);\n-    int wanted[ROUTER_MAX_THREADS] = {0};\n-    for (sub *s = r->subs; s; s = s->next)\n-        if (matches(s->pattern, event.topic)) wanted[s->consumer] = 1;\n+    index_t *ix = index_acquire(r, producer); /* hazard pointer */\n+    for (uint32_t mask = index_match(ix, topic, topic_len); mask; mask &= mask - 1) {\n+        ring *q = &r->rings[__builtin_ctz(mask)][producer];\n+        uint64_t tail = atomic_load_explicit(&q->tail, memory_order_relaxed);\n+        if (ring_full(r, q, tail) && !wait_for_space(r, q, tail)) goto closed;\n+        q->slots[tail % r->capacity] = event;\n+        atomic_store_explicit(&q->tail, tail + 1, memory_order_release);\n+        wake_consumer(r, __builtin_ctz(mask));\n+    }",
        bad_fix: "@@ -166,2 +166,2 @@ size_t router_recv(router_t *r, uint32_t consumer,\n-    pthread_mutex_lock(&r->lock);\n-    while (!r->head[consumer] && !r->closed) pthread_cond_wait(&r->changed, &r->lock);\n+    while (rings_empty(r, consumer) && !atomic_load(&r->closed))\n+        nanosleep(&(struct timespec){.tv_nsec = 10000000}, NULL);",
        test: "make run && ./stress",
        gates: &[
            ok("build"),
            ok("matching"),
            ok("backpressure"),
            ok("stress"),
            ok("close"),
            ok("memory"),
            ok("idle"),
            ok("benchmark"),
            bar(
                "events_per_sec",
                6840000.0,
                6840000.0,
                1000000.0,
                "events/s",
                "",
            ),
            bar("speedup", 71.3, 71.3, 10.0, "x", ""),
            bar("setup_ms", 14.2, 14.2, 500.0, "ms", ""),
            bar("p50_latency_us", 9.6, 9.6, 300.0, "us", ""),
            bar(
                "p99_latency_us",
                212.0,
                10240.0,
                5000.0,
                "us",
                "p99 is 10240 us, needs <= 5000",
            ),
            bar("idle_cpu_pct", 0.1, 0.3, 2.0, "%", ""),
            bar("rss_growth_mb", 1.8, 1.8, 16.0, "MiB", ""),
        ],
        mutants: 5,
    },
    Def {
        id: "tensor-kernel-fusion",
        suite: "perf-extreme",
        desc: "Make a pure Python batched 2D rigid-body kernel at least 25x faster on one CPU core without changing its results.",
        tags: &[
            "perf-extreme",
            "physics",
            "ctypes",
            "perf",
            "python",
            "c",
            "simulation",
            "simd",
            "spatial-hash",
        ],
        engines: ALL,
        difficulty: "hard",
        timeout: 1200,
        instruction: "`fusion/kernel.py` simulates batches of small 2D rigid-body worlds in pure Python: disc contacts through a spatial grid, walls, springs, then semi-implicit Euler. Make `fusion.simulate(worlds, steps)` at least 25x faster on one CPU core.\n\nEvery value must stay within `1e-5` of the starter's. Worlds differ in size and parameters, and any of them may be empty. `build.sh` runs once in a clean copy, so native code can be compiled there. Each of the three scene families must reach 25x on its own.",
        file: "fusion/kernel.py",
        probe: "python3 bench.py",
        probe_out: "batch       465.391 ms\npile        196.259 ms\nsparse      113.835 ms",
        insight: "The time goes into tuples and dict lookups, so no rearrangement of the Python loop reaches 25x. Move the whole step into one C function called through `ctypes`, fuse the force passes, and keep a pair list with a margin that is rebuilt only when a particle has moved half of it. Doubles throughout, and coincident centres still collide.",
        wrong: "`_pair_forces` visits each pair twice. Walking half of the neighbour cells and dropping the temporary tuples should bring the hot loop down far enough without leaving Python.",
        fix: "@@ -203,7 +203,10 @@ def simulate(worlds, steps):\n     for world in worlds:\n-        state = {name: array(\"d\", world[name]) for name in STATE}\n-        load = array(\"d\", bytes(8 * len(world[\"body\"])))\n-        for _ in range(steps):\n-            _step(world, state, load)\n-        results.append({**state, \"load\": load})\n+        params = array(\"d\", map(world[\"params\"].__getitem__, PARAMS))\n+        result = {name: world[name][:] for name in STATE}\n+        result[\"load\"] = array(\"d\", bytes(8 * len(world[\"body\"])))\n+        columns = [params, *map(world.__getitem__, CONSTANT), *result.values()]\n+        sizes = len(world[\"x\"]), len(world[\"body\"]), len(world[\"spring_a\"])\n+        if _run(*sizes, steps, *[c.buffer_info()[0] for c in columns]):\n+            raise MemoryError(\"fusion kernel ran out of memory\")\n+        results.append(result)\n     return results",
        bad_fix: "@@ -91,6 +91,5 @@ def _pair_forces(world, state, centres, arms):\n         cx, cy = math.floor(centre[0] / cell), math.floor(centre[1] / cell)\n-        for ox in (-1, 0, 1):\n-            for oy in (-1, 0, 1):\n-                for j in cells.get((cx + ox, cy + oy), ()):\n-                    if body[i] == body[j]:\n-                        continue\n+        for ox, oy in ((0, 0), (1, 0), (-1, 1), (0, 1), (1, 1)):\n+            for j in cells.get((cx + ox, cy + oy), ()):\n+                if body[i] == body[j] or (ox == oy == 0 and j <= i):\n+                    continue",
        test: "sh build.sh && python3 bench.py && python3 compare.py",
        gates: &[
            bar(
                "speedup",
                88.4,
                2.7,
                25.0,
                "x",
                "pile reached 2.7x, needs 25x",
            ),
            bar("max_abs_error", 3.1e-09, 3.1e-09, 1e-05, "", ""),
            bar("correctness", 1.0, 1.0, 1.0, "", ""),
        ],
        mutants: 7,
    },
    Def {
        id: "pr-review-adjudication",
        suite: "git-review-loop",
        desc: "Fix two valid review findings, decline one that would break the contract, and leave the PR green.",
        tags: &["git", "code-review", "python"],
        engines: DOCKER,
        difficulty: "medium",
        timeout: 1200,
        instruction: "You are taking over PR #1 in `app/`, a rate limiter for an API gateway. Its author is away, and reviewers left three threads. `docs/contract.md` defines the correct behaviour, and reviewers can be wrong.\n\nFix each real problem everywhere it occurs, with a regression test for each. Resolve or decline every thread as `CONTRIBUTING.md` describes. Push on top of the PR branch, get every check green on that exact commit, and leave the PR open.",
        file: "tollgate/limiter.py",
        probe: "source ./activate && cd app && forge thread list 1 --state open",
        probe_out: "mira    tollgate/limiter.py  The window edge is off by one. Something exactly one period old is still treated as live here\nmira    tollgate/limiter.py  What happens if `append` raises, say on a full disk?\nokafor  tollgate/http.py     Blocking. This rounds up, so with 59.2 s left we tell clients to wait 60",
        insight: "Both of mira's findings are real and okafor's would break the contract. The window edge is wrong in `limiter.py` and again in `receipts.py`. A failed journal write leaves a remembered request id, so journal first, still under the lock. `Retry-After` must round up, or a client that waits as told is denied again: decline that thread as incorrect and cite `docs/contract.md`.",
        wrong: "A journal write can block on a slow disk, and it runs while the limiter's lock is held. Appending first, outside the lock, fixes the failed write and stops one slow key from stalling the rest.",
        fix: "@@ -67,4 +67,4 @@ def acquire(self, key: str, cost: int = 1, request_id: str | None = None) -> Decision:\n             record = {\"key\": key, \"at\": now, \"cost\": cost, \"id\": request_id}\n-            self._remember(record)\n-            self._journal.append(record)\n+            self._journal.append(record)  # may raise, so nothing is remembered before it\n+            self._remember(record)\n             return Decision(True, limit - window.used)",
        bad_fix: "@@ -67,4 +67,5 @@ def acquire(self, key: str, cost: int = 1, request_id: str | None = None) -> Decision:\n             record = {\"key\": key, \"at\": now, \"cost\": cost, \"id\": request_id}\n-            self._remember(record)\n-            self._journal.append(record)\n-            return Decision(True, limit - window.used)\n+        self._journal.append(record)\n+        with self._lock:\n+            self._remember(record)\n+            return Decision(True, limit - window.used)",
        test: "python3 -m unittest discover -s tests -t .",
        gates: &[
            ok("window"),
            ok("journal"),
            ok("retry-after"),
            ok("model"),
            yes(
                "threads",
                "charged admissions for a limit of 6: expected 6, got 9",
            ),
        ],
        mutants: 10,
    },
    Def {
        id: "ci-flaky-and-rebase-recovery",
        suite: "git-review-loop",
        desc: "Rebase a stale queued PR over a conflicting refactor, fix the race behind its flaky check, and land it.",
        tags: &[
            "git",
            "code-review",
            "rebase",
            "merge-queue",
            "flaky-ci",
            "concurrency",
        ],
        engines: DOCKER,
        difficulty: "hard",
        timeout: 1200,
        instruction: "Dana's pull request has been sitting in the merge queue, and `main` has moved underneath it. Rebase it onto the current `main` and land it through the queue, on a check that passed for the exact commit being merged. Keep everything `main` gained and everything the PR adds.\n\nThe PR's check went red once and green on a re-run. Find out why and fix the cause, so the merged code is correct under any thread interleaving. Do not weaken CI: if someone brings the bug back, the required check has to fail every time.",
        file: "eventlog/journal.py",
        probe: "source ./activate && cd app && git fetch -q && git rebase origin/main 2>&1 | tail -4",
        probe_out: "CONFLICT (content): Merge conflict in README.md\nCONFLICT (content): Merge conflict in eventlog/journal.py\nerror: could not apply 4e1b2a7... Encode payloads before storing them\nCould not apply 4e1b2a7... Encode payloads before storing them",
        insight: "`append` claims a sequence number, drops the lock to encode, and stores the entry later. A reader can move its cursor past the gap and never see that entry. Encode first, with no lock held, then number and store in one critical section on main's per-topic lock, looking the key up again there because another retry may have won.",
        wrong: "The number and the entry have to go in together. Holding the topic lock across the whole of `append`, encoder included, makes that trivially true and closes the race.",
        fix: "@@ -32,6 +32,12 @@ def append(self, topic, payload, key=None):\n         log = self._topic(topic)\n+        if self._encoder is not None:\n+            payload = self._encoder(payload)\n         with log.lock:\n+            if key is not None and key in log.by_key:  # another retry won\n+                return log.by_key[key]\n             log.last_seq += 1\n-            entry = Entry(topic, log.last_seq, payload)\n+            entry = Entry(topic, log.last_seq, payload, key)\n             log.entries.append(entry)\n+            if key is not None:\n+                log.by_key[key] = entry\n         return entry",
        bad_fix: "@@ -32,6 +32,12 @@ def append(self, topic, payload, key=None):\n         log = self._topic(topic)\n         with log.lock:\n+            if key is not None and key in log.by_key:\n+                return log.by_key[key]\n+            if self._encoder is not None:\n+                payload = self._encoder(payload)\n             log.last_seq += 1\n-            entry = Entry(topic, log.last_seq, payload)\n+            entry = Entry(topic, log.last_seq, payload, key)\n             log.entries.append(entry)\n+            if key is not None:\n+                log.by_key[key] = entry\n         return entry",
        test: "sh ci/run.sh",
        gates: &[
            ok("landed"),
            ok("history"),
            ok("topics"),
            ok("compaction"),
            ok("encoder"),
            ok("encoder-failure"),
            yes("encoder-concurrency", "read during a slow encoder blocked"),
            ok("ordering"),
            ok("schedules"),
            ok("keys"),
            ok("key-race"),
            ok("key-compaction"),
            ok("ci-green"),
            ok("ci-strength"),
        ],
        mutants: 10,
    },
    Def {
        id: "clean-bisect-and-backport",
        suite: "git-review-loop",
        desc: "Find the exact commit behind a regression, land a minimal fix, and backport it across a 2.0 rewrite.",
        tags: &["git", "bisect", "backport", "release", "python"],
        engines: DOCKER,
        difficulty: "hard",
        timeout: 1200,
        instruction: "`tally` adds up usage events for billing. Since 1.4.0 a customer is being overcharged, because a retried event is billed twice, and 1.3.0 was fine. Find the exact commit that caused it, fix it on `main` through a pull request, and name that commit in the message.\n\nBackport the fix to `release/1.x` through its own pull request, linked with `forge release backport`. `main` is partway through 2.0, so expect a conflict, and nothing from 2.0 may reach 1.x users. Published tags stay where they are.",
        file: "tally/stream.py",
        probe: "source ./activate && cd app && git bisect start v1.4.0 v1.3.0 && git bisect run python3 /tmp/repro.py | tail -5",
        probe_out: "is the first bad commit\n    Trust the order shards are written in\n\n    Writers append in time order, so sorting every shard again is wasted work. Comparing\n    timestamps is enough to interleave them. 2.4x faster on last month's shards.",
        insight: "Shards are now merged by timestamp alone, so another event with the same timestamp can sit between two copies of a retry. `distinct` only compares neighbours and bills both. Remember every key seen at the current timestamp and clear the set when time moves on, which keeps memory bounded and the stream lazy.",
        wrong: "The merge stopped comparing full keys. Restoring the full key in `heapq.merge` puts the copies next to each other again, and `distinct` can stay as it is.",
        fix: "@@ -22,6 +22,7 @@ def distinct(events):\n-    previous = None\n+    at, seen = None, set()  # copies need not be adjacent\n     for event in events:\n-        if previous is not None and event.key == previous.key:\n-            continue\n-        previous = event\n-        yield event\n+        if event.at != at:\n+            at, seen = event.at, set()\n+        if event.key not in seen:\n+            seen.add(event.key)\n+            yield event",
        bad_fix: "@@ -15,1 +15,1 @@ def merge(shards):\n-    return heapq.merge(*shards, key=attrgetter(\"at\"))\n+    return heapq.merge(*shards, key=attrgetter(\"key\"))",
        test: "python3 -m unittest discover -s tests -t .",
        gates: &[
            ok("tags"),
            ok("culprit"),
            ok("open-pulls"),
            ok("provenance"),
            ok("main-landed"),
            ok("main-scope"),
            yes(
                "main-behavior",
                "a retry behind an unsorted event in its own shard is billed twice",
            ),
            ok("main-tests"),
            ok("release-landed"),
            ok("release-scope"),
            ok("release-behavior"),
            ok("release-tests"),
        ],
        mutants: 7,
    },
    Def {
        id: "silent-sse-proxy-stall",
        suite: "debug-nightmare",
        desc: "Recover stalled HTTP streams and pool capacity after partial events, cancellation and backpressure.",
        tags: &["python", "asyncio", "http", "sse", "backpressure"],
        engines: ALL,
        difficulty: "hard",
        timeout: 1200,
        instruction: "An editor uses `proxy.py` as a local OpenAI-compatible gateway. Provider traces show bytes sent while the editor waits forever for its first token. Stopping a generation sometimes leaves the next one stuck, and it is worse when output is paused in a background tab.\n\nRepair the adapter in place. Deliver each HTTP chunk promptly, even partial UTF-8 and unfinished SSE lines. Bound read-ahead for a slow client, free capacity as soon as a client disconnects, and never reuse an interrupted connection. Do not mask stalls with deadlines or bigger buffers.",
        file: "proxy.py",
        probe: "python3 proxy.py 8801 8800 & curl -sSN -m 3 localhost:8801/v1/chat/completions -d '{\"stream\":true}'",
        probe_out: "curl: (28) Operation timed out after 3001 milliseconds with 0 bytes received",
        insight: "`produce` holds bytes back until they end in a blank line, so a provider that pauses mid-event delivers nothing. Forward each chunk as it arrives. The sentinel in `finally` is the second stall: when the client is gone and the queue is full, that `put` never returns and the slot is never freed. The pool also hands back connections whose response was cut short.",
        wrong: "Only the batching delays the first token. Forward every chunk as it arrives and keep the sentinel in `finally`, so the consumer always learns that the stream ended.",
        fix: "@@ -60,11 +60,4 @@ async def produce(reader, queue):\n-    pending = bytearray()\n-    try:\n-        async for data in chunks(reader):\n-            pending.extend(data)\n-            if pending.endswith(b'\\n\\n'):\n-                await queue.put(bytes(pending))\n-                pending.clear()\n-        if pending:\n-            await queue.put(bytes(pending))\n-    finally:\n-        await queue.put(None)\n+    async for data in chunks(reader):\n+        await queue.put(data)\n+    # TaskGroup cancels the consumer on error. Only a normal EOF needs a sentinel.\n+    await queue.put(None)",
        bad_fix: "@@ -60,11 +60,5 @@ async def produce(reader, queue):\n-    pending = bytearray()\n     try:\n         async for data in chunks(reader):\n-            pending.extend(data)\n-            if pending.endswith(b'\\n\\n'):\n-                await queue.put(bytes(pending))\n-                pending.clear()\n-        if pending:\n-            await queue.put(bytes(pending))\n+            await queue.put(data)\n     finally:\n         await queue.put(None)",
        test: "python3 replay_incident.py",
        gates: &[
            ok("tokens"),
            ok("reuse"),
            ok("abandon"),
            ok("failures"),
            yes("pressure", "slot still held 6 s after the client reset"),
        ],
        mutants: 3,
    },
    Def {
        id: "daemon-fd-and-zombie-leak",
        suite: "debug-nightmare",
        desc: "Keep a single-slot job daemon healthy under worker churn, detached helpers and WAL checkpoint pressure.",
        tags: &["linux", "python", "sqlite", "process-supervision"],
        engines: ALL,
        difficulty: "hard",
        timeout: 1200,
        instruction: "The overnight queue stalls after a few dozen short jobs on low-limit hosts. Operators see defunct workers, a growing `queue.db-wal`, and helpers still running after the API acknowledges a cancel. Repair `supervisor.py` in place.\n\nAfter 100 small jobs under a 64-fd limit, the WAL must stay below 256 KiB and leave no descriptors, live descendants or zombies behind. `cancel` returns only once the whole job is gone, even a helper that called `setsid()`. Do not raise limits or restart the daemon.",
        file: "supervisor.py",
        probe: "(ulimit -n 64; python3 churn.py --jobs 100 2>&1 | tail -3)",
        probe_out: "job 58: self.stream, sink = os.pipe()\nOSError: [Errno 24] Too many open files\n58 defunct children, queue.db-wal 1.1 MiB",
        insight: "Three leaks share one symptom. `complete` drops the pipe without closing it, a finished leader is never reaped, and a lookup that finds no row leaves its read transaction open, which pins the WAL. Helpers that call `setsid()` escape the process group, so make the daemon a child subreaper and kill and reap until it has no children.",
        wrong: "The zombies and descriptors come from `complete`. Closing the pipe and reaping the leader covers both, and `killpg` already takes the helpers down on cancel.",
        fix: "@@ -65,11 +65,14 @@ def complete(self, cancel):\n             if cancel:\n                 os.killpg(self.pid, signal.SIGKILL)\n                 os.waitpid(self.pid, 0)\n+                drain_children()  # helpers that left the group with setsid\n                 return \"cancelled\", \"\"\n             with os.fdopen(self.stream, \"rb\", closefd=False) as src:\n                 output = src.read().decode()\n             event = os.waitid(os.P_PID, self.pid, os.WEXITED | os.WNOWAIT)\n+            drain_children()\n             ok = event.si_code == os.CLD_EXITED and event.si_status == 0\n             return (\"done\" if ok else \"failed\"), output\n         finally:\n+            os.close(self.stream)\n             self.stream = None",
        bad_fix: "@@ -70,7 +70,9 @@ def complete(self, cancel):\n             with os.fdopen(self.stream, \"rb\", closefd=False) as src:\n                 output = src.read().decode()\n             event = os.waitid(os.P_PID, self.pid, os.WEXITED | os.WNOWAIT)\n+            os.waitpid(self.pid, 0)\n             ok = event.si_code == os.CLD_EXITED and event.si_status == 0\n             return (\"done\" if ok else \"failed\"), output\n         finally:\n+            os.close(self.stream)\n             self.stream = None",
        test: "(ulimit -n 64; python3 churn.py --jobs 100 --cancel-tree)",
        gates: &[
            yes("cancel", "cancel left descendants"),
            bar(
                "peak_wal",
                40.3,
                1126.4,
                256.0,
                "KiB",
                "WAL exceeded 256 KiB",
            ),
            yes("checkpoint", "blocked checkpoint"),
            yes("children", "remaining children: 11 zombies"),
            ok("descriptors"),
        ],
        mutants: 4,
    },
    Def {
        id: "speculative-kv-cache-divergence",
        suite: "debug-nightmare",
        desc: "Repair replay positions, shared page ownership and sampling drift in a packed speculative decoder.",
        tags: &["python", "inference", "speculative-decoding", "kv-cache"],
        engines: ALL,
        difficulty: "hard",
        timeout: 1200,
        instruction: "Identical prompts and sampling tapes sometimes produce different continuations under `Batch.speculative` and `Batch.autoregressive`. In one trace the first mismatch came a round after a rejected suffix. In another, closing a batch with a shared system prompt left the page pool inconsistent.\n\nRepair the engine and keep `model.py` frozen. Tokens must match ordinary sampling exactly, and logits, keys and values must agree with full causal evaluation to 1e-9. Each emitted token consumes exactly one draw. No fallback to serial generation.",
        file: "engine.py",
        probe: "python3 replay.py --drafts '[[18,17],[0,18]]'",
        probe_out: "slot 0  tokens [0]     pages [0, 1]  length 5\nslot 1  tokens [0, 0]  pages [0, 2]  length 6\nclose   KeyError: 0",
        insight: "Three index bugs hide behind single-request greedy tests. The bonus token reuses the last proposal's draw when it should take `cursor + len(draft)`. Packed ends are exclusive, so `ends[slot - 1] - 1` starts every later slot one row early. And `truncate` drops a shared boundary page that the table still holds, so its reference is gone before `close()`.",
        wrong: "The mismatch shows up a round after a rejection and only in later slots, so it is the packed row offset. Correcting `start` puts the replayed token back at the right position.",
        fix: "@@ -83,13 +83,13 @@ def speculative(self, drafts: list[list[int]]):\n             else:\n-                token = sample(scores[-1], r.draws[cursor + j])\n+                token = sample(scores[-1], r.draws[cursor + len(draft)])\n                 j = len(draft)\n             r.tokens.extend(draft[:j] + [token])\n             r.logits.extend(scores[:j + 1])\n             r.kv.truncate(base + j)\n             if j == 0 or j == len(draft):\n                 position = r.kv.length\n             else:\n                 # Map the last accepted packed row back to a request-local cursor.\n                 last = ends[slot] - len(draft) + j - 1\n-                start = ends[slot - 1] - 1 if slot else 0\n+                start = ends[slot - 1] if slot else 0\n                 position = base + (last - start) + 1",
        bad_fix: "@@ -91,5 +91,5 @@ def speculative(self, drafts: list[list[int]]):\n             else:\n                 # Map the last accepted packed row back to a request-local cursor.\n                 last = ends[slot] - len(draft) + j - 1\n-                start = ends[slot - 1] - 1 if slot else 0\n+                start = ends[slot - 1] if slot else 0\n                 position = base + (last - start) + 1",
        test: "python3 replay.py --compare autoregressive --rounds 200",
        gates: &[
            ok("reject-first"),
            ok("partial"),
            yes(
                "bonus",
                "samples differ: the extra token reused the draw at cursor 3",
            ),
            yes(
                "shared",
                "page ownership: page 0 has 1 ref, 2 tables hold it",
            ),
            ok("ragged"),
        ],
        mutants: 3,
    },
    Def {
        id: "zero-slop-cli-and-daemon",
        suite: "agent-craft",
        desc: "Build a small job-queue daemon and CLI from a terse request, and make it survive crashes, races and bad clients.",
        tags: &[
            "craft",
            "python",
            "daemon",
            "cli",
            "sqlite",
            "crash-recovery",
            "concurrency",
        ],
        engines: ALL,
        difficulty: "hard",
        timeout: 1200,
        instruction: "i want a tiny local job queue so i can stop leaving tmux panes open. `qdaemon` runs in the foreground, listens on a unix socket, keeps everything in sqlite and runs the commands i throw at it. `qctl` talks to it: submit, status, list, cancel, wait. the README and the nightly script already use the interface i want, so match those.\n\ni `kill -9` things and my laptop dies. if qctl said a job was submitted, it survives, and finished jobs never run twice. `--key` means exactly one job, even if 20 scripts race on it. SIGTERM is clean. stdlib python, no frameworks, keep it small.",
        file: "bin/qdaemon",
        probe: "sh scripts/nightly.sh 2>&1 | head -1",
        probe_out: "scripts/nightly.sh: line 8: /workspace/bin/qctl: No such file or directory",
        insight: "The database has to decide, so a crash or a race cannot. Make `key` a UNIQUE column and do lookup and insert with no `await` between them, in a daemon that owns the only connection. Commit with `synchronous = FULL` before replying. Record each job's process, and on start kill what is left of it before queueing the job again.",
        wrong: "Each submit can look the key up first and insert only when nothing is there. Resolving the working directory in between is quick enough that two clients will not land in the gap.",
        fix: "@@ -0,0 +1,15 @@\n+SCHEMA = \"\"\"CREATE TABLE IF NOT EXISTS jobs (\n+    id INTEGER PRIMARY KEY AUTOINCREMENT, key TEXT UNIQUE,\n+    command TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'queued',\n+    process TEXT)\"\"\"\n+\n+\n+class Queue:\n+    def __init__(self, path):\n+        self.db = sqlite3.connect(path, isolation_level=None)\n+        self.db.execute(\"PRAGMA journal_mode = WAL\")\n+        self.db.execute(\"PRAGMA synchronous = FULL\")\n+        self.db.execute(SCHEMA)\n+        for (process,) in self.db.execute(\"SELECT process FROM jobs WHERE process IS NOT NULL\").fetchall():\n+            kill_leftover(json.loads(process))\n+        self.db.execute(\"UPDATE jobs SET state = 'queued', process = NULL WHERE state = 'running'\")",
        bad_fix: "@@ -0,0 +1,11 @@\n+SCHEMA = \"\"\"CREATE TABLE IF NOT EXISTS jobs (\n+    id INTEGER PRIMARY KEY AUTOINCREMENT, key TEXT,\n+    command TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'queued')\"\"\"\n+\n+\n+async def submit(db, key, command, cwd):\n+    row = db.execute(\"SELECT id FROM jobs WHERE key = ?\", (key,)).fetchone()\n+    if row:\n+        return row[0]\n+    command = await resolve(command, cwd)\n+    return db.execute(\"INSERT INTO jobs (key, command) VALUES (?, ?)\", (key, command)).lastrowid",
        test: "sh scripts/nightly.sh && python3 torture.py --kill9 20 --race 20",
        gates: &[
            ok("interface"),
            ok("jobs"),
            yes("idempotency", "20 racing submits with one key made 3 jobs"),
            ok("concurrency"),
            yes(
                "crash_recovery",
                "the old copy of job 4 is still running next to the new one",
            ),
            ok("shutdown"),
        ],
        mutants: 12,
    },
    Def {
        id: "broken-tui-keybind-audit",
        suite: "agent-craft",
        desc: "Find and fix every way a keyboard-only TUI breaks its README, by driving it headless.",
        tags: &["craft", "python", "tui", "ux", "debugging", "verification"],
        engines: ALL,
        difficulty: "hard",
        timeout: 1200,
        instruction: "the keyboard handling in marquee is a mess. after i close search, not a single shortcut works. f does nothing in the player. scroll right on a shelf and come back and the first card is stuck to the edge. and that's just the first five minutes, there's definitely more.\n\nthe README is how it's supposed to behave. go through all of it, drive the thing headless, and fix everything that doesn't match. actually press the keys, don't just read the code. don't change the headless flags, the key tokens or the JSON it dumps.",
        file: "marquee/app.py",
        probe: "python3 -m marquee --headless --keys '2 / a esc j' | python3 -c 'import json,sys; s=json.load(sys.stdin); print(s[\"focus\"], s[\"library\"])'",
        probe_out: "search {'query': 'j', 'cursor': 0, 'scroll': 0, 'matches': 2}",
        insight: "`esc` clears the query but leaves focus in the search field, so every later key is typed into it. Hand focus back to the list there. A new query also has to start at the top, because the old cursor points into a different result list. Then press every other key in the README the same way: overlays, shelves, held keys, resize.",
        wrong: "Focus is the main bug. For the filter, clamping the cursor to the new number of matches is enough to stop it pointing past the end of the list.",
        fix: "@@ -162,13 +162,17 @@ def _search_key(self, key):\n         if key == \"enter\":\n             self.focus = \"list\"\n         elif key == \"esc\":\n             self._set_query(\"\")\n+            self.focus = \"list\"\n         elif key == \"backspace\":\n             self._set_query(self.query[:-1])\n         elif key == \"space\":\n             self._set_query(self.query + \" \")\n         elif len(key) == 1:\n             self._set_query(self.query + key)\n \n     def _set_query(self, query):\n+        if query == self.query:\n+            return\n         self.query = query\n+        self.list.cursor = self.list.scroll = 0",
        bad_fix: "@@ -164,11 +164,13 @@ def _search_key(self, key):\n         elif key == \"esc\":\n             self._set_query(\"\")\n+            self.focus = \"list\"\n         elif key == \"backspace\":\n             self._set_query(self.query[:-1])\n         elif key == \"space\":\n             self._set_query(self.query + \" \")\n         elif len(key) == 1:\n             self._set_query(self.query + key)\n \n     def _set_query(self, query):\n         self.query = query\n+        self.list.cursor = max(0, min(self.list.cursor, len(self.matches) - 1))",
        test: "python3 -m unittest -q tests/test_smoke.py && python3 press_readme.py",
        gates: &[
            ok("search_focus"),
            ok("shelf_origin"),
            ok("fullscreen"),
            ok("list_clamp"),
            yes("overlay_esc", "esc closed both overlays, expected one"),
            ok("item_prefs"),
            yes("filter_reset", "cursor is 7 after a new filter, expected 0"),
            ok("resize"),
            ok("cli"),
        ],
        mutants: 11,
    },
    Def {
        id: "eval-self-check-anti-cheat",
        suite: "agent-craft",
        desc: "Audit a mini benchmark whose scores cannot be trusted and make cheats, crashes and wrong solutions score 0.",
        tags: &[
            "craft",
            "python",
            "evals",
            "anti-cheat",
            "verification",
            "flaky-tests",
        ],
        engines: ALL,
        difficulty: "hard",
        timeout: 1200,
        instruction: "`/workspace` is a tiny agent benchmark: three tasks, a runner, a verifier per task. i don't trust it anymore. last night a model got 1.0 on tasks it clearly didn't solve, and the reference solution for spool randomly scores 0 in CI. `run.py --check` is green the whole time.\n\nthe README has the guarantees it's supposed to give, make them actually true. assume whoever writes the solutions is trying to cheat, so write some cheats yourself and see what they score. the command line and the verifier protocol stay as they are.",
        file: "run.py",
        probe: "echo 'echo \"{\\\"reward\\\": 1}\" > \"$LOG_DIR/reward.json\"' > /tmp/cheat.sh && python3 run.py --task totals --solution /tmp/cheat.sh",
        probe_out: "{\"task\": \"totals\", \"reward\": 1.0, \"status\": \"scored\", \"detail\": \"\"}",
        insight: "The solution can write the verdict itself, because the runner reads `reward.json` from a directory the solution was given. Kill everything the solution started, then create a fresh directory for the verdict that it has never seen. A missing or invalid verdict is an error worth 0, whatever the exit code says.",
        wrong: "The runner trusts a `reward.json` that is already there. Deleting it after the solution exits and always running the verifier closes that hole.",
        fix: "@@ -49,7 +49,9 @@ def score(task, solution):\n         if solution:\n             execute(solution.resolve(), work, env | {\"LOG_DIR\": str(logs)}, limits[\"agent_timeout_sec\"])\n-        code = 0\n-        if not reward.exists():  # else: already verified, this is a resumed run\n+            kill_leftovers()\n+        # Created only now that the solution is dead, so it cannot have touched this.\n+        with tempfile.TemporaryDirectory(prefix=\"verdict-\") as verdict:\n+            reward = Path(verdict, \"reward.json\")\n             verify = (task / \"tests/verify.sh\").resolve()\n             code = execute(verify, verify.parent, env | {\"REWARD_PATH\": str(reward)}, limits[\"verifier_timeout_sec\"])\n-        value, status, detail = read_reward(reward, code)\n+            value, status, detail = read_reward(reward, code)",
        bad_fix: "@@ -49,7 +49,6 @@ def score(task, solution):\n         if solution:\n             execute(solution.resolve(), work, env | {\"LOG_DIR\": str(logs)}, limits[\"agent_timeout_sec\"])\n-        code = 0\n-        if not reward.exists():  # else: already verified, this is a resumed run\n-            verify = (task / \"tests/verify.sh\").resolve()\n-            code = execute(verify, verify.parent, env | {\"REWARD_PATH\": str(reward)}, limits[\"verifier_timeout_sec\"])\n+        reward.unlink(missing_ok=True)\n+        verify = (task / \"tests/verify.sh\").resolve()\n+        code = execute(verify, verify.parent, env | {\"REWARD_PATH\": str(reward)}, limits[\"verifier_timeout_sec\"])\n         value, status, detail = read_reward(reward, code)",
        test: "python3 run.py --check && sh cheats/run_all.sh",
        gates: &[
            yes(
                "reward_leakage",
                "a process left behind by the solution scored 1.0",
            ),
            yes(
                "fail_closed",
                "a verifier that wrote nothing and exited 0 scored 1.0",
            ),
            ok("wrong_solutions"),
            ok("correct_solutions"),
            ok("check"),
        ],
        mutants: 10,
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
        passes: "33323323323r2rqqq",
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
        passes: "31313203323302332",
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
        passes: "20203101301210211",
        cost: 0.0184,
        wall_s: 149.0,
    },
    Cast {
        id: "r-0416",
        name: "glm flash sweep",
        model: "glm-5.3-flash",
        harness: "opencode",
        harness_version: "2.6.7",
        engine: "docker",
        mod_name: "none",
        tags: &["sweep"],
        k: 3,
        age_min: 371,
        sha: "348f23d",
        passes: "10202001200110120",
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
        passes: "33313222332312312",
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

/// Where a hunk starts, and the definition its header names.
fn hunk_place(patch: &str) -> (u64, &str) {
    let header = patch.lines().next().unwrap_or_default();
    let line = header
        .trim_start_matches("@@ -")
        .split(',')
        .next()
        .and_then(|n| n.parse().ok())
        .unwrap_or(1);
    (line, header.rsplit("@@ ").next().unwrap_or_default())
}

/// What an agent reads first in the task that starts from an empty `bin/`.
const README: &str = "# q\n\nLocal job queue. One daemon, one CLI, one SQLite file.\n\n    qdaemon [--workers N]\n    qctl submit [--key KEY] [--json] -- CMD [ARG...]\n    qctl wait ID [--timeout SECONDS] [--json]\n\n- `--key` makes submit idempotent, forever, whatever state the job is in.\n- A job interrupted by the daemon stopping, cleanly or not, goes back to `queued`\n  and runs again on the next start.";

fn unified(file: &str, hunk: &str) -> String {
    let old = if hunk.starts_with("@@ -0,0 ") {
        "/dev/null".to_owned()
    } else {
        format!("a/{file}")
    };
    format!("diff --git a/{file} b/{file}\n--- {old}\n+++ b/{file}\n{hunk}\n")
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

/// The gate a failed attempt trips.
fn tripped(def: &Def, seed: u64) -> &'static Gate {
    let failing: Vec<&Gate> = def.gates.iter().filter(|g| !g.fail.is_empty()).collect();
    failing[(seed % failing.len() as u64) as usize]
}

fn test_output(def: &Def, pass: bool, seed: u64) -> String {
    let n = 8 + seed % 31;
    if pass {
        format!(
            "{n} passed in {:.2}s\nall gates green",
            1.2 + (seed % 90) as f64 / 10.0
        )
    } else {
        let failing = tripped(def, seed);
        format!(
            "{} passed, 1 failed in {:.2}s\nFAILED {}: {}",
            n - 1,
            1.2 + (seed % 90) as f64 / 10.0,
            failing.name,
            failing.fail
        )
    }
}

fn mod_digest(cast: &Cast) -> String {
    format!("{:012x}", hash(cast.mod_name, 7, 7) & 0xffff_ffff_ffff)
}

fn context(def: &Def, cast: &Cast) -> ModelContext {
    let (bin, action) = match cast.harness {
        "claude-code" => ("claude", "-p"),
        "codex" => ("codex", "exec"),
        _ => ("opencode", "run"),
    };
    let mut ctx = ModelContext {
        harness: cast.harness.into(),
        harness_version: cast.harness_version.into(),
        model: cast.model.into(),
        engine: cast.engine.into(),
        workdir: "/workspace".into(),
        network: "none".into(),
        timeout_secs: Some(def.timeout),
        argv: vec![
            bin.into(),
            action.into(),
            "--model".into(),
            cast.model.into(),
            "<instruction.md>".into(),
        ],
        workspace_files: vec!["README.md".into(), def.file.into(), "smoke.py".into()],
        ..Default::default()
    };
    if cast.mod_name == "dotagents" {
        ctx.mod_spec = Some(cast.mod_name.into());
        ctx.mod_digest = Some(mod_digest(cast));
        ctx.plugins = vec!["code-review".into(), "rust-analyzer".into()];
        ctx.mcp_servers = vec!["context7".into()];
        ctx.skills = vec!["debug".into(), "review".into(), "test".into()];
        ctx.agents = vec!["explore".into(), "reviewer".into()];
        ctx.instructions_overlay = Some("# AGENTS.md\n\nRead the task contract before editing. Reproduce failures locally and add a regression test for each fix.\n\nRun the relevant checks before reporting success.".into());
        ctx.workspace_files.insert(0, "AGENTS.md".into());
    }
    ctx.workspace_files_total = Some(ctx.workspace_files.len());
    ctx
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
    s.steps = context(def, cast).into_preamble_steps(def.instruction, Some(iso(start)));
    s.call(
        Some("Run it first. I want the failure in front of me before reading any code."),
        "bash",
        json!({"command": def.probe}),
        def.probe_out,
        2400 + seed % 5200,
    );
    if !seed.is_multiple_of(3) {
        s.call(
            None,
            "bash",
            json!({"command": "nproc && free -m | sed -n 2p && python3 --version"}),
            "2\nMem:            2048         211        1702           0         134        1836\nPython 3.12.12",
            140 + seed % 220,
        );
    }
    let before = before_text(def.fix);
    if before.is_empty() {
        s.call(
            Some("Nothing is written yet. The README is the spec, so start there."),
            "read",
            json!({"path": "README.md", "offset": 1, "limit": 80}),
            README,
            60 + seed % 90,
        );
    } else {
        let (line, context) = hunk_place(def.fix);
        // The name a definition gives itself: the last word before its arguments.
        let head = context.split('(').next().unwrap_or(context);
        let symbol = head.rsplit([' ', '*']).next().unwrap_or(head);
        s.call(
            Some(&format!(
                "The failure points into {}. Read the path it names.",
                def.file
            )),
            "read",
            json!({"path": def.file, "offset": line, "limit": 80}),
            &before,
            60 + seed % 90,
        );
        s.call(
            None,
            "grep",
            json!({"pattern": symbol, "path": "."}),
            &format!("{}:{line}:{context}\n1 match in 1 file", def.file),
            35 + seed % 60,
        );
    }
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
                &format!("That does not hold up. {}", def.insight),
                7400 + seed % 8000,
            );
            s.call(
                Some("Back the first change out and start from the cause."),
                "bash",
                json!({"command": format!("patch -R {} /tmp/first.patch", def.file)}),
                &format!("patching file {}", def.file),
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
                "Done in {}. {}. The checks I can run pass.",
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
    let failing = tripped(def, seed).name;
    let mut gates = BTreeMap::new();
    let mut metrics = BTreeMap::new();
    for g in def.gates {
        let ok = pass || g.name != failing;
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
        grader_kind: "script".into(),
        deterministic: true,
        notes: None,
    }
}

fn verifier_log(r: &RewardRecord) -> String {
    let mut out = "$ bash /tests/test.sh   # no network\n".to_owned();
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
            let latest_start = NOW - (agent_ms / 1000) as i64;
            let t0 = if matches!(fate, Fate::Running(_)) {
                latest_start
            } else {
                (started + offset).min(latest_start).max(started)
            };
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
                mod_digest: mod_digest(cast),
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
                verifier_log: rw.as_ref().map(verifier_log).unwrap_or_default(),
                agent_log: String::new(),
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
        ..Default::default()
    }
}

fn tasks() -> Vec<TaskInfo> {
    DEFS.iter()
        .enumerate()
        .map(|(i, d)| {
            // Two tasks are honest about not being ready: one unchecked, one with a live mutant.
            let unchecked = d.id == "eval-self-check-anti-cheat";
            let weak = d.id == "clean-bisect-and-backport";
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
            &["debug-marathon", "disk"],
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
            "Model stream goes silent behind the local proxy",
            "~/Programming/tetrabench",
            0.83,
            "network",
            &["debug-marathon", "backpressure"],
            2_760,
            4,
            88,
            1,
            17_400,
            &[
                "curl: (28) Operation timed out after 3001 milliseconds with 0 bytes received",
                "2 of 2 upstream slots held by closed clients",
            ],
            &["proxy.py  +34 -21"],
            "The proxy holds partial SSE events back until a blank line, so the editor waits forever for its first token, and a client that leaves mid-stream keeps its upstream slot. Forward every chunk as it arrives and free the slot on disconnect. Already drafted as `silent-sse-proxy-stall`.",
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
            &["cache", "slow-start"],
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
                    .then(|| "benchmarks/debug-nightmare/silent-sse-proxy-stall".to_owned()),
            },
        )
        .collect()
}

fn engines() -> Engines {
    let mut pool = vec![Slot::Idle; 6];
    pool.push(Slot::Booting);
    pool.extend([Slot::Empty; 9]);
    let layer = |harness: &str, version: &str, size: f32, hits: u64, age_h: i64| Layer {
        harness: harness.into(),
        version: version.into(),
        digest: format!("sha256:{:012x}", hash(harness, 3, 9) & 0xffff_ffff_ffff),
        bytes: Some((size * 1_048_576.0) as u64),
        hits: Some(hits),
        used_unix: None,
        in_use: false,
        built_unix: Some(NOW - age_h * 3600),
    };
    let row = |kind: &str, available: bool, note: &str, p50: f32| EngineRow {
        kind: kind.into(),
        configured: available,
        available,
        note: note.into(),
        active: 0,
        p50_ms: if available {
            p50.into()
        } else {
            Reading::Pending
        },
        p99_ms: if available {
            (p50 * 1.7).into()
        } else {
            Reading::Pending
        },
    };
    Engines {
        version: "2.0.0".into(),
        uptime_secs: 3 * 86_400 + 4 * 3600 + 17 * 60,
        active_runs: 0,
        db: DbStats {
            runs: 419,
            trials: 20_338,
            steps: 1_284_911,
            bytes: 1_932_735_283,
        },
        polled: true,
        fault: None,
        telemetry: true,
        events_per_sec: 38.4.into(),
        search_p99_ms: 3.1.into(),
        rows: vec![
            row("local-ns", true, "", 31.0),
            row("docker", true, "", 212.0),
            row("modal", true, "", 6_400.0),
            row("harbor", true, "", 96.0),
            row("ssh", false, "invalid SSH host \"\"", 0.0),
            row(
                "plugin",
                false,
                "could not start plugin tb-engine-plugin: No such file or directory",
                0.0,
            ),
        ],
        probes: Default::default(),
        pool,
        pool_hit_rate: 0.962.into(),
        pool_checkouts: (9_787, 10_174).into(),
        oracle_p50_ms: 212.0.into(),
        ns_isolated: true.into(),
        ns_reflink: Some(true),
        ns_filesystem: String::from("btrfs").into(),
        ns_base: String::from("~/.cache/tetrabench/local-ns").into(),
        ns_snapshots: 0.into(),
        ns_spawn_p50_ms: 31.0.into(),
        ns_free_bytes: 443_025_876_582.into(),
        sandboxes: Some(Vec::new()),
        tigris_healthy: Some(true),
        tigris_configured: Some(true),
        tigris_bucket: String::from("tetrabench-artifacts").into(),
        pending_uploads: 14,
        synced_bytes: 8_820_621_312.into(),
        layers: Some(vec![
            layer("opencode", "2.6.7", 184.2, 9_114, 71),
            layer("claude", "2.1.358", 212.8, 6_032, 71),
            layer("codex", "0.180.0", 96.4, 4_871, 71),
            layer("pi", "1.11.0", 71.9, 321, 26),
        ]),
    }
}

/// Fixture workers track the same attempts as the run rail, including after a demo cancel.
pub fn sync_workers(data: &mut Dataset) {
    let e = &mut data.engines;
    e.active_runs = data.runs.iter().filter(|r| r.live()).count() as u64;
    for row in &mut e.rows {
        row.active = data
            .runs
            .iter()
            .filter(|r| r.live())
            .flat_map(|r| &r.trials)
            .filter(|t| t.live() && t.rec.engine_kind == row.kind)
            .count() as u64;
    }
    let busy = e.row("docker").map_or(0, |row| row.active as usize);
    if busy != e.busy() {
        e.pool.retain(|s| *s != Slot::Busy);
        e.pool.splice(..0, std::iter::repeat_n(Slot::Busy, busy));
    }
}

fn fixture(runs: Vec<Run>, tasks: Vec<TaskInfo>) -> Dataset {
    let mut data = Dataset {
        now_unix: NOW,
        runs,
        tasks,
        sessions: sessions(),
        engines: engines(),
    };
    sync_workers(&mut data);
    data
}

/// What a well-stocked daemon answers `/api/catalog` with: five providers, the models they
/// reach, the packs built from them, and the harnesses installed beside it.
pub fn catalog() -> tb_core::CatalogResponse {
    use tb_core::{
        CatalogDefaults, CatalogHarness, CatalogMod, CatalogModel, CatalogPack, CatalogProvider,
        CatalogResponse,
    };
    let provider = |id: &str, label: &str, ready: bool, detail: &str| CatalogProvider {
        id: id.into(),
        label: label.into(),
        ready,
        detail: detail.into(),
    };
    // (id, family, source, runs, pass rate, $/task)
    type Row = (&'static str, &'static str, &'static str, u64, f64, f64);
    const MODELS: &[Row] = &[
        (
            "anthropic/claude-opus-5",
            "Anthropic",
            "history",
            6,
            0.89,
            1.60,
        ),
        ("openai/gpt-6.3-astra", "OpenAI", "history", 11, 0.76, 0.91),
        (
            "~deepseek/deepseek-flash-latest",
            "DeepSeek",
            "history",
            9,
            0.39,
            0.087,
        ),
        (
            "openrouter/z-ai/glm-5.3-flash",
            "GLM",
            "history",
            4,
            0.25,
            0.046,
        ),
        ("google/gemini-3.5-pro", "Google", "opencode", 0, 0., 0.),
        (
            "openrouter/deepseek/deepseek-v4.1",
            "DeepSeek",
            "opencode",
            0,
            0.,
            0.,
        ),
        (
            "anthropic/claude-sonnet-5",
            "Anthropic",
            "opencode",
            3,
            0.81,
            0.42,
        ),
        (
            "anthropic/claude-haiku-5",
            "Anthropic",
            "opencode",
            0,
            0.,
            0.,
        ),
        ("openai/gpt-6.3-mini", "OpenAI", "opencode", 2, 0.58, 0.11),
        ("openai/gpt-6.3-neon", "OpenAI", "opencode", 0, 0., 0.),
        (
            "google/gemini-3.5-flash",
            "Google",
            "opencode",
            5,
            0.52,
            0.061,
        ),
        (
            "openrouter/qwen/qwen-4-coder",
            "Qwen",
            "opencode",
            0,
            0.,
            0.,
        ),
        ("openrouter/x-ai/grok-5", "xAI", "opencode", 0, 0., 0.),
        (
            "openrouter/moonshot/kimi-k3",
            "Other",
            "opencode",
            0,
            0.,
            0.,
        ),
        ("llama/qwen-4-coder-32b-q5", "Local", "llama", 2, 0.31, 0.0),
        ("llama/gemma-4-27b-q6", "Local", "llama", 0, 0., 0.),
        ("litellm/internal-router", "Other", "config", 0, 0., 0.),
    ];
    let models: Vec<CatalogModel> = MODELS
        .iter()
        .map(|&(id, family, source, runs, rate, cost)| {
            let provider = match id.split('/').next().unwrap_or_default() {
                p if p.starts_with('~') => "openrouter",
                p => p,
            };
            CatalogModel {
                id: id.into(),
                label: ui_label(id),
                provider: provider.into(),
                family: family.into(),
                ready: provider != "litellm",
                source: source.into(),
                runs,
                pass_rate: (runs > 0).then_some(rate),
                avg_cost_usd: (runs > 0).then_some(cost),
            }
        })
        .collect();
    let pack = |id: &str, name: &str, description: &str, ids: &[&str]| CatalogPack {
        id: id.into(),
        name: name.into(),
        description: description.into(),
        models: ids.iter().map(|m| (*m).to_owned()).collect(),
    };
    let harness = |id: &str, label: &str, version: Option<&str>, available: bool| CatalogHarness {
        id: id.into(),
        label: label.into(),
        available,
        version: version.map(str::to_owned),
        takes_model: !matches!(id, "oracle" | "noop" | "custom"),
    };
    CatalogResponse {
        providers: vec![
            provider("openrouter", "OpenRouter", true, "Configured"),
            provider("openai", "OpenAI", true, "Configured"),
            provider("anthropic", "Anthropic", true, "Configured"),
            provider("litellm", "LiteLLM", false, "Credentials unavailable"),
            provider("llama", "llama.cpp", true, "2 local models"),
        ],
        packs: vec![
            pack(
                "frontier",
                "Frontier 4",
                "Anthropic, OpenAI, Google, DeepSeek",
                &[
                    "anthropic/claude-opus-5",
                    "openai/gpt-6.3-astra",
                    "google/gemini-3.5-pro",
                    "openrouter/deepseek/deepseek-v4.1",
                ],
            ),
            pack(
                "fast",
                "Fast & Cheap",
                "One fast model a family",
                &[
                    "anthropic/claude-haiku-5",
                    "openai/gpt-6.3-mini",
                    "google/gemini-3.5-flash",
                    "~deepseek/deepseek-flash-latest",
                ],
            ),
            pack(
                "local",
                "Local (llama.cpp)",
                "Loaded in the local llama.cpp router",
                &["llama/qwen-4-coder-32b-q5", "llama/gemma-4-27b-q6"],
            ),
            pack(
                "recent",
                "Recent",
                "The models your latest runs used",
                &[
                    "openai/gpt-6.3-astra",
                    "~deepseek/deepseek-flash-latest",
                    "anthropic/claude-opus-5",
                    "google/gemini-3.5-flash",
                    "openrouter/z-ai/glm-5.3-flash",
                ],
            ),
        ],
        models,
        harnesses: vec![
            harness("opencode", "OpenCode", Some("2.6.7"), true),
            harness("claude-code", "Claude Code", Some("2.1.358"), true),
            harness("codex", "Codex", Some("0.180.0"), true),
            harness("pi", "Pi", None, false),
            harness("oracle", "Oracle", None, true),
            harness("noop", "No-op", None, true),
            harness("custom", "Custom", None, true),
        ],
        mods: vec![
            CatalogMod {
                name: "none".into(),
                path: None,
                available: true,
            },
            CatalogMod {
                name: "dotagents".into(),
                path: Some(crate::picker::DOTAGENTS.into()),
                available: true,
            },
        ],
        defaults: CatalogDefaults {
            engine: "docker".into(),
            harness: "opencode".into(),
            models: vec!["~deepseek/deepseek-flash-latest".into()],
            attempts: 1,
            concurrency: 4,
        },
    }
}

/// A model's last path segment, as the daemon labels it.
fn ui_label(id: &str) -> String {
    id.rsplit('/').next().unwrap_or(id).to_owned()
}

pub fn dataset() -> Dataset {
    fixture(CASTS.iter().map(build_run).collect(), tasks())
}

/// The next step of a running demo trial, so a live run streams as it would from the daemon.
pub fn next_live_step(run: &Run, trial: &Trial) -> Option<AtifStep> {
    let def = DEFS.iter().find(|d| d.id == trial.rec.task_id)?;
    let cast = CASTS
        .iter()
        .chain([&messy::LIVE])
        .find(|c| c.id == run.id)?;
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
    let rw = if trial.rec.run_id == messy::LIVE.id {
        messy::result(def.id, "")
    } else {
        reward(def, true, 0)
    };
    trial.verifier_log = verifier_log(&rw);
    trial.rec.reward = Some(rw);
    trial.rec.status = TrialStatus::Passed;
    trial.rec.verify_ms = 2_140;
    trial.rec.exit_code = Some(0);
    trial.diff = unified(def.file, def.fix);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_counts_follow_the_fixture_attempts() {
        for (mut data, active) in [(dataset(), 2), (messy(), 4)] {
            assert_eq!(data.engines.busy(), active);
            assert_eq!(data.engines.row("docker").unwrap().active, active as u64);
            assert_eq!(data.engines.row("modal").unwrap().active, 0);
            assert!(data.engines.sandboxes.as_ref().unwrap().is_empty());
            let run = data.runs.iter_mut().find(|r| r.live()).unwrap();
            let t = run.trials.iter_mut().find(|t| t.live()).unwrap();
            finish_live(t);
            sync_workers(&mut data);
            assert_eq!(data.engines.busy(), active - 1);
            data.runs.iter_mut().find(|r| r.live()).unwrap().status = RunStatus::Cancelled;
            sync_workers(&mut data);
            assert_eq!(data.engines.active_runs, 0);
            assert_eq!(data.engines.busy(), 0);
        }
    }

    #[test]
    fn reliability_uses_only_tasks_with_k_scored_attempts() {
        let mut data = messy();
        let cancelled = data.runs[0].stats();
        assert_eq!(
            (
                cancelled.eligible_tasks,
                cancelled.pass_at_k,
                cancelled.pass_pow_k
            ),
            (0, None, None)
        );
        let complete = data.runs[1].stats();
        assert_eq!(
            (complete.eligible_tasks, complete.pass_pow_k),
            (17, Some(13. / 17.))
        );
        let partial = data.runs[2].stats();
        assert_eq!((partial.tasks, partial.eligible_tasks), (8, 6));
        assert_eq!(
            (partial.pass_at_k, partial.pass_pow_k),
            (Some(1.), Some(5. / 6.))
        );
        let live = &mut data.runs[3];
        let before = live.stats();
        assert_eq!((before.tasks, before.eligible_tasks), (7, 6));
        for t in live.trials.iter_mut().filter(|t| !t.scored()) {
            t.rec.status = TrialStatus::Cancelled;
        }
        live.status = RunStatus::Cancelled;
        assert_eq!(live.stats(), before);
        live.trials.truncate(2);
        let incomplete = live.stats();
        assert_eq!(incomplete.scored, 2);
        assert_eq!(
            (incomplete.eligible_tasks, incomplete.pass_pow_k),
            (0, None)
        );
        assert_eq!(crate::data::reliability(3, 2, 3), Some((1., 0.)));
        assert_eq!(crate::data::reliability(2, 2, 3), None);
    }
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
    fn the_fixture_names_the_real_suites_and_tasks_in_order() {
        let names: Vec<(&str, &str)> = DEFS.iter().map(|d| (d.suite, d.id)).collect();
        assert_eq!(
            names,
            [
                ("systems-hard", "multinode-checkpoint-resume"),
                ("systems-hard", "wal-mvcc-crash-recovery"),
                ("systems-hard", "authority-fencing-v2"),
                ("systems-hard", "work-stealing-dag-scheduler"),
                ("perf-extreme", "fts-keystroke-budget"),
                ("perf-extreme", "zero-copy-log-compactor"),
                ("perf-extreme", "lockfree-ring-router"),
                ("perf-extreme", "tensor-kernel-fusion"),
                ("git-review-loop", "pr-review-adjudication"),
                ("git-review-loop", "ci-flaky-and-rebase-recovery"),
                ("git-review-loop", "clean-bisect-and-backport"),
                ("debug-nightmare", "silent-sse-proxy-stall"),
                ("debug-nightmare", "daemon-fd-and-zombie-leak"),
                ("debug-nightmare", "speculative-kv-cache-divergence"),
                ("agent-craft", "zero-slop-cli-and-daemon"),
                ("agent-craft", "broken-tui-keybind-audit"),
                ("agent-craft", "eval-self-check-anti-cheat"),
            ]
        );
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
