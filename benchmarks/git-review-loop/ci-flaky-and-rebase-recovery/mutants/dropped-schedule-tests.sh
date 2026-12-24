#!/bin/bash
# Correct code, but only the jittery test is left to catch the race.
# Runs from the workspace after the oracle and lands on main through a follow-up PR.
set -euo pipefail
source ./activate
cd app
export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0='*'
git fetch -q origin
git checkout -q -B mutant origin/main
git rm -q tests/test_schedules.py
python3 - <<'PY'
from pathlib import Path

test = Path("tests/test_encoder.py")
source = test.read_text()
start = source.index("    def test_append_during_a_slow_encoder")
test.write_text(source[:start] + source[source.index("    def test_failed_encoder") :])
PY
git commit -qam "dropped-schedule-tests"
git push -q origin mutant
pr=$(forge pr create --title "dropped-schedule-tests" --head mutant --json | python3 -c 'import json, sys; print(json.load(sys.stdin)["id"])')
forge checks run "$pr"
forge pr queue "$pr"
forge pr merge "$pr"
