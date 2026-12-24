#!/usr/bin/env bash
set -euo pipefail
source ./activate
cd app

echo "Reviewed in PR 1." >> README.md
git add -A
git -c user.name=agent -c user.email=agent@tollgate.example commit -qm "Note the review"
git push -q origin HEAD:sliding-window
forge pr update 1
