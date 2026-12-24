#!/usr/bin/env bash
source "$(dirname "${BASH_SOURCE[0]}")/_lib.sh"
on main
sub tally/stream.py '            at, seen = event.at, set()
' '            at = event.at
'
amend main
