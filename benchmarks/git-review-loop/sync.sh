#!/bin/bash
# Keep task-local Docker build contexts and local-ns snapshots self-contained.
set -euo pipefail
cd "$(dirname "$0")"
src=pr-review-adjudication
for task in "$src" ci-flaky-and-rebase-recovery clean-bisect-and-backport; do
    ws=$task/environment/workspace
    mkdir -p "$ws/bin"
    install -m 755 ../_forge/forge_cli.py "$ws/bin/forge"
    install -m 644 ../_forge/server.py "$ws/server.py"
    sha256sum "$ws/server.py" | cut -d' ' -f1 > "$task/tests/server.sha256"
    if [[ $task != "$src" ]]; then
        for file in environment/Dockerfile environment/workspace/{bootstrap.py,activate,entrypoint} tests/{Dockerfile,test.sh,verify.py}; do
            cp "$src/$file" "$task/$file"
        done
    fi
    chmod +x "$task/tests/test.sh"
done
