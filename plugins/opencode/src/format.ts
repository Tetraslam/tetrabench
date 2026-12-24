import type { DiffFlip, RunDiff, RunRecord, RunStatus, TrialRecord } from "./client"

export interface LiveFlip {
  run_id: string
  task_id: string
  model?: string
  passed: boolean
  reward?: number
  cost_usd?: number
  duration_ms?: number
  at: number
}

export interface FlipDisplayRow {
  key: string
  kind: "regressed" | "improved" | "passed" | "failed"
  glyph: string
  badge: string
  task: string
  detail: string
}

export function isRunActive(status: RunStatus): boolean {
  return status === "running" || status === "queued"
}

export function statusGlyph(status: RunStatus): string {
  switch (status) {
    case "running":
      return "●"
    case "completed":
    case "finished":
    case "passed":
      return "✓"
    case "failed":
      return "✕"
    default:
      return "○"
  }
}

export function formatProgressBar(completed: number, total: number, width = 16): string {
  const w = Math.max(4, Math.floor(width))
  if (total <= 0) return "░".repeat(w)
  const ratio = Math.max(0, Math.min(1, completed / total))
  const filled = Math.round(ratio * w)
  return "█".repeat(filled) + "░".repeat(w - filled)
}

export function formatProgressCount(completed: number, total: number): string {
  return `${Math.max(0, Math.round(completed))}/${Math.max(0, Math.round(total))}`
}

export function formatPassRate(rate: number | null | undefined): string {
  if (rate === null || rate === undefined || !Number.isFinite(rate)) return "—"
  const pct = rate * 100
  if (pct >= 99.95) return "100%"
  return `${pct.toFixed(1)}%`
}

export function formatDeltaPassRate(delta: number | null | undefined): string {
  if (delta === null || delta === undefined || !Number.isFinite(delta)) return "—"
  const pct = delta * 100
  const sign = pct > 0 ? "+" : ""
  return `${sign}${pct.toFixed(1)}pp`
}

export function formatCost(usd: number | null | undefined): string {
  if (usd === null || usd === undefined || !Number.isFinite(usd)) return "$0.00"
  if (usd === 0) return "$0.00"
  if (Math.abs(usd) < 0.1) return `$${usd.toFixed(3)}`
  return `$${usd.toFixed(2)}`
}

export function formatDuration(ms: number | null | undefined): string {
  if (ms === null || ms === undefined || !Number.isFinite(ms) || ms < 0) return "—"
  if (ms < 1000) return `${Math.round(ms)}ms`
  const totalSec = ms / 1000
  if (totalSec < 60) return `${totalSec.toFixed(1)}s`
  const mins = Math.floor(totalSec / 60)
  const secs = Math.round(totalSec % 60)
  if (mins < 60) return `${mins}m${String(secs).padStart(2, "0")}s`
  const hrs = Math.floor(mins / 60)
  const remMins = mins % 60
  return `${hrs}h${String(remMins).padStart(2, "0")}m`
}

export function truncate(text: string, maxLen: number): string {
  if (maxLen <= 1) return text.slice(0, Math.max(0, maxLen))
  if (text.length <= maxLen) return text
  return `${text.slice(0, maxLen - 1)}…`
}

export function pickBaselineRun(runs: RunRecord[], active: RunRecord | null, explicitBaselineId: string | null): RunRecord | null {
  if (!active) return null
  if (explicitBaselineId && explicitBaselineId !== active.id) {
    const pinned = runs.find((r) => r.id === explicitBaselineId)
    if (pinned) return pinned
  }
  const others = runs.filter((r) => r.id !== active.id && r.completed_trials > 0)
  if (active.suite) {
    const sameSuite = others.find((r) => r.suite === active.suite)
    if (sameSuite) return sameSuite
  }
  return others[0] ?? null
}

function flipRowFromDiff(flip: DiffFlip, index: number): FlipDisplayRow {
  const regressed = flip.direction === "regressed"
  const scoreDetail =
    flip.before_reward !== null && flip.after_reward !== null
      ? `${flip.before_reward.toFixed(1)}→${flip.after_reward.toFixed(1)}`
      : regressed
        ? "P→F"
        : "F→P"
  return {
    key: `diff:${flip.task_id}:${flip.model ?? ""}:${index}`,
    kind: flip.direction,
    glyph: regressed ? "↓" : "↑",
    badge: regressed ? "P→F" : "F→P",
    task: flip.task_id,
    detail: flip.model ? `${scoreDetail} ${flip.model}` : scoreDetail,
  }
}

export function buildRecentFlips(
  diff: RunDiff | null,
  liveFlips: LiveFlip[],
  trials: TrialRecord[],
  limit = 6,
): FlipDisplayRow[] {
  const rows: FlipDisplayRow[] = []
  const seenTasks = new Set<string>()

  // 1. Cross-run regressions & improvements first (highest signal).
  if (diff && diff.flips.length > 0) {
    const ordered = [...diff.flips].sort((a, b) => {
      if (a.direction !== b.direction) return a.direction === "regressed" ? -1 : 1
      return a.task_id.localeCompare(b.task_id)
    })
    for (let i = 0; i < ordered.length && rows.length < limit; i++) {
      const f = ordered[i]
      const k = `${f.task_id}:${f.model ?? ""}`
      if (seenTasks.has(k)) continue
      seenTasks.add(k)
      rows.push(flipRowFromDiff(f, i))
    }
  }

  // 2. Live SSE trial completions (most recent first).
  for (let i = 0; i < liveFlips.length && rows.length < limit; i++) {
    const lf = liveFlips[i]
    const k = `${lf.task_id}:${lf.model ?? ""}`
    if (seenTasks.has(k)) continue
    seenTasks.add(k)
    const parts: string[] = []
    if (lf.reward !== undefined) parts.push(lf.reward.toFixed(2))
    if (lf.duration_ms !== undefined) parts.push(formatDuration(lf.duration_ms))
    rows.push({
      key: `live:${lf.task_id}:${lf.at}:${i}`,
      kind: lf.passed ? "passed" : "failed",
      glyph: lf.passed ? "✓" : "✕",
      badge: lf.passed ? "pass" : "fail",
      task: lf.task_id,
      detail: parts.join(" · ") || (lf.passed ? "pass" : "fail"),
    })
  }

  // 3. Recent completed trials from /api/runs/{id} (failures surfaced ahead of passes if no timestamps).
  const finished = trials
    .filter((t) => t.passed !== null || t.status === "passed" || t.status === "failed" || t.status === "error" || t.status === "timeout")
    .sort((a, b) => {
      if (a.finished_at && b.finished_at && a.finished_at !== b.finished_at) {
        return b.finished_at.localeCompare(a.finished_at)
      }
      const aPass = a.passed === true || a.status === "passed"
      const bPass = b.passed === true || b.status === "passed"
      if (aPass !== bPass) return aPass ? 1 : -1
      return a.task_id.localeCompare(b.task_id)
    })

  for (let i = 0; i < finished.length && rows.length < limit; i++) {
    const tr = finished[i]
    const k = `${tr.task_id}:${tr.model ?? ""}`
    if (seenTasks.has(k)) continue
    seenTasks.add(k)
    const ok = tr.passed === true || tr.status === "passed"
    const parts: string[] = []
    if (tr.reward !== null) parts.push(tr.reward.toFixed(2))
    if (tr.duration_ms !== null) parts.push(formatDuration(tr.duration_ms))
    rows.push({
      key: `trial:${tr.id}:${i}`,
      kind: ok ? "passed" : "failed",
      glyph: ok ? "✓" : "✕",
      badge: ok ? "pass" : tr.status === "timeout" ? "time" : "fail",
      task: tr.task_id,
      detail: parts.join(" · ") || tr.status,
    })
  }

  return rows
}
