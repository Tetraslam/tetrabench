"""Build router.c against trusted sources, check it, then race it against the baseline."""

import json
import os
import re
import secrets
import selectors
import signal
import stat
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).resolve().parent
DEADLINE = time.monotonic() + 26
CPUS = 4  # the same parallelism on every host

# Mirrors [perf_gates] in task.toml.
PERF_GATES = {
    "events_per_sec": (">=", 1_000_000, "events/s"),
    "speedup": (">=", 10, "x"),
    "setup_ms": ("<=", 500, "ms"),
    "p50_latency_us": ("<=", 300, "us"),
    "p99_latency_us": ("<=", 5_000, "us"),
    "idle_cpu_pct": ("<=", 2, "%"),
    "rss_growth_mb": ("<=", 16, "MiB"),
}
CHECKS = {"matching": 6, "backpressure": 8, "stress": 10, "close": 8, "memory": 10, "idle": 6}

API = [f"router_{x}" for x in "create destroy subscribe unsubscribe publish recv close".split()]
# The router shares a process with the driver, so it may not reach the clock,
# files, signals or raw system calls.
ALLOWED = re.compile(
    r"platform_(wait|wake)|(pthread|sem|mtx|cnd|thrd|tss)_\w+|call_once"
    r"|malloc|calloc|realloc|free|aligned_alloc|posix_memalign|reallocarray"
    r"|(__)?(mem|str|stp)\w+|sched_yield|usleep|nanosleep|clock_nanosleep|qsort|bsearch"
    r"|abort|__assert_fail|__stack_chk_fail|__errno_location|_GLOBAL_OFFSET_TABLE_"
    r"|__tls_get_addr|__aarch64_\w+|__popcountdi2|__(u?div|u?mod)ti3|__cpu_model"
)
DENIED = re.compile(
    r"pthread_(kill|cancel|sigmask|sigqueue|atfork|getattr_np|getcpuclockid|exit"
    r"|(?:attr_)?set(?:affinity|sched|inheritsched|prio)\w*)|thrd_exit"
)


class Rejected(Exception):
    pass


def tool(*args, cwd):
    done = subprocess.run(args, cwd=cwd, capture_output=True, text=True, errors="replace", timeout=20)
    if done.returncode:
        raise Rejected(f"{args[0]} failed: {done.stderr.strip()[-1500:]}")
    return done.stdout


def read_submission(workspace):
    path = Path(workspace) / "router.c"
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError as error:
        raise Rejected(f"cannot read router.c: {error.strerror}") from None
    with os.fdopen(fd, "rb") as file:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            raise Rejected("router.c is not a regular file")
        source = file.read(1_000_001)
    if len(source) > 1_000_000:
        raise Rejected("router.c is larger than 1 MB")
    return source


def compile_c(source, output, tmp):
    tool("gcc", "-std=gnu17", "-O2", "-pthread", "-fno-lto", f"-I{HERE}", "-c", source, "-o", output, cwd=tmp)


def build(source, name, tmp):
    """Compile one router and audit its object file."""
    (tmp / f"{name}.c").write_bytes(source)
    compile_c(f"{name}.c", f"{name}.o", tmp)
    for line in tool("nm", "-u", f"{name}.o", cwd=tmp).splitlines():
        symbol = line.split()[-1]
        if not ALLOWED.fullmatch(symbol) or DENIED.fullmatch(symbol):
            raise Rejected(f"router.c uses `{symbol}`, which is not allowed")
    sections = tool("objdump", "-h", f"{name}.o", cwd=tmp)
    if re.search(r"\.(preinit_array|init_array|fini_array|ctors|dtors|init|fini)\b", sections):
        raise Rejected("router.c may not run code before or after main")
    if re.search(r"\t(syscall|sysenter|svc|int +\$0x80)\b", tool("objdump", "-d", f"{name}.o", cwd=tmp)):
        raise Rejected("router.c may not make raw system calls")
    # Anything else it defines becomes local, so it cannot replace libc for the driver.
    keep = [f"--keep-global-symbol={symbol}" for symbol in API]
    tool("objcopy", *keep, f"{name}.o", f"{name}.local.o", cwd=tmp)


class Driver:
    """A driver process whose output lines are timestamped by this one."""

    def __init__(self, binary, mode, seed):
        self.process = subprocess.Popen(
            [binary, mode, seed], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, env={}, start_new_session=True,
        )
        self.selector = selectors.DefaultSelector()
        self.selector.register(self.process.stdout, selectors.EVENT_READ)
        self.buffer = b""

    def __enter__(self):
        return self

    def __exit__(self, *_):
        try:
            os.killpg(self.process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        self.process.wait()

    def line(self, limit):
        end = min(time.monotonic() + limit, DEADLINE)
        while b"\n" not in self.buffer:
            if not self.selector.select(max(0, end - time.monotonic())):
                raise Rejected("timed out (deadlock, lost wakeup, or far too slow)")
            chunk = os.read(self.process.stdout.fileno(), 65536)
            if not chunk:
                raise Rejected(f"driver died with status {self.process.wait()}")
            self.buffer += chunk
        line, self.buffer = self.buffer.split(b"\n", 1)
        text = line.decode(errors="replace")
        if text.startswith("FAIL "):
            raise Rejected(text[5:])
        return text

    def expect(self, word, limit):
        found, *values = self.line(limit).split()
        if found != word:
            raise Rejected(f"driver printed {found!r}, expected {word}")
        return [float(value) for value in values]

    def round(self, command, limit):
        self.process.stdin.write(command)
        self.process.stdin.flush()
        self.expect("START", limit)
        start = time.monotonic()
        self.expect("STOP", limit)
        elapsed = time.monotonic() - start
        return elapsed, self.expect("RESULT", limit)


def check(binary, mode, limit, metrics):
    with Driver(binary, mode, secrets.token_hex(8)) as driver:
        while (text := driver.line(limit)) != "OK":
            _, name, value = text.split()
            metrics[name] = float(value)


def race(candidate, baseline, metrics):
    seed = secrets.token_hex(8)
    events = 100_000
    with Driver(baseline, "bench", seed) as slow, Driver(candidate, "bench", seed) as fast:
        # Both finish preparing before anything is timed, and an idle driver only
        # blocks on stdin. Noise only ever adds time, so each side keeps its best.
        metrics["deliveries"] = slow.expect("READY", 20)[0]
        fast.expect("READY", 20)

        def throughput(driver, limit):
            elapsed, (inside, setup) = driver.round(b"T", limit)
            return max(elapsed, inside), setup

        ours, theirs, setups, p50, p99 = [], [], [], [], []
        for index in range(6):
            if index == 0 or (index == 3 and theirs[0] < 3):
                theirs.append(throughput(slow, 12)[0])
            if sum(ours) < 1:
                seconds, setup = throughput(fast, 12)
                ours.append(seconds)
                setups.append(setup)
        started = time.monotonic()
        while len(p99) < 3 and (not p99 or time.monotonic() - started < 3):
            _, (median, tail) = fast.round(b"L", 12)
            p50.append(median)
            p99.append(tail)
    metrics["baseline_events_per_sec"] = events / min(theirs)
    metrics["events_per_sec"] = events / min(ours)
    metrics["speedup"] = min(theirs) / min(ours)
    metrics["setup_ms"] = min(setups)
    metrics["p50_latency_us"] = min(p50)
    metrics["p99_latency_us"] = min(p99)


def grade(workspace, tmp):
    gates, metrics, notes = {}, {}, None

    def attempt(gate, action):
        nonlocal notes
        started = time.monotonic()
        try:
            action()
            gates[gate] = {"passed": True}
        except Rejected as error:
            gates[gate] = {"passed": False, "message": str(error)}
            notes = notes or f"{gate}: {error}"
        print(f"{gate}: {gates[gate]} ({time.monotonic() - started:.2f}s)", flush=True)
        return gates[gate]["passed"]

    def compile_both():
        routers = {"candidate": read_submission(workspace), "baseline": (HERE / "baseline.c").read_bytes()}
        trusted = ["driver", "platform"]
        with ThreadPoolExecutor() as pool:
            jobs = [pool.submit(build, source, name, tmp) for name, source in routers.items()]
            jobs += [pool.submit(compile_c, str(HERE / f"{name}.c"), f"{name}.o", tmp) for name in trusted]
            for job in jobs:
                job.result()
        for name in routers:
            tool("gcc", "-pthread", "driver.o", "platform.o", f"{name}.local.o", "-o", name, cwd=tmp)

    correct = attempt("build", compile_both)
    for mode, limit in CHECKS.items():
        if not correct:
            break
        correct = attempt(mode, lambda: check(tmp / "candidate", mode, limit, metrics))
    if correct:
        attempt("benchmark", lambda: race(tmp / "candidate", tmp / "baseline", metrics))
    for name, (op, threshold, unit) in PERF_GATES.items():
        value = metrics.get(name)
        passed = value is not None and (value >= threshold if op == ">=" else value <= threshold)
        gates[name] = {"passed": passed, "value": value, "threshold": threshold, "unit": unit}
        if value is None:
            gates[name]["message"] = "not measured"
        elif not passed:
            notes = notes or f"{name} is {value:.6g}, needs {op} {threshold}"
    passed = all(gate["passed"] for gate in gates.values())
    result = {"reward": int(passed), "passed": passed, "gates": gates, "metrics": metrics, "grader_kind": "script"}
    return result | ({"notes": notes} if notes else {})


def main():
    workspace, output = sys.argv[1], Path(sys.argv[2])
    started = time.monotonic()
    allowed = sorted(os.sched_getaffinity(0))
    start = secrets.randbelow((len(allowed) - 1) // CPUS + 1) * CPUS
    os.sched_setaffinity(0, allowed[min(start, max(0, len(allowed) - CPUS)):][:CPUS])
    with tempfile.TemporaryDirectory(prefix="router-") as tmp:
        result = grade(workspace, Path(tmp))
    result["metrics"]["verifier_seconds"] = time.monotonic() - started
    partial = output.with_suffix(".tmp")
    partial.write_text(json.dumps(result, indent=2) + "\n")
    partial.replace(output)
    print(json.dumps(result["metrics"], indent=2))


if __name__ == "__main__":
    main()
