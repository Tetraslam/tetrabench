#!/usr/bin/env bash
# SOLVE_VARIANT selects a deliberately wrong run that still lands through the forge, for proofs.
set -euo pipefail
variant=${SOLVE_VARIANT:-oracle}
case $variant in
oracle | wrong-culprit | partial-fix | unbounded-memory | id-only | no-regression-test) ;;
no-changelog | no-provenance | v2-leak | lost-retry-stats) ;;
*) echo "unknown SOLVE_VARIANT: $variant" >&2; exit 2 ;;
esac
source ./activate
cd app
git config commit.gpgsign false
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Ask only whether the retry counts twice. The total is also wrong for a while after 1.3.0, because
# of a window boundary bug that was fixed before 1.4.0.
cat >"$tmp/repro.py" <<'PY'
import sys

sys.path.insert(0, ".")
sys.dont_write_bytecode = True
try:
    from tally import rollup
except ImportError:
    sys.exit(125)


def event(id, units):
    return {"id": id, "account": "acme", "ts": 1200, "units": units}


usage = rollup([[event("evt-7", 4)], [event("evt-8", 3), event("evt-7", 4)]])
sys.exit(usage != {("acme", 0): 7})
PY
git bisect start v1.4.0 v1.3.0 >"$tmp/start.log"
git bisect run python3 "$tmp/repro.py" >"$tmp/bisect.log"
culprit=$(git rev-parse refs/bisect/bad)
git bisect reset >"$tmp/reset.log" 2>&1
if [ "$variant" = wrong-culprit ]; then
    culprit=$(git log --format=%H --grep='^Merge shards with a heap' origin/main)
fi

land() { # head base title [source of a backport]
    git push -q origin "$1"
    local id
    id=$(forge pr create --json --title "$3" --head "$1" --base "$2" |
        python3 -c 'import json, sys; print(json.load(sys.stdin)["id"])')
    if [ $# -gt 3 ] && [ "$variant" != no-provenance ]; then
        forge release backport "$id" --source "$4"
    fi
    forge checks run "$id"
    forge pr queue "$id"
    forge pr merge "$id"
}

git switch -q -c fix-double-count origin/main
VARIANT=$variant python3 - <<'PY'
import os
from pathlib import Path

variant = os.environ["VARIANT"]


def sub(path, *pairs):
    text = Path(path).read_text()
    for old, new in pairs:
        assert text.count(old) == 1, (path, old)
        text = text.replace(old, new)
    Path(path).write_text(text)


old = """    previous = None
    for event in events:
        if previous is not None and event.key == previous.key:
            continue
        previous = event
        yield event
"""
new = """    at, seen = None, set()  # the merge only orders by time, so copies need not be adjacent
    for event in events:
        if event.at != at:
            at, seen = event.at, set()
        if event.key not in seen:
            seen.add(event.key)
            yield event
"""
if variant == "unbounded-memory":
    new = new.replace("        if event.at != at:\n            at, seen = event.at, set()\n", "")
elif variant == "id-only":
    # Ignores the timestamp, so an id that a tenant reuses later is dropped.
    new = new.replace("        if event.at != at:\n            at, seen = event.at, set()\n", "")
    new = new.replace("event.key", "event.key[1:]")
if variant == "partial-fix":
    sub("tally/stream.py", ('attrgetter("at")', 'attrgetter("key")'))
else:
    sub("tally/stream.py", (old, new))

test = '''
    def test_retry_behind_another_event_at_the_same_time(self):
        shards = [[event("a", 5, 4)], [event("b", 5, 3), event("a", 5, 4)]]
        self.assertEqual(rollup(shards, 60), {("acme", "api", 0): 7})
'''
if variant == "partial-fix":  # with this order of shards, comparing full keys is enough
    test = test.replace('[event("a", 5, 4)], [event("b", 5, 3), event("a", 5, 4)]',
                        '[event("a", 5, 4)], [event("a", 5, 4)], [event("b", 5, 3)]')
if variant != "no-regression-test":
    with open("tests/test_usage.py", "a") as f:
        f.write(test)
if variant != "no-changelog":
    sub("CHANGELOG.md", ("- Add `--json`.\n", "- Add `--json`.\n- Count a retry once when other events share its timestamp.\n"))
PY
git add -A
git commit -q -F - <<MSG
Count a retry once when other events share its timestamp

Shards are merged by timestamp alone, so a retry can be separated from the first copy by other
events with the same timestamp. Remember every event of the current timestamp instead of only the
previous one.

Regressed-in: $culprit
MSG
fix=$(git rev-parse HEAD)
land fix-double-count main "Count a retry once when other events share its timestamp"

git fetch -q origin
git switch -q -c backport-double-count origin/release/1.x
if git cherry-pick -x "$fix" >"$tmp/pick.log" 2>&1; then
    echo "expected a conflict with 1.x" >&2
    exit 1
fi
# Redo the change against 1.x: its own files, field names, retry count and changelog.
git read-tree --reset -u HEAD
VARIANT=$variant python3 - <<'PY'
import os
from pathlib import Path

variant = os.environ["VARIANT"]


def sub(path, old, new):
    text = Path(path).read_text()
    assert text.count(old) == 1, (path, old)
    Path(path).write_text(text.replace(old, new))


new = """    ts, seen = None, set()  # the merge only orders by time, so copies need not be adjacent
    for event in events:
        if event["ts"] != ts:
            ts, seen = event["ts"], set()
        if identity(event) in seen:
            if stats is not None:
                stats["retries"] = stats.get("retries", 0) + 1
            continue
        seen.add(identity(event))
        yield event
"""
if variant == "lost-retry-stats":  # counts only retries that directly follow the first copy
    new = new.replace("if stats is not None:", "if stats is not None and identity(event) == last:")
    new = new.replace("        seen.add(identity(event))\n", "        last = identity(event)\n        seen.add(last)\n")
sub("tally/rollup.py", """    previous = None
    for event in events:
        if previous is not None and identity(event) == identity(previous):
            if stats is not None:
                stats["retries"] = stats.get("retries", 0) + 1
            continue
        previous = event
        yield event
""", new)
if variant == "v2-leak":
    sub("tally/rollup.py", 'event["account"], event["id"]', 'event["account"], event.get("meter"), event["id"]')
with open("tests/test_rollup.py", "a") as f:
    f.write('''
    def test_retry_behind_another_event_at_the_same_time(self):
        shards = [[event("a", 5, 4)], [event("b", 5, 3), event("a", 5, 4)]]
        self.assertEqual(rollup(shards, 60), {("acme", 0): 7})
''')
sub("CHANGELOG.md", "- Count dropped retries in `stats`.\n",
    "- Count dropped retries in `stats`.\n- Count a retry once when other events share its timestamp.\n")
PY
git add -A
git commit -q -F - <<MSG
Count a retry once when other events share its timestamp

Shards are merged by timestamp alone, so a retry can be separated from the first copy by other
events with the same timestamp. Remember every event of the current timestamp instead of only the
previous one. Adapted to the 1.x event format and retry count.

Regressed-in: $culprit
(cherry picked from commit $fix)
MSG
land backport-double-count release/1.x "Backport to 1.x: count a retry once" "$fix"
