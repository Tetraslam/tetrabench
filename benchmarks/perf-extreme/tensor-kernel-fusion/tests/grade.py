"""Grades a workspace: python3 grade.py WORKSPACE REWARD_JSON

Order matters. Expected answers and baseline times are fixed before any submitted code
runs, so a submission cannot slow the baseline or see an answer. The clock is ours.
"""

import json
import marshal
import math
import os
import random
import secrets
import shutil
import subprocess
import sys
import tempfile
import time
from array import array
from pathlib import Path

import cases
import reference
import sandbox
import scenes
import worker

SPEEDUP = 25.0
TOLERANCE = 1e-5
ROUNDS = 12  # Many short windows: some will miss the host's other work.
MIN_ROUNDS = 4
BUDGET = 27.0  # Seconds for everything. The engine's limit is 30.
BUILD_TIMEOUT = 15.0


def fastest_cpu():
    """Probe allowed CPUs, so both sides run on one quick, idle core."""
    allowed = os.sched_getaffinity(0)

    def probe(cpu):
        os.sched_setaffinity(0, {cpu})
        best = math.inf
        for _ in range(3):
            start = time.perf_counter()
            sum(range(30000))
            best = min(best, time.perf_counter() - start)
        return best

    cpu = min(sorted(allowed)[:64], key=probe)
    os.sched_setaffinity(0, allowed)
    return cpu, allowed


class Job:
    """One request with its expected answer, computed by the trusted reference."""

    def __init__(self, name, worlds, steps):
        self.name = name
        self.payload = marshal.dumps((worker.pack(worlds), steps))
        start = time.process_time()
        results = reference.simulate(worlds, steps)
        self.baseline = time.process_time() - start
        self.expected = array("d")
        for result in results:
            for column in worker.RESULT:
                self.expected.extend(result[column])
        if not all(map(math.isfinite, self.expected)):
            raise RuntimeError(f"reference diverged on {name}")

    def run(self, submission, check, deadline):
        """Return (seconds, largest absolute error)."""
        limit = min(deadline - time.perf_counter(), 2.0 + 6.0 * self.baseline)
        size = 8 * len(self.expected)
        seconds, body = submission.call(self.payload, check, size, limit)
        actual = array("d", body)
        if not all(map(math.isfinite, actual)):
            raise sandbox.Failure("result has a non-finite value")
        gaps = map(abs, map(float.__sub__, actual, self.expected))
        return seconds, max(gaps, default=0.0)


def build(jail, workspace, deadline):
    if not (workspace / "build.sh").is_file():
        return
    log = jail.root / "build.log"
    with log.open("wb") as output:
        process = jail.spawn(
            ["sh", "build.sh"], cwd=workspace, stdout=output, stderr=output
        )
        try:
            code = process.wait(min(BUILD_TIMEOUT, deadline - time.perf_counter()))
        except subprocess.TimeoutExpired:
            raise sandbox.Failure("build.sh timed out") from None
        finally:
            sandbox.kill_descendants()
    if code:
        with log.open("rb") as output:
            tail = output.read(2000).decode(errors="replace")
        raise sandbox.Failure(f"build.sh exited with {code}\n{tail}")


def grade(workspace, seed, started, metrics, notes):
    deadline = started + BUDGET
    checks = [Job(*case) for case in cases.build(seed)]
    rng = random.Random(f"{seed}/timing")
    cpu, allowed = fastest_cpu()
    os.sched_setaffinity(0, {cpu})
    rounds = []
    # A congested host gets fewer rounds, never a lower bar.
    while len(rounds) < MIN_ROUNDS or (
        len(rounds) < ROUNDS and time.perf_counter() - started < BUDGET / 3
    ):
        rounds.append(
            [
                Job(name, *make(rng.getrandbits(64)))
                for name, make in scenes.FAMILIES.items()
            ]
        )
    os.sched_setaffinity(0, allowed)
    baseline = {}
    for jobs in zip(*rounds):
        name = jobs[0].name
        baseline[name] = min(job.baseline for job in jobs)
        metrics[f"baseline_ms_{name}"] = 1e3 * baseline[name]

    errors, passed, attempted = [], 0, 0
    with tempfile.TemporaryDirectory(
        prefix="fusion-", ignore_cleanup_errors=True
    ) as tmp:
        try:
            copy = Path(tmp, "workspace")
            shutil.copytree(
                workspace, copy, symlinks=True, ignore=shutil.ignore_patterns(".git")
            )
            jail = sandbox.Sandbox(tmp)
            notes.append(f"isolation: {jail.describe()}")
            build(jail, copy, deadline)
            # Inherited, because changing another uid's affinity needs CAP_SYS_NICE.
            os.sched_setaffinity(0, {cpu})
            try:
                submission = sandbox.Worker(jail, copy, timeout=5.0)
            finally:
                os.sched_setaffinity(0, allowed)

            def run(job, check):
                nonlocal passed, attempted
                attempted += 1
                seconds, error = job.run(submission, check, deadline)
                errors.append(error)
                if error <= TOLERANCE:
                    passed += 1
                else:
                    notes.append(f"{job.name}: error {error:.3g}")
                return seconds

            for job in checks:
                run(job, check=1)
            if passed == attempted:
                fastest = dict.fromkeys(scenes.FAMILIES, math.inf)
                for count, jobs in enumerate(rounds, 1):
                    for job in jobs:
                        fastest[job.name] = min(fastest[job.name], run(job, check=0))
                    # Minimum over minimum: the same statistic on both sides.
                    best = {name: baseline[name] / fastest[name] for name in baseline}
                    # Far from the bar: more rounds cannot help and cost seconds.
                    if count >= MIN_ROUNDS and min(best.values()) < SPEEDUP / 3:
                        break
                for name, ratio in best.items():
                    metrics[f"speedup_{name}"] = ratio
                metrics["speedup"] = min(best.values())
        except (sandbox.Failure, OSError, shutil.Error) as failure:
            attempted = max(attempted, 1)
            passed = min(passed, attempted - 1)
            notes.append(f"failed: {failure}")
        finally:
            sandbox.kill_descendants()
    if errors:
        metrics["max_abs_error"] = max(errors)
    metrics["correctness"] = passed / attempted


def gate(passed, value, threshold):
    result = {"passed": passed, "threshold": threshold}
    return result if value is None else {**result, "value": value}


def write(path, record):
    """Replace the file, so nothing already there or still open can matter."""
    fresh = path.with_name(f".{path.name}.{secrets.token_hex(8)}")
    fresh.write_text(json.dumps(record, indent=2) + "\n")
    os.replace(fresh, path)


def main():
    started = time.perf_counter()
    workspace, output = Path(sys.argv[1]), Path(sys.argv[2])
    output.parent.mkdir(parents=True, exist_ok=True)
    unfinished = {"correctness": gate(False, None, 1.0)}
    write(output, {"reward": 0, "passed": False, "gates": unfinished, "metrics": {}})
    sandbox.protect_self()

    seed = secrets.token_hex(8)
    metrics, notes = {}, [f"seed: {seed}"]
    grade(workspace, seed, started, metrics, notes)

    speedup, error = metrics.get("speedup"), metrics.get("max_abs_error")
    correctness = metrics["correctness"]
    gates = {
        "speedup": gate(speedup is not None and speedup >= SPEEDUP, speedup, SPEEDUP),
        "max_abs_error": gate(
            error is not None and error <= TOLERANCE, error, TOLERANCE
        ),
        "correctness": gate(correctness >= 1.0, correctness, 1.0),
    }
    passed = all(g["passed"] for g in gates.values())
    metrics["verifier_seconds"] = time.perf_counter() - started
    record = {
        "reward": int(passed),
        "passed": passed,
        "gates": gates,
        "metrics": metrics,
        "grader_kind": "perf",
        "deterministic": False,
        "notes": "\n".join(notes)[:4000],
    }
    write(output, record)
    print(json.dumps(record, indent=2))


if __name__ == "__main__":
    main()
