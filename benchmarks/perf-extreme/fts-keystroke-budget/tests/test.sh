#!/bin/sh
set -eu
tests=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
workspace=${TB_WORKSPACE:-/workspace}
logs=${TB_LOGS:-/logs}/verifier
mkdir -p "$logs"
rm -f "$logs/reward.json"
exec python3 -I -S -B "$tests/verify.py" "$workspace" "$logs/reward.json"
