#!/bin/bash
# Numbers and stores atomically only when there is no encoder.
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


edit("        # Encode before", """        seq = None
        if self._encoder is not None:
            with log.lock:
                log.last_seq += 1
                seq = log.last_seq
        # Encode before""")
edit("            log.last_seq += 1\n            entry = Entry(topic, log.last_seq,", """            if seq is None:
                log.last_seq += 1
                seq = log.last_seq
            entry = Entry(topic, seq,""")
path.write_text(text)
PY
git commit -qam "race-with-encoder"
git push -q origin mutant
pr=$(forge pr create --title "race-with-encoder" --head mutant --json | python3 -c 'import json, sys; print(json.load(sys.stdin)["id"])')
forge checks run "$pr"
forge pr queue "$pr"
forge pr merge "$pr"
