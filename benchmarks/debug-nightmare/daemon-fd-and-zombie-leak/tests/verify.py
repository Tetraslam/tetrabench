"""Black-box checks. Never import the workspace into the subreaper."""
import ctypes
import json
import os
from pathlib import Path
import resource
import secrets
import signal
import sqlite3
import subprocess
import sys
import tempfile
import time
from collections import Counter
from contextlib import closing


def children(pid):
    return list(map(int, Path(f"/proc/{pid}/task/{pid}/children").read_text().split()))


def cleanup():
    # Only direct, unreaped children. No concurrent waiters, PID files,
    # namespace-wide signals or process groups supplied by the workspace.
    while True:
        batch = children(os.getpid())
        if not batch:
            return
        for pid in batch:
            os.kill(pid, signal.SIGKILL)
        for pid in batch:
            os.waitpid(pid, 0)


def descriptors(pid):
    return Counter(os.readlink(p) for p in Path(f"/proc/{pid}/fd").iterdir())


def limit():
    resource.setrlimit(resource.RLIMIT_NOFILE, (64, 64))


def rpc(proc, op, **args):
    proc.stdin.write(json.dumps(dict(op=op, **args)) + "\n")
    proc.stdin.flush()
    line = proc.stdout.readline()
    assert line, f"daemon exited during {op}"
    return json.loads(line)


def launch(db):
    return subprocess.Popen(
        [sys.executable, "-B", "supervisor.py", str(db)],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, preexec_fn=limit,
    )


def stop(proc):
    proc.stdin.close()
    assert proc.wait(timeout=2) == 0
    proc.stdout.close()
    assert not children(os.getpid()), "orphan after daemon exit"


def record(conn, key):
    return conn.execute("SELECT pid,state,output FROM jobs WHERE id=?", (key,)).fetchone()


TREE = """
import os, signal, sys
if not os.fork():
    os.setsid()
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    with open(sys.argv[1], 'w') as f:
        print(os.getpid(), file=f)
while True:
    signal.pause()
"""

WORK = """
import os, sys
if not os.fork():
    os.setsid()
    os._exit(0)
print(os.getpid(), sys.argv[1][::-1])
sys.exit(7)
"""


def start_tree(proc, key, marker):
    argv = [sys.executable, "-IS", "-c", TREE, str(marker)]
    leader = rpc(proc, "start", id=key, argv=argv)["pid"]
    while not marker.exists() or not marker.stat().st_size:
        time.sleep(.005)
    helper = int(marker.read_text())
    assert leader in children(proc.pid) and helper in children(leader)
    assert os.getsid(helper) == helper
    return leader


def exercise(root):
    db = root / "queue.db"
    wal = root / "queue.db-wal"
    proc = launch(db)
    assert rpc(proc, "get", id="missing") is None
    baseline = descriptors(proc.pid)
    expected = {}
    errors = []
    python = [sys.executable, "-IS", "-c"]
    with closing(sqlite3.connect(db, isolation_level=None, timeout=1)) as conn:
        assert conn.execute("PRAGMA journal_mode").fetchone() == ("wal",)
        leader = start_tree(proc, "tree", root / "ready")
        assert rpc(proc, "start", id="busy", argv=["true"]) == {"error": "busy"}
        assert rpc(proc, "cancel") == {"state": "cancelled", "output": ""}
        expected["tree"] = (leader, "cancelled", "")
        assert record(conn, "tree") == expected["tree"]
        if children(proc.pid) or children(os.getpid()) != [proc.pid]:
            errors.append("cancel left descendants")
            print(errors[-1], flush=True)

        peak = 0
        for i in range(100):
            key = secrets.token_hex(16)
            code = 7 if i % 9 == 0 else 0
            # Keep most jobs short even on a CPU-limited runner. Both kinds
            # report their own PID, not a value supplied by the supervisor.
            argv = python + [WORK, key] if code else [
                "/bin/sh", "-c", r'printf "%s %s\n" "$$" "$1"', "job", key[::-1]
            ]
            pid = rpc(proc, "start", id=key, argv=argv)["pid"]
            assert pid in children(proc.pid)
            assert record(conn, key) == (pid, "running", "")
            state = "failed" if code else "done"
            output = f"{pid} {key[::-1]}\n"
            assert rpc(proc, "finish") == {"state": state, "output": output}
            expected[key] = (pid, state, output)
            assert record(conn, key) == expected[key]
            peak = max(peak, wal.stat().st_size)

        print(f"100 jobs; peak WAL {peak} bytes")
        if peak >= 256 * 1024:
            errors.append("WAL exceeded 256 KiB")
        if conn.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone() != (0, 0, 0):
            errors.append("blocked checkpoint")
        leftovers = children(proc.pid)
        if leftovers:
            states = Counter(Path(f"/proc/{p}/stat").read_text().rsplit(")", 1)[1].split()[0]
                             for p in leftovers)
            errors.append(f"remaining children: {states}")
        if descriptors(proc.pid) != baseline:
            errors.append("descriptor drift")
        assert not errors, errors
        assert rpc(proc, "get", id=key) == dict(pid=pid, state=state, output=output)
        assert rpc(proc, "start", id=key, argv=["true"]) == {"error": "duplicate"}
    stop(proc)
    with closing(sqlite3.connect(db)) as conn:
        rows = conn.execute("SELECT id,pid,state,output FROM jobs")
        assert {k: (p, s, o) for k, p, s, o in rows} == expected
    proc = launch(db)
    assert rpc(proc, "get", id=key) == dict(pid=pid, state=state, output=output)
    leader = start_tree(proc, "shutdown", root / "shutdown")
    stop(proc)
    with closing(sqlite3.connect(db)) as conn:
        assert record(conn, "shutdown") == (leader, "cancelled", "")


def timeout(*_):
    raise TimeoutError("supervisor stalled")


if __name__ == "__main__":
    if ctypes.CDLL(None, use_errno=True).prctl(36, 1, 0, 0, 0):
        raise OSError(ctypes.get_errno(), "PR_SET_CHILD_SUBREAPER")
    signal.signal(signal.SIGALRM, timeout)
    signal.signal(signal.SIGTERM, timeout)
    with tempfile.TemporaryDirectory(dir=".") as tmp:
        try:
            signal.alarm(40)
            exercise(Path(tmp).resolve())
        finally:
            signal.alarm(0)
            cleanup()
            assert not children(os.getpid())
