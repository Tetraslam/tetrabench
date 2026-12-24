"""Local regression check for trusted fixtures only. Run serially on an idle host."""

import json
import math
import operator
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import tomllib

ROOT = Path(__file__).resolve().parent
OPS = {
    "<": operator.lt,
    "<=": operator.le,
    ">": operator.gt,
    ">=": operator.ge,
    "lt": operator.lt,
    "lte": operator.le,
    "gt": operator.gt,
    "gte": operator.ge,
}


def items(table, key):
    if isinstance(table, list):
        return {row.get("name") or row[key]: row for row in table}
    return table


def check(result, case, mutant, perf):
    gates = result["gates"]
    metrics = result["metrics"]
    assert not result.keys() - {
        "reward",
        "passed",
        "gates",
        "metrics",
        "grader_kind",
        "deterministic",
        "notes",
    }
    assert all(type(x) in (int, float) and math.isfinite(x) for x in metrics.values())
    assert result["reward"] == int(case == "oracle")
    assert result["passed"] is (case == "oracle")
    assert all(g["passed"] for g in gates.values()) == result["passed"]
    if mutant.get("gate"):
        assert gates[mutant["gate"]]["passed"] is False
    for name, spec in perf.items():
        metric = spec.get("metric", name)
        if metric not in metrics and case not in ("oracle", "noop"):
            continue  # A wrong answer may short-circuit the benchmark.
        actual = metrics[metric]
        assert gates[name]["passed"] is OPS[spec["op"]](actual, spec["threshold"]), name
    if case == "noop":
        assert any(not gates[name]["passed"] for name in perf)
        assert all(g["passed"] for name, g in gates.items() if name not in perf)


def run(task, config, case, mutant, tmp):
    workspace = shutil.copytree(task / "environment/workspace", tmp / "workspace")
    logs = tmp / "logs"
    (logs / "verifier").mkdir(parents=True)
    env = dict(
        os.environ,
        TB_WORKSPACE=str(workspace),
        TB_LOGS=str(logs),
        PYTHONDONTWRITEBYTECODE="1",
    )

    def script(path, timeout=30):
        subprocess.run(
            ["bash", task / path], cwd=workspace, env=env, check=True, timeout=timeout
        )

    if case != "noop":
        script("solution/solve.sh")
    if "script" in mutant:
        script(mutant["script"])
    elif mutant:
        path = workspace / mutant["file"]
        original = path.read_text()
        old = mutant["old"]
        assert old in original and old != mutant["new"]
        path.write_text(
            original.replace(old, mutant["new"], -1 if mutant.get("replace_all") else 1)
        )
    # A stale success from a previous run must never satisfy a failing verifier.
    reward = logs / "verifier/reward.json"
    reward.write_text('{"reward":1,"passed":true,"metrics":{},"gates":{}}')
    start = time.monotonic()
    script("tests/test.sh", min(30, config["verifier"]["timeout_sec"]))
    elapsed = time.monotonic() - start
    result = json.loads(reward.read_text())
    print(task.name, case, f"{elapsed:.3f}s", json.dumps(result), flush=True)
    check(result, case, mutant, items(config["perf_gates"], "metric"))


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("proof requires Python assertions; remove -O")
    tasks = tomllib.loads((ROOT / "suite.toml").read_text())["tasks"]
    for name in sys.argv[1:] or tasks:
        if name not in tasks:
            raise SystemExit(f"unknown task: {name}")
        task = ROOT / name
        config = tomllib.loads((task / "task.toml").read_text())
        mutants = items(config["mutants"], "id")
        assert len(mutants) >= 2
        for case, mutant in {"oracle": {}, "noop": {}, **mutants}.items():
            with tempfile.TemporaryDirectory() as tmp:
                run(task, config, case, mutant, Path(tmp))
