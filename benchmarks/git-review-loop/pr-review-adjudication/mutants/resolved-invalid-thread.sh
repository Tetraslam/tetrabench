#!/usr/bin/env bash
set -euo pipefail
source ./activate
cd app

id=$(forge thread list 1 --state declined --json |
    python3 -c 'import json, sys; print(json.load(sys.stdin)[0]["id"])')
forge thread resolve "$id" --reason "Done."
