# tetrabench

High-performance Rust-native agent evaluation engine, local daemon (`tbd`), CLI (`tb` / `tetrabench`), OpenTUI cockpit (`tb tui`), native Rune desktop app (`tb-app`), and personal benchmark suite.

## Stack

- **Core / CLI / Daemon**: Rust 2024 workspace, `tokio`, `axum`, `rusqlite` (WAL + FTS5), `reqwest` (`rustls-tls`), `clap`, `object_store` (Tigris/S3), `arrow`/`parquet` (ZSTD).
- **Desktop UI**: `rune` + `rune-ui` (`~/Programming/rune-ui`, pinned rev `080b627`). Follow [BRIEF.md](BRIEF.md) strictly; verify headlessly via `--out` (never open live windows during automated checks).
- **Terminal UI**: `opentui` (`0.9.17`, native Zig core fetched via `./scripts/fetch-opentui.sh`).
- **Cloud Fan-Out**: Lean Python `modal_worker/` (only touched for detached Modal Sandboxes).
- **Ecosystem**: `opa` (1Password Agents vault), `eventsd` (`127.0.0.1:4731`), `runs` (`metrics.jsonl` / `config.json` / `meta.json` compatibility), `ntfy` (`notify`), `opencode.db` read-only mining.

## Architecture & Contracts

Read [SPEC.md](SPEC.md) before editing any crate interface or API route.

- **Files are the contract**: runs write `run.json`, `metrics.jsonl`, `results.parquet`, and `trials/<task>/<attempt>/{trial.json,reward.json,trajectory.atif.json,agent.log,verifier.log,diff.patch}`.
- **Harbor-format compatible, Harbor-Python free**: natively runs Harbor task directories (`task.toml`, `instruction.md`, `environment/`, `solution/`, `tests/`) on our Rust engines (`local-ns`, `docker`, `modal`, `ssh`, `plugin`).
- **Secrets never serialize**: credentials resolved at runtime from `opa` / env / isolated native profiles never enter `run.json`, SQLite, trajectories, logs, or S3 artifacts.
- **No slop, no compliance theater**: keep code lean, modular, strongly typed, and ridiculously fast. Prefer direct syscalls/sockets over subprocess spawning in hot paths.

## Verification

Run `./check` before committing:
- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace`

For UI work in `tb-app`, render headless frames with `--out` and inspect them at 1:1.
For benchmarks in `benchmarks/`, prove `oracle = 1.0`, `noop = 0.0`, and all mutants `= 0.0` before marking ready.
