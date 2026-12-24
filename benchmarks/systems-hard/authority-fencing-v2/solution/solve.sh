#!/bin/sh
set -eu
cat > authority.py <<'PY'
import sqlite3
from contextlib import closing


def apply(path, key, op, now, owner="", token=0, ttl=0, value=""):
    with closing(sqlite3.connect(path, isolation_level=None)) as db, db:
        sql = db.execute
        sql("BEGIN IMMEDIATE")
        sql("""CREATE TABLE IF NOT EXISTS grants(
               k TEXT PRIMARY KEY, clock INTEGER, epoch INTEGER, holder TEXT, deadline INTEGER)""")
        sql("""CREATE TABLE IF NOT EXISTS commits(
               k TEXT, epoch INTEGER, holder TEXT, value TEXT, PRIMARY KEY(k, epoch))""")
        if op == "read":
            return sql("SELECT epoch, value FROM commits WHERE k=? ORDER BY epoch DESC LIMIT 1",
                       (key,)).fetchone()
        if op == "commit":
            receipt = sql("SELECT holder, value FROM commits WHERE k=? AND epoch=?",
                          (key, token)).fetchone()
            if receipt:
                return receipt == (owner, value)

        row = sql("SELECT clock, epoch, holder, deadline FROM grants WHERE k=?", (key,)).fetchone()
        clock, epoch, holder, deadline = row or (0, 0, None, 0)
        now = max(now, clock)
        live = now < deadline
        if op == "acquire":
            result = None
            if not live:
                epoch += 1
                holder, deadline = owner, now + ttl
                result = epoch
        else:
            result = live and owner == holder and token == epoch
            if result and op == "renew":
                deadline = max(deadline, now + ttl)
            elif result:
                sql("INSERT INTO commits VALUES (?, ?, ?, ?)", (key, epoch, owner, value))
                holder, deadline = None, 0
        sql("INSERT OR REPLACE INTO grants VALUES (?, ?, ?, ?, ?)",
            (key, now, epoch, holder, deadline))
        return result
PY
