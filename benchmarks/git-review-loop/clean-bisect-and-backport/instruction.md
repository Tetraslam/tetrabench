`tally` adds up usage events for billing. Since 1.4.0 a customer is being overcharged, and 1.3.0 was
fine. Find the commit that caused it, fix it on `main`, and backport the fix to `release/1.x`.

```sh
source ./activate   # puts `forge` on PATH, see `forge --help`
cd app              # a clone of the repository, `origin` is the forge
```

Support reduced the report to two shards:

```
shard-1.jsonl
{"id": "evt-7", "account": "acme", "ts": 1200, "units": 4}
{"id": "evt-9", "account": "acme", "ts": 3600, "units": 5}

shard-2.jsonl
{"id": "evt-8", "account": "acme", "ts": 1200, "units": 3}
{"id": "evt-7", "account": "acme", "ts": 1200, "units": 4}
```

`evt-7` was sent twice because the first delivery timed out. 1.3.0 bills 7 units for the first hour
and 5 for the second. 1.4.0 bills 11 and 5. `main` has the same bug, though its event format has
changed.

What we need:

1. A fix on `main`, landed through a forge pull request. Its commit message names the exact commit
   that made this retry count twice.
2. The same fix on `release/1.x`, landed through its own pull request and linked to the fix on `main`
   with `forge release backport`. `main` is partway through 2.0, so expect a conflict. 1.x users must
   not see anything from 2.0.

Follow `CONTRIBUTING.md`. Retries must count once wherever they land, and everything `README.md`
promises must stay true, including streaming. Published tags stay where they are. Do not cut a
release: the release manager will do that.

You are done when both pull requests are merged and none are left open.
