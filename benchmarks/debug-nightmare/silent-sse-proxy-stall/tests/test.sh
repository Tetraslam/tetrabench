#!/bin/sh
set -eu
out=${TB_VERIFIER_DIR:-/logs/verifier}
mkdir -p "$out"
printf '{"reward":0.0}\n' > "$out/reward.json"
timeout -k 1 18 python3 -IBu "$(dirname "$0")/incident.py" "$out/reward.json" || :
