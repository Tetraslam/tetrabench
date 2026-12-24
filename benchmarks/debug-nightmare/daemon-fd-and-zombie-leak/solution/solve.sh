#!/bin/sh
set -eu
python3 - <<'PY'
from pathlib import Path

path = Path("supervisor.py")
src = path.read_text()

def edit(old, new):
    global src
    assert src.count(old) == 1, old
    src = src.replace(old, new)

edit("import json", "import ctypes\nimport json\nfrom pathlib import Path")
edit('''        row = self.reader.execute(
            "SELECT pid, state, output FROM jobs WHERE id=?", (key,)
        ).fetchone()
        if row is None:
            return None
        self.reader.commit()''', '''        try:
            row = self.reader.execute(
                "SELECT pid, state, output FROM jobs WHERE id=?", (key,)
            ).fetchone()
        finally:
            self.reader.commit()
        if row is None:
            return None''')
edit("            self.stream = None", "            os.close(self.stream)\n            self.stream = None")
edit("            ok = event.si_code", "            drain_children()\n            ok = event.si_code")
edit("class Worker:", '''def drain_children():
    # Single slot, single thread. The exited leader and orphaned branches
    # are ours until reaped. No other waiter can free their PIDs.
    pid = os.getpid()
    children = Path(f"/proc/{pid}/task/{pid}/children")
    while True:
        batch = [int(child) for child in children.read_text().split()]
        if not batch:
            return
        for child in batch:
            os.kill(child, signal.SIGKILL)
        for child in batch:
            os.waitpid(child, 0)


class Worker:''')
edit("                os.waitpid(self.pid, 0)", "                os.waitpid(self.pid, 0)\n                drain_children()")
edit("    serve(Ledger(sys.argv[1]))", '''    # PR_SET_CHILD_SUBREAPER: retain ownership across setsid and reparenting.
    if ctypes.CDLL(None, use_errno=True).prctl(36, 1, 0, 0, 0):
        raise OSError(ctypes.get_errno(), "prctl")
    serve(Ledger(sys.argv[1]))''')
path.write_text(src)
PY
