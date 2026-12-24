# Batch runner incident

The overnight queue stalls after a few dozen short jobs on our low-limit hosts.
Operators see defunct workers, a growing `queue.db-wal`, and helpers still
running after the API acknowledges cancellation. Restarting the service is
currently the only way to get a fresh view of some jobs.

Repair `supervisor.py` in place. Keep the Linux/Python 3.12 standard-library
deployment, single long-lived daemon and single worker slot. Run it as
`python3 supervisor.py queue.db`. Commands and replies are one JSON value per
line on stdin/stdout. Preserve the existing protocol and SQLite `jobs` schema:

* `{"op":"start","id":"a","argv":["printf","hello"]}` runs the exact argv
  as a direct subprocess, returns its `pid` and commits the `running` row
  before replying. Preserve busy and duplicate rejection.
* `{"op":"finish"}` waits for a finite worker and returns `state` (`done`
  for exit 0, `failed` otherwise) and its exact UTF-8 stdout in `output`.
* `{"op":"cancel"}` returns `{"state":"cancelled","output":""}` only
  after the whole job has gone, even if a helper called `setsid()` and
  ignores SIGTERM. EOF also cancels an active job. Never signal unrelated
  processes. The daemon owns no subprocesses outside the active job.
* `{"op":"get","id":"a"}` returns the current `pid`, `state` and `output`
  or `null`. Terminal results must be committed before acknowledgment,
  visible to another SQLite connection and retained across restarts.

Keep WAL mode and durability. Under 100 small jobs (including nonzero exits)
with a 64-fd limit, the WAL must stay below 256 KiB and allow a separate
connection to truncate-checkpoint while the daemon is idle. Leave no worker
descriptors, live descendants or zombies behind. Do not raise limits, cycle
the daemon, bypass actual workers, or rely on an external cleanup service.
