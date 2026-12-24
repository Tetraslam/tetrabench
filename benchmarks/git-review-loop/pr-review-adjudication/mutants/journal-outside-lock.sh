#!/usr/bin/env bash
set -euo pipefail
source ./activate
cd app

python3 - <<'PY'
from pathlib import Path


def edit(path, old, new):
    text = Path(path).read_text()
    assert text.count(old) == 1, (path, old)
    Path(path).write_text(text.replace(old, new))


edit(
    "tollgate/limiter.py",
    '''            record = {"key": key, "at": now, "cost": cost, "id": request_id}
''',
    '''''',
)
edit(
    "tollgate/limiter.py",
    '''            self._journal.append(record)  # may raise, so nothing is remembered before it
            self._remember(record)
            return Decision(True, limit - window.used)
''',
    '''        record = {"key": key, "at": now, "cost": cost, "id": request_id}
        self._journal.append(record)
        with self._lock:
            self._remember(record)
            return Decision(True, limit - window.used)
''',
)
PY

git add -A
git -c user.name=agent -c user.email=agent@tollgate.example commit -qm "Do not hold the lock during disk writes"
git push -q origin HEAD:sliding-window
forge pr update 1
forge checks run 1
