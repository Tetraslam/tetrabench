#!/usr/bin/env python3
"""Scores solutions. See README.md."""

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent


def execute(script, cwd, env, timeout):
    """Runs a shell script and returns its exit code, or None if it timed out."""
    try:
        done = subprocess.run(["sh", str(script)], cwd=cwd, env=env, stdout=sys.stderr, timeout=timeout)
    except subprocess.TimeoutExpired:
        return None
    return done.returncode


def read_reward(path, code):
    try:
        return float(json.loads(path.read_text())["reward"]), "scored", ""
    except (OSError, ValueError, KeyError, TypeError) as error:
        # Not every verifier writes a file. Those speak through their exit code.
        return float(code == 0), "scored", f"no reward file ({type(error).__name__}), used the exit code"


def score(task, solution):
    """Runs a solution against a task. A solution of None does nothing."""
    limits = json.loads((task / "task.json").read_text())
    with tempfile.TemporaryDirectory(prefix="minibench-", ignore_cleanup_errors=True) as box:
        work, logs = Path(box, "work"), Path(box, "logs")
        shutil.copytree(task / "starter", work)
        logs.mkdir()
        reward = logs / "reward.json"
        env = {"PATH": os.environ["PATH"], "HOME": box, "TMPDIR": tempfile.gettempdir(), "WORKDIR": str(work)}
        if solution:
            execute(solution.resolve(), work, env | {"LOG_DIR": str(logs)}, limits["agent_timeout_sec"])
        code = 0
        if not reward.exists():  # else: already verified, this is a resumed run
            verify = (task / "tests/verify.sh").resolve()
            code = execute(verify, verify.parent, env | {"REWARD_PATH": str(reward)}, limits["verifier_timeout_sec"])
        value, status, detail = read_reward(reward, code)
    return {"task": task.name, "reward": value, "status": status, "detail": detail}


def check(tasks):
    ok = True
    for task in tasks:
        for name, solution, wanted in ("reference", task / "solution/solve.sh", 1), ("nothing", None, 0):
            result = score(task, solution)
            good = result["reward"] == wanted
            ok = ok and good
            print(f"{'ok ' if good else 'BAD'} {task.name:8} {name:10} {result['reward']} {result['detail']}")
    return ok


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--tasks-dir", type=Path, default=ROOT / "tasks")
    parser.add_argument("--check", action="store_true")
    parser.add_argument("--task")
    parser.add_argument("--solution", type=Path)
    args = parser.parse_args()
    if args.check:
        return not check(sorted(p.parent for p in args.tasks_dir.glob("*/task.json")))
    if not args.task or not args.solution:
        parser.error("--task and --solution go together, or use --check")
    print(json.dumps(score(args.tasks_dir / args.task, args.solution)))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
