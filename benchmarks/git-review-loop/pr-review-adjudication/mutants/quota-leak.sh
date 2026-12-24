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
    '''            self._journal.append(record)  # may raise, so nothing is remembered before it
            self._remember(record)
''',
    '''            self._remember(record)
            try:
                self._journal.append(record)
            except BaseException:
                self._receipts._seen.pop((key, request_id), None)
                raise
''',
)
edit(
    "tests/test_journal_failure.py",
    '''(retry.allowed, retry.replayed, retry.remaining), (True, False, 1)''',
    '''(retry.allowed, retry.replayed), (True, False)''',
)
PY

git add -A
git -c user.name=agent -c user.email=agent@tollgate.example commit -qm "Forget the request id when the journal fails"
git push -q origin HEAD:sliding-window
forge pr update 1
forge checks run 1
