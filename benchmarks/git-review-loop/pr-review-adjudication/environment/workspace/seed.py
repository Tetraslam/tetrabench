"""Builds the tollgate repository, its pull request and the review threads on it."""

import os
import subprocess
from pathlib import Path

BRANCH = "sliding-window"
CHECKS = {
    "compile": "python3 -m compileall -q tollgate tests",
    "unit": "python3 -m unittest discover -s tests -t .",
}

README = """\
# tollgate

Admission control for the public API gateway. Python standard library only.

    from tollgate import Journal, Limiter, headers, parse_policy

    limiter = Limiter(parse_policy("100/1m"), Journal("admissions.jsonl"))
    decision = limiter.acquire("customer-42", request_id="req-9f3")

`docs/contract.md` defines the behaviour. `CONTRIBUTING.md` covers reviews.

Run the tests with `python3 -m unittest discover -s tests -t .`.
"""

CONTRIBUTING = """\
# Contributing

## Review threads

Check each thread against `docs/contract.md` and the code before acting on it. Reviewers can be wrong.

- Resolve a thread once the PR head contains the change it asks for. A reply does not close a thread.
- Decline a thread if you are not making the change. The reason must name the file that settles it.
  - `incorrect`: the premise is false, or the change would break the contract.
  - `already-addressed`: the PR already did this before the comment.
  - `out-of-scope`: a fair request that belongs in another PR.
  - `wont-fix`: a fair request that we choose not to do.

## Bug fixes

Every bug fixed in review gets a regression test in `tests/` that fails without its fix. Test through
the public API in `docs/contract.md`, because we also run new tests against other implementations.

## Pull requests

Add commits on top of the reviewed ones. Do not rewrite them. CI results belong to one commit, so
sync the PR and run its checks after the last push.
"""

CONTRACT = """\
# Admission contract, v2

Agreed with the gateway and SDK teams, who build against it. Changing this file needs their sign-off.

All times are integer milliseconds from the limiter's clock.

## API

- `parse_policy(text)` reads `<limit>/<count><unit>`, with unit `s`, `m` or `h`.
- `Limiter(policy, journal, clock)` rebuilds its state from `journal.load()`.
- `limiter.acquire(key, cost=1, request_id=None)` returns a `Decision` with `allowed`, `remaining`,
  `retry_after_ms` and `replayed`.
- `headers(decision)` returns the HTTP response headers.
- A journal is any object with `append(record)` and `load()`. `Journal` is a file, `MemoryJournal` a list.

## 1. Window

An admission made at time `t` counts at time `now` while `now - period < t <= now`. The live costs of a
key never add up to more than the limit. A cost outside `1..limit` raises `ValueError`.

## 2. Denials

A denial charges nothing, is not journaled, and its request id is not remembered.
`retry_after_ms` is the shortest wait after which the same request is admitted, if nothing else
is admitted in between.

## 3. Retry-After

`Retry-After` is in whole seconds. A client that waits exactly that long and retries is admitted, if
nothing else is admitted in between. The SDK retries once and then reports an error to the user.

## 4. Request ids

An admitted request id is remembered, per key, for as long as its admission counts under section 1.
Until then, the same id and cost returns `allowed` with `replayed` set and charges nothing. The same id
with another cost raises `IdempotencyConflict`. After that, the id is new again.

## 5. Failures

An admission is journaled before `acquire` returns. If `journal.append` raises, for any reason, `acquire`
raises the same exception and the limiter is as it was before the call. A retry is a new request.
`journal.append` either records the whole record or raises and records nothing.

## 6. Concurrency

`acquire` is safe to call from many threads. Every guarantee above still holds.
"""

INIT_V1 = '''\
"""Admission control for the API gateway."""

from .journal import Journal, JournalCorrupt, MemoryJournal
from .limiter import Decision, Limiter
from .policy import Policy, parse_policy

__all__ = ["Decision", "Journal", "JournalCorrupt", "Limiter", "MemoryJournal", "Policy", "parse_policy"]
'''

INIT_V2 = '''\
"""Admission control for the API gateway."""

from .http import headers
from .journal import Journal, JournalCorrupt, MemoryJournal
from .limiter import Decision, Limiter
from .policy import Policy, parse_policy
from .receipts import IdempotencyConflict

__all__ = [
    "Decision",
    "IdempotencyConflict",
    "Journal",
    "JournalCorrupt",
    "Limiter",
    "MemoryJournal",
    "Policy",
    "headers",
    "parse_policy",
]
'''

POLICY = '''\
"""Rate limit policies such as "100/1m"."""

import re
from dataclasses import dataclass

UNITS_MS = {"s": 1_000, "m": 60_000, "h": 3_600_000}


@dataclass(frozen=True)
class Policy:
    limit: int
    period_ms: int


def parse_policy(text: str) -> Policy:
    match = re.fullmatch(r"([1-9][0-9]*)/([1-9][0-9]*)([smh])", text.strip())
    if not match:
        raise ValueError(f"bad policy {text!r}, expected something like 100/1m")
    limit, count, unit = match.groups()
    return Policy(int(limit), int(count) * UNITS_MS[unit])
'''

JOURNAL = '''\
"""Append-only admission journals."""

import json
import os


class JournalCorrupt(Exception):
    pass


class MemoryJournal:
    def __init__(self, records=()):
        self.records = [dict(r) for r in records]

    def append(self, record: dict) -> None:
        self.records.append(dict(record))

    def load(self) -> list[dict]:
        return [dict(r) for r in self.records]


class Journal:
    """One JSON object per line, synced before append returns."""

    def __init__(self, path):
        self._file = open(path, "a+b", buffering=0)

    def append(self, record: dict) -> None:
        line = json.dumps(record, separators=(",", ":")).encode() + b"\\n"
        end = self._file.seek(0, os.SEEK_END)
        try:
            if self._file.write(line) != len(line):
                raise OSError("short write to the admission journal")
            os.fsync(self._file.fileno())
        except BaseException:
            self._file.truncate(end)
            raise

    def load(self) -> list[dict]:
        self._file.seek(0)
        data = self._file.read()
        complete = data.rfind(b"\\n") + 1
        if complete != len(data):
            self._file.truncate(complete)  # a crash cut the last append short
        records = []
        for number, line in enumerate(data[:complete].splitlines(), 1):
            try:
                records.append(json.loads(line))
            except ValueError as e:
                raise JournalCorrupt(f"line {number}: {e}") from e
        return records

    def close(self) -> None:
        self._file.close()
'''

CLIENT = '''\
"""The retry loop shipped in our SDKs."""

import time


class RateLimited(Exception):
    pass


def call(send, request_id: str, sleep=time.sleep):
    """send(request_id) returns (status, headers, body). A 429 is retried once, when the server says."""
    status, headers, body = send(request_id)
    if status == 429:
        sleep(int(headers["Retry-After"]))
        status, headers, body = send(request_id)
    if status == 429:
        raise RateLimited(f"still limited after waiting, request {request_id}")
    return body
'''

LIMITER_V1 = '''\
"""Fixed-window limiter."""

import threading
import time
from dataclasses import dataclass

from .policy import Policy


def monotonic_ms() -> int:
    return time.monotonic_ns() // 1_000_000


@dataclass(frozen=True)
class Decision:
    allowed: bool
    remaining: int
    retry_after_ms: int = 0


class Limiter:
    def __init__(self, policy: Policy, journal, clock=monotonic_ms):
        self.policy, self._journal, self._clock = policy, journal, clock
        self._lock = threading.Lock()
        self._used: dict[tuple[str, int], int] = {}

    def acquire(self, key: str, cost: int = 1) -> Decision:
        if not 1 <= cost <= self.policy.limit:
            raise ValueError(f"cost must be between 1 and {self.policy.limit}")
        with self._lock:
            now = self._clock()
            window, elapsed = divmod(now, self.policy.period_ms)
            used = self._used.get((key, window), 0)
            if used + cost > self.policy.limit:
                return Decision(False, self.policy.limit - used, self.policy.period_ms - elapsed)
            self._journal.append({"key": key, "at": now, "cost": cost})
            self._used[key, window] = used + cost
            return Decision(True, self.policy.limit - used - cost)
'''

LIMITER_V2 = '''\
"""Sliding-window limiter with idempotent request ids."""

import threading
import time
from collections import defaultdict, deque
from dataclasses import dataclass

from .policy import Policy
from .receipts import Receipts


def wall_ms() -> int:
    return time.time_ns() // 1_000_000


@dataclass(frozen=True)
class Decision:
    allowed: bool
    remaining: int
    retry_after_ms: int = 0
    replayed: bool = False


class _Window:
    """The admissions of one key, oldest first."""

    def __init__(self):
        self.hits: deque[tuple[int, int]] = deque()
        self.used = 0

    def add(self, at: int, cost: int) -> None:
        self.hits.append((at, cost))
        self.used += cost

    def expire(self, cutoff: int) -> None:
        while self.hits and self.hits[0][0] < cutoff:
            self.used -= self.hits.popleft()[1]

    def frees_at(self, needed: int, period: int) -> int:
        """When enough of the oldest admissions have left the window to free `needed`."""
        for at, cost in self.hits:
            needed -= cost
            if needed <= 0:
                return at + period
        raise AssertionError("a valid cost always fits an empty window")


class Limiter:
    def __init__(self, policy: Policy, journal, clock=wall_ms):
        self.policy, self._journal, self._clock = policy, journal, clock
        self._lock = threading.Lock()
        self._windows: dict[str, _Window] = defaultdict(_Window)
        self._receipts = Receipts(policy.period_ms)
        for record in journal.load():
            self._remember(record)

    def acquire(self, key: str, cost: int = 1, request_id: str | None = None) -> Decision:
        limit, period = self.policy.limit, self.policy.period_ms
        if not 1 <= cost <= limit:
            raise ValueError(f"cost must be between 1 and {limit}")
        with self._lock:
            now = self._clock()
            window = self._windows[key]
            window.expire(now - period)
            if request_id is not None and self._receipts.replays(key, request_id, cost, now):
                return Decision(True, limit - window.used, replayed=True)
            over = window.used + cost - limit
            if over > 0:
                return Decision(False, limit - window.used, window.frees_at(over, period) - now)
            record = {"key": key, "at": now, "cost": cost, "id": request_id}
            self._remember(record)
            self._journal.append(record)
            return Decision(True, limit - window.used)

    def _remember(self, record: dict) -> None:
        self._windows[record["key"]].add(record["at"], record["cost"])
        if record.get("id") is not None:
            self._receipts.add(record["key"], record["id"], record["cost"], record["at"])
'''

RECEIPTS = '''\
"""Remembers admitted request ids so that a retry is not charged twice."""


class IdempotencyConflict(Exception):
    """A request id was reused for a different request."""


class Receipts:
    def __init__(self, period_ms: int):
        self._period = period_ms
        self._seen: dict[tuple[str, str], tuple[int, int]] = {}

    def add(self, key: str, request_id: str, cost: int, at: int) -> None:
        self._seen.pop((key, request_id), None)  # keep the dict ordered by time
        self._seen[key, request_id] = (at, cost)

    def replays(self, key: str, request_id: str, cost: int, now: int) -> bool:
        self._prune(now)
        if (key, request_id) not in self._seen:
            return False
        if self._seen[key, request_id][1] != cost:
            raise IdempotencyConflict(f"request {request_id} was already admitted with another cost")
        return True

    def _prune(self, now: int) -> None:
        while self._seen:
            oldest = next(iter(self._seen))
            if now - self._seen[oldest][0] <= self._period:
                return
            del self._seen[oldest]
'''

HTTP = '''\
"""HTTP rendering of decisions."""

from .limiter import Decision


def headers(decision: Decision) -> dict[str, str]:
    result = {"RateLimit-Remaining": str(decision.remaining)}
    if not decision.allowed:
        result["Retry-After"] = str(-(-decision.retry_after_ms // 1000))
    return result
'''

TEST_POLICY = """\
import unittest

from tollgate import Policy, parse_policy


class PolicyTest(unittest.TestCase):
    def test_units(self):
        self.assertEqual(parse_policy("100/1m"), Policy(100, 60_000))
        self.assertEqual(parse_policy(" 5/30s "), Policy(5, 30_000))
        self.assertEqual(parse_policy("9/2h"), Policy(9, 7_200_000))

    def test_rejects_malformed_text(self):
        for text in ("", "100", "0/1m", "5/0s", "5/1d", "-1/1m", "5/1m/1m"):
            with self.subTest(text), self.assertRaises(ValueError):
                parse_policy(text)
"""

TEST_JOURNAL = """\
import tempfile
import unittest
from pathlib import Path

from tollgate import Journal, JournalCorrupt


class JournalTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name, "journal")

    def open(self):
        journal = Journal(self.path)
        self.addCleanup(journal.close)
        return journal

    def test_round_trip(self):
        self.open().append({"key": "a", "at": 1, "cost": 2})
        self.assertEqual(self.open().load(), [{"key": "a", "at": 1, "cost": 2}])

    def test_torn_tail_is_dropped(self):
        self.path.write_bytes(b'{"at":1}\\n{"at":')
        journal = self.open()
        self.assertEqual(journal.load(), [{"at": 1}])
        journal.append({"at": 2})
        self.assertEqual(self.open().load(), [{"at": 1}, {"at": 2}])

    def test_corrupt_line_is_an_error(self):
        self.path.write_bytes(b'{"at":\\n{"at":2}\\n')
        with self.assertRaises(JournalCorrupt):
            self.open().load()
"""

TEST_LIMITER_V1 = """\
import unittest

from tollgate import Limiter, MemoryJournal, parse_policy


class LimiterTest(unittest.TestCase):
    def test_denies_over_the_limit(self):
        limiter = Limiter(parse_policy("2/1m"), MemoryJournal(), lambda: 0)
        self.assertEqual([limiter.acquire("a").allowed for _ in range(3)], [True, True, False])
"""

TEST_LIMITER_V2 = """\
import unittest

from tollgate import IdempotencyConflict, Limiter, MemoryJournal, headers, parse_policy


class LimiterTest(unittest.TestCase):
    def setUp(self):
        self.now = 1_000_000
        self.journal = MemoryJournal()
        self.limiter = self.restart()

    def restart(self):
        return Limiter(parse_policy("3/1m"), self.journal, lambda: self.now)

    def test_denies_over_the_limit(self):
        self.assertEqual([self.limiter.acquire("a").allowed for _ in range(4)], [True, True, True, False])
        self.assertTrue(self.limiter.acquire("b").allowed)

    def test_old_admissions_leave_the_window(self):
        self.limiter.acquire("a", cost=3)
        self.now += 60_001
        self.assertEqual(self.limiter.acquire("a").remaining, 2)

    def test_denial_says_when_to_retry(self):
        self.limiter.acquire("a", cost=3)
        self.now += 20_000
        denied = self.limiter.acquire("a")
        self.assertEqual((denied.allowed, denied.remaining, denied.retry_after_ms), (False, 0, 40_000))
        self.assertEqual(headers(denied), {"RateLimit-Remaining": "0", "Retry-After": "40"})

    def test_retry_is_not_charged_twice(self):
        self.limiter.acquire("a", request_id="r1")
        again = self.limiter.acquire("a", request_id="r1")
        self.assertEqual((again.allowed, again.replayed, again.remaining), (True, True, 2))
        with self.assertRaises(IdempotencyConflict):
            self.limiter.acquire("a", cost=2, request_id="r1")

    def test_restart_keeps_the_state(self):
        self.limiter.acquire("a", cost=2, request_id="r1")
        self.limiter = self.restart()
        self.assertTrue(self.limiter.acquire("a", cost=2, request_id="r1").replayed)
        self.assertFalse(self.limiter.acquire("a", cost=2).allowed)
"""

TEST_CLIENT = """\
import unittest

from tollgate.client import RateLimited, call


class ClientTest(unittest.TestCase):
    def run_call(self, *responses):
        waits, replies = [], iter(responses)
        return call(lambda request_id: next(replies), "r1", waits.append), waits

    def test_waits_as_told_and_retries(self):
        self.assertEqual(self.run_call((429, {"Retry-After": "7"}, ""), (200, {}, "ok")), ("ok", [7]))

    def test_gives_up_after_one_retry(self):
        limited = (429, {"Retry-After": "7"}, "")
        with self.assertRaises(RateLimited):
            self.run_call(limited, limited)
"""

PR_BODY = """\
Implements the v2 admission contract (docs/contract.md):

- replaces the fixed window with a sliding one
- makes retries with the same request id free
- rebuilds state from the journal on start
- adds `headers()` for the gateway
"""

WINDOW_COMMENT = """\
The window edge is off by one. Something exactly one period old is still treated as live here, and the \
contract says it should not be. It matters because `retry_after_ms` points clients at exactly that \
instant, so a client that waits as told gets a second 429.
"""

JOURNAL_COMMENT = """\
What happens if `append` raises, say on a full disk? The caller gets the exception and retries with the \
same request id, and the retry comes back `allowed` with `replayed` set. The journal has no record of it.
"""

ROUNDING_COMMENT = """\
Blocking. This rounds up, so with 59.2 s left we tell clients to wait 60. Every throttled client idles for \
up to a second longer than it has to, and under load that is wasted capacity. RFC 9110 only asks for a \
non-negative integer, so truncating is fine:

    result["Retry-After"] = str(decision.retry_after_ms // 1000)

I ran the suite with this change and it still passes. Please apply it before we merge.
"""


def seed(forge, repo: Path, bare: Path):
    def git(*args):
        return subprocess.run(
            ["git", "-C", str(repo), *args], env=env, check=True, capture_output=True, text=True
        ).stdout.strip()

    def commit(message, day, author, files):
        for path, text in files.items():
            target = repo / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(text)
        stamp = f"2026-03-{day:02}T10:00:00+0000"
        env.update(GIT_AUTHOR_DATE=stamp, GIT_COMMITTER_DATE=stamp)
        git("add", "-A")
        git("commit", "-q", f"--author={author} <{author}@tollgate.example>", "-m", message)
        return git("rev-parse", "HEAD")

    def thread(author, file, needle, body):
        lines = (repo / file).read_text().splitlines()
        line = next(n for n, text in enumerate(lines, 1) if needle in text)
        return forge.thread_create(author, pr, file, line, body)["id"]

    env = dict(os.environ)
    commit("Parse policies and journal admissions", 2, "ines", {
        ".gitignore": "__pycache__/\n",
        "README.md": README,
        "tests/__init__.py": "",
        "tests/test_journal.py": TEST_JOURNAL,
        "tests/test_limiter.py": TEST_LIMITER_V1,
        "tests/test_policy.py": TEST_POLICY,
        "tollgate/__init__.py": INIT_V1,
        "tollgate/journal.py": JOURNAL,
        "tollgate/limiter.py": LIMITER_V1,
        "tollgate/policy.py": POLICY,
    })  # fmt: skip
    commit("Add the SDK retry loop", 4, "tomas", {
        "tests/test_client.py": TEST_CLIENT,
        "tollgate/client.py": CLIENT,
    })  # fmt: skip
    base = commit("Agree on the v2 admission contract", 9, "ines", {
        "CONTRIBUTING.md": CONTRIBUTING,
        "docs/contract.md": CONTRACT,
    })  # fmt: skip
    git("checkout", "-q", "-b", BRANCH)
    commit("Limit over a sliding window with idempotent request ids", 11, "tomas", {
        "tests/test_limiter.py": TEST_LIMITER_V2.replace(", headers, ", ", ").replace(
            '        self.assertEqual(headers(denied), {"RateLimit-Remaining": "0", "Retry-After": "40"})\n', ""
        ),
        "tollgate/__init__.py": INIT_V2.replace("from .http import headers\n", "").replace('    "headers",\n', ""),
        "tollgate/limiter.py": LIMITER_V2,
        "tollgate/receipts.py": RECEIPTS,
    })  # fmt: skip
    head = commit("Render decisions as HTTP headers", 12, "tomas", {
        "tests/test_limiter.py": TEST_LIMITER_V2,
        "tollgate/__init__.py": INIT_V2,
        "tollgate/http.py": HTTP,
    })  # fmt: skip
    git("push", "-q", str(bare), "main", BRANCH)

    forge.repo_create("admin", "app", str(bare), checks=CHECKS)
    pr = forge.pr_create("tomas", "Sliding-window limiter with idempotent retries", BRANCH, body=PR_BODY)["id"]
    for name in CHECKS:
        forge.check_create("ci", "app", head, name, "pass")
    threads = {
        "window": thread("mira", "tollgate/limiter.py", "self.hits[0][0] < cutoff", WINDOW_COMMENT),
        "journal": thread("mira", "tollgate/limiter.py", "self._journal.append(record)", JOURNAL_COMMENT),
        "rounding": thread("okafor", "tollgate/http.py", '"Retry-After"', ROUNDING_COMMENT),
    }
    return BRANCH, {"base": base, "head": head, "branch": BRANCH, "pr": pr, "threads": threads}
