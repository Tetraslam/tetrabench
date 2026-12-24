export type RunStatus =
  | "queued"
  | "running"
  | "completed"
  | "finished"
  | "passed"
  | "failed"
  | "cancelled"
  | "canceled"
  | "unknown"

export type TrialStatus =
  | "queued"
  | "running"
  | "passed"
  | "failed"
  | "error"
  | "timeout"
  | "cancelled"
  | "unknown"

export interface RunRecord {
  id: string
  name: string
  status: RunStatus
  suite: string | null
  engine: string | null
  models: string[]
  harnesses: string[]
  tags: string[]
  total_trials: number
  completed_trials: number
  passed_trials: number
  failed_trials: number
  running_trials: number
  pass_rate: number | null
  pass_pow_k: number | null
  wilson_ci: [number, number] | null
  cost_usd: number
  duration_ms: number | null
  started_at: string | null
  ended_at: string | null
  updated_at: string | null
}

export interface TrialRecord {
  id: string
  run_id: string
  task_id: string
  attempt: number
  model: string | null
  harness: string | null
  status: TrialStatus
  passed: boolean | null
  reward: number | null
  cost_usd: number
  duration_ms: number | null
  steps: number | null
  error: string | null
  finished_at: string | null
}

export interface RunDetail {
  run: RunRecord
  trials: TrialRecord[]
}

export interface DiffFlip {
  task_id: string
  model: string | null
  harness: string | null
  direction: "improved" | "regressed"
  before_reward: number | null
  after_reward: number | null
}

export interface RunDiff {
  run_a: string
  run_b: string
  delta_pass_rate: number | null
  p_value: number | null
  delta_cost_usd: number | null
  flips: DiffFlip[]
}

export interface SseEvent {
  type: string
  run_id?: string
  trial_id?: string
  task_id?: string
  model?: string
  harness?: string
  status?: string
  passed?: boolean
  reward?: number
  cost_usd?: number
  duration_ms?: number
  step?: number
  raw: Record<string, unknown>
}

function asObj(v: unknown): Record<string, unknown> {
  return v && typeof v === "object" && !Array.isArray(v) ? (v as Record<string, unknown>) : {}
}

function asStr(v: unknown): string | null {
  return typeof v === "string" && v.length > 0 ? v : null
}

function asNum(v: unknown): number | null {
  return typeof v === "number" && Number.isFinite(v) ? v : null
}

function asBool(v: unknown): boolean | null {
  return typeof v === "boolean" ? v : null
}

function asStrArray(v: unknown): string[] {
  if (Array.isArray(v)) {
    return v.filter((x): x is string => typeof x === "string" && x.length > 0)
  }
  if (typeof v === "string" && v.length > 0) return [v]
  return []
}

function normalizeRate(v: number | null): number | null {
  if (v === null) return null
  if (v > 1 && v <= 100) return v / 100
  return Math.max(0, Math.min(1, v))
}

function normalizeWilson(raw: unknown): [number, number] | null {
  if (Array.isArray(raw) && raw.length >= 2) {
    const lo = normalizeRate(asNum(raw[0]))
    const hi = normalizeRate(asNum(raw[1]))
    if (lo !== null && hi !== null) return [lo, hi]
  }
  const obj = asObj(raw)
  const lo = normalizeRate(asNum(obj.low ?? obj.lower ?? obj.lo))
  const hi = normalizeRate(asNum(obj.high ?? obj.upper ?? obj.hi))
  if (lo !== null && hi !== null) return [lo, hi]
  return null
}

function normalizeRunStatus(v: unknown): RunStatus {
  const s = (asStr(v) ?? "unknown").toLowerCase()
  switch (s) {
    case "queued":
    case "pending":
      return "queued"
    case "running":
    case "active":
    case "in_progress":
      return "running"
    case "completed":
    case "done":
      return "completed"
    case "finished":
      return "finished"
    case "passed":
    case "ok":
      return "passed"
    case "failed":
    case "error":
      return "failed"
    case "cancelled":
    case "canceled":
      return "cancelled"
    default:
      return "unknown"
  }
}

function normalizeTrialStatus(v: unknown, passed: boolean | null): TrialStatus {
  const s = (asStr(v) ?? "").toLowerCase()
  switch (s) {
    case "queued":
    case "pending":
      return "queued"
    case "preparing":
    case "running":
    case "running_agent":
    case "grading":
    case "active":
      return "running"
    case "passed":
    case "pass":
    case "ok":
      return "passed"
    case "failed":
    case "fail":
      return "failed"
    case "error":
    case "errored":
      return "error"
    case "timeout":
    case "timed_out":
      return "timeout"
    case "cancelled":
    case "canceled":
      return "cancelled"
    case "completed":
    case "finished":
      if (passed === true) return "passed"
      if (passed === false) return "failed"
      return "unknown"
    default:
      if (passed === true) return "passed"
      if (passed === false) return "failed"
      return "unknown"
  }
}

function trialDurationMs(obj: Record<string, unknown>): number | null {
  const direct = asNum(obj.duration_ms ?? obj.wall_time_ms)
  if (direct !== null) return direct
  const setup = asNum(obj.setup_ms)
  const agent = asNum(obj.agent_ms)
  const verify = asNum(obj.verify_ms)
  if (setup !== null || agent !== null || verify !== null) {
    return (setup ?? 0) + (agent ?? 0) + (verify ?? 0)
  }
  const sec = asNum(obj.duration_s)
  return sec !== null ? sec * 1000 : null
}

function outcomePassRate(outcome: unknown): number | null {
  const o = asObj(outcome)
  const trials = asNum(o.trials)
  const passes = asNum(o.passes)
  if (trials !== null && trials > 0 && passes !== null) {
    return passes / trials
  }
  return null
}

export function normalizeRun(input: unknown, extraStats?: unknown): RunRecord {
  const r = asObj(input)
  const spec = asObj(r.spec)
  const stats = asObj(extraStats ?? r.stats ?? r.summary ?? r.aggregate)
  const id = asStr(r.run_id ?? r.id) ?? "unknown"
  const name = asStr(r.name ?? spec.name ?? r.title) ?? id

  const passed = Math.max(
    0,
    Math.round(asNum(r.passed_trials ?? r.trials_passed ?? r.passed ?? stats.passed_trials ?? stats.passed) ?? 0),
  )
  const completedRaw = asNum(
    r.finished ??
      r.completed_trials ??
      r.trials_completed ??
      r.finished_trials ??
      r.completed ??
      stats.finished ??
      stats.completed_trials ??
      stats.completed,
  )
  const failedRaw = asNum(r.failed_trials ?? r.trials_failed ?? r.failed ?? stats.failed_trials ?? stats.failed)
  const failed = Math.max(
    0,
    Math.round(failedRaw ?? (completedRaw !== null ? Math.max(0, completedRaw - passed) : 0)),
  )
  const running = Math.max(
    0,
    Math.round(asNum(r.running_trials ?? r.active_trials ?? r.running ?? stats.running_trials) ?? 0),
  )
  const completed = Math.max(passed + failed, Math.round(completedRaw ?? passed + failed))
  const totalRaw = asNum(
    r.total ??
      r.total_trials ??
      r.trials_total ??
      stats.trials ??
      stats.total_trials ??
      stats.total,
  )
  const total = Math.max(completed + running, Math.round(totalRaw ?? completed + running))

  const rawRate = asNum(
    r.pass_rate ??
      r.pass_at_1 ??
      r.pass_at_k ??
      r.mean_reward ??
      stats.pass_rate ??
      stats.pass_at_1 ??
      stats.pass_at_k ??
      stats.mean_reward,
  )
  // Avoid displaying 0% when no trials have finished yet and stats defaulted to 0.
  const passRate =
    completed > 0
      ? rawRate !== null
        ? normalizeRate(rawRate)
        : passed / completed
      : rawRate !== null && rawRate > 0
        ? normalizeRate(rawRate)
        : null
  const rawPowK = asNum(r.pass_pow_k ?? r.pass_hat_k ?? stats.pass_pow_k ?? stats.pass_hat_k)
  const passPowK = completed > 0 ? normalizeRate(rawPowK) : null
  const wilson =
    completed > 0
      ? normalizeWilson(r.wilson_ci ?? stats.wilson_ci) ??
        normalizeWilson({ low: r.ci_low ?? stats.ci_low, high: r.ci_high ?? stats.ci_high })
      : null

  const costUsd = asNum(r.total_cost_usd ?? r.cost_usd ?? stats.total_cost_usd ?? stats.cost_usd) ?? 0
  const durationMs =
    asNum(r.duration_ms ?? r.wall_time_ms ?? stats.duration_ms ?? stats.wall_time_ms) ??
    (asNum(r.elapsed_s ?? stats.elapsed_s) !== null ? (asNum(r.elapsed_s ?? stats.elapsed_s) as number) * 1000 : null)

  const tags = asStrArray(r.tags ?? spec.tags)
  const suite = asStr(r.suite ?? r.suite_name) ?? (tags[0] ?? null)

  return {
    id,
    name,
    status: normalizeRunStatus(r.status),
    suite,
    engine: asStr(r.engine ?? spec.engine),
    models: asStrArray(r.models ?? r.model ?? spec.models),
    harnesses: asStrArray(r.harnesses ?? r.harness ?? spec.harnesses),
    tags,
    total_trials: total,
    completed_trials: completed,
    passed_trials: passed,
    failed_trials: failed,
    running_trials: running,
    pass_rate: passRate,
    pass_pow_k: passPowK,
    wilson_ci: wilson,
    cost_usd: costUsd,
    duration_ms: durationMs,
    started_at: asStr(r.started_at),
    ended_at: asStr(r.ended_at ?? r.finished_at),
    updated_at: asStr(r.updated_at ?? r.ended_at ?? r.started_at),
  }
}

export function normalizeTrial(input: unknown, fallbackRunId = ""): TrialRecord {
  const t = asObj(input)
  const rewardObj = asObj(t.reward)
  const reward = asNum(typeof t.reward === "number" ? t.reward : rewardObj.reward ?? t.score)
  const passedRaw = asBool(t.passed ?? rewardObj.passed)
  const passed = passedRaw !== null ? passedRaw : reward !== null ? reward >= 1 : null
  const status = normalizeTrialStatus(t.status, passed)
  const taskId = asStr(t.task_id ?? t.task ?? t.task_name) ?? "unknown"
  const id = asStr(t.trial_id ?? t.id) ?? `${fallbackRunId}:${taskId}`

  return {
    id,
    run_id: asStr(t.run_id) ?? fallbackRunId,
    task_id: taskId,
    attempt: Math.max(0, Math.round(asNum(t.attempt) ?? 0)),
    model: asStr(t.model),
    harness: asStr(t.harness),
    status,
    passed,
    reward,
    cost_usd: asNum(t.cost_usd ?? t.total_cost_usd) ?? 0,
    duration_ms: trialDurationMs(t),
    steps: asNum(t.steps ?? t.step_count),
    error: asStr(t.error ?? t.failure_reason),
    finished_at: asStr(t.ended_at ?? t.finished_at ?? t.updated_at),
  }
}

function applyTrialsToRun(run: RunRecord, trials: TrialRecord[]): void {
  if (trials.length === 0) return
  let passed = 0
  let failed = 0
  let running = 0
  let totalCost = 0
  let totalDuration = 0
  for (const tr of trials) {
    totalCost += tr.cost_usd
    if (tr.duration_ms !== null) totalDuration += tr.duration_ms
    if (tr.status === "passed" || tr.passed === true) passed++
    else if (
      tr.status === "failed" ||
      tr.status === "error" ||
      tr.status === "timeout" ||
      tr.passed === false
    ) {
      failed++
    } else if (tr.status === "running") {
      running++
    }
  }
  run.total_trials = Math.max(run.total_trials, trials.length)
  run.passed_trials = Math.max(run.passed_trials, passed)
  run.failed_trials = Math.max(run.failed_trials, failed)
  run.running_trials = running
  run.completed_trials = Math.max(run.completed_trials, passed + failed)
  if (run.pass_rate === null && run.completed_trials > 0) {
    run.pass_rate = run.passed_trials / run.completed_trials
  }
  if (run.cost_usd === 0 && totalCost > 0) {
    run.cost_usd = totalCost
  }
  if ((run.duration_ms === null || run.duration_ms === 0) && totalDuration > 0) {
    run.duration_ms = totalDuration
  }
}

export function normalizeRunDetail(input: unknown): RunDetail {
  const obj = asObj(input)
  const runSource = obj.run ? obj.run : obj
  const run = normalizeRun(runSource, obj.stats ?? obj.summary ?? obj.aggregate)
  const rawTrials = Array.isArray(obj.trials) ? obj.trials : []
  const trials = rawTrials.map((t) => normalizeTrial(t, run.id))
  applyTrialsToRun(run, trials)
  return { run, trials }
}

export function normalizeDiff(input: unknown, runA: string, runB: string): RunDiff {
  const obj = asObj(input)
  const passRateObj = asObj(obj.pass_rate)
  const flips: DiffFlip[] = []

  const pushFlip = (item: unknown, fallbackDir?: "improved" | "regressed") => {
    const f = asObj(item)
    const taskId = asStr(f.task_id ?? f.task ?? f.name)
    if (!taskId) return
    const rawDir = (asStr(f.flip ?? f.direction ?? f.kind) ?? "").toLowerCase()
    if (rawDir === "unchanged_pass" || rawDir === "unchanged_fail" || rawDir === "unchanged") return

    const before =
      asNum(f.before_reward ?? f.reward_a ?? f.a_reward) ??
      outcomePassRate(f.a) ??
      (asBool(f.a_passed ?? f.before_passed) === true
        ? 1
        : asBool(f.a_passed ?? f.before_passed) === false
          ? 0
          : null)
    const after =
      asNum(f.after_reward ?? f.reward_b ?? f.b_reward) ??
      outcomePassRate(f.b) ??
      (asBool(f.b_passed ?? f.after_passed) === true
        ? 1
        : asBool(f.b_passed ?? f.after_passed) === false
          ? 0
          : null)

    let direction: "improved" | "regressed" | null = fallbackDir ?? null
    if (!direction) {
      if (rawDir.includes("regress") || rawDir === "pass_to_fail" || rawDir === "p->f") {
        direction = "regressed"
      } else if (rawDir.includes("improv") || rawDir === "fail_to_pass" || rawDir === "f->p") {
        direction = "improved"
      } else if (before !== null && after !== null && before !== after) {
        direction = after > before ? "improved" : "regressed"
      }
    }
    if (!direction) return
    flips.push({
      task_id: taskId,
      model: asStr(f.model),
      harness: asStr(f.harness),
      direction,
      before_reward: before,
      after_reward: after,
    })
  }

  // tb-core::stats::RunDiff puts TaskDiff entries in `tasks` and numeric counts in `regressions`/`improvements`.
  if (Array.isArray(obj.tasks)) {
    for (const item of obj.tasks) pushFlip(item)
  }
  if (Array.isArray(obj.regressions)) {
    for (const item of obj.regressions) pushFlip(item, "regressed")
  }
  if (Array.isArray(obj.improvements)) {
    for (const item of obj.improvements) pushFlip(item, "improved")
  }
  if (Array.isArray(obj.flips)) {
    for (const item of obj.flips) pushFlip(item)
  }

  return {
    run_a: asStr(obj.run_a ?? obj.a) ?? runA,
    run_b: asStr(obj.run_b ?? obj.b) ?? runB,
    delta_pass_rate: asNum(obj.delta_pass_rate ?? obj.pass_rate_delta ?? passRateObj.delta),
    p_value: asNum(obj.p_value ?? obj.bootstrap_p_value ?? passRateObj.p_value),
    delta_cost_usd: asNum(obj.delta_cost_usd ?? obj.cost_delta_usd),
    flips,
  }
}

export function parseSseFrame(eventName: string | null, dataRaw: string): SseEvent | null {
  const trimmed = dataRaw.trim()
  if (!trimmed) return null
  try {
    const parsed = JSON.parse(trimmed)
    const outer = asObj(parsed)
    const type = asStr(outer.event ?? outer.type) ?? eventName ?? "message"
    // tb-core::api::DaemonEvent uses #[serde(tag = "event", content = "data")]
    const payload = outer.data && typeof outer.data === "object" && !Array.isArray(outer.data)
      ? asObj(outer.data)
      : outer
    const rewardObj = asObj(payload.reward)
    const reward = asNum(typeof payload.reward === "number" ? payload.reward : rewardObj.reward)
    const passed = asBool(payload.passed ?? rewardObj.passed)

    return {
      type,
      run_id: asStr(payload.run_id) ?? undefined,
      trial_id: asStr(payload.trial_id) ?? undefined,
      task_id: asStr(payload.task_id ?? payload.task) ?? undefined,
      model: asStr(payload.model) ?? undefined,
      harness: asStr(payload.harness) ?? undefined,
      status: asStr(payload.status) ?? undefined,
      passed: passed ?? undefined,
      reward: reward ?? undefined,
      cost_usd: asNum(payload.cost_usd) ?? undefined,
      duration_ms: trialDurationMs(payload) ?? undefined,
      step: asNum(payload.step) ?? undefined,
      raw: outer,
    }
  } catch {
    return null
  }
}

export class TetrabenchClient {
  readonly base: string

  constructor(base = process.env.TB_DAEMON || process.env.TETRABENCH_DAEMON || "http://127.0.0.1:4740") {
    this.base = base.replace(/\/+$/, "")
  }

  private async getJson<T>(path: string, timeoutMs = 4000): Promise<T> {
    const res = await fetch(`${this.base}${path}`, {
      signal: AbortSignal.timeout(timeoutMs),
    })
    if (!res.ok) {
      throw new Error(`tbd ${res.status}: ${await res.text()}`)
    }
    return (await res.json()) as T
  }

  async listRuns(limit = 50): Promise<RunRecord[]> {
    const data = await this.getJson<unknown>(`/api/runs?limit=${limit}`)
    const arr = Array.isArray(data) ? data : (asObj(data).runs as unknown[] | undefined) ?? []
    return arr.map((item) => normalizeRun(item))
  }

  async getRun(id: string): Promise<RunDetail> {
    const encoded = encodeURIComponent(id)
    const data = await this.getJson<unknown>(`/api/runs/${encoded}`)
    const detail = normalizeRunDetail(data)
    if (detail.trials.length === 0) {
      try {
        const trialData = await this.getJson<unknown>(`/api/runs/${encoded}/trials`)
        const arr = Array.isArray(trialData) ? trialData : (asObj(trialData).trials as unknown[] | undefined) ?? []
        if (arr.length > 0) {
          detail.trials = arr.map((t) => normalizeTrial(t, detail.run.id))
          applyTrialsToRun(detail.run, detail.trials)
        }
      } catch {
        // Run may genuinely have 0 trials yet
      }
    }
    return detail
  }

  async getDiff(runA: string, runB: string): Promise<RunDiff> {
    const q = new URLSearchParams({ a: runA, b: runB })
    const data = await this.getJson<unknown>(`/api/diff?${q.toString()}`)
    return normalizeDiff(data, runA, runB)
  }

  async cancelRun(id: string): Promise<void> {
    const res = await fetch(`${this.base}/api/runs/${encodeURIComponent(id)}/cancel`, {
      method: "POST",
      signal: AbortSignal.timeout(8000),
    })
    if (!res.ok) {
      throw new Error(`cancel ${res.status}: ${await res.text()}`)
    }
  }

  async resumeRun(id: string): Promise<void> {
    const res = await fetch(`${this.base}/api/runs/${encodeURIComponent(id)}/resume`, {
      method: "POST",
      signal: AbortSignal.timeout(8000),
    })
    if (!res.ok) {
      throw new Error(`resume ${res.status}: ${await res.text()}`)
    }
  }

  /** Subscribe to tbd SSE stream (/api/events) with silent exponential backoff reconnect. */
  subscribe(onEvent: (ev: SseEvent) => void, onStatus?: (online: boolean) => void): () => void {
    const controller = new AbortController()
    let stopped = false

    const loop = async () => {
      let delayMs = 1000
      while (!stopped) {
        try {
          const res = await fetch(`${this.base}/api/events`, {
            signal: controller.signal,
            headers: { Accept: "text/event-stream" },
          })
          if (!res.ok || !res.body) throw new Error(`HTTP ${res.status}`)
          onStatus?.(true)
          delayMs = 1000

          const reader = res.body.getReader()
          const decoder = new TextDecoder()
          let buf = ""
          let currentEvent: string | null = null
          let dataLines: string[] = []

          const flush = () => {
            if (dataLines.length > 0) {
              const ev = parseSseFrame(currentEvent, dataLines.join("\n"))
              if (ev) onEvent(ev)
            }
            currentEvent = null
            dataLines = []
          }

          while (!stopped) {
            const { value, done } = await reader.read()
            if (done) {
              flush()
              break
            }
            buf += decoder.decode(value, { stream: true })
            let nl = buf.indexOf("\n")
            while (nl !== -1) {
              const line = buf.slice(0, nl).replace(/\r$/, "")
              buf = buf.slice(nl + 1)
              if (line === "") {
                flush()
              } else if (line.startsWith(":")) {
                // SSE comment / keepalive
              } else if (line.startsWith("event:")) {
                currentEvent = line.slice(6).trim() || null
              } else if (line.startsWith("data:")) {
                dataLines.push(line.slice(5).trimStart())
              }
              nl = buf.indexOf("\n")
            }
          }
        } catch {
          if (stopped) break
          onStatus?.(false)
          await new Promise((r) => setTimeout(r, delayMs))
          delayMs = Math.min(delayMs * 2, 15_000)
        }
      }
    }

    void loop()
    return () => {
      stopped = true
      controller.abort()
    }
  }
}
