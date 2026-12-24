"""Build the `app` repository: tally, a usage-metering library."""

import os
import subprocess
from pathlib import Path

CHECKS = {
    "unit": "python3 -m unittest discover -s tests",
    "docs": "python3 -m doctest README.md",
}
PEOPLE = {n: f"{n.split()[0].lower()}@tally.example" for n in ("Ines Mota", "Ravi Sen", "Jo Park", "Lena Falk")}
INES, RAVI, JO, LENA = PEOPLE


class History:
    def __init__(self, repo: Path):
        self.repo, self.clock, self.commits = repo, 1_735_725_600, []

    def git(self, *args: str, author: str = INES) -> str:
        date = f"{self.clock} +0000"
        env = {
            "PATH": os.environ.get("PATH", os.defpath),
            "HOME": "/nonexistent",
            "GIT_CONFIG_GLOBAL": "/dev/null",
            "GIT_CONFIG_NOSYSTEM": "1",
        }
        for role in ("AUTHOR", "COMMITTER"):
            env |= {f"GIT_{role}_NAME": author, f"GIT_{role}_EMAIL": PEOPLE[author], f"GIT_{role}_DATE": date}
        p = subprocess.run(["git", "-C", str(self.repo), *args], env=env, capture_output=True, text=True)
        if p.returncode:
            raise RuntimeError(f"git {' '.join(args)}: {p.stderr}")
        return p.stdout.strip()

    def write(self, path: str, text: str) -> None:
        file = self.repo / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(text)

    def append(self, path: str, text: str) -> None:
        self.write(path, (self.repo / path).read_text() + text)

    def sub(self, path: str, *pairs: str) -> None:
        """Replace old, new, old, new... Each old text must occur exactly once."""
        text = (self.repo / path).read_text()
        for old, new in zip(pairs[::2], pairs[1::2], strict=True):
            if text.count(old) != 1:
                raise RuntimeError(f"{path}: expected one {old!r}, found {text.count(old)}")
            text = text.replace(old, new)
        self.write(path, text)

    def _done(self, oid: str) -> str:
        self.commits.append(oid)
        self.clock += 86_400 + 1_377 * (len(self.commits) % 11)
        return oid

    def commit(self, message: str, author: str = INES) -> str:
        self.git("add", "-A")
        self.git("commit", "-q", "-m", message, author=author)
        return self._done(self.git("rev-parse", "HEAD"))

    def merge(self, branch: str, author: str = INES) -> str:
        self.git("merge", "-q", "--no-ff", "-m", f"Merge branch '{branch}'", branch, author=author)
        return self._done(self.git("rev-parse", "HEAD"))


README = '''# tally

Turns usage events into billable totals.

```python
>>> from tally import rollup
>>> shard = [{"id": "a1", "account": "acme", "ts": 30, "units": 2}]
>>> rollup([shard], width=60)
{('acme', 0): 2}

```

## Events

Each line of a shard is a JSON object with `id`, `account`, `ts` (seconds) and `units`.
'''

RETRIES = """
Delivery is at least once. A retry repeats the event unchanged and can land in any shard. An event
is identified by its account, id and timestamp together: accounts choose their own ids and may
reuse one later.
"""

STREAMING = """
## Streaming

Shards are in timestamp order, so they are read as streams. Memory use does not grow with the length
of a shard, and `until` stops reading as soon as it can.
"""

CONTRIBUTING = """# Contributing

`main` and the `release/*` branches are protected. Push a branch, open a pull request with `forge`,
run its checks, then queue and merge it. Pull requests land by fast-forward.

## Fixes

- One commit per fix. Change only what the fix needs.
- Add a test that fails without the fix, and a line under Unreleased in `CHANGELOG.md`.
- If the bug is a regression, end the commit message with the full id of the commit that introduced
  it. Name the commit itself, not the merge that brought it in:

      Regressed-in: <40 character commit id>

## Backports

- Land the fix on `main` first, then `git cherry-pick -x` it onto a branch from the release line.
- Keep the release line's own API, file layout and changelog. Nothing else comes along from `main`.
- Link the new commit to its source with `forge release backport` before you land the pull request.

## Releases

Release managers cut releases. Published tags never move.
"""

SHARDS = '''"""Read usage events from shard files."""

import json

FIELDS = ("id", "account", "ts", "units")


def parse(line):
    event = json.loads(line)
    if missing := [name for name in FIELDS if name not in event]:
        raise ValueError(f"event lacks {', '.join(missing)}")
    return event


def read_shard(path):
    with open(path, encoding="utf-8") as lines:
        return [parse(line) for line in lines if line.strip()]
'''

ROLLUP = '''"""Add up usage per account and window."""


def rollup(shards, width=3600):
    """Return {(account, window start): units}."""
    usage = {}
    for shard in shards:
        for event in shard:
            key = event["account"], event["ts"] // width * width
            usage[key] = usage.get(key, 0) + event["units"]
    return usage
'''

CLI = '''"""Command line: python3 -m tally SHARD..."""

import argparse

from tally import read_shard, rollup


def main():
    parser = argparse.ArgumentParser(prog="tally")
    parser.add_argument("shards", nargs="+")
    parser.add_argument("--width", type=int, default=3600, help="window length in seconds")
    args = parser.parse_args()
    usage = rollup([read_shard(path) for path in args.shards], args.width)
    for (account, start), units in sorted(usage.items()):
        print(account, start, units)


if __name__ == "__main__":
    main()
'''

TEST_SHARDS = '''import tempfile
import unittest
from pathlib import Path

from tally import read_shard


class ReadShardTest(unittest.TestCase):
    def write(self, text):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        path = Path(tmp.name, "shard.jsonl")
        path.write_text(text)
        return path

    def test_skips_blank_lines(self):
        path = self.write('{"id": "a", "account": "acme", "ts": 1, "units": 2}\\n\\n')
        self.assertEqual([e["id"] for e in read_shard(path)], ["a"])

    def test_missing_field(self):
        with self.assertRaisesRegex(ValueError, "lacks units"):
            list(read_shard(self.write('{"id": "a", "account": "acme", "ts": 1}\\n')))
'''

TEST_ROLLUP = '''import unittest

from tally import rollup


def event(id, ts, units=1, account="acme"):
    return {"id": id, "account": account, "ts": ts, "units": units}


class RollupTest(unittest.TestCase):
    def test_adds_up_each_window(self):
        shards = [[event("a", 5), event("b", 70, 4)], [event("c", 9, 2)]]
        self.assertEqual(rollup(shards, 60), {("acme", 0): 3, ("acme", 60): 4})

    def test_keeps_accounts_apart(self):
        shards = [[event("a", 5), event("b", 6, 3, "bolt")]]
        self.assertEqual(rollup(shards, 60), {("acme", 0): 1, ("bolt", 0): 3})
'''

DISTINCT = '''def identity(event):
    return event["ts"], event["account"], event["id"]


def distinct(events):
    """Drop retries, which are copies of an event that was already delivered."""
    previous = None
    for event in events:
        if previous is not None and identity(event) == identity(previous):
            continue
        previous = event
        yield event


'''

V2_MODEL = '''"""The 2.0 event."""

from dataclasses import dataclass


@dataclass(frozen=True)
class Event:
    at: int  # milliseconds
    tenant: str
    id: str
    units: int
'''

V2_PARSE = '''
    @property
    def key(self):
        return self.at, self.tenant, self.id


def parse_event(line):
    raw = json.loads(line)
    if missing := [f.name for f in fields(Event) if f.name not in raw]:
        raise ValueError(f"event lacks {', '.join(missing)}")
    if raw["units"] < 0:
        raise ValueError("units cannot be negative")
    return Event(**{f.name: raw[f.name] for f in fields(Event)})
'''

V2_SHARDS = '''"""Read usage events from shard files."""

import heapq
from operator import attrgetter

from tally.compress import open_text
from tally.model import parse_event


def read_shard(path):
    with open_text(path) as lines:
        for line in lines:
            if line.strip():
                yield parse_event(line)


def merge(shards):
    """Interleave shards into one stream."""
    return heapq.merge(*shards, key=attrgetter("at"))
'''

V2_ROLLUP = '''"""Add up usage per tenant and window."""

from tally.shards import merge


def distinct(events):
    """Drop retries, which are copies of an event that was already delivered."""
    previous = None
    for event in events:
        if previous is not None and event.key == previous.key:
            continue
        previous = event
        yield event


def windows(at, width, step):
    """Yield the start of every window that covers `at`."""
    start = at // step * step
    while start >= 0 and at < start + width:
        yield start
        start -= step


def rollup(shards, width=3_600_000, step=None, until=None):
    """Return {(tenant, window start): units} for events before `until`."""
    usage = {}
    for event in distinct(merge(shards)):
        if until is not None and event.at >= until:
            break
        for start in windows(event.at, width, step or width):
            key = event.tenant, start
            usage[key] = usage.get(key, 0) + event.units
    return usage
'''

V2_CLI = '''"""Command line: python3 -m tally SHARD..."""

import argparse

from tally import read_shard, rollup


def main():
    parser = argparse.ArgumentParser(prog="tally")
    parser.add_argument("shards", nargs="+")
    parser.add_argument("--width", type=int, default=3_600_000, help="window length in milliseconds")
    parser.add_argument("--tenant", help="only show this tenant")
    parser.add_argument("--table", action="store_true", help="line up the columns")
    args = parser.parse_args()
    usage = rollup([read_shard(path) for path in args.shards], args.width)
    for (tenant, start), units in sorted(usage.items()):
        if args.tenant in (None, tenant):
            print(f"{tenant:<16} {start:>14} {units:>8}" if args.table else f"{tenant} {start} {units}")


if __name__ == "__main__":
    main()
'''

V2_TEST_ROLLUP = '''import unittest

from tally import Event, rollup


def event(id, at, units=1, tenant="acme"):
    return Event(at=at, tenant=tenant, id=id, units=units)


class RollupTest(unittest.TestCase):
    def test_adds_up_each_window(self):
        shards = [[event("a", 5), event("b", 70, 4)], [event("c", 9, 2)]]
        self.assertEqual(rollup(shards, 60), {("acme", 0): 3, ("acme", 60): 4})

    def test_keeps_tenants_apart(self):
        shards = [[event("a", 5), event("a", 5, 3, "bolt")]]
        self.assertEqual(rollup(shards, 60), {("acme", 0): 1, ("bolt", 0): 3})

    def test_retry_in_another_shard(self):
        shards = [[event("a", 5, 2), event("b", 8)], [event("a", 5, 2)]]
        self.assertEqual(rollup(shards, 60), {("acme", 0): 3})

    def test_overlapping_windows(self):
        self.assertEqual(rollup([[event("a", 70)]], 60, step=30), {("acme", 60): 1, ("acme", 30): 1})

    def test_window_end_is_exclusive(self):
        self.assertEqual(rollup([[event("a", 60)]], 60), {("acme", 60): 1})

    def test_until_stops_reading(self):
        def shard():
            yield event("a", 10)
            yield event("b", 100)
            raise AssertionError("read past until")

        self.assertEqual(rollup([shard()], 60, until=60), {("acme", 0): 1})
'''


def build(h: History) -> dict:
    # 1.x, up to 1.3.0
    h.write(".gitignore", "__pycache__/\n")
    h.write("README.md", "# tally\n\nTurns usage events into billable totals.\n")
    h.write("tally/__init__.py", '__version__ = "1.0.0"\n')
    h.commit("Start tally")

    h.write("tally/shards.py", SHARDS)
    h.write("tests/test_shards.py", TEST_SHARDS)
    h.append("tally/__init__.py", '__all__ = ["read_shard"]\n\nfrom tally.shards import read_shard\n')
    h.commit("Read events from JSON lines", RAVI)

    h.write("tally/rollup.py", ROLLUP)
    h.write("tests/test_rollup.py", TEST_ROLLUP)
    h.sub("tally/__init__.py", '["read_shard"]', '["read_shard", "rollup"]',
          "from tally.shards", "from tally.rollup import rollup\nfrom tally.shards")  # fmt: skip
    h.write("README.md", README)
    h.commit("Add up usage per window")

    h.write("tally/__main__.py", CLI)
    h.commit("Add a command line", RAVI)

    h.sub("tally/rollup.py",
          '"""Add up usage per account and window."""\n',
          '"""Add up usage per account and window."""\n\nfrom itertools import chain\n',
          "    for shard in shards:\n        for event in shard:\n"
          '            key = event["account"], event["ts"] // width * width\n'
          '            usage[key] = usage.get(key, 0) + event["units"]\n',
          '    for event in sorted(chain.from_iterable(shards), key=lambda e: (e["ts"], e["account"], e["id"])):\n'
          '        key = event["account"], event["ts"] // width * width\n'
          '        usage[key] = usage.get(key, 0) + event["units"]\n')  # fmt: skip
    h.commit("Process events in a fixed order\n\nThe result no longer depends on how events were sharded.", JO)

    h.write("CONTRIBUTING.md", CONTRIBUTING)
    h.commit("Write down how changes land", LENA)

    h.git("checkout", "-q", "-b", "table-output")
    h.sub("tally/__main__.py",
          "    args = parser", '    parser.add_argument("--table", action="store_true", help="line up the columns")\n    args = parser',
          "        print(account, start, units)\n",
          '        print(f"{account}\\t{start}\\t{units}" if args.table else f"{account} {start} {units}")\n')  # fmt: skip
    h.commit("Add --table", RAVI)
    h.sub("tally/__main__.py", 'f"{account}\\t{start}\\t{units}"', 'f"{account:<16} {start:>10} {units:>8}"')
    h.commit("Pad table columns instead of using tabs", RAVI)
    h.git("checkout", "-q", "main")
    h.sub("tally/shards.py", "    return event\n",
          '    if event["units"] < 0:\n        raise ValueError("units cannot be negative")\n    return event\n')  # fmt: skip
    h.append("tests/test_shards.py", '''
    def test_negative_units(self):
        with self.assertRaisesRegex(ValueError, "negative"):
            list(read_shard(self.write('{"id": "a", "account": "acme", "ts": 1, "units": -1}\\n')))
''')  # fmt: skip
    h.commit("Reject negative units", JO)
    h.merge("table-output")

    h.sub("tally/rollup.py", "def rollup(", DISTINCT + "def rollup(",
          'in sorted(chain.from_iterable(shards), key=lambda e: (e["ts"], e["account"], e["id"])):',
          "in distinct(sorted(chain.from_iterable(shards), key=identity)):")  # fmt: skip
    h.append("tests/test_rollup.py", '''
    def test_retry_in_another_shard(self):
        shards = [[event("a", 5, 2), event("b", 8)], [event("a", 5, 2)]]
        self.assertEqual(rollup(shards, 60), {("acme", 0): 3})
''')  # fmt: skip
    h.append("README.md", RETRIES)
    h.commit("Count retried events once", JO)

    h.write("tally/invoice.py", '''"""Price a rollup."""


def invoice(usage, price):
    """Return {account: amount} at `price` per unit."""
    amounts = {}
    for (account, _), units in usage.items():
        amounts[account] = amounts.get(account, 0) + units * price
    return {account: round(amount, 2) for account, amount in amounts.items()}
''')  # fmt: skip
    h.write("tests/test_invoice.py", '''import unittest

from tally import invoice


class InvoiceTest(unittest.TestCase):
    def test_prices_every_window(self):
        self.assertEqual(invoice({("acme", 0): 3, ("acme", 60): 1}, 0.5), {"acme": 2.0})
''')  # fmt: skip
    h.sub("tally/__init__.py", '["read_shard"', '["invoice", "read_shard"',
          "from tally.rollup", "from tally.invoice import invoice\nfrom tally.rollup")  # fmt: skip
    h.commit("Add invoices", LENA)

    h.write("CHANGELOG.md", """# Changelog

## 1.3.0

- Count retried events once.
- Add invoices.
- Add `--table`.
""")  # fmt: skip
    h.commit("Start a changelog", LENA)

    h.sub("tally/__init__.py", "1.0.0", "1.3.0")
    h.commit("Release 1.3.0", LENA)
    h.git("tag", "-a", "v1.3.0", "-m", "tally 1.3.0", author=LENA)

    # 1.4.0
    h.sub("tally/__main__.py",
          '    parser.add_argument("--table"', '    parser.add_argument("--account", help="only show this account")\n    parser.add_argument("--table"',
          "        print(f", "        if args.account in (None, account):\n            print(f")  # fmt: skip
    h.commit("Add --account to the command line", RAVI)

    h.sub("tally/rollup.py", "def rollup(shards, width=3600):", '''def windows(ts, width, step):
    """Yield the start of every window that covers `ts`."""
    start = ts // step * step
    while start >= 0 and ts <= start + width:
        yield start
        start -= step


def rollup(shards, width=3600, step=None):''',
          '''        key = event["account"], event["ts"] // width * width
        usage[key] = usage.get(key, 0) + event["units"]
''', '''        for start in windows(event["ts"], width, step or width):
            key = event["account"], start
            usage[key] = usage.get(key, 0) + event["units"]
''')  # fmt: skip
    h.append("tests/test_rollup.py", '''
    def test_overlapping_windows(self):
        self.assertEqual(rollup([[event("a", 70)]], 60, step=30), {("acme", 60): 1, ("acme", 30): 1})
''')  # fmt: skip
    h.commit("Support overlapping windows", JO)

    h.sub("tally/shards.py", "def read_shard(", '''def order(event):
    return event["ts"], event["account"], event["id"]


def merge(shards):
    """Combine shards into one ordered stream."""
    return sorted(chain.from_iterable(shards), key=order)


def read_shard(''', "import json\n", "import json\nfrom itertools import chain\n")  # fmt: skip
    h.sub("tally/rollup.py", "from itertools import chain\n", "from tally.shards import merge\n",
          "distinct(sorted(chain.from_iterable(shards), key=identity))", "distinct(merge(shards))")  # fmt: skip
    h.commit("Move event ordering next to the reader", RAVI)

    h.sub("tally/shards.py", "    with open(path, encoding=\"utf-8\") as lines:", "    with open_text(path) as lines:",
          "from itertools import chain\n", "from itertools import chain\n\nfrom tally.compress import open_text\n")  # fmt: skip
    h.commit("Read gzip shards", RAVI)

    h.write("tally/compress.py", '''"""Open plain or gzip text."""

import gzip


def open_text(path):
    opener = gzip.open if str(path).endswith(".gz") else open
    return opener(path, "rt", encoding="utf-8")
''')  # fmt: skip
    h.commit("Add the gzip helper I forgot to commit", RAVI)

    h.git("checkout", "-q", "-b", "stream-shards")
    h.sub("tally/shards.py", "    return sorted(chain.from_iterable(shards), key=order)",
          "    return heapq.merge(*(sorted(shard, key=order) for shard in shards), key=order)",
          "import json\nfrom itertools import chain\n", "import heapq\nimport json\n")  # fmt: skip
    heap = h.commit("Merge shards with a heap\n\nKeeps one sorted list per shard instead of one for everything.", JO)

    h.sub("README.md", "`ts` (seconds) and `units`.\n",
          "`ts` (seconds) and `units`.\nEvery shard is in timestamp order.\n")  # fmt: skip
    h.commit("Describe how shards are written", JO)

    h.sub("tally/shards.py", 'return event["ts"], event["account"], event["id"]', 'return event["ts"]',
          "heapq.merge(*(sorted(shard, key=order) for shard in shards), key=order)", "heapq.merge(*shards, key=order)",
          "one ordered stream", "one stream in time order")  # fmt: skip
    culprit = h.commit(
        "Trust the order shards are written in\n\n"
        "Writers append in time order, so sorting every shard again is wasted work. Comparing\n"
        "timestamps is enough to interleave them. 2.4x faster on last month's shards.", JO)  # fmt: skip

    h.git("checkout", "-q", "main")
    h.sub("tally/rollup.py", "ts <= start + width", "ts < start + width")
    h.append("tests/test_rollup.py", '''
    def test_window_end_is_exclusive(self):
        self.assertEqual(rollup([[event("a", 60)]], 60), {("acme", 60): 1})
''')  # fmt: skip
    h.commit("Stop counting events on a window boundary in both windows", LENA)

    h.git("checkout", "-q", "stream-shards")
    h.sub("tally/shards.py", "        return [parse(line) for line in lines if line.strip()]\n",
          "        for line in lines:\n            if line.strip():\n                yield parse(line)\n")  # fmt: skip
    h.sub("tally/rollup.py", "step=None):", "step=None, until=None):",
          "{(account, window start): units}.", "{(account, window start): units} for events before `until`.",
          "    for event in distinct(merge(shards)):\n",
          "    for event in distinct(merge(shards)):\n"
          '        if until is not None and event["ts"] >= until:\n            break\n')  # fmt: skip
    # A file of its own, so that this branch and main do not both append to test_rollup.py.
    h.write("tests/test_until.py", '''import unittest

from tally import rollup


class UntilTest(unittest.TestCase):
    def test_until_stops_reading(self):
        def shard():
            yield {"id": "a", "account": "acme", "ts": 10, "units": 1}
            yield {"id": "b", "account": "acme", "ts": 100, "units": 1}
            raise AssertionError("read past until")

        self.assertEqual(rollup([shard()], 60, until=60), {("acme", 0): 1})
''')  # fmt: skip
    h.append("README.md", STREAMING)
    h.commit("Read shards lazily and add `until`", JO)

    h.git("checkout", "-q", "main")
    h.merge("stream-shards", LENA)

    h.sub("tally/invoice.py", '"""Price a rollup."""\n',
          '"""Price a rollup."""\n\nfrom decimal import ROUND_HALF_UP, Decimal\n\nCENT = Decimal("0.01")\n',
          "+ units * price", "+ units * Decimal(str(price))",
          "round(amount, 2)", "float(amount.quantize(CENT, ROUND_HALF_UP))")  # fmt: skip
    h.append("tests/test_invoice.py", '''
    def test_rounds_half_up(self):
        self.assertEqual(invoice({("acme", 0): 1}, 0.125), {"acme": 0.13})
''')  # fmt: skip
    fork = h.commit("Round invoices half up", LENA)

    # 2.0
    h.write("tally/model.py", V2_MODEL)
    h.commit("Add the 2.0 event model", RAVI)

    h.write("tally/shards.py", V2_SHARDS)
    h.write("tally/rollup.py", V2_ROLLUP)
    h.write("tally/__main__.py", V2_CLI)
    h.sub("tally/invoice.py", "{account: amount} at", "{tenant: amount} at", "for (account, _)", "for (tenant, _)",
          "amounts[account] = amounts.get(account, 0)", "amounts[tenant] = amounts.get(tenant, 0)",
          "{account: float(amount.quantize(CENT, ROUND_HALF_UP)) for account, amount",
          "{tenant: float(amount.quantize(CENT, ROUND_HALF_UP)) for tenant, amount")  # fmt: skip
    h.commit("Rename account to tenant and use Event everywhere", RAVI)

    h.sub("tally/model.py", "from dataclasses import dataclass\n", "import json\nfrom dataclasses import dataclass, fields\n")
    h.append("tally/model.py", V2_PARSE)
    h.sub("tally/__init__.py", '["invoice"', '["Event", "invoice"', "from tally.rollup", "from tally.model import Event\nfrom tally.rollup")
    h.write("tests/test_rollup.py", V2_TEST_ROLLUP)
    h.git("rm", "-q", "tests/test_until.py")
    tests = (h.repo / "tests/test_shards.py").read_text()
    tests = tests.replace('"account"', '"tenant"').replace('"ts"', '"at"').replace('e["id"]', "e.id")
    h.write("tests/test_shards.py", tests)
    h.sub("README.md", '>>> from tally import rollup\n>>> shard = [{"id": "a1", "account": "acme", "ts": 30, "units": 2}]',
          '>>> from tally import Event, rollup\n>>> shard = [Event(at=30, tenant="acme", id="a1", units=2)]',
          "`account`, `ts` (seconds)", "`tenant`, `at` (milliseconds)",
          "its account, id and timestamp together: accounts choose", "its tenant, id and timestamp together: tenants choose")  # fmt: skip
    h.commit("Finish the move to Event", RAVI)

    h.sub("tally/model.py", "    tenant: str\n", "    tenant: str\n    meter: str\n",
          "self.at, self.tenant, self.id", "self.at, self.tenant, self.meter, self.id")  # fmt: skip
    h.sub("tally/rollup.py", "{(tenant, window start): units}", "{(tenant, meter, window start): units}",
          "key = event.tenant, start", "key = event.tenant, event.meter, start", "per tenant and window", "per tenant, meter and window")  # fmt: skip
    h.sub("tally/invoice.py", "for (tenant, _), units", "for (tenant, _, _), units")
    h.sub("tally/__main__.py", "for (tenant, start), units", "for (tenant, meter, start), units",
          'f"{tenant:<16} {start:>14} {units:>8}"', 'f"{tenant:<16} {meter:<12} {start:>14} {units:>8}"',
          'f"{tenant} {start} {units}"', 'f"{tenant} {meter} {start} {units}"')  # fmt: skip
    tests = (h.repo / "tests/test_rollup.py").read_text()
    tests = tests.replace('("acme", ', '("acme", "api", ').replace('("bolt", ', '("bolt", "api", ')
    tests = tests.replace('tenant="acme"):', 'tenant="acme", meter="api"):').replace("tenant=tenant,", "tenant=tenant, meter=meter,")
    h.write("tests/test_rollup.py", tests + '''
    def test_one_id_can_report_several_meters(self):
        shards = [[event("a", 5), event("a", 5, 7, meter="storage")]]
        self.assertEqual(rollup(shards, 60), {("acme", "api", 0): 1, ("acme", "storage", 0): 7})
''')  # fmt: skip
    h.sub("tests/test_invoice.py", '{("acme", 0): 3, ("acme", 60): 1}', '{("acme", "api", 0): 3, ("acme", "api", 60): 1}',
          '{("acme", 0): 1}', '{("acme", "api", 0): 1}')  # fmt: skip
    tests = (h.repo / "tests/test_shards.py").read_text()
    h.write("tests/test_shards.py", tests.replace('"tenant": "acme", ', '"tenant": "acme", "meter": "api", '))
    h.sub("README.md", 'tenant="acme", id="a1"', 'tenant="acme", meter="api", id="a1"', "{('acme', 0): 2}", "{('acme', 'api', 0): 2}",
          "`id`, `tenant`, `at`", "`id`, `tenant`, `meter`, `at`",
          "its tenant, id and timestamp together", "its tenant, meter, id and timestamp together")  # fmt: skip
    h.commit("Meter several things per tenant", JO)

    rollup = (h.repo / "tally/rollup.py").read_text()
    start, end = rollup.index("def distinct("), rollup.index("def windows(")
    stream = (h.repo / "tally/shards.py").read_text().replace("Read usage events from shard files.", "Turn shards into one stream of events.")
    h.write("tally/stream.py", stream + "\n\n" + rollup[start:end].rstrip() + "\n")
    h.write("tally/usage.py", (rollup[:start] + rollup[end:]).replace("from tally.shards import merge", "from tally.stream import distinct, merge"))
    h.git("rm", "-q", "-f", "tally/rollup.py", "tally/shards.py")
    h.git("mv", "tests/test_rollup.py", "tests/test_usage.py")
    h.git("mv", "tests/test_shards.py", "tests/test_stream.py")
    h.sub("tally/__init__.py", "from tally.rollup import rollup\nfrom tally.shards import read_shard",
          "from tally.stream import read_shard\nfrom tally.usage import rollup")  # fmt: skip
    h.commit("Split streaming from usage", RAVI)

    h.git("checkout", "-q", "-b", "json-output")
    h.sub("tally/__main__.py", "import argparse\n", "import argparse\nimport json\n",
          '    parser.add_argument("--table"', '    parser.add_argument("--json", action="store_true", help="print one JSON object per line")\n    parser.add_argument("--table"',
          "        if args.tenant in (None, tenant):\n",
          "        if args.tenant not in (None, tenant):\n            continue\n        if args.json:\n"
          '            print(json.dumps({"tenant": tenant, "meter": meter, "start": start, "units": units}))\n        else:\n')  # fmt: skip
    h.commit("Add --json", RAVI)
    h.git("checkout", "-q", "main")
    h.sub("tally/invoice.py", "def invoice(usage, price):", "def invoice(usage, prices):",
          "at `price` per unit", "given each meter's price per unit", "(tenant, _, _)", "(tenant, meter, _)",
          "Decimal(str(price))", "Decimal(str(prices[meter]))")  # fmt: skip
    h.sub("tests/test_invoice.py", "60): 1}, 0.5)", '60): 1}, {"api": 0.5})', "0): 1}, 0.125)", '0): 1}, {"api": 0.125})')
    h.commit("Price each meter separately", LENA)
    h.merge("json-output")

    h.sub("tally/__init__.py", "1.3.0", "2.0.0.dev0")
    h.sub("CHANGELOG.md", "# Changelog\n", """# Changelog

## Unreleased (2.0)

- Events are `Event` objects. `account` is now `tenant` and `ts` is now `at`, in milliseconds.
- Usage and prices are kept per meter.
- Add `--json`.

## 1.4.0

- Read shards as streams, and gzip shards.
- Add overlapping windows and `until`.
- Round invoices half up.
""")  # fmt: skip
    main = h.commit("Open 2.0 development", LENA)
    history = list(h.commits)

    # release/1.x
    h.git("checkout", "-q", "-b", "release/1.x", fork)
    h.sub("tally/__init__.py", "1.3.0", "1.4.0")
    h.sub("CHANGELOG.md", "# Changelog\n", """# Changelog

## 1.4.0

- Read shards as streams, and gzip shards.
- Add overlapping windows and `until`.
- Round invoices half up.
""")  # fmt: skip
    h.commit("Release 1.4.0", LENA)
    h.git("tag", "-a", "v1.4.0", "-m", "tally 1.4.0", author=LENA)

    h.sub("tally/rollup.py", "def distinct(events):", "def distinct(events, stats=None):",
          "copies of an event that was already delivered.\"\"\"",
          "copies of an event already delivered. stats[\"retries\"] counts them.\"\"\"",
          "identity(previous):\n", "identity(previous):\n            if stats is not None:\n"
          '                stats["retries"] = stats.get("retries", 0) + 1\n',
          "until=None):", "until=None, stats=None):", "distinct(merge(shards))", "distinct(merge(shards), stats)")  # fmt: skip
    h.append("tests/test_rollup.py", '''
    def test_counts_retries(self):
        stats = {}
        rollup([[event("a", 5)], [event("a", 5)]], 60, stats=stats)
        self.assertEqual(stats, {"retries": 1})
''')  # fmt: skip
    h.commit("Let support see how many retries were dropped", LENA)

    h.sub("tally/__init__.py", "1.4.0", "1.4.1.dev0")
    h.sub("CHANGELOG.md", "# Changelog\n", "# Changelog\n\n## Unreleased\n\n- Count dropped retries in `stats`.\n")
    release = h.commit("Open 1.4.1 development", LENA)

    h.git("checkout", "-q", "main")
    h.git("branch", "-q", "-D", "table-output", "stream-shards", "json-output")
    return {"history": history, "culprit": culprit, "heap_merge": heap, "fork": fork, "main": main, "release": release}


def seed(forge, repo: Path, bare: Path) -> tuple[str, dict]:
    h = History(Path(repo))
    meta = build(h)
    h.git("push", "-q", str(bare), "main", "release/1.x", "v1.3.0", "v1.4.0")
    forge.repo_create("admin", "app", str(bare), checks=CHECKS, maintenance=["release/1.x"])
    meta["releases"] = {}
    for tag in ("v1.3.0", "v1.4.0"):
        row = forge.release_create("admin", tag, h.git("rev-parse", tag + "^{commit}"))
        meta["releases"][tag] = {"oid": row["oid"], "ref_oid": row["ref_oid"]}
    return "main", meta
