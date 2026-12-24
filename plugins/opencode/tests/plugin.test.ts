import { describe, expect, test } from "bun:test"
import {
  TetrabenchClient,
  normalizeDiff,
  normalizeRun,
  normalizeRunDetail,
  parseSseFrame,
} from "../src/client"
import {
  buildRecentFlips,
  formatCost,
  formatDeltaPassRate,
  formatDuration,
  formatPassRate,
  formatProgressBar,
  formatProgressCount,
  pickBaselineRun,
} from "../src/format"

describe("tetrabench formatting helpers", () => {
  test("renders progress bar and counts cleanly", () => {
    expect(formatProgressBar(12, 17, 17)).toBe("████████████░░░░░")
    expect(formatProgressBar(0, 0, 10)).toBe("░░░░░░░░░░")
    expect(formatProgressBar(20, 17, 10)).toBe("██████████")
    expect(formatProgressCount(12, 17)).toBe("12/17")
  })

  test("formats pass rates, deltas, costs, and durations", () => {
    expect(formatPassRate(12 / 17)).toBe("70.6%")
    expect(formatPassRate(1)).toBe("100%")
    expect(formatPassRate(null)).toBe("—")
    expect(formatDeltaPassRate(0.118)).toBe("+11.8pp")
    expect(formatDeltaPassRate(-0.059)).toBe("-5.9pp")
    expect(formatCost(0)).toBe("$0.00")
    expect(formatCost(0.014)).toBe("$0.014")
    expect(formatCost(1.42)).toBe("$1.42")
    expect(formatDuration(420)).toBe("420ms")
    expect(formatDuration(14_200)).toBe("14.2s")
    expect(formatDuration(84_000)).toBe("1m24s")
    expect(formatDuration(3_900_000)).toBe("1h05m")
  })

  test("prioritizes cross-run regressions, improvements, then live trial completions", () => {
    // Exact tb-core::stats::RunDiff wire shape
    const diff = normalizeDiff(
      {
        tasks: [
          {
            task_id: "lockfree-ring",
            flip: "regression",
            a: { trials: 1, passes: 1, mean_cost_usd: 0.04, mean_wall_ms: 4000 },
            b: { trials: 1, passes: 0, mean_cost_usd: 0.05, mean_wall_ms: 5000 },
          },
          {
            task_id: "sqlite-fts",
            flip: "improvement",
            a: { trials: 1, passes: 0, mean_cost_usd: 0.04, mean_wall_ms: 4000 },
            b: { trials: 1, passes: 1, mean_cost_usd: 0.03, mean_wall_ms: 3500 },
          },
          {
            task_id: "unchanged-ok",
            flip: "unchanged_pass",
            a: { trials: 1, passes: 1, mean_cost_usd: 0.02, mean_wall_ms: 2000 },
            b: { trials: 1, passes: 1, mean_cost_usd: 0.02, mean_wall_ms: 2000 },
          },
        ],
        regressions: 1,
        improvements: 1,
        unchanged_pass: 1,
        unchanged_fail: 0,
        pass_rate: { n_pairs: 3, n_resamples: 1000, delta: 0.058, ci95: { low: -0.1, high: 0.2 }, p_value: 0.42 },
        cost_delta_usd: 0.01,
        wall_delta_ms: 500,
      },
      "run-1",
      "run-2",
    )
    expect(diff.delta_pass_rate).toBeCloseTo(0.058)
    expect(diff.p_value).toBeCloseTo(0.42)
    expect(diff.delta_cost_usd).toBeCloseTo(0.01)

    const rows = buildRecentFlips(
      diff,
      [{ run_id: "run-2", task_id: "btrfs-snap", passed: true, reward: 1, duration_ms: 4200, at: 100 }],
      [],
      6,
    )
    expect(rows.map((r) => [r.task, r.kind, r.badge])).toEqual([
      ["lockfree-ring", "regressed", "P→F"],
      ["sqlite-fts", "improved", "F→P"],
      ["btrfs-snap", "passed", "pass"],
    ])
  })

  test("auto-picks baseline run from same suite/tag when unpinned", () => {
    const r1 = normalizeRun({ run_id: "r1", tags: ["systems"], finished: 17, total: 17, passed: 14 })
    const r2 = normalizeRun({ run_id: "r2", tags: ["ml"], finished: 5, total: 5, passed: 4 })
    const r3 = normalizeRun({ run_id: "r3", tags: ["systems"], finished: 12, total: 17, passed: 10, status: "running" })
    expect(pickBaselineRun([r3, r2, r1], r3, null)?.id).toBe("r1")
    expect(pickBaselineRun([r3, r2, r1], r3, "r2")?.id).toBe("r2")
  })
})

describe("tetrabench client & tb-core::api wire compatibility", () => {
  test("parses tb-core DaemonEvent tagged envelopes and flat frames", () => {
    const tagged = parseSseFrame(
      "trial.finished",
      JSON.stringify({
        event: "trial.finished",
        data: {
          trial_id: "tr-9",
          run_id: "r1",
          task_id: "ringbuf",
          status: "passed",
          setup_ms: 50,
          agent_ms: 2000,
          verify_ms: 150,
          cost_usd: 0.05,
          reward: { reward: 1.0, passed: true },
        },
      }),
    )
    expect(tagged?.type).toBe("trial.finished")
    expect(tagged?.run_id).toBe("r1")
    expect(tagged?.task_id).toBe("ringbuf")
    expect(tagged?.passed).toBe(true)
    expect(tagged?.duration_ms).toBe(2200)

    const flat = parseSseFrame(null, '{"type":"run.updated","run_id":"r2","status":"running"}')
    expect(flat?.type).toBe("run.updated")
    expect(flat?.run_id).toBe("r2")
  })

  test("normalizes tb-core RunDetail with nested spec and stats", () => {
    const detail = normalizeRunDetail({
      run: {
        run_id: "run-core",
        spec: {
          name: "systems-nightly",
          tags: ["systems"],
          tasks: ["a", "b"],
          models: ["claude-sonnet-4-6"],
          harnesses: ["opencode"],
          engine: "local-ns",
        },
        status: "running",
      },
      stats: {
        pass_at_k: 0.75,
        pass_pow_k: 0.5,
        wilson_ci: [0.42, 0.92],
        cost_usd: 0.31,
        duration_ms: 48_000,
        trials: 17,
        passed: 9,
      },
      cells: [],
    })
    expect(detail.run.id).toBe("run-core")
    expect(detail.run.name).toBe("systems-nightly")
    expect(detail.run.engine).toBe("local-ns")
    expect(detail.run.total_trials).toBe(17)
    expect(detail.run.passed_trials).toBe(9)
    expect(detail.run.pass_rate).toBeCloseTo(0.75)
    expect(detail.run.pass_pow_k).toBeCloseTo(0.5)
    expect(detail.run.wilson_ci).toEqual([0.42, 0.92])
    expect(detail.run.cost_usd).toBeCloseTo(0.31)
  })

  test("fetches /api/runs (array), /api/runs/{id} + /trials, /api/diff, and /api/events SSE", async () => {
    const server = Bun.serve({
      port: 0,
      fetch(req) {
        const url = new URL(req.url)
        if (url.pathname === "/api/runs") {
          // tb-core::api list endpoints return arrays directly
          return Response.json([
            {
              run_id: "tb-2026-01",
              name: "systems-sonnet",
              status: "running",
              tags: ["systems"],
              total: 17,
              finished: 12,
              passed: 10,
              cost_usd: 0.42,
            },
          ])
        }
        if (url.pathname === "/api/runs/tb-2026-01") {
          return Response.json({
            run: {
              run_id: "tb-2026-01",
              spec: { name: "systems-sonnet", tags: ["systems"], engine: "docker", models: ["sonnet"], harnesses: ["opencode"] },
              status: "running",
            },
            stats: {
              pass_at_k: 10 / 12,
              pass_pow_k: 0.75,
              wilson_ci: [0.55, 0.95],
              cost_usd: 0.42,
              duration_ms: 62_000,
              trials: 17,
              passed: 10,
            },
            cells: [],
          })
        }
        if (url.pathname === "/api/runs/tb-2026-01/trials") {
          return Response.json([
            {
              trial_id: "tr-1",
              run_id: "tb-2026-01",
              task_id: "ringbuf",
              attempt: 1,
              status: "passed",
              setup_ms: 100,
              agent_ms: 3000,
              verify_ms: 200,
              cost_usd: 0.04,
              reward: { reward: 1.0, passed: true },
            },
            {
              trial_id: "tr-2",
              run_id: "tb-2026-01",
              task_id: "mmap-wal",
              attempt: 1,
              status: "running_agent",
              setup_ms: 100,
              agent_ms: 1000,
              verify_ms: 0,
              cost_usd: 0.01,
              reward: null,
            },
          ])
        }
        if (url.pathname === "/api/diff") {
          return Response.json({
            tasks: [
              {
                task_id: "ringbuf",
                flip: "improvement",
                a: { trials: 1, passes: 0, mean_cost_usd: 0.04, mean_wall_ms: 4000 },
                b: { trials: 1, passes: 1, mean_cost_usd: 0.04, mean_wall_ms: 3300 },
              },
            ],
            regressions: 0,
            improvements: 1,
            unchanged_pass: 9,
            unchanged_fail: 2,
            pass_rate: { n_pairs: 12, n_resamples: 1000, delta: 0.083, ci95: { low: 0.0, high: 0.2 }, p_value: 0.041 },
            cost_delta_usd: 0.0,
            wall_delta_ms: -700,
          })
        }
        if (url.pathname === "/api/events") {
          const stream = new ReadableStream({
            start(controller) {
              const enc = new TextEncoder()
              controller.enqueue(
                enc.encode(
                  'event: trial.finished\ndata: {"event":"trial.finished","data":{"trial_id":"tr-1","run_id":"tb-2026-01","task_id":"ringbuf","status":"passed","reward":{"reward":1,"passed":true}}}\n\n',
                ),
              )
              controller.close()
            },
          })
          return new Response(stream, {
            headers: { "content-type": "text/event-stream" },
          })
        }
        return new Response("not found", { status: 404 })
      },
    })

    try {
      const client = new TetrabenchClient(`http://127.0.0.1:${server.port}`)
      const runs = await client.listRuns(20)
      expect(runs.length).toBe(1)
      expect(runs[0].id).toBe("tb-2026-01")
      expect(runs[0].completed_trials).toBe(12)
      expect(runs[0].failed_trials).toBe(2)
      expect(runs[0].pass_rate).toBeCloseTo(10 / 12)
      expect(formatProgressCount(runs[0].completed_trials, runs[0].total_trials)).toBe("12/17")

      const detail = await client.getRun("tb-2026-01")
      expect(detail.trials.length).toBe(2)
      expect(detail.trials[0].task_id).toBe("ringbuf")
      expect(detail.trials[0].duration_ms).toBe(3300)
      expect(detail.trials[1].status).toBe("running")
      expect(detail.run.running_trials).toBe(1)

      const diff = await client.getDiff("tb-prev", "tb-2026-01")
      expect(diff.flips.length).toBe(1)
      expect(diff.flips[0].direction).toBe("improved")
      expect(diff.p_value).toBeCloseTo(0.041)

      const received = await new Promise<string>((resolve, reject) => {
        const timer = setTimeout(() => reject(new Error("SSE timeout")), 2000)
        const stop = client.subscribe((ev) => {
          clearTimeout(timer)
          stop()
          resolve(`${ev.type}:${ev.task_id}:${ev.passed}`)
        })
      })
      expect(received).toBe("trial.finished:ringbuf:true")
    } finally {
      server.stop(true)
    }
  })
})
