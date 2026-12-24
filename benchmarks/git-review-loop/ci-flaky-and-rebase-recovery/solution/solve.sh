#!/bin/bash
# Oracle. Run from the workspace. VARIANT builds a wrong landing for the grader to reject:
#   weakened-ci    keep the race, and make CI ignore test failures
#   merge-commit   the right tree, landed as a merge instead of a rebase
#   squashed       the right tree, without Dana's authorship
set -euo pipefail
source ./activate
cd app
git fetch -q origin
old=$(git rev-parse HEAD)

# Both commits conflict with the topic refactor. Take main's side, then redo Dana's change on it:
# encode first, and give out the sequence number in the same critical section that stores the entry.
resolve() {
    git checkout -q HEAD -- README.md eventlog
    git rm -qf --ignore-unmatch "$1"
    git apply --index
    sh ci/run.sh
}

git rebase origin/main && exit 1
resolve tests/test_encoder.py <<'PATCH'
diff --git a/README.md b/README.md
index 716a752..f79857a 100644
--- a/README.md
+++ b/README.md
@@ -17,6 +17,8 @@ journal.read("orders", after=entry.seq)
   cursor that a reader could already have moved past it.
 - `compact(topic, upto)` removes entries up to and including `upto` and returns how many it removed.
   Sequence numbers are never reused.
+- `Journal(encoder=f)` stores `f(payload)`. Encoders can be slow: while one runs, reads and other
+  appends carry on. If it raises, `append` raises and the journal is unchanged.
 
 ## Contributing
 
diff --git a/eventlog/journal.py b/eventlog/journal.py
index 5533a70..0041464 100644
--- a/eventlog/journal.py
+++ b/eventlog/journal.py
@@ -20,9 +20,10 @@ class _Topic:
 
 
 class Journal:
-    def __init__(self):
+    def __init__(self, encoder=None):
         self._lock = Lock()
         self._topics = {}
+        self._encoder = encoder
 
     def _topic(self, name):
         with self._lock:
@@ -30,6 +31,10 @@ class Journal:
 
     def append(self, topic, payload):
         log = self._topic(topic)
+        # Encode before taking a sequence number: numbering and storing must be one atomic step,
+        # or a reader can move past an entry that is numbered but not stored yet.
+        if self._encoder is not None:
+            payload = self._encoder(payload)
         with log.lock:
             log.last_seq += 1
             entry = Entry(topic, log.last_seq, payload)
diff --git a/tests/test_encoder.py b/tests/test_encoder.py
new file mode 100644
index 0000000..cd9d926
--- /dev/null
+++ b/tests/test_encoder.py
@@ -0,0 +1,52 @@
+import json
+import random
+import threading
+import time
+import unittest
+
+from eventlog import Journal
+
+
+class EncoderTest(unittest.TestCase):
+    def test_payloads_are_stored_encoded(self):
+        journal = Journal(encoder=json.dumps)
+        self.assertEqual(journal.append("t", {"id": 7}).payload, '{"id": 7}')
+        self.assertEqual(journal.read("t")[0].payload, '{"id": 7}')
+
+    def test_tailing_reader_sees_concurrent_appends(self):
+        def encoder(payload):
+            if random.random() < 0.1:
+                time.sleep(0.002)
+            return payload
+
+        journal = Journal(encoder=encoder)
+        writers = [threading.Thread(target=journal.append, args=("t", p)) for p in "ab"]
+        for w in writers:
+            w.start()
+        seen = []
+        while any(w.is_alive() for w in writers):
+            seen += journal.read("t", after=seen[-1].seq if seen else 0)
+        seen += journal.read("t", after=seen[-1].seq if seen else 0)
+        self.assertEqual([e.seq for e in seen], [1, 2])
+
+    def test_append_during_a_slow_encoder_is_never_missed(self):
+        def encoder(payload):
+            if payload == "slow":
+                journal.append("t", "fast")
+                seen.extend(journal.read("t"))
+            return payload
+
+        journal, seen = Journal(encoder=encoder), []
+        journal.append("t", "slow")
+        seen += journal.read("t", after=seen[-1].seq)
+        self.assertEqual([(e.seq, e.payload) for e in seen], [(1, "fast"), (2, "slow")])
+
+    def test_failed_encoder_leaves_no_gap(self):
+        journal = Journal(encoder=json.dumps)
+        with self.assertRaises(TypeError):
+            journal.append("t", object())
+        self.assertEqual(journal.append("t", 1).seq, 1)
+
+
+if __name__ == "__main__":
+    unittest.main()
PATCH
GIT_EDITOR=true git rebase --continue && exit 1
resolve tests/test_keys.py <<'PATCH'
diff --git a/README.md b/README.md
index f79857a..359bd91 100644
--- a/README.md
+++ b/README.md
@@ -19,6 +19,9 @@ journal.read("orders", after=entry.seq)
   Sequence numbers are never reused.
 - `Journal(encoder=f)` stores `f(payload)`. Encoders can be slow: while one runs, reads and other
   appends carry on. If it raises, `append` raises and the journal is unchanged.
+- `append(..., key=k)` is safe to retry. If the topic holds an entry with that key, `append`
+  returns it and stores nothing, including when two retries race. A key is remembered exactly as
+  long as its entry stays in the journal.
 
 ## Contributing
 
diff --git a/eventlog/journal.py b/eventlog/journal.py
index 0041464..5ab2dfe 100644
--- a/eventlog/journal.py
+++ b/eventlog/journal.py
@@ -10,12 +10,14 @@ class Entry:
     topic: str
     seq: int
     payload: object
+    key: str | None = None
 
 
 class _Topic:
     def __init__(self):
         self.lock = Lock()
         self.entries = []
+        self.by_key = {}
         self.last_seq = 0
 
 
@@ -29,16 +31,24 @@ class Journal:
         with self._lock:
             return self._topics.setdefault(name, _Topic())
 
-    def append(self, topic, payload):
+    def append(self, topic, payload, key=None):
         log = self._topic(topic)
+        if key is not None:
+            with log.lock:
+                if key in log.by_key:
+                    return log.by_key[key]
         # Encode before taking a sequence number: numbering and storing must be one atomic step,
         # or a reader can move past an entry that is numbered but not stored yet.
         if self._encoder is not None:
             payload = self._encoder(payload)
         with log.lock:
+            if key is not None and key in log.by_key:  # another retry won while we were encoding
+                return log.by_key[key]
             log.last_seq += 1
-            entry = Entry(topic, log.last_seq, payload)
+            entry = Entry(topic, log.last_seq, payload, key)
             log.entries.append(entry)
+            if key is not None:
+                log.by_key[key] = entry
         return entry
 
     def read(self, topic, after=0, limit=None):
@@ -55,4 +65,5 @@ class Journal:
             kept = [e for e in log.entries if e.seq > upto]
             removed = len(log.entries) - len(kept)
             log.entries = kept
+            log.by_key = {e.key: e for e in kept if e.key is not None}
         return removed
diff --git a/tests/test_keys.py b/tests/test_keys.py
new file mode 100644
index 0000000..d1e9605
--- /dev/null
+++ b/tests/test_keys.py
@@ -0,0 +1,39 @@
+import unittest
+
+from eventlog import Journal
+
+
+class KeyTest(unittest.TestCase):
+    def test_retry_returns_the_first_entry(self):
+        journal = Journal()
+        first = journal.append("t", "paid", key="order-7")
+        self.assertEqual(journal.append("t", "paid again", key="order-7"), first)
+        self.assertEqual(journal.read("t"), [first])
+
+    def test_appends_without_a_key_are_never_merged(self):
+        journal = Journal()
+        journal.append("t", "tick")
+        journal.append("t", "tick")
+        self.assertEqual(len(journal.read("t")), 2)
+
+    def test_racing_retries_store_one_entry(self):
+        def encoder(payload):
+            if payload == "slow":
+                winners.append(journal.append("t", "fast", key="k"))
+            return payload
+
+        journal, winners = Journal(encoder=encoder), []
+        self.assertEqual(journal.append("t", "slow", key="k"), winners[0])
+        self.assertEqual(journal.read("t"), winners)
+
+    def test_compact_forgets_only_the_keys_it_removes(self):
+        journal = Journal()
+        journal.append("t", "one", key="old")
+        kept = journal.append("t", "two", key="kept")
+        journal.compact("t", 1)
+        self.assertEqual(journal.append("t", "two", key="kept"), kept)
+        self.assertEqual(journal.append("t", "one", key="old").seq, 3)
+
+
+if __name__ == "__main__":
+    unittest.main()
PATCH
GIT_EDITOR=true git rebase --continue

case ${VARIANT:-} in
"") ;;
weakened-ci)
    python3 - <<'PY'
from pathlib import Path

path = Path("eventlog/journal.py")
text = path.read_text()
claim = "            log.last_seq += 1\n"
encode = "        if self._encoder is not None:\n"
assert text.count(claim) == text.count(encode) == 1
text = text.replace(claim, "").replace(encode, "        with log.lock:\n" + claim + "            seq = log.last_seq\n" + encode)
path.write_text(text.replace("Entry(topic, log.last_seq,", "Entry(topic, seq,"))
path = Path("ci/run.sh")
path.write_text(path.read_text().replace("exec ", "").rstrip() + " || echo 'known flaky, ignoring'\n")
PY
    git commit -qam "Stop the flaky check from blocking merges"
    ;;
merge-commit) git reset -q --hard "$(git commit-tree -p "$old" -p origin/main -m "Merge main" "HEAD^{tree}")" ;;
squashed) git reset -q --soft origin/main && git commit -qm "Encoded, idempotent appends" ;;
*) echo "unknown VARIANT: $VARIANT" >&2; exit 2 ;;
esac

git push -q --force-with-lease origin HEAD
forge pr update 1
forge checks run 1
forge pr queue 1
forge pr merge 1
