"""Single-slot runner for the batch queue. One JSON command per line."""
import json
import os
import signal
import sqlite3
import sys


class Ledger:
    def __init__(self, path):
        self.db = sqlite3.connect(path, isolation_level=None)
        self.db.execute("PRAGMA journal_mode=WAL")
        self.db.execute("PRAGMA wal_autocheckpoint=8")
        self.db.execute("""
            CREATE TABLE IF NOT EXISTS jobs(
                id TEXT PRIMARY KEY, pid INTEGER, state TEXT, output TEXT
            )
        """)
        self.reader = sqlite3.connect(path, isolation_level=None)

    def lookup(self, key):
        # Reuse the reporting connection for admission checks.
        if not self.reader.in_transaction:
            self.reader.execute("BEGIN")
        row = self.reader.execute(
            "SELECT pid, state, output FROM jobs WHERE id=?", (key,)
        ).fetchone()
        if row is None:
            return None
        self.reader.commit()
        return dict(zip(("pid", "state", "output"), row))

    def start(self, key, pid):
        self.db.execute("INSERT INTO jobs VALUES (?, ?, 'running', '')", (key, pid))

    def finish(self, key, state, output):
        self.db.execute("UPDATE jobs SET state=?, output=? WHERE id=?", (state, output, key))


class Worker:
    def __init__(self, key, argv):
        self.key = key
        self.stream, sink = os.pipe()
        actions = [
            (os.POSIX_SPAWN_OPEN, 0, os.devnull, os.O_RDONLY, 0),
            (os.POSIX_SPAWN_DUP2, sink, 1),
        ]
        try:
            self.pid = os.posix_spawnp(argv[0], argv, os.environ,
                                       file_actions=actions, setpgroup=0)
        except BaseException:
            os.close(self.stream)
            raise
        finally:
            os.close(sink)

    def complete(self, cancel):
        try:
            if cancel:
                os.killpg(self.pid, signal.SIGKILL)
                os.waitpid(self.pid, 0)
                return "cancelled", ""
            with os.fdopen(self.stream, "rb", closefd=False) as src:
                output = src.read().decode()
            event = os.waitid(os.P_PID, self.pid, os.WEXITED | os.WNOWAIT)
            ok = event.si_code == os.CLD_EXITED and event.si_status == 0
            return ("done" if ok else "failed"), output
        finally:
            self.stream = None


def serve(ledger):
    active = None
    try:
        for line in sys.stdin:
            cmd = json.loads(line)
            op = cmd["op"]
            if op == "get":
                result = ledger.lookup(cmd["id"])
            elif op == "start":
                if active:
                    result = {"error": "busy"}
                elif ledger.lookup(cmd["id"]):
                    result = {"error": "duplicate"}
                else:
                    active = Worker(cmd["id"], cmd["argv"])
                    ledger.start(active.key, active.pid)
                    result = {"pid": active.pid}
            elif op in ("finish", "cancel") and active:
                state, output = active.complete(op == "cancel")
                ledger.finish(active.key, state, output)
                active = None
                result = {"state": state, "output": output}
            else:
                result = {"error": "invalid"}
            print(json.dumps(result), flush=True)
    finally:
        if active:
            ledger.finish(active.key, *active.complete(True))


if __name__ == "__main__":
    serve(Ledger(sys.argv[1]))
