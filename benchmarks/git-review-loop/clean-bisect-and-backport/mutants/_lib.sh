# Sourced from the workspace after the oracle has run. Changes the remote behind the forge's back.
set -euo pipefail
source ./activate
bare=$PWD/.state/app.git
cd app
git config commit.gpgsign false
git fetch -q origin

on() { git checkout -q --detach "origin/$1"; }

amend() { # branch [git commit options]
    local branch=$1
    shift
    git add -A
    git commit -q --amend --no-edit "$@"
    git push -q "$bare" HEAD:refs/heads/mutant
    git --git-dir="$bare" update-ref "refs/heads/$branch" "$(git rev-parse HEAD)"
    git --git-dir="$bare" update-ref -d refs/heads/mutant
}

sub() { # file old new
    python3 - "$@" <<'PY'
import sys
from pathlib import Path

path, old, new = sys.argv[1:]
text = Path(path).read_text()
assert text.count(old) == 1, f"{path}: {old!r} is not there once"
Path(path).write_text(text.replace(old, new))
PY
}
