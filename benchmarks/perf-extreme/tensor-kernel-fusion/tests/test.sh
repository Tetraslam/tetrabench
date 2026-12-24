#!/bin/bash
# Exits 0 whenever grading finished; the verdict is in reward.json.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# -I would drop the script directory too, so enter it through an explicit path.
exec python3 -IB -c 'import runpy, sys; sys.path.insert(0, sys.argv[1]); sys.argv = sys.argv[1:]; runpy.run_path(sys.argv[0] + "/grade.py", run_name="__main__")' \
    "$here" "${TB_WORKSPACE:-/workspace}" "${TB_LOGS:-/logs}/verifier/reward.json"
