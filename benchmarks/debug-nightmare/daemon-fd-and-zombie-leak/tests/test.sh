#!/bin/sh
set -eu
out=${TB_VERIFIER_DIR:-/logs/verifier}
mkdir -p "$out"
printf '{"reward":0.0}\n' > "$out/reward.json"
if python3 -I -B "$(dirname "$0")/verify.py"; then
    printf '{"reward":1.0}\n' > "$out/reward.json"
fi
