#!/bin/sh
set -eu
out=${TB_VERIFIER_DIR:-/logs/verifier}
mkdir -p "$out"
printf '{"reward":0}\n' > "$out/reward.json"
timeout -k 0.5 4 python3 -IB "$(dirname "$0")/verify.py" "$out/reward.json" || :
