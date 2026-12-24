#!/usr/bin/env bash
source "$(dirname "${BASH_SOURCE[0]}")/_lib.sh"
on release/1.x
sub tally/rollup.py '            if stats is not None:
                stats["retries"] = stats.get("retries", 0) + 1
' ''
amend release/1.x
