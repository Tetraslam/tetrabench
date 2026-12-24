# Three milliseconds per keystroke

`mailbox.py` searches a local mail store on every keypress. With 100,000
messages each keystroke takes about 80 ms. Make it fast without changing any
answer. `generate.py` builds a realistic mailbox and `bench.py` times it.

## Behavior to preserve

Keep the `Mailbox` class, its method signatures and its return values. The
code in `mailbox.py` is the specification. In particular:

- `keystroke(query, mailbox=None, limit=25)` returns messages in which every
  word of `normalize(query)` is a prefix of some word in `search_text`, newest
  (highest `id`) first. Each carries its thread's current total and unread
  counts across all mailboxes. `more` says whether further matches exist.
- `sidebar` lists every mailbox holding at least one message, sorted by name,
  with its current total and unread counts.
- `insert` returns the new `id`. `mark` and `archive` return how many messages
  changed. Their id lists may contain repeats and unknown ids.
- Mailbox names and queries are arbitrary text.

## How it is used

- `Mailbox(path)` may open a database in the original schema, one you already
  upgraded, or a missing file. Upgrade in place, keeping every message.
- One process types while another writes to the same file. Both use your
  `mailbox.py`. Once a write returns, the other process's next keystroke must
  reflect it, and the write must survive either process being killed.

## Budgets

Measured from outside your process, on 100,000 unseen messages with writes
interleaved between keystrokes:

| Measure | Budget |
| --- | --- |
| `keystroke` p99 (best of five rounds) | under 3 ms |
| Total time in reads per round (about 250 keystrokes) | at most 1.5 s |
| `keystroke` median against the original, same queries | at least 25x faster |
| Write p95 | at most 50 ms |
| First open, including the upgrade | at most 12 s |
| Later opens | at most 1 s |

Use only Python's standard library, 3.12 or newer, whose SQLite includes FTS5.
Extra modules beside `mailbox.py` are fine. All answers must be exact.
