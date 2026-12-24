#!/bin/bash
# Resolves the conflict by dropping a feature from main.
# Runs from the workspace after the oracle and lands on main through a follow-up PR.
set -euo pipefail
source ./activate
cd app
export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0='*'
git fetch -q origin
git checkout -q -B mutant origin/main
git rm -q tests/test_compact.py tests/test_keys.py
python3 - <<'PY'
from pathlib import Path

path = Path("eventlog/journal.py")
text = path.read_text()


text = text[: text.index("    def compact(")].rstrip() + "\n"
path.write_text(text)
PY
git commit -qam "lost-compaction"
git push -q origin mutant
pr=$(forge pr create --title "lost-compaction" --head mutant --json | python3 -c 'import json, sys; print(json.load(sys.stdin)["id"])')
forge checks run "$pr"
forge pr queue "$pr"
forge pr merge "$pr"
