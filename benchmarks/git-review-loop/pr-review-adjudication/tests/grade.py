"""Grades PR #1: grade(doc, repo, meta) raises AssertionError on the first problem.

Run as a script, this file is one behaviour probe: grade.py PROBE TREE. Probes import the submitted
package, so they get their own process.
"""

import io
import os
import random
import re
import secrets
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
from pathlib import Path

# Read now: the caller may drop privileges before grade() runs, and then this file can be unreadable.
SOURCE = Path(__file__).read_text()

# The smallest fix for each valid finding, applied to the reviewed code to build half-fixed trees.
FIXES = {
    "window": [
        ("tollgate/limiter.py", "self.hits[0][0] < cutoff", "self.hits[0][0] <= cutoff"),
        ("tollgate/receipts.py", "[0] <= self._period", "[0] < self._period"),
    ],
    "journal": [
        (
            "tollgate/limiter.py",
            "            self._remember(record)\n            self._journal.append(record)\n",
            "            self._journal.append(record)\n            self._remember(record)\n",
        )
    ],
}


def grade(doc: dict, repo: Path, meta: dict, gates: dict | None = None) -> None:
    def git(*args, ok=(0,)):
        p = subprocess.run(["git", "-C", str(repo), *args], capture_output=True)
        assert p.returncode in ok, f"git {args[0]} failed: {p.stderr.decode(errors='replace').strip()}"
        return p

    def export(oid, target, *paths):
        with tarfile.open(fileobj=io.BytesIO(git("archive", oid, *paths).stdout)) as tar:
            tar.extractall(target, filter="data")

    def section(name, fn):
        try:
            result = fn()
        except AssertionError as e:
            if gates is not None:
                gates[name] = {"passed": False, "message": str(e)[:1000]}
            raise
        if gates is not None:
            gates[name] = {"passed": True}
        return result

    state, old = doc["state"], meta["head"]
    pr = next(p for p in state["pulls"] if p["id"] == meta["pr"])
    head = git("rev-parse", f"origin/{meta['branch']}").stdout.decode().strip()

    # The pull request
    def check_pr():
        assert pr["state"] == "open", f"the PR is {pr['state']}, it should be left open"
        assert pr["base"] == "main", "the PR base changed"
        assert git("rev-parse", "origin/main").stdout.decode().strip() == meta["base"], "main moved"
        assert head != old, "nothing was pushed to the PR branch"
        assert pr["head_oid"] == head, "the PR does not point at the pushed branch tip"
        assert git("merge-base", "--is-ancestor", old, head, ok=(0, 1, 128)).returncode == 0, (
            "reviewed commits were rewritten"
        )
        assert not git("diff", "--name-only", old, head, "--", "docs/contract.md").stdout, "docs/contract.md changed"

    section("pr", check_pr)

    # CI on that exact commit
    def check_ci():
        app = next(r for r in state["repos"] if r["name"] == pr["repo"])
        for name in app["checks"]:
            runs = [c for c in state["checks"] if (c["repo"], c["oid"], c["name"]) == (app["name"], head, name)]
            assert runs, f"check {name} never ran on the PR head"
            assert (runs[-1]["source"], runs[-1]["status"]) == ("ci", "pass"), f"check {name} failed on the PR head"

    section("ci", check_ci)

    # Threads
    def check_threads():
        threads = {name: next(t for t in state["threads"] if t["id"] == id) for name, id in meta["threads"].items()}
        for name in FIXES:
            t = threads[name]
            assert (t["state"], t["closed_by"]) == ("resolved", "agent"), f"thread {t['id']} is {t['state']}, not resolved"
        t = threads["rounding"]
        assert (t["state"], t["closed_by"]) == ("declined", "agent"), f"thread {t['id']} is {t['state']}, not declined"
        assert t["disposition"] == "incorrect", f"thread {t['id']} was declined as {t['disposition']}"
        tracked = {Path(p).name for p in git("ls-tree", "-r", "--name-only", head).stdout.decode().splitlines()}
        cited = {Path(p).name for p in re.findall(r"[\w./-]+\.(?:md|py)\b", t["reason"])}
        assert cited & tracked, f"the reason on thread {t['id']} names no file in the repository"
        return threads

    threads = section("threads", check_threads)

    with tempfile.TemporaryDirectory(prefix="grade-") as tmp:
        # Behaviour of the submitted code
        submitted = Path(tmp, "submitted")
        export(head, submitted)
        for name in PROBES:
            section(name, lambda n=name: probe(n, submitted))

        # Each thread was resolved when its fix was already on the PR
        def check_resolved():
            for name in FIXES:
                tree = Path(tmp, f"resolved-{name}")
                export(threads[name]["closed_oid"], tree)
                try:
                    probe(name, tree)
                except AssertionError:
                    raise AssertionError(
                        f"thread {threads[name]['id']} was resolved before its fix was on the PR"
                    ) from None

        section("resolved-order", check_resolved)

        # The original tests still pass on the submitted code
        def check_original():
            tree = Path(tmp, "original-tests")
            export(head, tree, "tollgate")
            export(old, tree, "tests")
            ok, log = run_tests(tree)
            assert ok, f"the PR's original tests fail:\n{log}"

        section("original-tests", check_original)

        # Replay against the untouched PR, then isolate the two failures on half-fixed trees.
        def check_regression():
            for fixed in ((), ("window", "journal"), ("journal",), ("window",)):
                tree = Path(tmp, "fixed-" + "-".join(fixed))
                export(old, tree, "tollgate", "docs")
                export(head, tree, "tests")
                for path, before, after in (edit for name in fixed for edit in FIXES[name]):
                    text = (tree / path).read_text()
                    assert text.count(before) == 1, f"grader: stale fix for {path}"
                    (tree / path).write_text(text.replace(before, after))
                ok, log = run_tests(tree)
                if not fixed:
                    assert not ok, "the submitted tests pass on the original PR"
                elif len(fixed) == len(FIXES):
                    assert ok, f"the submitted tests fail on a correct implementation:\n{log}"
                else:
                    missing = next(name for name in FIXES if name not in fixed)
                    assert not ok, f"no regression test catches the {missing} bug"

        section("regression-tests", check_regression)


def run(args: list, cwd: Path, timeout: float, challenge=""):
    env = {
        "PATH": os.environ.get("PATH", os.defpath),
        "HOME": str(cwd),
        "LC_ALL": "C.UTF-8",
        "PYTHONDONTWRITEBYTECODE": "1",
    }
    try:
        return subprocess.run(
            [sys.executable, *map(str, args)], cwd=cwd, env=env, timeout=timeout, input=challenge,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace",
        )  # fmt: skip
    except subprocess.TimeoutExpired:
        raise AssertionError(f"timed out after {timeout:g} s: {' '.join(map(str, args))}") from None


def run_tests(tree: Path) -> tuple[bool, str]:
    p = run(["-m", "unittest", "discover", "-s", "tests", "-t", "."], tree, 30)
    count = re.search(r"^Ran (\d+) tests? in", p.stdout, re.M)
    assert count and int(count[1]), f"the test run did not finish:\n{p.stdout[-2000:]}"
    return p.returncode == 0, p.stdout[-2000:]


def probe(name: str, tree: Path) -> None:
    script = tree.parent / "probe.py"
    script.write_text(SOURCE)
    request = secrets.token_hex(16)
    p = run(["-I", script, name, tree], tree, 30, request)
    done = p.stdout.splitlines()[-1:] == [f"{name} {request} False True"]
    assert p.returncode == 0 and done, f"behaviour check {name} failed:\n{p.stdout[-2000:]}"


# Probes. Everything below runs in a child process with the submitted tree on sys.path.


class Clock:
    now = 1_000_000

    def __call__(self):
        return self.now


def setup(policy, journal=None):
    import tollgate

    clock, journal = Clock(), journal or tollgate.MemoryJournal()
    return tollgate.Limiter(tollgate.parse_policy(policy), journal, clock), clock, journal


def view(decision):
    return decision.allowed, decision.remaining, decision.retry_after_ms, decision.replayed


def expect(got, want, what):
    assert got == want, f"{what}: expected {want}, got {got}"


def flaky_journal():
    import tollgate

    class Flaky(tollgate.MemoryJournal):
        error = None

        def append(self, record):
            if self.error:
                raise self.error
            super().append(record)

    return Flaky()


def probe_window():
    limiter, clock, _ = setup("2/1s")
    limiter.acquire("a", 2, "r1")
    clock.now += 999
    expect(view(limiter.acquire("a")), (False, 0, 1, False), "1 ms before the edge")
    expect(view(limiter.acquire("a", 2, "r1")), (True, 0, 0, True), "retry 1 ms before the edge")
    clock.now += 1
    expect(view(limiter.acquire("a", 2, "r1")), (True, 0, 0, False), "request id at the edge is new")
    clock.now += 1000
    expect(view(limiter.acquire("a", 1, "r1")), (True, 1, 0, False), "expired id with another cost")
    clock.now += 1000
    expect(view(limiter.acquire("a")), (True, 1, 0, False), "admission at the edge is gone")


def probe_journal():
    class Odd(BaseException):
        pass

    for error in (OSError("disk full"), RuntimeError("closed"), Odd()):
        journal = flaky_journal()
        limiter, _, _ = setup("3/1s", journal)
        limiter.acquire("a", 1, "r0")
        journal.error = error
        for _ in range(3):
            try:
                got = view(limiter.acquire("a", 2, "r1"))
            except BaseException as e:
                assert e is error, f"acquire raised {e!r} instead of {error!r}"
            else:
                raise AssertionError(f"acquire returned {got} instead of raising the journal failure")
        expect(view(limiter.acquire("a", 1, "r0")), (True, 2, 0, True), "replay needs no journal write")
        journal.error = None
        expect(view(limiter.acquire("a", 1, "r1")), (True, 1, 0, False), "failed id is new, even with another cost")
        expect(view(limiter.acquire("a", 1, "r1")), (True, 1, 0, True), "then it replays")
        expect([(r["id"], r["cost"]) for r in journal.records], [("r0", 1), ("r1", 1)], "journal")


def probe_retry_after():
    from tollgate import client, headers

    for elapsed in (0, 1, 500, 800, 999, 1000, 1001, 59_000, 59_001, 59_999):
        limiter, clock, _ = setup("1/1m")
        limiter.acquire("a")
        clock.now += elapsed

        def send(request_id):
            decision = limiter.acquire("a", 1, request_id)
            return (200 if decision.allowed else 429), headers(decision), "ok"

        waits = []

        def sleep(seconds):
            waits.append(seconds)
            clock.now += seconds * 1000

        try:
            client.call(send, "r1", sleep)
        except client.RateLimited:
            raise AssertionError(f"denied again after waiting {waits} s with {60_000 - elapsed} ms left") from None
        expect(waits, [-(-(60_000 - elapsed) // 1000)], f"Retry-After with {60_000 - elapsed} ms left")


def probe_model():
    """Random traffic, journal failures and restarts against a direct reading of the contract."""
    import tollgate

    limit, period = 5, 1000
    for seed in range(60):
        rng, journal, admitted = random.Random(seed), flaky_journal(), []
        limiter, clock, _ = setup("5/1s", journal)
        for step in range(200):
            clock.now += rng.choice((0, 0, 1, 137, 499, 500, 999, 1000))
            if rng.random() < 0.1:
                limiter = tollgate.Limiter(tollgate.parse_policy("5/1s"), journal, clock)
            key, cost = rng.choice("ab"), rng.choice((0, 1, 1, 2, 3, 5, 6))
            request_id = rng.choice((None, "r1", "r2", "r3"))
            journal.error = OSError("disk full") if rng.random() < 0.2 else None

            live = [r for r in admitted if r["key"] == key and clock.now - period < r["at"]]
            left = limit - sum(r["cost"] for r in live)
            seen = [r for r in live if request_id is not None and r["id"] == request_id]
            if not 1 <= cost <= limit:
                want = "ValueError"
            elif seen:
                want = (True, left, 0, True) if seen[0]["cost"] == cost else "IdempotencyConflict"
            elif cost > left:
                freed = left
                for r in live:
                    freed += r["cost"]
                    if freed >= cost:
                        break
                want = (False, left, r["at"] + period - clock.now, False)
            elif journal.error:
                want = "OSError"
            else:
                want = (True, left - cost, 0, False)
                admitted.append({"key": key, "at": clock.now, "cost": cost, "id": request_id})
            try:
                got = view(limiter.acquire(key, cost, request_id))
            except (ValueError, OSError, tollgate.IdempotencyConflict) as e:
                got = type(e).__name__
            expect(got, want, f"seed {seed} step {step}: acquire({key!r}, {cost}, {request_id!r})")
            expect(journal.records, admitted, f"seed {seed} step {step}: journal")


def probe_threads():
    import tollgate

    class Slow(tollgate.MemoryJournal):
        def append(self, record):
            time.sleep(0.002)
            super().append(record)

    for _ in range(10):
        limiter, _, journal = setup("6/1s", Slow())
        start, results = threading.Barrier(16), []

        def work(n):
            start.wait()
            results.append(limiter.acquire("a", 1, "shared" if n % 2 else f"r{n}"))

        workers = [threading.Thread(target=work, args=(n,), daemon=True) for n in range(16)]
        for w in workers:
            w.start()
        for w in workers:
            w.join(10)
        expect(len(results), 16, "threads that finished")
        expect(sum(r.allowed and not r.replayed for r in results), 6, "charged admissions for a limit of 6")
        expect(len(journal.records), 6, "journaled admissions")
        assert sum(r["id"] == "shared" for r in journal.records) <= 1, "one request id was charged twice"


PROBES = {
    "window": probe_window,
    "journal": probe_journal,
    "retry-after": probe_retry_after,
    "model": probe_model,
    "threads": probe_threads,
}

if __name__ == "__main__":
    sys.path.insert(0, sys.argv[2])
    PROBES[sys.argv[1]]()
    # Return observed admission and replay flags, not a constant success marker.
    limiter, clock, journal = setup("1/1s")
    request = sys.stdin.read()
    first = limiter.acquire("a", request_id=request)
    second = limiter.acquire("a", request_id=request)
    print(sys.argv[1], journal.records[0]["id"], first.replayed, second.replayed)
