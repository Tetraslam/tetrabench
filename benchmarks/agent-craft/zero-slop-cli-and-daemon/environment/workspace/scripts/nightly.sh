#!/bin/sh
# cron, 03:00. Safe to fire twice: the key is per day.
set -eu
q=/workspace/bin/qctl
day=$(date +%F)
field() { python3 -c 'import json, sys; print(json.load(sys.stdin)[sys.argv[1]])' "$1"; }

backup=$($q submit --json --key "backup-$day" -- sh -c 'tar czf /tmp/notes.tgz -C "$HOME" notes' | field id)
if ! $q wait "$backup" --timeout 3600 --json > /tmp/backup.json; then
    echo "backup is $(field state < /tmp/backup.json)" >&2
    exit 1
fi
$q submit --key "prune-$day" -- find /tmp -name 'notes.*.tgz' -mtime +14 -delete
