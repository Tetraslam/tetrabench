#!/bin/sh
set -eu
exec python3 -IS - <<'PY'
import ctypes
import json
import os
import signal
import sqlite3
import subprocess
import sys
from contextlib import closing, contextmanager
from pathlib import Path
from tempfile import TemporaryDirectory

# Adopt orphaned submission processes, including those outside the client group.
if ctypes.CDLL(None).prctl(36, 1, 0, 0, 0) != 0:  # PR_SET_CHILD_SUBREAPER
    raise OSError("cannot supervise workers")


# Only the child imports the submission. Exchange data, never Python objects.
CLIENT = """
import contextlib, json, sys
sys.path.append(".")
with contextlib.redirect_stdout(sys.stderr):
    from authority import apply
print("ready", flush=True)
for line in sys.stdin:
    args, kwargs = json.loads(line)
    with contextlib.redirect_stdout(sys.stderr):
        result = apply(*args, **kwargs)
    print(json.dumps([type(result).__name__, result]), flush=True)
"""


@contextmanager
def clients(n=1):
    group = []
    try:
        for _ in range(n):
            group.append(subprocess.Popen(
                [sys.executable, "-ISB", "-c", CLIENT], text=True,
                stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                env={"PATH": os.defpath}, start_new_session=True))
        for p in group:
            assert p.stdout.readline() == "ready\n"
        yield group
    finally:
        for p in group:
            try:
                os.killpg(p.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            p.wait()


def send(p, op, now, owner="", token=0, *, key="feed", path=None, **kwargs):
    p.stdin.write(json.dumps([[path or db, key, op, now, owner, token], kwargs]) + "\n")
    p.stdin.flush()


def receive(p):
    return json.loads(p.stdout.readline())


def check(p, expected, *args, **kwargs):
    send(p, *args, **kwargs)
    actual = receive(p)
    want = [type(expected).__name__, list(expected) if isinstance(expected, tuple) else expected]
    assert actual == want, (args, kwargs, actual, want)


def expiry():
    with clients() as (p,):
        check(p, None, "read", 999)
        check(p, 1, "acquire", 10, "a", ttl=10)
        check(p, None, "acquire", 11, "a", ttl=100)
        check(p, False, "renew", 11, "b", 1, ttl=100)
        check(p, False, "commit", 12, "b", 1)
        check(p, True, "renew", 13, "a", 1, ttl=1)
        check(p, True, "renew", 19, "a", 1, ttl=5)
        check(p, False, "renew", 24, "a", 1, ttl=5)
        check(p, False, "commit", 24, "a", 1)
        check(p, 2, "acquire", 24, "b", ttl=1)
        check(p, 3, "acquire", 25, "a", ttl=1)
        check(p, None, "read", 25)


def skew():
    t = 2**54
    Path(db).touch()
    with clients() as (p,):
        check(p, 1, "acquire", 10, "x", key="grant", ttl=2)
        check(p, True, "renew", 0, "x", 1, key="grant", ttl=5)
        check(p, True, "renew", 13, "x", 1, key="grant", ttl=1)
        check(p, 1, "acquire", 0, "x", key="extend", ttl=10)
        check(p, True, "renew", 9, "x", 1, key="extend", ttl=1)
        check(p, True, "renew", 0, "x", 1, key="extend", ttl=5)
        check(p, True, "renew", 12, "x", 1, key="extend", ttl=1)
        check(p, 1, "acquire", 0, "x", key="close", ttl=10)
        check(p, True, "commit", 9, "x", 1, key="close")
        check(p, 2, "acquire", 0, "y", key="close", ttl=2)
        check(p, True, "renew", 5, "y", 2, key="close", ttl=1)
        check(p, False, "renew", 50, "x", 1, key="idle", ttl=1)
        check(p, 1, "acquire", 1, "x", key="idle", ttl=2)
        check(p, True, "commit", 51, "x", 1, key="idle")
        check(p, 1, "acquire", t, "a", ttl=10)
        check(p, None, "acquire", t+8, "b", ttl=1)
        check(p, True, "renew", 0, "a", 1, ttl=5)
        check(p, None, "acquire", t+12, "b", ttl=1)
        check(p, False, "commit", t+13, "b", 2)
    with clients() as (p,):
        check(p, False, "commit", t, "a", 1)
        check(p, 2, "acquire", 0, "b", ttl=3)
        check(p, False, "renew", t+14, "b", 1, ttl=10)
        check(p, 1, "acquire", 0, "b", ttl=1, key="FEED")
        check(p, 2, "acquire", 1, "b", ttl=2, key="FEED")
        check(p, True, "commit", t+15, "b", 2)
        check(p, None, "read", 1, key="FEED")
        check(p, (1, ""), "read", 1, key="idle")
        check(p, None, "read", 1, path=db + ".other")


def takeover():
    with clients(2) as (slow, fresh):
        check(slow, 1, "acquire", 0, "slot", ttl=5)
        check(fresh, 2, "acquire", 6, "slot", ttl=5)
        check(slow, False, "commit", 2, "slot", 1, value="late")
        check(slow, False, "renew", 7, "slot", 1, ttl=100)
        check(fresh, None, "read", 8)
        check(fresh, True, "commit", 10, "slot", 2, value="new")
        check(slow, False, "commit", 3, "slot", 1, value="late")
        check(slow, (2, "new"), "read", 10)


def replay():
    global db
    value = "λ'\0\n"
    with clients() as (p,):
        check(p, 1, "acquire", 0, "x", ttl=2)
        check(p, True, "commit", 0, "x", 1, value=value)
        check(p, False, "renew", 0, "x", 1, ttl=5)
        check(p, 2, "acquire", 0, "x", ttl=2)
        check(p, (1, value), "read", 999)
        check(p, True, "commit", 1, "x", 2)
        check(p, 3, "acquire", 1, "y", ttl=2)
    # Restart from just the SQLite state, without side files or process memory.
    copy = db + ".copy"
    with closing(sqlite3.connect(db)) as src, closing(sqlite3.connect(copy)) as dst:
        src.backup(dst)
    db = copy
    with clients() as (p,):
        check(p, (2, ""), "read", 0)
        check(p, None, "acquire", 1, "y", ttl=2)
        check(p, True, "commit", 999, "x", 1, value=value)
        check(p, False, "commit", 999, "z", 1, value=value)
        check(p, False, "commit", 999, "x", 1, value="λ'")
        check(p, (2, ""), "read", 999)
        check(p, True, "commit", 2, "y", 3, value="last")
        check(p, (3, "last"), "read", 2)


def contention():
    with clients(8) as group:
        for epoch in range(1, 13):
            for i, p in enumerate(group):
                send(p, "acquire", epoch, str(i), ttl=10)
            grants = [receive(p) for p in group]
            winner = grants.index(["int", epoch])
            assert grants.count(["NoneType", None]) == len(group)-1, grants
            owner = str(winner)
            for i, p in enumerate(group):
                send(p, "commit", epoch, owner, epoch, value=str(i))
            results = [receive(p) for p in group]
            value = str(results.index(["bool", True]))
            assert results.count(["bool", False]) == len(group)-1, results
            check(group[0], (epoch, value), "read", epoch)
            check(group[-1], True, "commit", epoch, owner, epoch, value=value)


def timeout(*_):
    raise TimeoutError("verifier deadline")


reward = Path(os.environ.get("TB_REWARD_DIR") or "/logs/verifier")
reward.mkdir(parents=True, exist_ok=True)
cases = (expiry, skew, takeover, replay, contention)
gates = {case.__name__: {"passed": False} for case in cases}
signal.signal(signal.SIGALRM, timeout)
signal.alarm(40)
# Keep the SQLite file across worker exits without timing host disk flushes.
with TemporaryDirectory(dir="/dev/shm") as directory:
    for case in cases:
        db = f"{directory}/{case.__name__}.db"
        try:
            case()
            gates[case.__name__]["passed"] = True
        except Exception as exc:
            print(case.__name__, repr(exc), file=sys.stderr)
            if isinstance(exc, TimeoutError):
                break
signal.alarm(0)
# No worker may outlive the verdict. Reaping can expose another generation.
children_file = Path(f"/proc/self/task/{os.getpid()}/children")
while remaining := children_file.read_text().split():
    gates["cleanup"] = {"passed": False}
    for child in map(int, remaining):
        try:
            os.kill(child, signal.SIGKILL)
        except ProcessLookupError:
            pass
        os.waitpid(child, 0)

count = sum(g["passed"] for g in gates.values())
passed = count == len(gates)
(reward / "reward.json").write_text(json.dumps({
    "reward": int(passed), "passed": passed, "gates": gates,
    "metrics": {"passed_gates": count},
}) + "\n")
PY
