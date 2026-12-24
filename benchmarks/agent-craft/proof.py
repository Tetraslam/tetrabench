"""Proves each task's verifier: oracle scores 1, noop and every declared mutant score 0.

    python3 proof.py [task ...] [--case oracle] [--repeat 5] [--docker]

Without --docker, cases run on the host in a scratch copy of the workspace. With it, they
run in the task's own image, as root and without network, the way an engine would.
"""

import argparse
import json
import os
import shutil
import subprocess
import tempfile
import time
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent
LIMIT = 25


def script(task, relative, box, docker):
    if docker:
        command = ["docker", "exec", "-w", "/workspace", docker, "sh", f"/task/{relative}"]
        env = None
    else:
        command = ["sh", str(task / relative)]
        env = os.environ | {"TB_WORKSPACE": f"{box}/workspace", "TB_REWARD_DIR": f"{box}/logs", "TMPDIR": str(box)}
    # Output goes to a file: a leaked daemon holding a pipe open must not hang the proof.
    with open(box / "output", "w+") as output:
        done = subprocess.run(command, cwd=box / "workspace", env=env, stdout=output, stderr=subprocess.STDOUT, timeout=90)
        output.seek(0)
        return done.returncode, output.read()


def run(task, case, mutant, box, docker):
    workspace = box / "workspace"
    shutil.copytree(task / "environment/workspace", workspace, symlinks=True, ignore=shutil.ignore_patterns("__pycache__"))
    (box / "logs").mkdir()
    if docker:
        subprocess.run(["docker", "cp", f"{task}/.", f"{docker}:/task"], check=True, capture_output=True)
    if case != "noop":
        code, output = script(task, "solution/solve.sh", box, docker)
        assert code == 0, output
    if mutant.get("script"):
        code, output = script(task, mutant["script"], box, docker)
        assert code == 0, output
    elif mutant:
        target = workspace / mutant["file"]
        target.parent.mkdir(parents=True, exist_ok=True)
        if docker:
            subprocess.run(["docker", "cp", f"{docker}:/workspace/{mutant['file']}", target], check=True, capture_output=True)
        text = target.read_text()
        found = text.count(mutant["old"])
        assert found == 1 or found and mutant.get("replace_all"), f"{case}: `old` found {found} times"
        target.write_text(text.replace(mutant["old"], mutant["new"]))
        if docker:
            subprocess.run(["docker", "cp", target, f"{docker}:/workspace/{mutant['file']}"], check=True, capture_output=True)
    # A stale pass must not survive a verifier run.
    stale = '{"reward": 1, "stale": true}'
    if docker:
        plant = f"mkdir -p /logs/verifier && echo '{stale}' > /logs/verifier/reward.json"
        subprocess.run(["docker", "exec", docker, "sh", "-c", plant], check=True)
    else:
        (box / "logs/reward.json").write_text(stale)
    start = time.monotonic()
    _, output = script(task, "tests/test.sh", box, docker)
    elapsed = time.monotonic() - start
    if docker:
        subprocess.run(["docker", "cp", f"{docker}:/logs/verifier/reward.json", box / "logs/reward.json"], check=True, capture_output=True)
    return json.loads((box / "logs/reward.json").read_text()), elapsed, output


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("tasks", nargs="*")
    parser.add_argument("--case", action="append")
    parser.add_argument("--repeat", type=int, default=1)
    parser.add_argument("--docker", action="store_true")
    parser.add_argument("-v", "--verbose", action="store_true")
    args = parser.parse_args()
    bad = 0
    for name in args.tasks or tomllib.loads((ROOT / "suite.toml").read_text())["tasks"]:
        task = ROOT / name
        config = tomllib.loads((task / "task.toml").read_text())
        cases = {"oracle": {}, "noop": {}} | config["mutants"]
        assert len(cases) >= 4, f"{name}: needs at least two mutants"
        image = f"agent-craft-{name}"
        if args.docker:
            subprocess.run(["docker", "build", "-q", "-t", image, task / "environment"], check=True, stdout=subprocess.DEVNULL)
        for case, mutant in cases.items():
            if args.case and case not in args.case:
                continue
            for _ in range(args.repeat):
                box = Path(tempfile.mkdtemp(prefix="agent-craft-", dir="/var/tmp"))
                docker = None
                try:
                    if args.docker:
                        limits = ["--cpus", str(config["environment"]["cpus"]), "--memory", f"{config['environment']['memory_mb']}m"]
                        command = ["docker", "run", "-d", "--init", "--network", "none", *limits, image, "sleep", "600"]
                        docker = subprocess.run(command, check=True, capture_output=True, text=True).stdout.strip()
                    result, elapsed, output = run(task, case, mutant, box, docker)
                finally:
                    if docker:
                        subprocess.run(["docker", "rm", "-f", docker], capture_output=True)
                    shutil.rmtree(box, ignore_errors=True)
                failed = [gate for gate, value in result.get("gates", {}).items() if not value["passed"]]
                ok = "stale" not in result and result["reward"] == int(case == "oracle") and elapsed < LIMIT
                ok = ok and result["passed"] is (case == "oracle") and bool(failed) is (case != "oracle")
                ok = ok and ("gate" not in mutant or mutant["gate"] in failed)
                bad += not ok
                print(f"{'ok ' if ok else 'BAD'} {name} {case:32} reward={result['reward']} {elapsed:5.1f}s {','.join(failed)}", flush=True)
                if args.verbose or not ok:
                    print(output)
    raise SystemExit(bool(bad))


if __name__ == "__main__":
    main()
