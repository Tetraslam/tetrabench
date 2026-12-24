#!/usr/bin/env bash
source "$(dirname "${BASH_SOURCE[0]}")/_lib.sh"
on release/1.x
git checkout -q origin/main -- tally/stream.py tally/model.py
amend release/1.x
