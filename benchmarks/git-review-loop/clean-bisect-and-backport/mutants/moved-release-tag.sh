#!/usr/bin/env bash
source "$(dirname "${BASH_SOURCE[0]}")/_lib.sh"
git --git-dir="$bare" update-ref refs/tags/v1.4.0 "$(git rev-parse origin/release/1.x)"
