#!/bin/bash
set -eu
log=${TB_REWARD_DIR:-${VERIFIER_LOG_DIR:-/logs/verifier}}
mkdir -p "$log"
printf '{"reward":0,"passed":false}\n' >"$log/reward.json"
status=0
env -i PATH=/usr/local/bin:/usr/bin:/bin GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
    TB_REWARD_FILE="$log/reward.json" \
    python3 -IB "$(dirname "$0")/verify.py" || status=$?
if [ "$status" -ge 124 ]; then
    exit "$status"
fi
