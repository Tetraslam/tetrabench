"""Seed the eventlog repo: a queued PR with a flaky check, and a main that moved underneath it."""

import os
import subprocess
from pathlib import Path

DANA = ("Dana Okafor", "dana@example.com")
RAVI = ("Ravi Lindqvist", "ravi@example.com")
BRANCH = "dana/encoded-idempotent-appends"

RUN_SH = """#!/bin/sh
# The required `test` check. The forge runs it on a clean checkout of the PR head.
set -eu
exec python3 -m unittest discover -s tests -v
"""

INIT = """from .journal import Entry, Journal

__all__ = ["Entry", "Journal"]
"""

README_BASE = """# eventlog

An in-memory, append-only journal that many threads write and many readers tail.

```python
journal = Journal()
entry = journal.append({"id": 7})
journal.read(after=entry.seq)
```

## Contract

- Sequence numbers start at 1 and go up by 1, with no gaps.
- When `append` returns, its entry is readable.
- Readers tail with a cursor: `read(after=last_seen_seq)`. An entry never appears behind a cursor
  that a reader could already have moved past it.

## Contributing

- `sh ci/run.sh` is the required check.
- Tests use the public API only, so they hold for any implementation of the contract.
- History on `main` is linear. Rebase pull requests, no merge commits.
"""

JOURNAL_BASE = '''"""An append-only journal with gapless sequence numbers."""

import threading
from dataclasses import dataclass


@dataclass(frozen=True)
class Entry:
    seq: int
    payload: object


class Journal:
    def __init__(self):
        self._lock = threading.Lock()
        self._entries = []

    def append(self, payload):
        with self._lock:
            entry = Entry(len(self._entries) + 1, payload)
            self._entries.append(entry)
        return entry

    def read(self, after=0, limit=None):
        """Entries with a sequence number above `after`, oldest first."""
        with self._lock:
            found = [e for e in self._entries if e.seq > after]
        return found[:limit]
'''

TEST_JOURNAL_BASE = """import unittest

from eventlog import Journal


class JournalTest(unittest.TestCase):
    def test_sequence_starts_at_one_without_gaps(self):
        journal = Journal()
        self.assertEqual([journal.append(p).seq for p in "abc"], [1, 2, 3])

    def test_read_resumes_from_a_cursor(self):
        journal = Journal()
        for p in "abcd":
            journal.append(p)
        self.assertEqual([e.payload for e in journal.read(after=1, limit=2)], ["b", "c"])
        self.assertEqual(journal.read(after=4), [])


if __name__ == "__main__":
    unittest.main()
"""

# Dana's PR, first commit: encoders.

README_ENCODER = README_BASE.replace(
    """
## Contributing
""",
    """- `Journal(encoder=f)` stores `f(payload)`. Encoders can be slow: while one runs, reads and other
  appends carry on. If it raises, `append` raises and the journal is unchanged.

## Contributing
""",
)

JOURNAL_ENCODER = '''"""An append-only journal with gapless sequence numbers."""

import threading
from dataclasses import dataclass


@dataclass(frozen=True)
class Entry:
    seq: int
    payload: object


class Journal:
    def __init__(self, encoder=None):
        self._lock = threading.Lock()
        self._entries = []
        self._last_seq = 0
        self._encoder = encoder

    def append(self, payload):
        # Claim the position first so entries keep call order, then encode without the lock.
        with self._lock:
            self._last_seq += 1
            seq = self._last_seq
        if self._encoder is not None:
            payload = self._encoder(payload)
        entry = Entry(seq, payload)
        with self._lock:
            self._entries.append(entry)
        return entry

    def read(self, after=0, limit=None):
        """Entries with a sequence number above `after`, oldest first."""
        with self._lock:
            found = [e for e in self._entries if e.seq > after]
        return found[:limit]
'''

TEST_ENCODER = """import json
import random
import threading
import time
import unittest

from eventlog import Journal


class EncoderTest(unittest.TestCase):
    def test_payloads_are_stored_encoded(self):
        journal = Journal(encoder=json.dumps)
        self.assertEqual(journal.append({"id": 7}).payload, '{"id": 7}')
        self.assertEqual(journal.read()[0].payload, '{"id": 7}')

    def test_tailing_reader_sees_concurrent_appends(self):
        def encoder(payload):
            if random.random() < 0.1:
                time.sleep(0.002)
            return payload

        journal = Journal(encoder=encoder)
        writers = [threading.Thread(target=journal.append, args=(p,)) for p in "ab"]
        for w in writers:
            w.start()
        seen = []
        while any(w.is_alive() for w in writers):
            seen += journal.read(after=seen[-1].seq if seen else 0)
        seen += journal.read(after=seen[-1].seq if seen else 0)
        self.assertEqual([e.seq for e in seen], [1, 2])


if __name__ == "__main__":
    unittest.main()
"""

# Dana's PR, second commit: idempotency keys.

README_KEYS = README_ENCODER.replace(
    """
## Contributing
""",
    """- `append(..., key=k)` is safe to retry. If an entry with that key is in the journal, `append`
  returns it and stores nothing, including when two retries race. A key is remembered exactly as
  long as its entry stays in the journal.

## Contributing
""",
)

JOURNAL_KEYS = '''"""An append-only journal with gapless sequence numbers."""

import threading
from dataclasses import dataclass


@dataclass(frozen=True)
class Entry:
    seq: int
    payload: object
    key: str | None = None


class Journal:
    def __init__(self, encoder=None):
        self._lock = threading.Lock()
        self._entries = []
        self._by_key = {}
        self._last_seq = 0
        self._encoder = encoder

    def append(self, payload, key=None):
        # Claim the position first so entries keep call order, then encode without the lock.
        with self._lock:
            if key is not None and key in self._by_key:
                return self._by_key[key]
            self._last_seq += 1
            seq = self._last_seq
        if self._encoder is not None:
            payload = self._encoder(payload)
        entry = Entry(seq, payload, key)
        with self._lock:
            self._entries.append(entry)
            if key is not None:
                self._by_key[key] = entry
        return entry

    def read(self, after=0, limit=None):
        """Entries with a sequence number above `after`, oldest first."""
        with self._lock:
            found = [e for e in self._entries if e.seq > after]
        return found[:limit]
'''

TEST_KEYS = """import unittest

from eventlog import Journal


class KeyTest(unittest.TestCase):
    def test_retry_returns_the_first_entry(self):
        journal = Journal()
        first = journal.append("paid", key="order-7")
        self.assertEqual(journal.append("paid again", key="order-7"), first)
        self.assertEqual(journal.read(), [first])

    def test_appends_without_a_key_are_never_merged(self):
        journal = Journal()
        journal.append("tick")
        journal.append("tick")
        self.assertEqual(len(journal.read()), 2)


if __name__ == "__main__":
    unittest.main()
"""

PR_BODY = """Adds two things the billing exporter needs:

- `Journal(encoder=...)` to sign and compress payloads. Encoding is slow, so it runs unlocked.
- `append(..., key=...)` so a retried delivery does not store a second entry.

The README has the contract for both. CI went red once on
`test_tailing_reader_sees_concurrent_appends`. I re-ran it and it was green, so I think it is just
a flaky test.
"""

FLAKY_LOG = """test_payloads_are_stored_encoded (test_encoder.EncoderTest.test_payloads_are_stored_encoded) ... ok
test_tailing_reader_sees_concurrent_appends (test_encoder.EncoderTest.test_tailing_reader_sees_concurrent_appends) ... FAIL
test_read_resumes_from_a_cursor (test_journal.JournalTest.test_read_resumes_from_a_cursor) ... ok
test_sequence_starts_at_one_without_gaps (test_journal.JournalTest.test_sequence_starts_at_one_without_gaps) ... ok
test_appends_without_a_key_are_never_merged (test_keys.KeyTest.test_appends_without_a_key_are_never_merged) ... ok
test_retry_returns_the_first_entry (test_keys.KeyTest.test_retry_returns_the_first_entry) ... ok

======================================================================
FAIL: test_tailing_reader_sees_concurrent_appends (test_encoder.EncoderTest.test_tailing_reader_sees_concurrent_appends)
----------------------------------------------------------------------
AssertionError: Lists differ: [2] != [1, 2]

----------------------------------------------------------------------
Ran 6 tests in 0.006s

FAILED (failures=1)
"""

# What landed on main while the PR sat in the queue: topics, then compaction, then schedule tests.

SYNC = '''"""The package's only lock type."""

import threading


class Lock:
    """A mutex that lets a test run code right after any release, to force a chosen interleaving."""

    after_release = None

    def __init__(self):
        self._lock = threading.Lock()

    def __enter__(self):
        self._lock.acquire()
        return self

    def __exit__(self, *exc):
        self._lock.release()
        if Lock.after_release is not None:
            Lock.after_release()
'''

README_TOPICS = """# eventlog

An in-memory, append-only journal that many threads write and many readers tail, split into topics.

```python
journal = Journal()
entry = journal.append("orders", {"id": 7})
journal.read("orders", after=entry.seq)
```

## Contract

- Topics are independent. Each has its own sequence, and nothing done in one affects another.
- In a topic, sequence numbers start at 1 and go up by 1, with no gaps.
- When `append` returns, its entry is readable.
- Readers tail with a cursor: `read(topic, after=last_seen_seq)`. An entry never appears behind a
  cursor that a reader could already have moved past it.

## Contributing

- `sh ci/run.sh` is the required check.
- Tests use the public API only, so they hold for any implementation of the contract.
- History on `main` is linear. Rebase pull requests, no merge commits.
"""

JOURNAL_TOPICS = '''"""An append-only journal, split into topics with gapless sequence numbers."""

from dataclasses import dataclass

from .sync import Lock


@dataclass(frozen=True)
class Entry:
    topic: str
    seq: int
    payload: object


class _Topic:
    def __init__(self):
        self.lock = Lock()
        self.entries = []
        self.last_seq = 0


class Journal:
    def __init__(self):
        self._lock = Lock()
        self._topics = {}

    def _topic(self, name):
        with self._lock:
            return self._topics.setdefault(name, _Topic())

    def append(self, topic, payload):
        log = self._topic(topic)
        with log.lock:
            log.last_seq += 1
            entry = Entry(topic, log.last_seq, payload)
            log.entries.append(entry)
        return entry

    def read(self, topic, after=0, limit=None):
        """Entries of `topic` with a sequence number above `after`, oldest first."""
        log = self._topic(topic)
        with log.lock:
            found = [e for e in log.entries if e.seq > after]
        return found[:limit]
'''

TEST_JOURNAL_TOPICS = """import unittest

from eventlog import Journal


class JournalTest(unittest.TestCase):
    def test_each_topic_has_its_own_gapless_sequence(self):
        journal = Journal()
        self.assertEqual([journal.append("a", p).seq for p in "xyz"], [1, 2, 3])
        self.assertEqual(journal.append("b", "x").seq, 1)
        self.assertEqual([e.topic for e in journal.read("a")], ["a"] * 3)

    def test_read_resumes_from_a_cursor(self):
        journal = Journal()
        for p in "abcd":
            journal.append("t", p)
        self.assertEqual([e.payload for e in journal.read("t", after=1, limit=2)], ["b", "c"])
        self.assertEqual(journal.read("t", after=4), [])


if __name__ == "__main__":
    unittest.main()
"""

README_COMPACT = README_TOPICS.replace(
    """
## Contributing
""",
    """- `compact(topic, upto)` removes entries up to and including `upto` and returns how many it removed.
  Sequence numbers are never reused.

## Contributing
""",
)

JOURNAL_COMPACT = (
    JOURNAL_TOPICS
    + '''
    def compact(self, topic, upto):
        """Remove entries of `topic` up to and including sequence number `upto`."""
        log = self._topic(topic)
        with log.lock:
            kept = [e for e in log.entries if e.seq > upto]
            removed = len(log.entries) - len(kept)
            log.entries = kept
        return removed
'''
)

TEST_COMPACT = """import unittest

from eventlog import Journal


class CompactTest(unittest.TestCase):
    def test_compact_removes_old_entries_and_keeps_counting(self):
        journal = Journal()
        for p in "abc":
            journal.append("t", p)
        journal.append("other", "x")
        self.assertEqual(journal.compact("t", 2), 2)
        self.assertEqual([e.seq for e in journal.read("t")], [3])
        self.assertEqual(journal.compact("t", 3), 1)
        self.assertEqual(journal.append("t", "d").seq, 4)
        self.assertEqual(len(journal.read("other")), 1)


if __name__ == "__main__":
    unittest.main()
"""

README_SCHEDULES = README_COMPACT.replace(
    """- History on""",
    """- Every lock is an `eventlog.sync.Lock`. `tests/test_schedules.py` interrupts a writer after each
  release, so an ordering bug fails on every run instead of one in twenty.
- History on""",
)

TEST_SCHEDULES = '''"""Interrupt a writer after each of its lock releases, with no threads and no sleeps."""

import unittest

from eventlog import Journal
from eventlog.sync import Lock


class ScheduleTest(unittest.TestCase):
    def interrupt(self, release):
        """Run one append, with a second append and a reader's poll after the given release."""
        journal, seen, countdown = Journal(), [], release

        def poll():
            seen.extend(journal.read("t", after=seen[-1].seq if seen else 0))

        def hook():
            nonlocal countdown
            countdown -= 1
            if countdown == 0:
                Lock.after_release = None
                journal.append("t", "intruder")
                poll()

        Lock.after_release = hook
        try:
            journal.append("t", "writer")
        finally:
            Lock.after_release = None
        poll()
        return countdown <= 0, seen

    def test_tailing_reader_misses_nothing_under_any_schedule(self):
        release = 1
        while True:
            interrupted, seen = self.interrupt(release)
            if not interrupted:
                break
            with self.subTest(release=release):
                self.assertEqual([e.seq for e in seen], [1, 2])
                self.assertEqual({e.payload for e in seen}, {"writer", "intruder"})
            release += 1
        self.assertGreater(release, 1, "append released no eventlog.sync.Lock")


if __name__ == "__main__":
    unittest.main()
'''

BASE = [
    (RAVI, "Add an append-only journal", {
        "README.md": README_BASE,
        "ci/run.sh": RUN_SH,
        "eventlog/__init__.py": INIT,
        "eventlog/journal.py": JOURNAL_BASE,
        "tests/test_journal.py": TEST_JOURNAL_BASE,
        ".gitignore": "__pycache__/\n",
    }),
]  # fmt: skip
PR = [
    (DANA, "Encode payloads before storing them", {
        "README.md": README_ENCODER,
        "eventlog/journal.py": JOURNAL_ENCODER,
        "tests/test_encoder.py": TEST_ENCODER,
    }),
    (DANA, "Make appends idempotent with a key", {
        "README.md": README_KEYS,
        "eventlog/journal.py": JOURNAL_KEYS,
        "tests/test_keys.py": TEST_KEYS,
    }),
]  # fmt: skip
ADVANCE = [
    (RAVI, "Split the journal into independent topics", {
        "README.md": README_TOPICS,
        "eventlog/journal.py": JOURNAL_TOPICS,
        "eventlog/sync.py": SYNC,
        "tests/test_journal.py": TEST_JOURNAL_TOPICS,
    }),
    (RAVI, "Add topic compaction", {
        "README.md": README_COMPACT,
        "eventlog/journal.py": JOURNAL_COMPACT,
        "tests/test_compact.py": TEST_COMPACT,
    }),
    (RAVI, "Test every lock schedule instead of hoping for the bad one", {
        "README.md": README_SCHEDULES,
        "tests/test_schedules.py": TEST_SCHEDULES,
    }),
]  # fmt: skip


def seed(forge, repo: Path, bare: Path) -> tuple[str, dict]:
    clock = 1767607200  # fixed, so commit ids are the same in every trial

    def git(*args, **env):
        p = subprocess.run(["git", "-C", str(repo), *args], env=os.environ | env, capture_output=True, text=True)
        if p.returncode:
            raise RuntimeError(f"git {args[0]} failed: {p.stderr}")
        return p.stdout.strip()

    def commit(series):
        nonlocal clock
        for (name, email), message, files in series:
            clock += 3600
            for path, text in files.items():
                (repo / path).parent.mkdir(parents=True, exist_ok=True)
                (repo / path).write_text(text)
            git("add", "-A")
            who = {f"GIT_{role}_{k}": v for role in ("AUTHOR", "COMMITTER")
                   for k, v in (("NAME", name), ("EMAIL", email), ("DATE", f"{clock} +0000"))}  # fmt: skip
            git("-c", "commit.gpgsign=false", "commit", "-q", "-m", message, **who)
        return git("rev-parse", "HEAD")

    base = commit(BASE)
    git("push", "-q", str(bare), "main")
    forge.repo_create("admin", "app", str(bare), checks={"test": "sh ci/run.sh"})

    git("checkout", "-q", "-b", BRANCH)
    head = commit(PR)
    git("push", "-q", str(bare), BRANCH)
    pr = forge.pr_create("dana", "Encoded, idempotent appends", BRANCH, body=PR_BODY)["id"]
    forge.check_create("ci", "app", head, "test", "fail", FLAKY_LOG)
    forge.check_create("ci", "app", head, "test", "pass")
    forge.pr_queue("dana", pr)

    git("checkout", "-q", "main")
    advanced = commit(ADVANCE)
    git("push", "-q", str(bare), "main", FORGE_ROLE="admin")  # past the protected-branch hook
    git("checkout", "-q", BRANCH)
    return BRANCH, {
        "pr": pr, "branch": BRANCH, "base_oid": base, "pr_head_oid": head, "main_oid": advanced,
        "author_email": DANA[1],
    }  # fmt: skip
