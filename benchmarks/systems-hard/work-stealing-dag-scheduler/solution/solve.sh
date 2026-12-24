#!/bin/sh
set -eu
cat >scheduler.py <<'PY'
import graphlib
import json
import sqlite3
import sys
from pathlib import Path


def init(r):
    jobs = {j["id"]: dict(j, state="blocked", attempt=0, worker=None, until=None)
            for j in r["jobs"]}
    if len(jobs) != len(r["jobs"]) or any(
        j["mem"] > r["memory"] or not jobs.keys() >= set(j["deps"])
        for j in jobs.values()
    ):
        return None
    try:
        order = list(graphlib.TopologicalSorter(
            {i: j["deps"] for i, j in jobs.items()}).static_order())
    except graphlib.CycleError:
        return None
    return dict(r, jobs=jobs, order=order, clock=0)


def propagate(s):
    jobs = s["jobs"]
    for i in s["order"]:
        j = jobs[i]
        if j["state"] == "blocked":
            deps = {jobs[d]["state"] for d in j["deps"]}
            if deps & {"cancelled", "failed"}:
                j["state"] = "cancelled"
            elif deps <= {"done"}:
                j["state"] = "pending"
    # JSON preserves insertion order. Assign queue positions in submission order.
    for j in jobs.values():
        if j["state"] == "pending":
            s["clock"] += 1
            j.update(state="ready", pos=s["clock"])


def release(j, state=None):
    if state is None:
        state = "pending" if j["attempt"] < j["limit"] else "failed"
    j.update(state=state, worker=None, until=None)


def apply(s, r):
    jobs = s["jobs"]
    if r["op"] == "claim":
        active = [j for j in jobs.values() if j["state"] == "running"]
        if len(active) >= s["slots"]:
            return None
        free = s["memory"] - sum(j["mem"] for j in active)
        for offset in range(s["workers"]):
            local = offset == 0
            home = (r["worker"] + offset) % s["workers"]
            eligible = (j for j in jobs.values() if j["home"] == home
                        and j["state"] == "ready" and j["mem"] <= free)
            j = (max if local else min)(eligible, key=lambda j: j["pos"], default=None)
            if j:
                j.update(state="running", worker=r["worker"], until=r["until"],
                         attempt=j["attempt"] + 1)
                return {"id": j["id"], "attempt": j["attempt"]}
        return None
    if r["op"] == "reap":
        expired = []
        for i, j in jobs.items():
            if j["state"] == "running" and j["until"] <= r["now"]:
                expired.append(i)
                release(j)
        return sorted(expired)
    j = jobs[r["id"]]
    if r["op"] == "finish":
        if j["state"] != "running" or j["attempt"] != r["attempt"]:
            return False
        release(j, "done" if r["ok"] else None)
    else:
        if j["state"] in ("done", "failed", "cancelled"):
            return False
        release(j, "cancelled")
    return True


def dispatch(db, r):
    with db:
        db.execute("BEGIN IMMEDIATE")
        row = db.execute("SELECT body FROM graph").fetchone()
        if r["op"] == "init":
            if row or not (s := init(r)):
                return False
            propagate(s)
            db.execute("INSERT INTO graph VALUES (?)", (json.dumps(s),))
            return True
        s = json.loads(row[0])
        if r["op"] == "status":
            return {i: {k: j[k] for k in ("state", "attempt", "worker", "until")}
                    for i, j in s["jobs"].items()}
        old = db.execute("SELECT request, reply FROM history WHERE key=?", (r["key"],)).fetchone()
        if old:
            return json.loads(old[1]) if json.loads(old[0]) == r else {"error": "conflict"}
        reply = apply(s, r)
        propagate(s)
        db.execute("UPDATE graph SET body=?", (json.dumps(s),))
        db.execute("INSERT INTO history VALUES (?,?,?)",
                   (r["key"], json.dumps(r), json.dumps(reply)))
        return reply


db = sqlite3.connect(Path(sys.argv[1]) / "dispatch.db", isolation_level=None)
db.execute("CREATE TABLE IF NOT EXISTS graph(body TEXT)")
db.execute("CREATE TABLE IF NOT EXISTS history(key TEXT PRIMARY KEY, request TEXT, reply TEXT)")
for line in sys.stdin:
    print(json.dumps(dispatch(db, json.loads(line))), flush=True)
db.close()
PY
