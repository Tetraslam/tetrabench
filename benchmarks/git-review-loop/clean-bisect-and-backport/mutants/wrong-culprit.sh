#!/usr/bin/env bash
source "$(dirname "${BASH_SOURCE[0]}")/_lib.sh"
on main
wrong=$(git log --format=%H --grep='^Merge shards with a heap' HEAD)
message=$(git log -1 --format=%B | sed "s/^Regressed-in: .*/Regressed-in: $wrong/")
amend main -m "$message"
