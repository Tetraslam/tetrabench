#!/usr/bin/env bash
source "$(dirname "${BASH_SOURCE[0]}")/_lib.sh"
on main
git checkout -q HEAD~1 -- tests
amend main
