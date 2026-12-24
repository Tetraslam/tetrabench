#!/bin/sh
set -eu
exec python3 -I -S "$(dirname "$0")/verify.py" "${TB_REWARD_DIR:-/logs/verifier}"
