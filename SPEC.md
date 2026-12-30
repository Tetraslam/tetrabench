# tetrabench — Architecture & Specification

A ridiculously fast, local-first, agent-native benchmark & evaluation engine written in Rust.
Runs Harbor-format and native tasks across Linux namespaces (`btrfs`/`overlayfs`), native Docker (warm container pool + pre-baked harness layers), detached parallel Modal Sandboxes, SSH/`exe.dev` VMs, and JSON-RPC plugins.

---

## 1. Performance Targets (Hard Engineering Bar)

| Surface | Target | Mechanism |
| --- | --- | --- |
| CLI cold start (`tb --help`, `tb ls`) | `< 8 ms` | Native Rust binary, lazy daemon client, direct SQLite read-only fallback |
| Task discovery & validation (100 tasks) | `< 15 ms` | Parallel `rayon` / `tokio` directory walk, zero-copy TOML parse |
| SQLite FTS5 search (100k indexed steps) | `< 5 ms p99` | WAL mode, prepared statements, covering indexes, no `COUNT(*)` in hot loops |
| `local-ns` sandbox spawn + exec + teardown | `< 35 ms` | Linux `unshare` (user/mount/pid/net) + `btrfs` CoW snapshot / reflink clone |
| Warm `docker` oracle trial | `< 250 ms` | Direct `/var/run/docker.sock` HTTP API, BuildKit cache, pre-booted warm container pool |
| Harness boot overhead (`opencode`/`codex`/`claude`/`pi`) | `0 ms` install | Content-addressed pre-baked harness tool-layers mounted read-only into sandboxes |
| Live event streaming (agent line -> UI frame) | `< 16 ms` | Multiplexed stream -> `tbd` broadcast SSE -> Rune / OpenTUI incremental update |
| Parquet export | `> 500k rows/s` | Direct Arrow/Parquet ZSTD writer in Rust |
| Desktop UI (`tb-app`) | `120 fps`, 0 CLS | Rune GPU renderer, virtualized lists, retained paint, partial damage |

---

## 2. Workspace Layout

```text
crates/
  tb-core/        # Frozen domain types, Harbor/Tetrabench task parser, ATIF v1 model,
                  # Reward/Cost/Stats (pass@k, pass^k, Wilson CI, paired bootstrap, Pareto),
                  # content-addressed store, Arrow/Parquet + runs-compatible metrics.jsonl writer
  tb-engines/     # SandboxEngine trait + 5 backends:
                  #   local-ns (Linux unshare + btrfs CoW / overlayfs)
                  #   docker (native Unix-socket Docker Engine API + BuildKit + warm pool)
                  #   modal (detached parallel Modal Sandboxes + image snapshots + Tigris sync)
                  #   ssh (OpenSSH ControlMaster + exe.dev VMs / GPU nodes / computer-use)
                  #   plugin (JSON-RPC 2.0 over stdio)
                  #   + optional harbor CLI compat bridge
  tb-harnesses/   # AgentHarness trait + up-to-date adapters:
                  #   opencode (v2.6.7, @opencode/cli)
                  #   claude-code (v2.1.358, @anthropic-ai/claude-code)
                  #   codex (v0.180.0, @openai/codex)
                  #   pi (v1.11.0, @earendil-works/pi-coding-agent)
                  #   oracle (task solution/solve.sh)
                  #   custom (arbitrary shell command)
                  # + Pre-baked HarnessLayerCache
                  # + Composable HarnessMod engine (dotagents-grade configs, plugins, MCPs,
                  #   subagents, skills, commands, AGENTS.md/CLAUDE.md layers, {file:...} secret
                  #   bindings, selective disable/enable/dot-path ablations)
                  # + AuthResolver (opa, env, isolated OAuth/setup-token profiles, OpenRouter,
                  #   LiteLLM, Anthropic, OpenAI, local llama.cpp 127.0.0.1:9931)
                  # + Live NDJSON/stdout -> ATIF step normalizers
  tb-graders/     # Grader trait + implementations:
                  #   script (separate no-network container running tests/test.sh -> reward.json)
                  #   command (lightweight inline verifier without extra Dockerfile)
                  #   perf (threshold/speedup/latency/memory gates on structured JSON output)
                  #   llm-judge (opt-in multi-sample rubric judge, explicitly tagged non-deterministic)
                  #   composite (hard binary gates + secondary continuous/perf metrics)
  tb-mine/        # Read-only ~/.local/share/opencode/opencode.db (v1 + v2) miner:
                  #   scores & clusters sessions (debug marathons, retries, perf chases, PR loops),
                  #   inspects tool calls/diffs/errors, drafts sanitized reproducible tasks
  tb-daemon/      # `tbd` (127.0.0.1:4740 + $XDG_RUNTIME_DIR/tetrabench.sock):
                  #   Axum HTTP + SSE API, SQLite WAL + FTS5 index, parallel matrix scheduler,
                  #   cancellation & crash recovery, Tigris/S3 sync (object_store),
                  #   eventsd emitter (127.0.0.1:4731/emit), runs bridge, ntfy notifier
  tb-cli/         # `tb` & `tetrabench` binaries: full CLI with --json parity + offline dir mode
  tb-tui/         # `tb tui`: OpenTUI (Zig + Rust) cockpit with Retina Kitty charts
  tb-app/         # `tb-app`: Native Rune + rune-ui GPU desktop cockpit
modal_worker/     # Lean Python Modal detached fan-out worker (~250 LOC)
plugins/opencode/ # OpenCode sidebar widget & integration
skill/tetrabench/ # Agent skill (SKILL.md)
benchmarks/       # 5 personal benchmark suites (17 deterministic tasks)
systemd/          # tbd.service user unit
```

---

## 3. On-Disk Contracts ("Files Are the Contract")

### 3.1 Task Directory Format (Harbor-Compatible + Native Extensions)

Any directory containing `task.toml` + `instruction.md` is a valid task. No central catalog registration is required to run a task (`tb run ./path/to/task`). Suites are simple directories, glob patterns, or optional `suite.toml` tag selectors.

```text
my-task/
├── task.toml              # metadata, limits, engine hints, grader config, tags
├── instruction.md         # prompt given to the agent
├── environment/           # optional: Dockerfile, docker-compose.yaml, or rootfs/workspace files
│   ├── Dockerfile
│   └── workspace/         # optional initial files (usable directly by local-ns without Docker!)
├── solution/
│   └── solve.sh           # oracle reference solution (must score 1.0)
└── tests/
    ├── Dockerfile         # optional separate no-network verifier image
    └── test.sh            # writes /logs/verifier/reward.json (and optional diagnostics)
```

`task.toml` accepts all standard Harbor 0.22+ fields (`[metadata]`, `[agent]`, `[verifier]`, `[environment]`) PLUS native Tetrabench extensions (`[grader]`, `[perf_gates]`, `[local_ns]`, `[mutants]`). Unknown fields in upstream Harbor tasks are preserved cleanly so any external Harbor / Terminal-Bench task works out of the box.

### 3.2 Run Directory Format (`~/.local/share/tetrabench/runs/<run-id>/`)

Compatible with both `runs` (`metrics.jsonl`, `config.json`, `meta.json`) and Polars (`results.parquet`):

```text
runs/<run-id>/
├── run.json               # resolved immutable spec (tasks, matrix axes, mod digests, engine, git sha; NO secrets)
├── config.json            # flattened config snapshot for `runs` interoperability
├── meta.json              # {name, tags, git_sha, host, started_at, ended_at, status}
├── metrics.jsonl          # append-only per-trial summary rows (1 line per finished trial)
├── results.parquet        # ZSTD Parquet compacted from metrics.jsonl + trial metrics
└── trials/
    └── <trial-id>/
        ├── trial.json     # status, timestamps, durations (setup/agent/verify), tokens, cost_usd, exit codes
        ├── reward.json    # {reward: 0|1|float, passed: bool, gates: {...}, metrics: {...}, grader_kind: "..."}
        ├── trajectory.atif.json   # standard ATIF v1 trajectory (steps, tool_calls, observations, reasoning)
        ├── agent.log      # raw streaming agent stdout/stderr
        ├── verifier.log   # raw verifier stdout/stderr
        ├── diff.patch     # workspace git diff produced by the agent
        └── artifacts/     # any declared extra artifacts
```

---

## 4. Complex Harness Mod System (`HarnessMod`)

Supports real-world setups as complex as `~/Programming/dotagents` without manual hacking:

- **Sources**: local directory (auto-detects OpenCode `opencode.json`/`agents/`/`skills/`/`commands/`/`AGENTS.md`, Claude Code `.claude/`/`CLAUDE.md`/`settings.json`, Codex `config.toml`/`AGENTS.md`, Pi `.pi/`), explicit `mod.toml`, or git URL (`github:owner/repo#ref::path:subdir`).
- **Layered Composition**: `mods = [base, overlay, ...]` merged deterministically:
  - JSON/TOML configs deep-merge objects, deduplicate plugin lists by package name, merge `mcp.servers`, `providers`, `agents`, `permissions`.
  - Instructions (`AGENTS.md` / `CLAUDE.md`) support `replace`, `append`, or `prepend`.
  - Relative plugin directories (`./tell`, `./pr`, `./gateway-routes`, `./llama`), skills (`skills/*/SKILL.md`), subagent files (`agents/*.md`), and commands (`commands/*.md`) are bundled cleanly into the sandbox's isolated config home with paths rewritten to sandbox roots.
- **Secret Bindings**: `{file:~/.config/opencode/<key>}` and `{opa:op://Agents/...}` references resolve at runtime into mode-`0600` files inside an ephemeral tmpfs/private dir mounted only for the agent phase, never copied into artifacts/logs/S3. `--mod-strip-missing-secrets` cleanly disables MCPs/plugins whose optional secrets aren't provided.
- **First-Class Ablations**:
  - `--mod-disable mcp:linear,mcp:baku,plugin:./tell,skill:critique,agent:fable`
  - `--mod-enable mcp:context7`
  - `--mod-set experimental.sqlite_fts=false`
  - `tb ablate @systems --vary "mod=none,~/Programming/dotagents,~/Programming/dotagents?disable=skill:critique"`
- **Reproducibility**: every resolved mod stack hashes to a canonical `mod_digest` (excluding secret values!) recorded in `run.json`.

---

## 5. Frozen Daemon HTTP + SSE Contract (`tbd`, `127.0.0.1:4740`)

All UIs (`tb`, `tb tui`, `tb-app`, OpenCode plugin) speak this exact API (over loopback TCP or `$XDG_RUNTIME_DIR/tetrabench.sock`):

- `GET  /api/health` — version, uptime, active runs, pool stats, db stats
- `GET  /api/runs?status=&tag=&model=&harness=&q=&limit=` — fast indexed run list
- `POST /api/runs` — launch a run or matrix sweep (returns `run_id` immediately)
- `GET  /api/runs/{id}` — run metadata, aggregate stats (pass@k, pass^k, Wilson CI, cost, duration), cell matrix
- `POST /api/runs/{id}/cancel` — cancel active trials & clean sandboxes
- `POST /api/runs/{id}/resume` — resume incomplete/failed trials in place
- `GET  /api/runs/{id}/trials?task=&model=&status=` — filtered trials
- `GET  /api/trials/{trial_id}` — trial summary, reward gates, cost breakdown, diff metadata
- `GET  /api/trials/{trial_id}/trajectory?offset=&limit=` — paginated/streaming ATIF steps
- `GET  /api/trials/{trial_id}/diff` — unified workspace diff
- `GET  /api/trials/{trial_id}/logs?stream=agent|verifier&tail=` — live or final logs
- `GET  /api/diff?a={run_a}&b={run_b}&confidence=0.95` — task-by-task flip table, paired bootstrap p-value & CI at `confidence`, `verdict` (`improved`/`regressed`/`inconclusive`), cost/time deltas
- `GET  /api/matrix?runs={id1,id2,...}` — cross-run leaderboard + Pareto frontier points
- `GET  /api/failures/{run_id}` — clustered failure modes by verifier gate & error signature
- `GET  /api/tasks?suite=&tag=&q=` — discovered tasks & suites
- `POST /api/tasks/check` — run parallel lint / oracle / noop check
- `GET  /api/search?q=&run_id=&limit=` — sub-5ms SQLite FTS5 search across trajectories, logs, instructions, diffs
- `POST /api/sql` — read-only SQLite query over `runs`, `trials`, `steps`, `gates`, `tasks`
- `GET  /api/mine/sessions?limit=&min_score=&q=` — ranked candidate sessions from `opencode.db`
- `GET  /api/mine/sessions/{id}` — distilled session analysis (retries, diffs, errors, draft preview)
- `POST /api/mine/draft` — materialize a task directory from a session
- `GET  /api/engines` — engine status, warm Docker container pool, active Modal sandboxes, Tigris sync health
- `GET  /api/events` — SSE stream (`run.started`, `run.updated`, `run.finished`, `trial.started`, `trial.step`, `trial.log`, `trial.finished`, `pool.updated`)

---

## 6. Ecosystem Integrations

- **`opa` (1Password Agents Vault)**: native resolution of `op://Agents/...` references without prompting (e.g., OpenRouter, Anthropic, OpenAI, Tigris, Context7).
- **`eventsd` (`POST http://127.0.0.1:4731/emit`)**: emits `tetrabench.run.started`, `tetrabench.trial.finished`, `tetrabench.run.finished`, `tetrabench.regression` to wake OpenCode automations immediately.
- **`runs` bridge**: each run writes `metrics.jsonl`, `config.json`, `meta.json` under the run directory (and optional `~/.local/share/tetrabench/runs` can be added as a `local` source in `runs`!).
- **`ntfy` (`notify`)**: optional `--notify` flag pings your phone when a long/detached Modal sweep finishes or regresses.
- **Tigris / S3**: `object_store` async sync with content-addressed deduplication and byte-range reads (no mandatory full-bucket rehashing on read!).
