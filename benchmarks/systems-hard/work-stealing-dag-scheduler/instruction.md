# Dispatch a build graph

Implement `python3 scheduler.py STORE` in the workspace using Python 3.12's standard library on Linux. STORE is an existing private directory, initially empty. Independent long-lived processes share it. Read one JSON object per stdin line, write exactly one JSON value per stdout line, flush immediately, and exit cleanly on EOF. No daemon, network or state outside STORE.

Every request must appear atomic across processes. A reply means the transition and its replay record survive process death. A killed process must leave either the whole transition or none, without blocking survivors. Power loss is out of scope.

## Requests

* `{"op":"init","workers":3,"slots":2,"memory":8,"jobs":[{"id":"cc","home":0,"mem":5,"deps":[],"limit":2}]}` installs one immutable graph. Return `true`. Reject duplicate IDs, unknown dependencies, cycles or jobs larger than `memory` with `false`, leaving the store uninitialized. Any init after success returns `false` without changing state. Input order need not be topological.
* `{"op":"status"}` returns an object keyed by every job ID. Each value has exactly `{"state":"ready","attempt":0,"worker":null,"until":null}` with current values. `worker` and `until` are null except while running. `attempt` counts claims and never decreases.
* `{"op":"claim","key":"k1","worker":1,"until":42}` starts one job. Return `{"id":"cc","attempt":1}` or `null` if none fits. Workers are queue indices, not capacity limits. Across all processes, running count must never exceed `slots` and total running `mem` must never exceed `memory`.
* `{"op":"finish","key":"k2","id":"cc","attempt":1,"ok":true}` accepts only the current running attempt. Return `true` if accepted, otherwise `false`. Success sets `done`; failure consumes this attempt and retries as described below.
* `{"op":"cancel","key":"k3","id":"cc"}` returns `false` for terminal jobs. Otherwise return `true` and set `cancelled`, even if running. A concurrent successful finish and cancellation of the same running job have exactly one winner.
* `{"op":"reap","key":"k4","now":42}` treats every running job with `until <= now` as a failed attempt. Return the sorted list of affected IDs. Time is caller-supplied: only reap expires claims. A worker's death alone does not change state.

For each keyed request, persist its original reply, including `null`, `false` or an empty list. Replaying the same request (even concurrently, after restart or after other changes) returns that reply with no further effects. Keys are global; reuse with different content returns `{"error":"conflict"}`. Object field order is immaterial.

## Scheduling

Roots start `ready`; other jobs start `blocked`. As soon as all dependencies are `done`, enqueue the job as `ready`. Each worker has a deque. Append newly ready jobs to their home tails in original input order within each transition, including initialization and retries. Claim the newest fitting local job; failing that, visit other workers in increasing cyclic order starting at `(worker+1) % workers`, taking the oldest fitting job from the first eligible victim. Leave skipped jobs in place.

Leaving `running` immediately releases both resources. On failure, enqueue for retry if `attempt < limit`, otherwise mark `failed`. Failure at the limit or cancellation immediately marks all transitive dependents `cancelled`. Terminal states (`done`, `failed`, `cancelled`) never change.

Assume well-formed requests with exactly the fields shown, known IDs after initialization, distinct dependency entries, nonempty ASCII identifiers and keys, valid zero-based worker indices, nonnegative integer timestamps, and positive integer capacities, costs, limits and finish attempts. Only init is sent before successful initialization. Support up to 256 jobs, 16 workers, 16 simultaneous clients and 2,000 requests per store.
