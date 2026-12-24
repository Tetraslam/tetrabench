#!/usr/bin/env bash
# Always exits 0 once reward.json is written; the reward carries the verdict.
set -uo pipefail
here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
workspace=${TB_WORKSPACE:-/workspace}
logs=${TB_LOGS:-/logs}
mkdir -p -- "$logs/verifier" || exit 1
printf '{"reward": 0, "passed": false, "notes": "verifier did not finish"}\n' >"$logs/verifier/reward.json"
env -i PATH=/usr/local/bin:/usr/bin:/bin LC_ALL=C \
    python3 -I "$here/verify.py" "$workspace" "$logs/verifier/reward.json"
exit 0
