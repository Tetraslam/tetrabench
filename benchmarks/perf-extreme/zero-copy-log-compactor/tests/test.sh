#!/usr/bin/env bash
set -euo pipefail
tests=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
workspace=${TB_WORKSPACE:-/workspace}
logs=${TB_LOGS:-/logs}/verifier
mkdir -p "$logs"
rm -f "$logs/reward.json"
# If grading itself breaks, the trial must read as a failure.
printf '{"reward": 0, "passed": false, "notes": "verifier did not finish"}\n' >"$logs/reward.json"
if [ "$(id -u)" = 0 ]; then
    chmod 700 "$tests" 2>/dev/null || true
fi
exec python3 -I -B "$tests/verify.py" "$workspace" "$logs/reward.json"
