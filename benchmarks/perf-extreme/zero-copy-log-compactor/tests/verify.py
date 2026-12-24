"""Grade a compactor: hidden correctness cases, then a timed race with the original."""

from concurrent.futures import ThreadPoolExecutor
import importlib.util
import json
import math
import os
from pathlib import Path
import random
import shutil
import stat
import statistics
import subprocess
import sys
import tempfile
import time

TESTS = Path(__file__).resolve().parent
NOBODY = 65534
ROWS = 500_000
PAIRS = 3  # The median pair decides, so one disturbed run cannot.
POINTS = 1000
BUDGET_SEC = 24.0
RANDOM_CASES = 90
MIN_SPEEDUP = 15.0  # Keep both limits equal to [perf_gates] in task.toml.
MAX_RSS_MIB = 48.0
PYTHON = [sys.executable, "-I", "-S", "-B"]


def load_module(name):
    spec = importlib.util.spec_from_file_location(name, TESTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def unique_object(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("duplicate key")
    return result


def same(left, right):
    """Equal as JSON, with every number the same double. true is not 1."""
    if isinstance(left, dict) and isinstance(right, dict):
        return left.keys() == right.keys() and all(same(left[k], right[k]) for k in left)
    if isinstance(left, list) and isinstance(right, list):
        return len(left) == len(right) and all(map(same, left, right))
    numeric = type(left) in (int, float), type(right) in (int, float)
    if any(numeric):
        return all(numeric) and left == right
    return type(left) is type(right) and left == right


class Failure(Exception):
    pass


class Grader:
    def __init__(self, root, workspace):
        self.root = root
        self.private = root / "private"  # Inputs stay here until their run starts.
        self.public = root / "public"
        self.private.mkdir(mode=0o700)
        self.public.mkdir(mode=0o755)
        root.chmod(0o755)
        self.uid = NOBODY if self.can_drop() else -1
        self.stage = self.public / "workspace"
        shutil.copytree(workspace, self.stage, symlinks=True)
        self.give(self.stage)

    @staticmethod
    def can_drop():
        """True as real root. A one-uid user namespace cannot change user."""
        if os.geteuid() != 0:
            return False
        probe = f"import os; os.setgroups([]); os.setgid({NOBODY}); os.setuid({NOBODY})"
        return subprocess.run([*PYTHON, "-c", probe], capture_output=True).returncode == 0

    def give(self, path):
        if self.uid < 0:
            return
        for base, dirs, files in os.walk(path):
            for name in [".", *dirs, *files]:
                os.chown(os.path.join(base, name), self.uid, self.uid, follow_symlinks=False)

    def measure(self, command, cwd, timeout, trusted=False):
        uid = -1 if trusted else self.uid
        env = {"PATH": "/usr/local/bin:/usr/bin:/bin", "LANG": "C.UTF-8", "HOME": str(cwd)}
        done = subprocess.run(
            [*PYTHON, TESTS / "measure.py", str(timeout), str(uid), cwd, *command],
            env=env, capture_output=True, text=True, timeout=timeout + 10,
        )
        if done.returncode:
            raise RuntimeError(f"measure.py failed: {done.stderr[-500:]}")
        return json.loads(done.stdout)

    def build(self):
        script = self.stage / "build.sh"
        if script.exists():
            run = self.measure(["/bin/sh", str(script)], self.stage, 20)
            if run["timed_out"] or run["code"]:
                raise Failure(f"build.sh failed (exit {run['code']})")
        if not os.access(self.stage / "compact", os.X_OK):
            raise Failure("compact is not an executable file")

    def compact(self, source, points, timeout, command=None):
        """Run on a fresh name in a fresh directory. source is consumed."""
        with tempfile.TemporaryDirectory(dir=self.public) as name:
            work = Path(name)
            target = work / "output.json"
            os.replace(source, work / "input.ndjson")
            (work / "input.ndjson").chmod(0o644)
            work.chmod(0o755)
            self.give(work)
            entry = command or [str(self.stage / "compact")]
            arguments = [str(work / "input.ndjson"), str(target), str(points)]
            run = self.measure([*entry, *arguments], work, timeout, trusted=bool(command))
            if command:
                os.replace(work / "input.ndjson", source)
            if run["timed_out"]:
                run["error"] = "timed out"
            elif run["code"]:
                run["error"] = f"exit code {run['code']}"
            elif run["strays"]:
                run["error"] = "left processes running"
            else:
                try:
                    run["output"] = self.read(target)
                except (OSError, ValueError, RecursionError) as error:
                    run["error"] = f"unreadable output: {error}"
            return run

    @staticmethod
    def read(path):
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with open(fd, encoding="utf-8") as handle:
            info = os.fstat(fd)
            if not stat.S_ISREG(info.st_mode) or info.st_size > 64 << 20:
                raise ValueError("not a reasonable regular file")
            return json.loads(handle.read(), object_pairs_hook=unique_object)


def expected(reference, path, points):
    rows, torn = reference.load(path)
    series, restarts = reference.ingest(rows)
    return {
        "rows": len(rows),
        "torn": torn,
        "restarts": restarts,
        "metrics": {k: reference.summarize(v, points) for k, v in series.items() if v},
    }


def correctness(grader, gen, reference, rng):
    cases = list(gen.handmade())
    for index in range(RANDOM_CASES):
        rows = rng.choice([3, 20, 200, 200, 1000])
        cases.append((f"random-{index}", gen.small(rng, rows), rng.choice([3, 4, 10, 50, 333])))
    cases.append(("random-large", gen.small(rng, 30_000), 700))
    rng.shuffle(cases)

    def check(case):
        index, (name, data, points) = case
        path = grader.private / f"case-{index}"
        path.write_bytes(data)
        want = expected(reference, path, points)
        run = grader.compact(path, points, 5)
        if "error" in run:
            return f"{name}: {run['error']}"
        return None if same(run["output"], want) else f"{name}: wrong output"

    failures, numbered = [], list(enumerate(cases))
    with ThreadPoolExecutor(2) as pool:  # Nothing is timed here.
        for start in range(0, len(numbered), 8):
            failures += filter(None, pool.map(check, numbered[start : start + 8]))
            if len(failures) >= 5:
                break
    return failures


def race(grader, seed, began):
    """Alternate original and candidate, on inputs neither has seen."""
    def generate(index):
        path = grader.private / f"stream-{index}"
        code = (
            "import importlib.util as u, random, sys\n"
            "s = u.spec_from_file_location('gen', sys.argv[1]); g = u.module_from_spec(s)\n"
            "s.loader.exec_module(g)\n"
            "g.stream(random.Random(sys.argv[2]), sys.argv[3], int(sys.argv[4]))\n"
        )
        subprocess.run(
            [*PYTHON, "-c", code, TESTS / "gen.py", f"{seed}-{index}", path, str(ROWS)],
            check=True,
        )
        return path

    slow, fast, cpu, failures = [], [], [], []
    rss = original_rss = 0.0
    original = [*PYTHON, str(TESTS / "reference.py")]
    for index in range(PAIRS):
        pair_began = time.monotonic()
        path = generate(index)
        base = grader.compact(path, POINTS, 20, command=original)
        if "error" in base:
            raise RuntimeError(f"baseline: {base['error']}")
        run = grader.compact(path, POINTS, max(2.0, base["wall"] * 2.5))
        slow.append(base["wall"])
        fast.append(run["wall"])
        cpu.append(run["cpu"])
        rss = max(rss, run["rss"])
        original_rss = max(original_rss, base["rss"])
        if run["timed_out"]:
            failures.append(f"stream-{index}: timed out")  # A speed failure as well.
        elif "error" in run:
            failures.append(f"stream-{index}: {run['error']}")
        elif not same(run["output"], base["output"]):
            failures.append(f"stream-{index}: wrong output")
        if slow[0] / fast[0] < MIN_SPEEDUP / 4:
            break  # Hopeless. Skip the remaining slow runs.
        now = time.monotonic()
        if now - began + 1.2 * (now - pair_began) > BUDGET_SEC:
            break  # A slow host gets fewer pairs rather than a verifier timeout.
    return failures, {
        "speedup": statistics.median(a / b for a, b in zip(slow, fast)),
        "peak_rss_mib": rss,
        "candidate_sec": statistics.median(fast),
        "candidate_cpu_sec": statistics.median(cpu),
        "timed_pairs": float(len(slow)),
        "baseline_sec": statistics.median(slow),
        "baseline_peak_rss_mib": original_rss,
    }


def grade(workspace):
    began = time.monotonic()
    gen, reference = load_module("gen"), load_module("reference")
    seed = os.urandom(16).hex()
    metrics = {"correctness": 0.0, "speedup": 0.0}
    failures = []
    with tempfile.TemporaryDirectory(prefix="compactor-", ignore_cleanup_errors=True) as root:
        try:
            grader = Grader(Path(root), workspace)
            metrics["candidate_unprivileged"] = float(grader.uid >= 0)
            grader.build()
            failures = correctness(grader, gen, reference, random.Random(seed))
            wrong, measured = race(grader, seed, began)
            failures += wrong
            metrics.update(measured)
        except (Failure, shutil.Error, OSError) as error:
            failures.append(str(error))
    metrics["correctness"] = float(not failures)
    rss = metrics.get("peak_rss_mib")
    gates = {
        "correctness": {
            "passed": not failures, "value": metrics["correctness"], "threshold": 1.0,
        },
        "speedup": {
            "passed": metrics["speedup"] >= MIN_SPEEDUP,
            "value": metrics["speedup"], "threshold": MIN_SPEEDUP, "unit": "x",
        },
        "peak_rss_mib": {
            "passed": rss is not None and 0 < rss < MAX_RSS_MIB,
            "value": rss, "threshold": MAX_RSS_MIB, "unit": "MiB",
        },
    }
    if failures:
        gates["correctness"]["message"] = "; ".join(failures)[:1000]
    passed = all(gate["passed"] for gate in gates.values())
    assert all(math.isfinite(value) for value in metrics.values())
    return {
        "reward": int(passed),
        "passed": passed,
        "gates": gates,
        "metrics": metrics,
        "grader_kind": "script",
        "notes": f"seed {seed}",
    }


def main():
    workspace, report = map(Path, sys.argv[1:])
    result = grade(workspace)
    partial = report.with_name(f".{report.name}.{os.getpid()}")
    partial.write_text(json.dumps(result, indent=2) + "\n")
    os.replace(partial, report)
    print(json.dumps(result, indent=2))


main()
