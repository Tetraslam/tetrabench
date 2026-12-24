#!/bin/bash
set -eu
log=${VERIFIER_LOG_DIR:-/logs/verifier}
mkdir -p "$log"
printf '{"reward":0,"passed":false}\n' >"$log/reward.json"
if env -i PATH=/usr/local/bin:/usr/bin:/bin GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null \
    timeout 90 python3 -IB "$(dirname "$0")/verify.py"; then
    printf '{"reward":1,"passed":true}\n' >"$log/reward.json"
fi
