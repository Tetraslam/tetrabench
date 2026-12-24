/** @jsxImportSource @opentui/solid */
import { Plugin, usePlugin } from "@opencode/plugin/tui"
import { For, Show, createEffect, createMemo, createSignal, onCleanup } from "solid-js"
import {
  type RunDetail,
  type RunDiff,
  type RunRecord,
  TetrabenchClient,
} from "./client"
import {
  type FlipDisplayRow,
  type LiveFlip,
  buildRecentFlips,
  formatCost,
  formatDeltaPassRate,
  formatDuration,
  formatPassRate,
  formatProgressBar,
  formatProgressCount,
  isRunActive,
  pickBaselineRun,
  statusGlyph,
  truncate,
} from "./format"

const PANEL_NAME = "tetrabench.panel"

type SavedState = {
  sidebar: boolean
  collapsed: boolean
  pinnedRunId: string | null
  baselineRunId: string | null
}

// Precision Bench Instrument tokens (BRIEF.md) with theme fallbacks.
const BENCH_COLORS = {
  accent: "#2DD4BF",
  pass: "#34D399",
  fail: "#F87171",
  warn: "#FBBF24",
}

export default Plugin.define({
  id: "tetrabench.tui",
  setup(context) {
    const daemonUrl =
      typeof context.options?.daemon === "string"
        ? context.options.daemon
        : process.env.TB_DAEMON || process.env.TETRABENCH_DAEMON || "http://127.0.0.1:4740"
    const client = new TetrabenchClient(daemonUrl)

    // Sidebar widget is opt-in and OFF by default; `/tb on` enables it.
    const [saved, updateSaved] = context.storage.store<SavedState>("tetrabench-ui", {
      initial: {
        sidebar: false,
        collapsed: false,
        pinnedRunId: null,
        baselineRunId: null,
      },
    })

    const [panelOpen, setPanelOpen] = createSignal(false)
    const isVisible = () => Boolean(saved.sidebar) || panelOpen()

    const [online, setOnline] = createSignal(false)
    const [runs, setRuns] = createSignal<RunRecord[]>([])
    const [detail, setDetail] = createSignal<RunDetail | null>(null)
    const [diff, setDiff] = createSignal<RunDiff | null>(null)
    const [liveFlips, setLiveFlips] = createSignal<LiveFlip[]>([])

    // Active run: pinned if present, else first live running/queued run, else latest run.
    const activeRun = createMemo<RunRecord | null>(() => {
      const list = runs()
      if (list.length === 0) return null
      const pinned = saved.pinnedRunId
      if (pinned) {
        const hit = list.find((r) => r.id === pinned)
        if (hit) return hit
      }
      return list.find((r) => isRunActive(r.status)) ?? list[0]
    })

    const effectiveRun = createMemo<RunRecord | null>(() => {
      const cur = activeRun()
      const d = detail()
      if (cur && d && d.run.id === cur.id) return d.run
      return cur
    })

    const baselineRun = createMemo<RunRecord | null>(() =>
      pickBaselineRun(runs(), activeRun(), saved.baselineRunId),
    )

    const recentFlips = createMemo<FlipDisplayRow[]>(() => {
      const cur = activeRun()
      const curFlips = cur ? liveFlips().filter((f) => f.run_id === cur.id) : []
      const curTrials = cur && detail()?.run.id === cur.id ? detail()!.trials : []
      const curDiff = cur && diff()?.run_b === cur.id ? diff() : null
      return buildRecentFlips(curDiff, curFlips, curTrials, 10)
    })

    const refreshRuns = async () => {
      try {
        const list = await client.listRuns(60)
        setRuns(list)
        setOnline(true)
      } catch {
        setOnline(false)
      }
    }

    const refreshActiveDetail = async () => {
      const cur = activeRun()
      if (!cur) {
        setDetail(null)
        setDiff(null)
        return
      }
      const base = baselineRun()
      try {
        const [d, df] = await Promise.all([
          client.getRun(cur.id),
          base ? client.getDiff(base.id, cur.id).catch(() => null) : Promise.resolve(null),
        ])
        setDetail(d)
        setDiff(df)
      } catch {
        // tbd briefly unavailable; SSE loop recovers automatically
      }
    }

    createEffect(() => {
      if (!isVisible()) return
      activeRun()?.id
      baselineRun()?.id
      void refreshActiveDetail()
    })

    const setSidebarEnabled = (enabled: boolean) => {
      void updateSaved((draft) => {
        draft.sidebar = enabled
        if (enabled) draft.collapsed = false
      })
      if (enabled) void refreshRuns()
      context.ui.toast.show({
        message: enabled ? "Tetrabench sidebar enabled" : "Tetrabench sidebar hidden",
        variant: "info",
      } as any)
    }

    const toggleSidebar = () => setSidebarEnabled(!saved.sidebar)

    const toggleCollapse = () => {
      void updateSaved((draft) => {
        draft.collapsed = !draft.collapsed
      })
    }

    const cycleRun = (delta: number) => {
      const list = runs()
      if (list.length === 0) return
      const cur = activeRun() ? list.findIndex((r) => r.id === activeRun()!.id) : 0
      const next = list[(cur + delta + list.length) % list.length]
      void updateSaved((draft) => {
        draft.pinnedRunId = next.id
      })
    }

    const togglePin = () => {
      const r = activeRun()
      if (!r) return
      const currentlyPinned = saved.pinnedRunId === r.id
      void updateSaved((draft) => {
        draft.pinnedRunId = currentlyPinned ? null : r.id
      })
      context.ui.toast.show({
        message: currentlyPinned ? "Auto-following latest active eval" : `Pinned ${r.id}`,
        variant: "info",
      } as any)
    }

    const openRunPicker = async () => {
      const list = runs()
      if (list.length === 0) {
        context.ui.toast.show({ message: "No runs found in tbd", variant: "info" } as any)
        return
      }
      const picked = await context.ui.dialog.select({
        title: "Select tetrabench run",
        current: activeRun()?.id,
        options: [
          {
            title: "Auto-follow latest active run",
            value: "__auto__",
            description: "Follow whichever benchmark run is active",
          },
          ...list.map((r) => ({
            title: `${statusGlyph(r.status)} ${r.name}`,
            value: r.id,
            category: r.suite ?? r.engine ?? r.status,
            description: `${formatProgressCount(r.completed_trials, r.total_trials)} · pass ${formatPassRate(r.pass_rate)} · ${formatCost(r.cost_usd)}`,
          })),
        ],
      })
      if (!picked) return
      void updateSaved((draft) => {
        draft.pinnedRunId = picked === "__auto__" ? null : picked
      })
    }

    const openBaselinePicker = async () => {
      const cur = activeRun()
      const candidates = runs().filter((r) => !cur || r.id !== cur.id)
      if (candidates.length === 0) {
        context.ui.toast.show({ message: "Need at least two runs to compare flips", variant: "info" } as any)
        return
      }
      const picked = await context.ui.dialog.select({
        title: `Baseline run for diff${cur ? ` (vs ${cur.name})` : ""}`,
        current: baselineRun()?.id,
        options: [
          {
            title: "Auto-select prior run",
            value: "__auto__",
            description: "Compare against the previous run of the same suite",
          },
          ...candidates.map((r) => ({
            title: `${statusGlyph(r.status)} ${r.name}`,
            value: r.id,
            category: r.suite ?? r.status,
            description: `${formatProgressCount(r.completed_trials, r.total_trials)} · pass ${formatPassRate(r.pass_rate)} · ${formatCost(r.cost_usd)}`,
          })),
        ],
      })
      if (!picked) return
      void updateSaved((draft) => {
        draft.baselineRunId = picked === "__auto__" ? null : picked
      })
    }

    const confirmCancelActive = async () => {
      const r = effectiveRun()
      if (!r || !isRunActive(r.status)) {
        context.ui.toast.show({ message: "No active run to cancel", variant: "info" } as any)
        return
      }
      const ok = await context.ui.dialog.confirm({
        title: `Cancel ${r.name}?`,
        message: `Stop active trials and clean sandboxes for ${r.id}.`,
        label: { confirm: "Cancel run", cancel: "Keep running" },
      })
      if (!ok) return
      try {
        await client.cancelRun(r.id)
        void refreshRuns()
        context.ui.toast.show({ message: `Cancelled ${r.id}`, variant: "info" } as any)
      } catch (err) {
        context.ui.toast.show({ message: `Cancel failed: ${String(err)}`, variant: "error" } as any)
      }
    }

    const openHelp = () => {
      context.ui.dialog.show(() => (
        <box flexDirection="column" paddingLeft={2} paddingRight={2} paddingTop={1} paddingBottom={1} gap={1}>
          <text fg={context.theme.text.base}>
            <b>tetrabench · shortcuts</b>
          </text>
          <box flexDirection="column">
            <text fg={context.theme.text.muted}>
              <b>from anywhere (composer):</b>
            </text>
            <text fg={context.theme.text.base}>  alt+b  or  /tb  or  /bench    open full Bench panel</text>
            <text fg={context.theme.text.base}>  /tb on | off | toggle         show / hide sidebar widget (off by default)</text>
            <text fg={context.theme.text.base}>  /tb pick | diff | cancel      pick run, pick diff baseline, cancel run</text>
            <text fg={context.theme.text.base}>  /tb refresh | help            force refresh / shortcuts</text>
          </box>
          <box flexDirection="column">
            <text fg={context.theme.text.muted}>
              <b>inside the Bench panel:</b>
            </text>
            <text fg={context.theme.text.base}>  ↑ / ↓  or  k / j              prev / next run</text>
            <text fg={context.theme.text.base}>  b                             toggle sidebar widget on / off</text>
            <text fg={context.theme.text.base}>  p                             pin / auto-follow active run</text>
            <text fg={context.theme.text.base}>  d                             pick baseline run for diff flips</text>
            <text fg={context.theme.text.base}>  x                             cancel active run (with confirm)</text>
            <text fg={context.theme.text.base}>  r                             refresh from tbd</text>
            <text fg={context.theme.text.base}>  f                             toggle fullscreen</text>
            <text fg={context.theme.text.base}>  ?  /  esc                     shortcuts / close</text>
          </box>
          <text fg={context.theme.text.muted}>esc to close</text>
        </box>
      ))
    }

    // Initial load + SSE subscription (/api/events)
    void refreshRuns()
    const stopSse = client.subscribe(
      (ev) => {
        if (ev.type === "trial.finished" && ev.run_id && ev.task_id) {
          const passed = ev.passed ?? (ev.reward !== undefined ? ev.reward >= 1 : ev.status === "passed")
          setLiveFlips((prev) =>
            [
              {
                run_id: ev.run_id!,
                task_id: ev.task_id!,
                model: ev.model,
                passed,
                reward: ev.reward,
                cost_usd: ev.cost_usd,
                duration_ms: ev.duration_ms,
                at: Date.now(),
              },
              ...prev,
            ].slice(0, 32),
          )
          void refreshRuns()
          if (isVisible() && ev.run_id === activeRun()?.id) {
            void refreshActiveDetail()
          }
          return
        }

        if (
          ev.type === "run.started" ||
          ev.type === "run.updated" ||
          ev.type === "run.finished" ||
          ev.type === "trial.started"
        ) {
          void refreshRuns()
          if (isVisible() && (!ev.run_id || ev.run_id === activeRun()?.id)) {
            void refreshActiveDetail()
          }
          if (ev.type === "run.finished" && isVisible()) {
            context.ui.toast.show({
              title: "tetrabench",
              message: `Run finished: ${ev.run_id ?? "eval"}`,
              variant: ev.status === "failed" ? "error" : "success",
            } as any)
          }
        }
      },
      (isUp) => {
        setOnline(isUp)
        if (isUp) void refreshRuns()
      },
    )

    const statusColorFor = (plugin: any, status: RunRecord["status"]): string => {
      if (status === "running") return BENCH_COLORS.accent
      if (status === "completed" || status === "finished" || status === "passed") {
        return plugin?.theme?.status?.success ?? BENCH_COLORS.pass
      }
      if (status === "failed") return plugin?.theme?.status?.error ?? BENCH_COLORS.fail
      if (status === "queued") return BENCH_COLORS.warn
      return plugin?.theme?.text?.muted ?? "#8C9AA3"
    }

    const flipColorFor = (plugin: any, kind: FlipDisplayRow["kind"]): string => {
      if (kind === "regressed" || kind === "failed") return plugin?.theme?.status?.error ?? BENCH_COLORS.fail
      return plugin?.theme?.status?.success ?? BENCH_COLORS.pass
    }

    // 1. Opt-in sidebar live eval progress widget (off by default, `/tb on` to toggle)
    const SidebarWidget = () => {
      const plugin = usePlugin()
      const run = effectiveRun
      const flips = createMemo(() => recentFlips().slice(0, 4))

      return (
        <Show when={Boolean(saved.sidebar)}>
          <box flexDirection="column" width="100%" marginTop={1} gap={0}>
            <box flexDirection="row" justifyContent="space-between" width="100%">
              <text fg={plugin.theme.text.base} onMouseUp={toggleCollapse}>
                <b>{saved.collapsed ? "▸" : "▼"} Bench</b>
              </text>
              <box flexDirection="row" gap={1}>
                <Show when={!saved.collapsed && online() && run()}>
                  <text fg={plugin.theme.text.muted} onMouseUp={openHelp}>
                    ?
                  </text>
                  <text fg={plugin.theme.text.muted} onMouseUp={() => context.ui.panel.open(PANEL_NAME)}>
                    ⤢
                  </text>
                </Show>
                <text fg={plugin.theme.text.muted} onMouseUp={() => setSidebarEnabled(false)}>
                  ×
                </text>
              </box>
            </box>

            <Show when={!saved.collapsed}>
              <Show
                when={online() && run()}
                fallback={
                  <text fg={plugin.theme.text.muted}>
                    {online() ? "no runs indexed" : `tbd offline (${daemonUrl.replace(/^https?:\/\//, "")})`}
                  </text>
                }
              >
                {(r: any) => (
                  <box flexDirection="column" width="100%" gap={0}>
                    {/* Active run name + status */}
                    <box flexDirection="row" justifyContent="space-between" width="100%">
                      <text fg={plugin.theme.text.base} onMouseUp={() => void openRunPicker()}>
                        <span fg={statusColorFor(plugin, r().status)}>{statusGlyph(r().status)}</span>{" "}
                        {saved.pinnedRunId === r().id ? "*" : ""}
                        {truncate(r().name, 20)}
                      </text>
                      <text fg={plugin.theme.text.muted}>{r().status}</text>
                    </box>

                    {/* Progress bar + tabular trial count (e.g. 12/17) */}
                    <box flexDirection="row" justifyContent="space-between" width="100%">
                      <text fg={BENCH_COLORS.accent}>
                        {formatProgressBar(r().completed_trials, r().total_trials, 18)}
                      </text>
                      <text fg={plugin.theme.text.base}>
                        <b>{formatProgressCount(r().completed_trials, r().total_trials)}</b>
                      </text>
                    </box>

                    {/* Pass rate + cost */}
                    <box flexDirection="row" justifyContent="space-between" width="100%">
                      <text fg={plugin.theme.text.muted}>
                        pass{" "}
                        <span fg={r().pass_rate !== null && r().pass_rate >= 0.8 ? BENCH_COLORS.pass : plugin.theme.text.base}>
                          <b>{formatPassRate(r().pass_rate)}</b>
                        </span>
                        <Show when={diff()?.delta_pass_rate !== null && diff()?.delta_pass_rate !== undefined}>
                          {" "}
                          <span fg={(diff()!.delta_pass_rate ?? 0) >= 0 ? BENCH_COLORS.pass : BENCH_COLORS.fail}>
                            ({formatDeltaPassRate(diff()!.delta_pass_rate)})
                          </span>
                        </Show>
                      </text>
                      <text fg={plugin.theme.text.muted}>{formatCost(r().cost_usd)}</text>
                    </box>

                    {/* Recent trial flips */}
                    <Show when={flips().length > 0}>
                      <box flexDirection="column" width="100%" marginTop={1}>
                        <text fg={plugin.theme.text.muted}>
                          {diff()?.flips.length ? `flips vs ${truncate(baselineRun()?.name ?? "", 16)}` : "recent trials"}
                        </text>
                        <For each={flips()}>
                          {(row) => (
                            <box flexDirection="row" justifyContent="space-between" width="100%">
                              <text fg={plugin.theme.text.base}>
                                <span fg={flipColorFor(plugin, row.kind)}>{row.glyph}</span>{" "}
                                {truncate(row.task, 20)}
                              </text>
                              <text fg={flipColorFor(plugin, row.kind)}>{row.badge}</text>
                            </box>
                          )}
                        </For>
                      </box>
                    </Show>
                  </box>
                )}
              </Show>
            </Show>
          </box>
        </Show>
      )
    }

    // 2. Full interactive Session Panel (`/tb` or `/bench` or `alt+b`)
    const BenchPanel = (props: { panel: any }) => {
      const plugin = usePlugin()
      setPanelOpen(true)
      onCleanup(() => setPanelOpen(false))

      plugin.keymap.layer(() => ({
        mode: "global",
        priority: 500,
        commands: [
          { id: "tb.panel.run_prev", title: "Previous run", bind: ["up", "k"], run: () => cycleRun(-1) },
          { id: "tb.panel.run_next", title: "Next run", bind: ["down", "j"], run: () => cycleRun(1) },
          { id: "tb.panel.sidebar", title: "Toggle sidebar widget", bind: "b", run: toggleSidebar },
          { id: "tb.panel.pin", title: "Pin/unpin run", bind: "p", run: togglePin },
          { id: "tb.panel.diff", title: "Select diff baseline", bind: "d", run: () => void openBaselinePicker() },
          { id: "tb.panel.cancel", title: "Cancel active run", bind: "x", run: () => void confirmCancelActive() },
          {
            id: "tb.panel.refresh",
            title: "Refresh runs",
            bind: "r",
            run: () => {
              void refreshRuns().then(() => refreshActiveDetail())
            },
          },
          { id: "tb.panel.fullscreen", title: "Toggle fullscreen", bind: "f", run: () => props.panel.toggleFullscreen() },
          { id: "tb.panel.help", title: "Show shortcuts", bind: ["?", "shift+/"], run: openHelp },
          { id: "tb.panel.close", title: "Close bench panel", bind: "escape", run: () => props.panel.close() },
        ],
        bindings: [
          "tb.panel.run_prev",
          "tb.panel.run_next",
          "tb.panel.sidebar",
          "tb.panel.pin",
          "tb.panel.diff",
          "tb.panel.cancel",
          "tb.panel.refresh",
          "tb.panel.fullscreen",
          "tb.panel.help",
          "tb.panel.close",
        ],
      }))

      const barWidth = createMemo(() => Math.max(24, Math.min(56, (props.panel.width ?? 84) - 26)))
      const run = effectiveRun

      return (
        <box flexDirection="column" paddingLeft={2} paddingRight={2} paddingTop={1} paddingBottom={1} gap={1}>
          <box flexDirection="row" justifyContent="space-between" width="100%">
            <text fg={plugin.theme.text.base}>
              <b>tetrabench</b> · {run()?.name ?? "none"} [{run()?.status ?? "-"}]
              {run() && saved.pinnedRunId === run()!.id ? " (pinned)" : " (auto)"}
            </text>
            <text fg={plugin.theme.text.muted}>
              {online() ? daemonUrl.replace(/^https?:\/\//, "") : "tbd offline"}
            </text>
          </box>

          <Show
            when={online() && run()}
            fallback={
              <text fg={plugin.theme.text.muted}>
                {online()
                  ? "No runs recorded yet. Start one with `tb run @systems --oracle`."
                  : `tbd is not reachable at ${daemonUrl}. Start with \`systemctl --user start tbd\` or \`tbd\`.`}
              </text>
            }
          >
            {(r: any) => (
              <box flexDirection="column" gap={1}>
                {/* Progress bar + summary figures */}
                <box flexDirection="column" gap={0}>
                  <box flexDirection="row" justifyContent="space-between" width="100%">
                    <text fg={BENCH_COLORS.accent}>
                      {formatProgressBar(r().completed_trials, r().total_trials, barWidth())}{" "}
                      <span fg={plugin.theme.text.base}>
                        <b>{formatProgressCount(r().completed_trials, r().total_trials)}</b>
                      </span>
                    </text>
                    <text fg={plugin.theme.text.base}>
                      pass <b>{formatPassRate(r().pass_rate)}</b> · {formatCost(r().cost_usd)} ·{" "}
                      {formatDuration(r().duration_ms)}
                    </text>
                  </box>

                  <box flexDirection="row" justifyContent="space-between" width="100%">
                    <text fg={plugin.theme.text.muted}>
                      <span fg={BENCH_COLORS.pass}>pass {r().passed_trials}</span> ·{" "}
                      <span fg={BENCH_COLORS.fail}>fail {r().failed_trials}</span> ·{" "}
                      <span fg={BENCH_COLORS.accent}>run {r().running_trials}</span>
                      <Show when={r().wilson_ci}>
                        {" · "}95% CI [{formatPassRate(r().wilson_ci[0])}..{formatPassRate(r().wilson_ci[1])}]
                      </Show>
                      <Show when={r().pass_pow_k !== null}>
                        {" · "}pass^k {formatPassRate(r().pass_pow_k)}
                      </Show>
                    </text>
                    <Show when={baselineRun()}>
                      <text fg={plugin.theme.text.muted}>
                        vs {truncate(baselineRun()!.name, 20)} ({formatDeltaPassRate(diff()?.delta_pass_rate)}
                        {diff()?.p_value !== null && diff()?.p_value !== undefined
                          ? `, p=${diff()!.p_value!.toFixed(3)}`
                          : ""}
                        )
                      </text>
                    </Show>
                  </box>
                </box>

                {/* Recent trial flips / outcomes */}
                <box flexDirection="column">
                  <text fg={plugin.theme.text.muted}>
                    <b>{diff()?.flips.length ? "trial flips & recent outcomes" : "recent trials"}</b>
                  </text>
                  <Show
                    when={recentFlips().length > 0}
                    fallback={<text fg={plugin.theme.text.muted}>  waiting for finished trials…</text>}
                  >
                    <For each={recentFlips().slice(0, 8)}>
                      {(row) => (
                        <box flexDirection="row" justifyContent="space-between" width="100%">
                          <text fg={plugin.theme.text.base}>
                            {"  "}
                            <span fg={flipColorFor(plugin, row.kind)}>{row.glyph}</span>{" "}
                            {truncate(row.task, 36).padEnd(36)}
                          </text>
                          <text fg={flipColorFor(plugin, row.kind)}>
                            {row.badge.padEnd(5)}{" "}
                            <span fg={plugin.theme.text.muted}>{row.detail}</span>
                          </text>
                        </box>
                      )}
                    </For>
                  </Show>
                </box>

                {/* Run list */}
                <box flexDirection="column">
                  <text fg={plugin.theme.text.muted}>
                    <b>runs ({runs().length})</b> — ↑↓ switch · b sidebar ({saved.sidebar ? "on" : "off"}) · p pin · d diff · x cancel · r refresh · f full · esc close
                  </text>
                  <For each={runs().slice(0, 8)}>
                    {(item) => (
                      <text fg={item.id === r().id ? plugin.theme.text.base : plugin.theme.text.muted}>
                        {item.id === r().id ? "▸ " : "  "}
                        <span fg={statusColorFor(plugin, item.status)}>{statusGlyph(item.status)}</span>{" "}
                        {truncate(item.name, 28).padEnd(28)}{" "}
                        {formatProgressCount(item.completed_trials, item.total_trials).padStart(7)}{" "}
                        {formatPassRate(item.pass_rate).padStart(6)}{" "}
                        {formatCost(item.cost_usd).padStart(7)}
                      </text>
                    )}
                  </For>
                </box>
              </box>
            )}
          </Show>
        </box>
      )
    }

    // Register sidebar & panel slots
    const stopSidebar = context.ui.slot({
      append: "sidebar.content",
      render: () => <SidebarWidget />,
    } as any)

    const stopPanel = context.ui.slot({
      append: "session.panel",
      render: (panel: any) => (
        <Show when={panel.name === PANEL_NAME}>
          <BenchPanel panel={panel} />
        </Show>
      ),
    } as any)

    // Global conflict-free keymap & `/tb` / `/bench` slash command
    context.keymap.layer(() => ({
      mode: "global",
      priority: 50,
      commands: [
        {
          id: "tetrabench.open",
          title: "Tetrabench: open bench panel",
          group: "Tetrabench",
          bind: "alt+b",
          palette: true,
          slash: { name: "tb", aliases: ["bench"], arguments: true },
          run: (rawArg?: unknown) => {
            const sub = (typeof rawArg === "string" ? rawArg : "").trim().toLowerCase()
            if (sub === "on" || sub === "show") {
              setSidebarEnabled(true)
              return
            }
            if (sub === "off" || sub === "hide") {
              setSidebarEnabled(false)
              return
            }
            if (sub === "sidebar" || sub === "toggle") {
              toggleSidebar()
              return
            }
            if (sub === "pick" || sub === "pin") {
              void openRunPicker()
              return
            }
            if (sub === "diff" || sub === "baseline") {
              void openBaselinePicker()
              return
            }
            if (sub === "cancel" || sub === "stop") {
              void confirmCancelActive()
              return
            }
            if (sub === "refresh" || sub === "sync") {
              void refreshRuns().then(() => refreshActiveDetail())
              context.ui.toast.show({ message: "Refreshed tetrabench runs", variant: "info" } as any)
              return
            }
            if (sub === "help" || sub === "?") {
              openHelp()
              return
            }
            void refreshRuns()
            context.ui.panel.open(PANEL_NAME)
          },
        },
        {
          id: "tetrabench.sidebar.toggle",
          title: "Tetrabench: toggle sidebar widget",
          group: "Tetrabench",
          palette: true,
          run: toggleSidebar,
        },
        {
          id: "tetrabench.pick",
          title: "Tetrabench: pick or pin run",
          group: "Tetrabench",
          palette: true,
          run: () => void openRunPicker(),
        },
        {
          id: "tetrabench.diff",
          title: "Tetrabench: pick diff baseline run",
          group: "Tetrabench",
          palette: true,
          run: () => void openBaselinePicker(),
        },
        {
          id: "tetrabench.help",
          title: "Tetrabench: show shortcuts",
          group: "Tetrabench",
          palette: true,
          run: openHelp,
        },
      ],
      bindings: ["tetrabench.open"],
    }))

    return () => {
      stopSse()
      if (typeof stopSidebar === "function") stopSidebar()
      if (typeof stopPanel === "function") stopPanel()
    }
  },
})
