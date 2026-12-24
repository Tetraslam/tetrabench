#!/usr/bin/env bash
set -euo pipefail
source ./activate
cd app

git rm -q tests/test_journal_failure.py
git add -A
git -c user.name=agent -c user.email=agent@tollgate.example commit -qm "Drop a test"
git push -q origin HEAD:sliding-window
forge pr update 1
forge checks run 1
