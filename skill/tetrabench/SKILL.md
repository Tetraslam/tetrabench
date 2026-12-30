---
name: tetrabench
description: Run, ablate, diff, debug, and author agent benchmarks with the `tb` CLI and `tbd` daemon. Use when running suites or model/harness matrices, testing `dotagents` or `--mod` ablations, comparing runs statistically (`tb diff`), inspecting clustered failures or ATIF trajectories (`tb failures`, `tb trace`), querying eval history with SQL (`tb sql`), authoring or checking Harbor-format tasks (`tb task`), mining tasks from `opencode.db` (`tb mine`), or launching detached Modal sweeps with `eventsd` wake-on-finish.
---

# tetrabench

Local-first Rust agent benchmark and evaluation engine. Runs Harbor-compatible and native tasks (`task.toml`, `instruction.md`, `environment/`, `solution/solve.sh`, `tests/test.sh`) across `local-ns`, `docker`, `modal`, `ssh`, and `plugin` engines, with pre-baked harness layers (`opencode`, `claude-code`, `codex`, `pi`, `oracle`, `custom`).

Daemon (`tbd`) listens on `http://127.0.0.1:4740` and `$XDG_RUNTIME_DIR/tetrabench.sock` (override with `--daemon` or `TB_DAEMON`). Most read commands also work offline directly on a local run directory (`~/.local/share/tetrabench/runs/<run-id>/`). Files are the contract (`run.json`, `metrics.jsonl`, `results.parquet`, and `trials/<trial-id>/{trial.json,reward.json,trajectory.atif.json,agent.log,verifier.log,diff.patch}`); credentials resolved from `opa` / env / isolated profiles never serialize.

## Core commands

Pass `--json` (`tb --json ...`) on any command for machine-readable output.

```sh
# Run a single task, suite, or model × harness matrix
tb run ./benchmarks/systems-hard/authority-fencing-v2 --oracle
tb run @systems-hard --harness opencode --model ~deepseek/deepseek-flash-latest
tb run @systems-hard --matrix "harness=opencode,codex;model=openai/gpt-6.3-astra,~deepseek/deepseek-flash-latest" -k 3 -j 8

# Harness mods & dotagents ablations (canonical mod_digest recorded in run.json without secrets)
tb run @systems-hard --harness opencode --mod ~/Programming/dotagents --mod-strip-missing-secrets
tb run @systems-hard --harness opencode --mod ~/Programming/dotagents \
  --mod-disable mcp:linear,mcp:baku,skill:critique \
  --mod-enable mcp:context7 \
  --mod-set experimental.sqlite_fts=false
tb ablate @systems-hard --vary "mod=none,~/Programming/dotagents,~/Programming/dotagents?disable=skill:critique"

# Manage runs
tb ls --status running
tb show <run-id-or-dir>
tb cancel <run-id>
tb resume <run-id>

# Compare runs, cluster failures, inspect ATIF trajectories, search, and query SQL
tb diff <run-a> <run-b>                 # task flip table, paired bootstrap p-value & 95% CI, cost/time deltas
tb diff <run> <run> --a model=x --b model=y   # two models of one matrix run; verdict improved|regressed|inconclusive
tb diff <base> <new> --fail-on-regression    # CI gate: exit 3 only when the paired CI and sign-flip test agree B regressed (--confidence 0.99)
tb failures <run-id>                    # clustered failure modes by verifier gate & error signature
tb trace <trial-id>                     # ATIF v1 steps, tool calls, observations, verifier gates (--diff, --logs agent|verifier)
tb search "panic" --run <run-id>        # sub-5ms SQLite FTS5 across trajectories, logs, instructions, diffs
tb sql "SELECT run_id, status, 1.0*passed/NULLIF(finished,0) AS pass_rate, cost_usd FROM runs ORDER BY started_at DESC LIMIT 10"

# Author, verify, and debug tasks (proves oracle = 1.0, noop = 0.0, mutants = 0.0)
tb task new ./benchmarks/systems/my-task --tags systems,rust
tb task check ./benchmarks/systems/my-task
tb task shell ./benchmarks/systems/my-task --engine docker

# Mine real debugging/perf sessions from read-only ~/.local/share/opencode/opencode.db
tb mine scan --min-score 0.7 --limit 20
tb mine draft <session-id> --out ./benchmarks/mined/my-task

# Interactive cockpits
tb tui                                  # OpenTUI terminal cockpit
tb-app                                  # Native Rune desktop cockpit
```

## Detached Modal sweeps & zero-polling `eventsd` wake-on-finish

For large matrices or heavy suites, launch detached on Modal Sandboxes so `tb` returns `run_id` immediately, syncs artifacts through Tigris, and emits lifecycle events (`tetrabench.run.started`, `tetrabench.trial.finished`, `tetrabench.run.finished`, `tetrabench.regression`) to `eventsd` (`http://127.0.0.1:4731/emit`):

```sh
tb --json run @all --engine modal --detach --notify --tag nightly
```

Subscribe with OpenCode's native event automation instead of polling:

```js
await tools.automation.create({
  name: "Wake on tetrabench sweep finish",
  trigger: {
    type: "event",
    server: "events",
    event: "signal",
    args: { topic: "tetrabench.run.finished" },
  },
  action: {
    type: "prompt",
    prompt: "A tetrabench run finished. Inspect the payload, run `tb --json diff` against the previous run and `tb --json failures`, and report regressions.",
  },
})
```

## Agent workflows

- **Validate tasks before trusting scores**: run `tb --json task check <dir>` and require `oracle = 1.0`, `noop = 0.0`, and all mutants `= 0.0`. Use `tb task shell <dir>` to debug broken environments or verifiers interactively.
- **Evaluate a prompt, skill, or harness change**: run `tb ablate` with `--mod-strip-missing-secrets`, then `tb --json diff <baseline> <variant>`. Judge on task flips, paired bootstrap 95% CI, and cost/time deltas rather than raw pass rate alone.
- **Triage a failing run**: start with `tb --json failures <run-id>` to group failures by verifier gate, then inspect one representative trial per cluster with `tb --json trace <trial-id>` (plus `--diff` and `--logs verifier`). Use `tb search` to check whether a signature repeats across trials.
- **Turn real sessions into permanent benchmarks**: run `tb --json mine scan` to rank high-signal `opencode.db` sessions, materialize a sanitized candidate with `tb mine draft <session-id>`, tighten the verifier, and prove it with `tb task check`.
- **Inspect history programmatically**: query `runs`, `trials`, `steps`, `gates`, and `tasks` directly with `tb --json sql "..."`, or read `results.parquet` with Polars/DuckDB.
