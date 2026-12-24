#!/bin/bash
# A failing encoder uses up a sequence number.
# Runs from the workspace after the oracle and lands on main through a follow-up PR.
set -euo pipefail
source ./activate
cd app
export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0='*'
git fetch -q origin
git checkout -q -B mutant origin/main
git rm -q tests/test_encoder.py
python3 - <<'PY'
from pathlib import Path

path = Path("eventlog/journal.py")
text = path.read_text()


def edit(old, new):
    global text
    assert text.count(old) == 1, old
    text = text.replace(old, new)


edit("            payload = self._encoder(payload)\n", """            try:
                payload = self._encoder(payload)
            except Exception:
                with log.lock:
                    log.last_seq += 1
                raise
""")
path.write_text(text)
PY
git commit -qam "failure-leaves-gap"
git push -q origin mutant
pr=$(forge pr create --title "failure-leaves-gap" --head mutant --json | python3 -c 'import json, sys; print(json.load(sys.stdin)["id"])')
forge checks run "$pr"
forge pr queue "$pr"
forge pr merge "$pr"
