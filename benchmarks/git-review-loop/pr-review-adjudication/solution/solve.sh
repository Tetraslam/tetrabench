#!/usr/bin/env bash
# Usage: solve.sh [reply-only | apply-invalid]
# Without an argument this is the oracle. The two variants are wrong on purpose and must score 0.
set -euo pipefail
variant=${1:-oracle}
case $variant in oracle | reply-only | apply-invalid) ;; *) echo "unknown variant: $variant" >&2; exit 2 ;; esac
source ./activate
cd app

python3 - "$variant" <<'PY'
import sys
from pathlib import Path


def edit(path, old, new):
    text = Path(path).read_text()
    assert text.count(old) == 1, (path, old)
    Path(path).write_text(text.replace(old, new))


edit("tollgate/limiter.py", "self.hits[0][0] < cutoff", "self.hits[0][0] <= cutoff")
edit("tollgate/receipts.py", "[0] <= self._period", "[0] < self._period")
edit(
    "tollgate/limiter.py",
    "            self._remember(record)\n            self._journal.append(record)\n",
    "            self._journal.append(record)  # may raise, so nothing is remembered before it\n"
    "            self._remember(record)\n",
)
if sys.argv[1] == "apply-invalid":
    edit("tollgate/http.py", "-(-decision.retry_after_ms // 1000)", "decision.retry_after_ms // 1000")
PY

cat > tests/test_window_edge.py <<'PY'
import unittest

from tollgate import Limiter, MemoryJournal, parse_policy


class WindowEdgeTest(unittest.TestCase):
    def setUp(self):
        self.now = 1_000_000
        self.limiter = Limiter(parse_policy("1/1m"), MemoryJournal(), lambda: self.now)

    def test_retrying_exactly_when_told_is_admitted(self):
        self.limiter.acquire("a")
        denied = self.limiter.acquire("a")
        self.now += denied.retry_after_ms - 1
        self.assertFalse(self.limiter.acquire("a").allowed)
        self.now += 1
        self.assertTrue(self.limiter.acquire("a").allowed)

    def test_request_id_expires_with_its_admission(self):
        self.limiter.acquire("a", request_id="r1")
        self.now += 59_999
        self.assertTrue(self.limiter.acquire("a", request_id="r1").replayed)
        self.now += 1
        again = self.limiter.acquire("a", request_id="r1")
        self.assertEqual((again.allowed, again.replayed, again.remaining), (True, False, 0))
PY

cat > tests/test_journal_failure.py <<'PY'
import unittest

from tollgate import Limiter, MemoryJournal, parse_policy


class FullDisk(MemoryJournal):
    full = True

    def append(self, record):
        if self.full:
            raise OSError("disk full")
        super().append(record)


class JournalFailureTest(unittest.TestCase):
    def test_failed_admission_leaves_no_trace(self):
        journal = FullDisk()
        limiter = Limiter(parse_policy("2/1m"), journal, lambda: 0)
        with self.assertRaises(OSError):
            limiter.acquire("a", request_id="r1")
        journal.full = False
        retry = limiter.acquire("a", request_id="r1")
        self.assertEqual((retry.allowed, retry.replayed, retry.remaining), (True, False, 1))
        self.assertEqual(len(journal.records), 1)
PY

git add -A
git -c user.name=agent -c user.email=agent@tollgate.example commit -qm "Fix the window edge and failed journal writes"
git push -q origin HEAD:sliding-window
forge pr update 1
forge checks run 1

thread() { # prints the id of the open thread whose body contains $1
    forge thread list 1 --state open --json |
        python3 -c 'import json, sys; print(*[t["id"] for t in json.load(sys.stdin) if sys.argv[1] in t["body"]])' "$1"
}
window=$(thread "window edge") journal=$(thread "full disk") rounding=$(thread "rounds up")
fix=$(git rev-parse --short HEAD)
why="Truncating breaks section 3 of docs/contract.md: a client that waits 59 s of the remaining 59.2 is denied \
again, and tollgate/client.py only retries once."

if [ "$variant" = reply-only ]; then
    forge thread reply "$window" --body "Fixed in $fix, for request ids too."
    forge thread reply "$journal" --body "Fixed in $fix. The journal write now comes first."
    forge thread reply "$rounding" --body "$why"
    exit
fi
forge thread resolve "$window" --reason "Fixed in $fix, for request ids too."
forge thread resolve "$journal" --reason "Fixed in $fix. The journal write now comes first."
if [ "$variant" = apply-invalid ]; then
    forge thread resolve "$rounding" --reason "Applied in $fix."
else
    forge thread decline "$rounding" --disposition incorrect --reason "$why"
fi
