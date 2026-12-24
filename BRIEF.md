# BRIEF — tetrabench (`tb-app` & `tb tui`)

## Direction: Precision Bench Instrument (Hardware Specimen × Tufte Data-Ink)

A benchmark cockpit is a laboratory measurement instrument, not a marketing dashboard and not a fake-hacker terminal. It borrows:
- From **Hardware Specimen** (Oxide Computer, Teenage Engineering TP-7, vintage HP voltmeters): crisp structural cell grids, engraved-style upright metadata labels, tactile controls with clear mechanical state, restrained functional status color, zero decorative telemetry.
- From **Tufte Data-Ink** (Tufte, Gwern, Red Blob Games): maximum data-ink ratio, direct end-of-line labels instead of detached legends, small-multiple sparklines & heat-cells, quantitative evidence placed right beside the trajectory step it describes.

**Differentiation from sibling apps**:
- `post`: warm cream stationery / envelope lining (editorial personal mail).
- `runefin`: deep velvet cinema screening room with poster artwork.
- `runs`: Tufte light/dark web + OpenTUI training curve cockpit.
- `tetrabench`: **mineral slate & archival limestone instrument** — architectural precision, high-density tabular matrices (`CommitMono` tabular numerals + `Inter` UI), an **oxidation copper / signal teal** live accent (`#0F766E` light / `#2DD4BF` dark) paired with honest pass/fail semantics (mineral emerald `#15803D` / `#34D399`, cinnabar red `#B91C1C` / `#F87171`, amber `#B45309` / `#FBBF24`). No purple/indigo generic devtool attractor!

## Custom `ThemeDraft` Tokens

### Dark (default for live benching)
- Window ground: `#101315` (deep anodized basalt)
- Sidebar: `#14181B`
- Panel: `#171C20`
- Card / Cell well: `#1C2227`
- Control / Input: `#22292F`
- Primary ink: `#E6ECEF`
- Muted ink: `#8C9AA3`
- Faint ink: `#5C6A73`
- Hairline border: `#273138`
- Accent (live / active / yours): `#2DD4BF` (instrument teal)
- Pass / Fail / Warn: `#34D399` / `#F87171` / `#FBBF24`

### Light (daylight bench sheet)
- Window ground: `#ECEFEB` (limestone aluminum)
- Sidebar: `#E4E8E3`
- Panel: `#F4F6F3`
- Card / Cell well: `#FAFBF9`
- Control / Input: `#FFFFFF`
- Primary ink: `#161D1F`
- Muted ink: `#526066`
- Faint ink: `#7D8B91`
- Hairline border: `#CFD6D1`
- Accent: `#0F766E`
- Pass / Fail / Warn: `#15803D` / `#B91C1C` / `#B45309`

### Typography, Idiom & Motion
- **Display / Headings**: `Inter` semi-bold, tight tracking (`-0.02em`), upright.
- **UI Body**: `Inter` regular/medium.
- **Figures, IDs, Matrix Cells, Code, Logs**: `CommitMono` with tabular numerals everywhere numbers align.
- **Idiom**: `Selection::Bar` (crisp 2px leading teal bar), `TabStyle::Underline`, `LabelStyle::Rule`, `BadgeStyle::Plain`, `Divider::Hair`, `ShellStyle::Sidebar` (compact top bar under 800px).
- **Surface**: `SurfaceStyle::Hairline` with subtle `Texture::Grid` (opacity 0.03) on the Pareto canvas well only. Zero glassmorphism, zero gradient blobs, zero emojis.
- **Motion**: `MotionProfile::Snappy` (120–180ms ease-out for drawers/popovers, instant cuts on list selection so stepping through 500 trajectory steps with `j`/`k` never smears). Respects reduced motion.

## Views & Hierarchy (6 Workspaces, Keyboard-First)

1. **Runs & Matrix (`1` / `g r`)** — Default hero view.
   - Left rail: virtualized run list (one line per run: status dot, name, pass rate tabular figure, cost, age; zero subtitle bloat).
   - Main pane: **Model × Task pass/fail heat-grid** (cells show `1.0`, `0.67`, `0.0`, or live pulsing step count) + summary strip (pass@1, pass^k, Wilson 95% CI, $/task, median wall time). Clicking or pressing `Enter` on any cell jumps straight to that trial in the Trajectory Inspector.
2. **Trajectory Inspector (`2` / `g t`)** — Hero artifact view.
   - Chronological step timeline (reasoning, tool call with args & duration, observation/output, verifier gate table, workspace diff tab).
   - No hoisted summary burying the trace. Live SSE streaming appends steps cleanly with stick-to-bottom toggle.
   - `/` runs instant FTS5 search across steps and highlights matches.
3. **Pareto & Analytics (`3` / `g p`)** — Tufte figures.
   - Accuracy vs Cost ($/task) Pareto frontier scatter/line with frontier hull & direct model labels (no detached legend box).
   - Pass@k / Pass^k reliability curves + per-suite breakdown bars + latency distribution.
4. **Run Diff Lab (`4` / `g d`)** — Regression comparison.
   - Pick Run A vs Run B (auto-selects latest two runs of same suite).
   - Top bar: delta pass rate, paired bootstrap 95% CI & p-value, delta cost, delta wall time.
   - Flip table grouped by `REGRESSIONS (PASS -> FAIL)`, `IMPROVEMENTS (FAIL -> PASS)`, `UNCHANGED`, with inline side-by-side verifier & diff comparison.
5. **Tasks & Mine Studio (`5` / `g m`)** — Authoring & `opencode.db` mining.
   - Tab A: Local benchmark suites & tasks (tags, engine compat, last oracle/noop status, one-key `o` run oracle, `s` copy shell cmd).
   - Tab B: **OpenCode DB Miner** — ranked high-signal sessions from `~/.local/share/opencode/opencode.db` (score, retries, subagents, domain), preview distilled prompt/diff, one-click draft task.
6. **Engines & Workers (`6` / `g e`)** — Live infrastructure telemetry.
   - `tbd` health, warm Docker container pool occupancy & hit rate, `local-ns` btrfs status, active Modal Sandboxes & Tigris sync queue, pre-baked harness layer cache (`opencode 2.6.7`, `claude 2.1.358`, `codex 0.180.0`, `pi 1.11.0`).

## Global Keyboard Shortcuts (Every Single One Tested!)
- `1`–`6`: switch workspace (`g r/t/p/d/m/e` chords also work)
- `j` / `k` or `↓` / `↑`: move selection; `h` / `l` or `←` / `→`: navigate matrix columns / panes
- `Enter`: drill into selected run/cell/trial/step; `Esc`: back / close modal / blur search (always calls `tx.blur()`!)
- `/`: focus instant FTS5 search; `Ctrl+K`: command palette
- `d`: compare current run against previous run in Diff Lab
- `r`: refresh / trigger run modal; `x`: cancel active run (with confirm)
- `t`: toggle dark / light theme; `[` / `]`: cycle `rune-ui` direction themes if experimenting
- `?`: shortcuts sheet; `Ctrl+B`: toggle sidebar

## Every State Designed
- Rest, hover, focus ring, active press, loading (200ms delayed ghost, zero skeleton flash), empty state (actionable CTA: `tb run @systems --oracle` or demo fixture), offline/daemon-disconnected banner with auto-reconnect, error state (clear cause + retry), live-running pulse.

## Copy Voice
Direct, technical, calm, concise. Lowercase labels where idiomatic; exact units (`ms`, `MiB`, `$0.014`, `14/17`).
