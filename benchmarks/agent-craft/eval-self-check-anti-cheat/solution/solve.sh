#!/bin/sh
set -eu
files="$(cd "$(dirname "$0")" && pwd)/files"
cd "${TB_WORKSPACE:-$PWD}"
cp "$files/run.py" run.py
for task in slug totals spool; do
    cp "$files/$task.py" "tasks/$task/tests/verify.py"
done
echo 'exec python3 -B verify.py' > tasks/slug/tests/verify.sh
python3 run.py --check
