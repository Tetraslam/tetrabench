#!/usr/bin/env bash
source "$(dirname "${BASH_SOURCE[0]}")/_lib.sh"
on main
git checkout -q HEAD~1 -- tally/stream.py
sub tally/stream.py 'attrgetter("at")' 'attrgetter("key")'
amend main
