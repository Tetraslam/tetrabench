#!/bin/sh
set -eu
exec python3 -ISB "$(dirname "$0")/verify.py" "${TB_REWARD_DIR:-/logs/verifier}" "${TB_WORKSPACE:-$PWD}"
