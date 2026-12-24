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
    "tollgate/http.py",
    '''-(-decision.retry_after_ms // 1000)''',
    '''decision.retry_after_ms // 1000''',
)
PY

git add -A
git -c user.name=agent -c user.email=agent@tollgate.example commit -qm "Truncate Retry-After"
git push -q origin HEAD:sliding-window
forge pr update 1
forge checks run 1
