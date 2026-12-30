<div align="center">

# tetrabench

**Local-first Rust agent benchmark and evaluation engine.**

[![CI](https://github.com/Tetraslam/tetrabench/actions/workflows/ci.yml/badge.svg)](https://github.com/Tetraslam/tetrabench/actions/workflows/ci.yml)
[![License](https://img.shields.io/github/license/Tetraslam/tetrabench)](LICENSE)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/runs-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/runs-light.png">
  <img src="docs/screenshots/runs-dark.png" alt="tetrabench desktop cockpit showing the Runs and Model x Task pass/fail matrix">
</picture>

</div>

Runs Harbor-compatible and native tasks across Linux namespaces, Docker, Modal Sandboxes, SSH VMs, and JSON-RPC plugins. Runs write plain files (`run.json`, `metrics.jsonl`, `results.parquet`, and per-trial ATIF v1 trajectories) with zero secret serialization.

## Measured performance

Measured on this Rust 2024 release build:

| Path | Measured |
| --- | --- |
| CLI cold start (`tb --help` / `tb ls --json`) | **1.29 ms** / **2.49 ms** median |
| 100-task discovery and validation | **0.81 ms** |
| `local-ns` (`unshare` + btrfs CoW) sandbox lifecycle | **2.97 ms** median |
| Warm Docker oracle trial through HTTP `run.finished` | **190.7 ms** median |
| SQLite FTS5 search across 100k indexed steps | **0.70 ms** p99 |
| Live SSE streaming (8 concurrent trials) | **0.89 ms** p99 |
| Arrow/Parquet ZSTD export | **3.27M rows/sec** |

## Four surfaces, one daemon

`tbd` serves HTTP + SSE over `127.0.0.1:4740` and `$XDG_RUNTIME_DIR/tetrabench.sock`, backed by SQLite WAL + FTS5. Every surface reads the same API, and `tb` also operates offline directly on local run directories.

- **`tb` / `tetrabench` CLI**: full `--json` parity, offline direct-directory mode, Cartesian sweeps (`--matrix`), ablations (`tb ablate`), paired bootstrap comparison of runs or models with an improved/regressed/inconclusive verdict and a CI gate (`tb diff --fail-on-regression`), failure clustering (`tb failures`), ATIF inspection (`tb trace`), read-only SQL (`tb sql`), interactive sandbox shells (`tb task shell`), and session mining (`tb mine`).
- **`tb-app` desktop cockpit**: native GPU app built on Rune and `rune-ui` with six keyboard-first views (Runs & Matrix, Trajectory Inspector, Pareto & Analytics, Diff Lab, Tasks & Mine, Engines).
- **`tb tui` terminal cockpit**: native OpenTUI (`0.9.17`) cockpit with Retina Kitty graphics charts and Braille fallback.
- **Agent ecosystem**: OpenCode V2 sidebar plugin ([`plugins/opencode`](plugins/opencode)), agent skill ([`skill/tetrabench/SKILL.md`](skill/tetrabench/SKILL.md)), `eventsd` wake-on-finish events, `runs`-compatible `metrics.jsonl` / `config.json` / `meta.json`, `opa` runtime secret resolution, and optional `ntfy` completion alerts (`--notify`).

<details>
<summary>More desktop views: Pareto &amp; Analytics, Trajectory Inspector, Run Diff Lab</summary>

<br>

**Pareto &amp; Analytics:** accuracy vs. cost frontier with Wilson 95% intervals, pass@k vs. pass^k reliability, per-suite pass rates, and wall-time distributions.

![Pareto and Analytics view in tb-app](docs/screenshots/pareto-dark.png)

**Trajectory Inspector:** chronological ATIF v1 step timeline with inline tool calls, verifier gates, token breakdown, workspace diff, and instant FTS5 search.

![Trajectory Inspector view in tb-app](docs/screenshots/trajectory-dark.png)

**Run Diff Lab:** task-by-task regressions and improvements with paired bootstrap 95% CI, p-value, and side-by-side verifier output and workspace diffs.

![Run Diff Lab view in tb-app](docs/screenshots/diff-dark.png)

</details>

## Engines and harnesses

### Execution engines

| Engine | Isolation and runtime |
| --- | --- |
| `local-ns` | Linux `unshare` (user/mount/pid/net) + btrfs CoW / overlayfs staging; no Docker required |
| `docker` | Direct `/var/run/docker.sock` HTTP API, BuildKit caching, warm container pool |
| `modal` | Detached parallel Modal Sandboxes (`modal_worker/`) with image snapshots and Tigris/S3 sync |
| `ssh` | OpenSSH ControlMaster over remote VMs, GPU hosts, or `exe.dev` machines |
| `plugin` | JSON-RPC 2.0 over stdio for custom backends, plus a `harbor` compatibility bridge |

### Pinned harnesses and `HarnessMod` ablations

Pre-baked content-addressed harness layers mount read-only into sandboxes with zero per-trial install overhead:

- `opencode` `2.6.7` (`@opencode/cli`)
- `claude-code` `2.1.358` (`@anthropic-ai/claude-code`)
- `codex` `0.180.0` (`@openai/codex`)
- `pi` `1.11.0` (`@earendil-works/pi-coding-agent`)
- `oracle` (runs `solution/solve.sh`) and `custom` (arbitrary shell command)

Composable `HarnessMod` layers support `dotagents`-style setups (JSON/TOML deep merge, skills, plugins, MCP servers, subagents, `AGENTS.md`/`CLAUDE.md` overlays, `{file:...}` and `{opa:op://...}` tmpfs-only secret bindings) and first-class ablations with a canonical `mod_digest` recorded in `run.json` (excluding secret values):

```sh
tb ablate @systems-hard \
  --agent opencode \
  --model ~deepseek/deepseek-flash-latest \
  --vary "mod=none,~/Programming/dotagents,~/Programming/dotagents?disable=skill:critique" \
  --mod-strip-missing-secrets
```

## Personal benchmark suites and session miner

Five suites containing 17 deterministic tasks live under `benchmarks/`. Every task is verified against `oracle = 1.0`, `noop = 0.0`, and mutants `= 0.0` via `tb task check`.

| Suite | Tasks | Focus |
| --- | --- | --- |
| [`systems-hard`](benchmarks/systems-hard) | 4 | SQLite fencing leases, multinode checkpoint resume, WAL/MVCC crash recovery, work-stealing DAG scheduler |
| [`perf-extreme`](benchmarks/perf-extreme) | 4 | Sub-3 ms FTS5 keystroke budget, lock-free ring router, fused tensor kernels, zero-copy log compactor |
| [`git-review-loop`](benchmarks/git-review-loop) | 3 | Flaky CI and rebase recovery, clean bisect and backport, PR review thread adjudication |
| [`debug-nightmare`](benchmarks/debug-nightmare) | 3 | Daemon FD/zombie leaks, silent SSE proxy stalls, speculative KV-cache divergence |
| [`agent-craft`](benchmarks/agent-craft) | 3 | Headless TUI keybind audit, anti-cheat eval self-check, crash-safe CLI and daemon from terse specs |

`tb mine` scans `~/.local/share/opencode/opencode.db` read-only to rank high-signal debugging or performance sessions and draft sanitized, reproducible task directories:

```sh
tb mine scan --min-score 0.7 --limit 20
tb mine draft <session-id> --out ./benchmarks/mined/my-task
```

## Quick start

### Install

```sh
# Build release binaries (tb, tetrabench, tbd, tb-app), install tbd.service, and link the agent skill
./scripts/install.sh --skill

# Headless install (skips tb-app if sibling ../rune-ui is not checked out)
./scripts/install.sh --no-app --skill
```

### Run and verify

```sh
# Run the full local workspace checks (fmt, clippy, tests)
./check

# Prove a task's oracle = 1.0, noop = 0.0, and mutants = 0.0
tb task check ./benchmarks/systems-hard/authority-fencing-v2

# Run an oracle check or a model x harness sweep
tb run ./benchmarks/systems-hard/authority-fencing-v2 --oracle
tb run @systems-hard --matrix "agent=opencode,codex;model=openai/gpt-6.3-astra,~deepseek/deepseek-flash-latest" -k 3 -j 8

# Compare two models of that sweep; exit 3 only if B regressed beyond noise
tb diff <run-id> <run-id> --a model=openai/gpt-6.3-astra --b model=~deepseek/deepseek-flash-latest --fail-on-regression

# Inspect runs in the terminal or desktop cockpit
tb tui
tb-app --demo
```

## References and archive

- Architecture, on-disk contracts, and HTTP/SSE API: [`SPEC.md`](SPEC.md)
- Desktop and TUI design specification: [`BRIEF.md`](BRIEF.md)
- Agent CLI workflow reference: [`skill/tetrabench/SKILL.md`](skill/tetrabench/SKILL.md)
- Previous Python v0.3.0 codebase: preserved at git tag `archive/v0.3-python`
- License: [MIT](LICENSE)
