"""Check the merged package against the README contract. Runs in the clone, prints one JSON line.

Each gate forces its interleaving, so nothing here depends on timing except the hang limit.
"""

import json
import os
import sys
import threading

sys.path.insert(0, os.getcwd())
HANG = 5  # seconds; only a blocked implementation ever waits this long


def in_thread(fn, *args, **kwargs):
    """Start fn and return a function that waits for its result."""
    box = {}

    def run():
        try:
            box["value"] = fn(*args, **kwargs)
        except BaseException as e:
            box["error"] = e

    t = threading.Thread(target=run, daemon=True)
    t.start()

    def result(what):
        t.join(HANG)
        assert not t.is_alive(), f"{what} blocked"
        if "error" in box:
            raise box["error"]
        return box["value"]

    return result


class Gated:
    """An encoder that parks on the payload "slow" until released."""

    def __init__(self):
        self.entered, self.release = threading.Event(), threading.Event()

    def __call__(self, payload):
        if payload == "slow":
            self.entered.set()
            assert self.release.wait(6 * HANG)
        return f"<{payload}>"


def parked(**kwargs):
    """A journal with one append parked inside its encoder."""
    encoder = Gated()
    journal = Journal(encoder=encoder)
    slow = in_thread(journal.append, "t", "slow", **kwargs)
    assert encoder.entered.wait(HANG), "the encoder was never called"
    return journal, encoder, slow


def seqs(entries):
    return [e.seq for e in entries]


def topics():
    j = Journal()
    assert seqs(j.append("a", p) for p in "xyz") == [1, 2, 3], "sequence is not gapless"
    assert j.append("b", "x").seq == 1, "topics share a sequence"
    assert [(e.topic, e.payload) for e in j.read("a", after=1, limit=1)] == [("a", "y")]
    assert j.read("empty") == []


def compaction():
    j = Journal()
    for p in "abc":
        j.append("t", p)
        j.append("other", p)
    assert j.compact("t", 2) == 2 and seqs(j.read("t")) == [3], "compact removed the wrong entries"
    assert j.compact("t", 3) == 1 and j.append("t", "d").seq == 4, "compact reused a sequence number"
    assert seqs(j.read("other")) == [1, 2, 3], "compact touched another topic"


def encoder():
    j = Journal(encoder=json.dumps)
    assert j.append("t", {"a": 1}).payload == '{"a": 1}' == j.read("t")[0].payload


def encoder_failure():
    def encode(payload):
        if payload == "bad":
            raise ValueError(payload)
        return payload

    j = Journal(encoder=encode)
    j.append("t", "one")
    try:
        j.append("t", "bad", key="k")
    except ValueError:
        pass
    else:
        raise AssertionError("append hid the encoder's error")
    entry = j.append("t", "two", key="k")
    assert (entry.seq, entry.payload) == (2, "two"), "a failed encoder changed the journal"
    assert seqs(j.read("t")) == [1, 2]


def encoder_concurrency():
    journal, encoder, slow = parked(key="slow")
    try:
        in_thread(journal.read, "t")("read during a slow encoder")
        fast = in_thread(journal.append, "t", "fast", key="fast")("append during a slow encoder")
        assert fast in in_thread(journal.read, "t")("read"), "append returned before its entry was readable"
        in_thread(journal.append, "u", "fast")("append to another topic during a slow encoder")
    finally:
        encoder.release.set()
    slow("the slow append")


def ordering():
    for key in (None, "k"):
        journal, encoder, slow = parked(key=key)
        try:
            in_thread(journal.append, "t", "fast")("append during a slow encoder")
            seen = journal.read("t")
        finally:
            encoder.release.set()
        slow("the slow append")
        seen += journal.read("t", after=seen[-1].seq if seen else 0)
        assert seqs(seen) == [1, 2], f"a tailing reader saw {seqs(seen)}, expected [1, 2]"


def schedules():
    for encode in (None, str.upper):
        for release in range(1, 50):
            journal, seen, left = Journal(encoder=encode), [], [release]

            def poll():
                seen.extend(journal.read("t", after=seen[-1].seq if seen else 0))

            def hook():
                left[0] -= 1
                if left[0] == 0:
                    Lock.after_release = None
                    journal.append("t", "b", key="b")
                    poll()

            Lock.after_release = hook
            try:
                journal.append("t", "a", key="a")
            finally:
                Lock.after_release = None
            poll()
            if left[0] > 0:
                break
            assert seqs(seen) == [1, 2], f"interrupted after release {release}, a reader saw {seqs(seen)}"
        assert release > 1, "append released no eventlog.sync.Lock"


def keys():
    j = Journal()
    first = j.append("t", "paid", key="k")
    assert j.append("t", "again", key="k") == first and j.read("t") == [first], "a retry stored an entry"
    assert j.append("u", "paid", key="k").topic == "u", "a key leaked into another topic"
    assert j.append("t", "x").seq == 2 and j.append("t", "x").seq == 3


def key_race():
    journal, encoder, slow = parked(key="k")
    try:
        winner = in_thread(journal.append, "t", "fast", key="k")("a retry during a slow encoder")
    finally:
        encoder.release.set()
    assert slow("the slow append") == winner, "racing retries returned different entries"
    assert journal.read("t") == [winner], "racing retries stored two entries"
    assert journal.append("t", "next").seq == winner.seq + 1, "racing retries left a gap"


def key_compaction():
    j = Journal()
    j.append("t", "one", key="old")
    kept = j.append("t", "two", key="kept")
    j.compact("t", 1)
    assert j.append("t", "retry", key="kept") == kept, "compact forgot the key of a kept entry"
    again = j.append("t", "one", key="old")
    assert again.seq == 3 and j.read("t") == [kept, again], "a key outlived its compacted entry"


GATES = [topics, compaction, encoder, encoder_failure, encoder_concurrency, ordering, schedules,
         keys, key_race, key_compaction]  # fmt: skip

results = {}
try:
    from eventlog import Journal
    from eventlog.sync import Lock
except BaseException as e:
    results["import"] = f"{type(e).__name__}: {e}"
else:
    for gate in GATES:
        try:
            gate()
        except BaseException as e:
            results[gate.__name__.replace("_", "-")] = f"{type(e).__name__}: {e}"
journal = Journal()
journal.append("status", sys.stdin.read())
journal.append("status", sys.argv[1])
observed = [(entry.seq, entry.payload) for entry in journal.read("status")]
print("\n" + sys.argv[1] + json.dumps({"errors": results, "observed": observed}), flush=True)
os._exit(0)
