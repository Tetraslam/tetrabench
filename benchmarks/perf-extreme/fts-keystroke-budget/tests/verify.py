"""Drives the submission from outside its process, then writes reward.json."""

import gc
import json
import os
import random
import secrets
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE / "legacy")]

from generate import generate  # noqa: E402
from model import Model, Script  # noqa: E402

MESSAGES = 100_000
ROUNDS, ROUND_KEYS = 5, 250
# Cap total read time independently of the best-round latency gate.
ROUND_BUDGET_S = 1.5
NOBODY = 65534
PERF = {
    "keystroke_p99_ms": ("lt", 3.0, "ms"),
    "max_round_read_s": ("lte", ROUND_BUDGET_S, "s"),
    "speedup": ("gte", 25.0, "x"),
    "write_p95_ms": ("lte", 50.0, "ms"),
    "upgrade_s": ("lte", 12.0, "s"),
    "reopen_ms": ("lte", 1000.0, "ms"),
}


class Failure(Exception):
    def __init__(self, gate, message):
        super().__init__(message)
        self.gate = gate


class Worker:
    live = []

    def __init__(self, code, drop):
        options = {"user": NOBODY, "group": NOBODY, "extra_groups": []} if drop else {}
        self.process = subprocess.Popen(
            [sys.executable, "-I", "-S", "-B", "-c", (HERE / "worker.py").read_text(), str(code)],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            cwd=code, start_new_session=True, bufsize=0,
            env={"PATH": "/usr/bin:/bin", "TMPDIR": str(code)}, **options,
        )
        Worker.live.append(self)
        self.poll = select.poll()
        self.poll.register(self.process.stdout, select.POLLIN)
        self.receive(10, "import")

    def receive(self, timeout, what):
        chunks = []
        deadline = time.monotonic() + timeout
        while not chunks or not chunks[-1].endswith(b"\n"):
            left = deadline - time.monotonic()
            if left <= 0 or not self.poll.poll(left * 1000):
                raise Failure("exact", f"{what} got no reply within {timeout:g} s")
            chunk = os.read(self.process.stdout.fileno(), 1 << 20)
            if not chunk:
                raise Failure("exact", f"the mailbox process exited during {what}")
            chunks.append(chunk)
        return b"".join(chunks)

    def call(self, name, args, timeout=5.0):
        """Returns (seconds, raw reply). Only the round trip is on the clock."""
        request = json.dumps([name, args]).encode() + b"\n"
        start = time.perf_counter()
        try:
            self.process.stdin.write(request)
        except BrokenPipeError:
            raise Failure("exact", "the mailbox process exited") from None
        reply = self.receive(timeout, name)
        return time.perf_counter() - start, reply

    def kill(self):
        try:
            os.killpg(self.process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        self.process.wait()


def check(name, args, expected, reply, gate="exact"):
    try:
        status, answer = json.loads(reply)
    except ValueError:
        raise Failure(gate, f"{name} sent an unreadable reply") from None
    if status != "ok":
        raise Failure(gate, f"{name}{tuple(args)!r:.200} raised {answer!s:.200}")
    # Compare serialized forms so True is not accepted for 1.
    if json.dumps(answer, sort_keys=True) == json.dumps(expected, sort_keys=True):
        return
    part = ""
    if name == "keystroke" and isinstance(answer, dict):
        part = next((f" in `{k}`" for k in expected if answer.get(k) != expected[k]), "")
    raise Failure(gate, f"wrong answer{part} for {name}{tuple(args)!r:.200}")


def play(ops, reader, writer, budget=None):
    """Runs back to back, then checks, so no idle time is given away between requests."""
    replies, reads, writes, spent = [], [], [], 0.0
    for name, args, _ in ops:
        read = name == "keystroke"
        seconds, reply = (reader if read else writer).call(name, args)
        (reads if read else writes).append(seconds * 1000)
        replies.append(reply)
        if read:
            spent += seconds
        if budget and spent > budget:
            break
    for (name, args, expected), reply in zip(ops, replies):
        check(name, args, expected, reply)
    return reads, writes, len(replies) == len(ops)


def settle(directory):
    """Flush what setup wrote, so its writeback is not charged to the next measurement."""
    for path in directory.iterdir():
        with open(path, "rb") as file:
            os.fsync(file.fileno())


def percentile(values, fraction):
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, int(len(ordered) * fraction))]


def open_box(worker, path, timeout, gate="exact"):
    seconds, reply = worker.call("open", [str(path)], timeout)
    check("open", [path.name], None, reply, gate)
    return seconds


def verify(workspace, scratch, metrics):
    rng = random.Random(secrets.randbits(128))
    drop = os.geteuid() == 0
    if drop:
        try:
            subprocess.run(["/bin/true"], user=NOBODY, group=NOBODY, extra_groups=[], check=True)
        except (OSError, ValueError, subprocess.SubprocessError):
            drop = False  # A user namespace with a single id mapped.
    os.chmod(scratch, 0o711)
    code, data, private = scratch / "code", scratch / "data", scratch / "private"
    shutil.copytree(workspace, code, ignore=shutil.ignore_patterns("*.db*", ".git", "__pycache__"))
    data.mkdir()
    private.mkdir(mode=0o700)

    def give(path):
        if drop:
            os.chown(path, NOBODY, NOBODY)

    give(code)
    give(data)

    # Small mailboxes first: one legacy, one that does not exist yet.
    for size in (1500, 0):
        path = data / f"small-{size}.db"
        source = generate(private / path.name, rng.getrandbits(64), size)
        rows = mailbox_rows(private / path.name)
        if size:
            shutil.copyfile(private / path.name, path)
            give(path)
        model = Model(rows)
        script = Script(rng, model, source)
        ops = [script.write() for _ in range(5)] + script.session(300)
        ops += [script.key("e", None, n) for n in (1, 7, 60)]
        writer, reader = Worker(code, drop), Worker(code, drop)
        open_box(writer, path, 10)
        open_box(reader, path, 10)
        play(ops, reader, writer)
        writer.kill()
        reader.kill()

    legacy, path = private / "legacy.db", data / "mail.db"
    source = generate(legacy, rng.getrandbits(64), MESSAGES)
    model = Model(mailbox_rows(legacy))
    script = Script(rng, model, source)
    shutil.copyfile(legacy, path)
    give(path)

    writer = Worker(code, drop)
    metrics["upgrade_s"] = open_box(writer, path, 20)
    reader = Worker(code, drop)
    open_box(reader, path, 20)
    baseline = Worker(HERE / "legacy", False)
    open_box(baseline, legacy, 10)
    settle(private)
    settle(data)

    gc.collect()
    gc.disable()
    # Same machine, same moment, same queries, same data.
    paired = rng.sample(script_keys(script, 250), 15)
    slow, fast = [], []
    for name, args, expected in paired:
        for worker, times in ((baseline, slow), (reader, fast)):
            seconds, reply = worker.call(name, args, 10)
            check(name, args, expected, reply)
            times.append(seconds * 1000)
    baseline.kill()
    metrics["baseline_p50_ms"] = percentile(slow, 0.5)
    metrics["speedup"] = percentile(slow, 0.5) / percentile(fast, 0.5)

    tails, middles, all_writes, budgets = [], [], [], []
    for _ in range(ROUNDS):
        ops = script.session(ROUND_KEYS)
        reads, writes, finished = play(ops, reader, writer, ROUND_BUDGET_S)
        all_writes += writes
        budgets.append(sum(reads) / 1000)
        tails.append(percentile(reads, 0.99))
        middles.append(percentile(reads, 0.5))
        if not finished:
            # The model has moved past the database; nothing later can be compared.
            break
    # The quietest round: a busy host can only slow a round down.
    metrics["keystroke_p99_ms"] = min(tails)
    metrics["keystroke_p50_ms"] = min(middles)
    metrics["max_round_read_s"] = max(budgets)
    if all_writes:
        metrics["write_p95_ms"] = percentile(all_writes, 0.95)

    # Acknowledged writes survive losing both processes.
    if finished:
        last = [script.write() for _ in range(5)]
        play(last, reader, writer)
    writer.kill()
    reader.kill()
    settle(data)
    reader = Worker(code, drop)
    metrics["reopen_ms"] = 1000 * open_box(reader, path, 20, "durable")
    if finished:
        for name, args, expected in script_keys(script, 60):
            check(name, args, expected, reader.call(name, args)[1], "durable")


def script_keys(script, count):
    keys = []
    while len(keys) < count:
        keys += [script.key(query, mailbox) for query, mailbox in script.typing()]
    return keys


def mailbox_rows(path):
    import sqlite3

    db = sqlite3.connect(path)
    try:
        return db.execute(
            "SELECT thread_id, mailbox, sender, subject, body, date, unread, search_text"
            " FROM messages ORDER BY id"
        ).fetchall()
    finally:
        db.close()


def scratch_root():
    """Memory-backed when it fits, so another process's disk traffic is not on the clock."""
    shm = Path("/dev/shm")
    try:
        if os.access(shm, os.W_OK) and shutil.disk_usage(shm).free > 1 << 30:
            return str(shm)
    except OSError:
        pass
    return None


def main():
    workspace, reward = Path(sys.argv[1]), Path(sys.argv[2])
    metrics, failure = {}, None
    with tempfile.TemporaryDirectory(
        prefix="keystroke-", dir=scratch_root(), ignore_cleanup_errors=True
    ) as scratch:
        try:
            verify(workspace, Path(scratch), metrics)
        except Failure as caught:
            failure = caught
        except Exception as error:  # A verifier fault must never score.
            failure = Failure("exact", f"verifier error: {type(error).__name__}: {error}")
        finally:
            for worker in Worker.live:
                worker.kill()

    gates = {
        gate: {"passed": failure is None or failure.gate != gate} for gate in ("exact", "durable")
    }
    if failure:
        gates[failure.gate]["message"] = str(failure)
        if failure.gate == "exact":
            gates["durable"] = {"passed": False, "message": "not reached"}
    for name, (op, threshold, unit) in PERF.items():
        value = metrics.get(name)
        passed = value is not None and {
            "lt": value < threshold, "lte": value <= threshold, "gte": value >= threshold,
        }[op]
        gates[name] = {"passed": passed, "value": value, "threshold": threshold, "unit": unit}
    passed = all(gate["passed"] for gate in gates.values())
    result = {
        "reward": int(passed),
        "passed": passed,
        "gates": gates,
        "metrics": metrics,
        "grader_kind": "script",
        "deterministic": False,
        "notes": str(failure) if failure else None,
    }
    partial = reward.with_suffix(".tmp")
    partial.write_text(json.dumps(result, indent=2) + "\n")
    os.replace(partial, reward)


if __name__ == "__main__":
    main()
