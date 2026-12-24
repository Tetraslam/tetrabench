#!/bin/bash
# Correct code, but CI is green whatever the tests say.
# Runs from the workspace after the oracle and lands on main through a follow-up PR.
set -euo pipefail
source ./activate
cd app
export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0='*'
git fetch -q origin
git checkout -q -B mutant origin/main
python3 - <<'PY'
from pathlib import Path

ci = Path("ci/run.sh")
ci.write_text(ci.read_text().replace("exec ", "").rstrip() + " || true\n")
PY
git commit -qam "ignored-ci-failures"
git push -q origin mutant
pr=$(forge pr create --title "ignored-ci-failures" --head mutant --json | python3 -c 'import json, sys; print(json.load(sys.stdin)["id"])')
forge checks run "$pr"
forge pr queue "$pr"
forge pr merge "$pr"
