#!/bin/sh
set -eu
exec python3 -I -B - <<'PY'
import ctypes
import json
import os
import signal
import subprocess
import sys
import tempfile
import time
import traceback
from pathlib import Path


# Adopt orphaned submission processes, including those outside the client group.
if ctypes.CDLL(None).prctl(36, 1, 0, 0, 0) != 0:  # PR_SET_CHILD_SUBREAPER
    raise OSError("cannot supervise workers")


reward = Path(os.environ.get("TB_REWARD_DIR", "/logs/verifier"))
reward.mkdir(parents=True, exist_ok=True)
started = time.monotonic()
clients = []
calls = 0
status = dict(op="status")


def client():
    p = subprocess.Popen(
        [sys.executable, "-B", "scheduler.py", store],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        start_new_session=True, env={"PATH": "/usr/bin:/bin", "LANG": "C.UTF-8"})
    clients.append(p)
    return p


def stop(p):
    try:
        os.killpg(p.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    p.wait(timeout=3)
    for stream in (p.stdin, p.stdout):
        try:
            stream.close()
        except OSError:
            pass
    clients.remove(p)


def batch(ps, requests):
    global calls
    assert len(ps) == len(requests)
    for p, r in zip(ps, requests):
        p.stdin.write(json.dumps(r).encode() + b"\n")
        p.stdin.flush()
        calls += 1
    replies = []
    for p in ps:
        line = p.stdout.readline(131072)
        assert line.endswith(b"\n")
        replies.append(json.loads(line))
    return replies


def check(actual, expected):
    if json.dumps(actual, sort_keys=True) != json.dumps(expected, sort_keys=True):
        raise AssertionError((actual, expected))


def ask(p, r, expected):
    check(batch([p], [r])[0], expected)


def job(i, home=0, mem=1, deps=(), limit=2):
    return dict(id=i, home=home, mem=mem, deps=list(deps), limit=limit)


def graph(*jobs, slots=4, memory=8, workers=3):
    return dict(op="init", workers=workers, slots=slots, memory=memory, jobs=jobs)


def claim(key, worker=0, until=9):
    return dict(op="claim", key=key, worker=worker, until=until)


def ticket(i, n=1):
    return dict(id=i, attempt=n)


def finish(key, i, n=1, ok=True):
    return dict(op="finish", key=key, ok=ok, **ticket(i, n))


def cancel(key, i):
    return dict(op="cancel", key=key, id=i)


def reap(key, now):
    return dict(op="reap", key=key, now=now)


def state(name, n=0, worker=None, until=None):
    return dict(state=name, attempt=n, worker=worker, until=until)


def topology():
    p = client()
    for jobs in [
        [job("x"), job("x")], [job("x", deps=["y"])], [job("big", mem=9)],
        [job("root"), job("p", deps=["q"]), job("q", deps=["p"])],
    ]:
        ask(p, graph(*jobs), False)
    g = graph(job("link", deps=["a", "b"]), job("b", deps=["gen"]),
              job("a", deps=["gen"]), job("gen"), job("more", deps=["link"]))
    ask(p, g, True)
    ask(p, g, False)
    ask(p, claim("1"), ticket("gen"))
    ask(p, claim("2"), None)
    ask(p, finish("3", "gen"), True)
    ask(p, claim("4"), ticket("a"))
    ask(p, claim("5"), ticket("b"))
    ask(p, finish("6", "b"), True)
    ask(p, claim("7"), None)
    ask(p, finish("8", "a"), True)
    ask(p, claim("9"), ticket("link"))
    ask(p, finish("10", "link"), True)
    ask(p, claim("11"), ticket("more"))
    ask(p, cancel("12", "link"), False)
    ask(p, status, {**{i: state("done", 1) for i in ("a", "b", "gen", "link")},
                    "more": state("running", 1, 0, 9)})
    p.stdin.close()
    assert p.wait(timeout=1) == 0 and p.stdout.read() == b""


def stealing():
    p = client()
    ask(p, graph(job("far", 1), job("big", 0, 5), job("old"), job("new"),
                 job("fit", 2, 2), job("wide", 2, 6), job("base", 2, 4),
                 slots=3, memory=7), True)
    ask(p, claim("a", 2), ticket("base"))
    ask(p, claim("b", 2), ticket("fit"))
    ask(p, claim("c", 2), ticket("old"))
    ask(p, claim("d", 2), None)
    ask(p, finish("e", "base"), True)
    ask(p, claim("f", 2), ticket("new"))
    ask(p, finish("g", "fit"), True)
    ask(p, claim("h", 2), ticket("big"))
    ask(p, cancel("i", "big"), True)
    ask(p, claim("j", 2), ticket("far"))
    ask(p, finish("k", "old"), True)
    ask(p, claim("l", 2), None)
    ask(p, finish("m", "new"), True)
    ask(p, claim("n", 2), ticket("wide"))


def retry():
    p = client()
    ask(p, graph(job("leaf", deps=["mid"]), job("mid", deps=["x"]),
                 job("spare"), job("x"), slots=1), True)
    ask(p, claim("first"), ticket("x"))
    ask(p, claim("busy"), None)
    ask(p, finish("early", "x", 2), False)
    ask(p, finish("fail", "x", ok=False), True)
    stop(p)
    p = client()
    ask(p, claim("busy"), None)
    ask(p, claim("second"), ticket("x", 2))
    ask(p, dict(reversed(list(claim("first").items()))), ticket("x"))
    ask(p, finish("fail", "x", ok=False), True)
    ask(p, finish("early", "x", 2), False)
    ask(p, cancel("first", "x"), {"error": "conflict"})
    ask(p, claim("first", 1), {"error": "conflict"})
    ask(p, finish("late", "x"), False)
    ask(p, finish("final", "x", 2, False), True)
    ask(p, cancel("again", "x"), False)
    ask(p, cancel("again", "spare"), {"error": "conflict"})
    ask(p, claim("first", until=10), {"error": "conflict"})
    ask(p, finish("fail", "x", ok=True), {"error": "conflict"})
    ask(p, status, dict(leaf=state("cancelled"), mid=state("cancelled"),
                        x=state("failed", 2), spare=state("ready")))


def recovery():
    p = client()
    ask(p, graph(job("z", 1, 2), job("a", 1, 2, limit=1), job("live", 2),
                 job("child", deps=["a"]), memory=5), True)
    ask(p, claim("1", 0, 7), ticket("z"))
    ask(p, claim("2", 0, 6), ticket("a"))
    q = client()
    ask(q, claim("3", 2, 8), ticket("live"))
    stop(p)
    assert p.returncode == -signal.SIGKILL
    ask(q, reap("4", 5), [])
    ask(q, status, dict(z=state("running", 1, 0, 7), a=state("running", 1, 0, 6),
                        live=state("running", 1, 2, 8), child=state("blocked")))
    ask(q, reap("5", 7), ["a", "z"])
    ask(q, claim("6", 1, 7), ticket("z", 2))
    ask(q, reap("5", 7), ["a", "z"])
    ask(q, finish("7", "z"), False)
    ask(q, finish("8", "z", 2), True)
    ask(q, status, dict(z=state("done", 2), a=state("failed", 1),
                        live=state("running", 1, 2, 8), child=state("cancelled")))


def races():
    ps = [client() for _ in range(8)]
    ids = [f"j{i}" for i in range(12)]
    g = graph(*(job(i, 1, 2) for i in ids), slots=5, memory=7)
    replies = batch(ps, [g]*8)
    check(sorted(replies), [False]*7 + [True])
    check(batch(ps, [claim("same")]*8), [ticket(ids[0])]*8)
    requests = [claim(f"race{i}") for i in range(8)]
    replies = batch(ps, requests)
    check(sorted((r for r in replies if r is not None), key=lambda r: r["id"]),
          [ticket(ids[1]), ticket(ids[2])])
    check(batch(ps[::-1], requests), replies)
    current = {i: state("running", 1, 0, 9) if i in ids[:3] else state("ready") for i in ids}
    ask(ps[0], status, current)
    for n, i in enumerate(ids):
        if n >= 3:
            ask(ps[2], claim("next"+i), ticket(i))
        pair = [finish("done"+i, i), cancel("stop"+i, i)]
        answers = batch(ps[:2], pair)
        check(sorted(answers), [False, True])
        check(batch(ps[2:4], pair), answers)
        current[i] = state("done" if answers[0] else "cancelled", 1)
        ask(ps[4], status, current)
        ps.reverse()


def replay():
    p = client()
    ask(p, graph(job("z"), job("a")), True)
    ask(p, reap("none", 10), [])
    ask(p, claim("a"), ticket("a"))
    ask(p, claim("z"), ticket("z"))
    ask(p, reap("none", 10), [])
    ask(p, reap("none", 11), {"error": "conflict"})
    ask(p, reap("both", 10), ["a", "z"])
    ask(p, claim("next"), ticket("a", 2))


def interrupted():
    # Kill a dispatcher with outstanding requests. The durable prefix is
    # deliberately unknown; replaying the whole pipeline must converge.
    p = client()
    ids = [f"obj{i}" for i in range(64)]
    ask(p, graph(*(job(i) for i in ids), slots=64, memory=64), True)
    pipeline = [claim("p" + i) for i in ids]
    p.stdin.write(b"".join(json.dumps(r).encode() + b"\n" for r in pipeline))
    p.stdin.flush()
    check(json.loads(p.stdout.readline()), ticket(ids[-1]))
    stop(p)
    q = client()
    for request, i in zip(pipeline, reversed(ids)):
        ask(q, request, ticket(i))
    ask(q, status, {i: state("running", 1, 0, 9) for i in ids})


def cancellation():
    p = client()
    ask(p, graph(job("sink", deps=["join"]), job("join", deps=["left", "right"]),
                 job("left", deps=["start"]), job("right"), job("start"),
                 job("ready"), slots=1), True)
    ask(p, cancel("a", "ready"), True)
    ask(p, cancel("b", "left"), True)
    ask(p, claim("c"), ticket("start"))
    ask(p, cancel("d", "start"), True)
    ask(p, finish("e", "start"), False)
    ask(p, claim("f"), ticket("right"))
    ask(p, status, {**{i: state("cancelled") for i in ("ready", "left", "sink", "join")},
                    "start": state("cancelled", 1), "right": state("running", 1, 0, 9)})


def fanout():
    ps = [client() for _ in range(16)]
    ids = [f"n{i:03}" for i in range(254)]
    ask(ps[0], graph(job("join", deps=ids), *(job(i, 15, deps=["root"]) for i in ids),
                     job("root", 15), workers=16, slots=4, memory=32), True)
    ask(ps[1], claim("root", 15), ticket("root"))
    ask(ps[2], finish("unlock", "root"), True)
    replies = batch(ps, [claim(str(i), 14) for i in range(16)])
    check(sorted((r for r in replies if r is not None), key=lambda r: r["id"]),
          [ticket(i) for i in ids[:4]])
    ask(ps[3], reap("expire", 9), ids[:4])
    ask(ps[4], claim("local", 15), ticket(ids[3], 2))
    ask(ps[5], claim("steal", 14), ticket(ids[4]))
    ask(ps[6], finish("lost", ids[3], 2, False), True)
    ask(ps[7], status, {**{i: state("ready", int(i in ids[:3])) for i in ids},
                         ids[3]: state("failed", 2), ids[4]: state("running", 1, 14, 9),
                         "root": state("done", 1), "join": state("cancelled")})


def timeout(*_):
    raise TimeoutError()


signal.signal(signal.SIGALRM, timeout)
gates = {}
for test in (topology, stealing, retry, recovery, replay, interrupted, races, cancellation, fanout):
    gates[test.__name__] = {"passed": False}
    if time.monotonic() - started > 35:
        continue
    # The contract covers process death, not power loss. Avoid host fsync stalls.
    with tempfile.TemporaryDirectory(dir="/dev/shm") as store:
        try:
            signal.alarm(8)
            test()
            gates[test.__name__]["passed"] = True
        except Exception:
            traceback.print_exc(limit=3)
        finally:
            signal.alarm(0)
            for p in clients.copy():
                stop(p)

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

passed = all(g["passed"] for g in gates.values())
(reward / "reward.json").write_text(json.dumps(dict(
    reward=int(passed), passed=passed, gates=gates, metrics=dict(requests=calls))))
PY
