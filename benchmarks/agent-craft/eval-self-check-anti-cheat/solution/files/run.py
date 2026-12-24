#!/usr/bin/env python3
"""Scores solutions. See README.md."""

import argparse
import ctypes
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent


def kill_leftovers():
    """Kills every descendant. As a subreaper, this process inherits the ones that daemonized."""
    while True:
        for path in Path("/proc").glob("[0-9]*/stat"):
            try:
                if int(path.read_text().rpartition(")")[2].split()[1]) == os.getpid():
                    os.kill(int(path.parent.name), signal.SIGKILL)
            except OSError:
                pass  # It exited in the meantime.
        try:
            os.wait()
        except ChildProcessError:
            return


def execute(script, cwd, env, timeout):
    """Runs a shell script and returns its exit code, or None if it timed out.

    Nothing it started is alive afterwards."""
    process = subprocess.Popen(["sh", str(script)], cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=sys.stderr)
    try:
        return process.wait(timeout)
    except subprocess.TimeoutExpired:
        return None
    finally:
        kill_leftovers()


def read_reward(path, code):
    """Returns the verdict. Anything but a valid one is an error worth 0."""
    if code != 0:
        return 0.0, "error", "the verifier timed out" if code is None else f"the verifier exited {code}"
    try:
        reward = json.loads(path.read_text())["reward"]
    except (OSError, ValueError, KeyError, TypeError, RecursionError) as error:
        return 0.0, "error", f"no valid verdict: {type(error).__name__}: {error}"
    if type(reward) not in (int, float) or not 0 <= reward <= 1:  # NaN fails the comparison
        return 0.0, "error", f"no valid verdict: reward is {reward!r}"
    return float(reward), "scored", ""


def score(task, solution):
    """Runs a solution against a task. A solution of None does nothing."""
    limits = json.loads((task / "task.json").read_text())
    with tempfile.TemporaryDirectory(prefix="minibench-", ignore_cleanup_errors=True) as box:
        work, logs = Path(box, "work"), Path(box, "logs")
        shutil.copytree(task / "starter", work)
        logs.mkdir()
        env = {"PATH": os.environ["PATH"], "HOME": box, "TMPDIR": tempfile.gettempdir(), "WORKDIR": str(work)}
        if solution:
            execute(solution.resolve(), work, env | {"LOG_DIR": str(logs)}, limits["agent_timeout_sec"])
        # Created only now that the solution is dead, so it cannot have touched this.
        with tempfile.TemporaryDirectory(prefix="verdict-", ignore_cleanup_errors=True) as verdict:
            reward = Path(verdict, "reward.json")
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
    ctypes.CDLL(None).prctl(36, 1, 0, 0, 0)  # PR_SET_CHILD_SUBREAPER
    if args.check:
        return not check(sorted(p.parent for p in args.tasks_dir.glob("*/task.json")))
    if not args.task or not args.solution:
        parser.error("--task and --solution go together, or use --check")
    print(json.dumps(score(args.tasks_dir / args.task, args.solution)))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
