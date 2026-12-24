# Recover a snapshot-isolated key/value store

Implement `store.py` in Python 3.12, standard library only. Use ordinary Linux files, no database engines or external programs. Keep all durable state in the specified files. Data fits in memory.

## API

`Store(directory, hook=None)` opens and recovers an existing directory (str or Path), possibly empty. One instance owns it at a time. Different threads may use different transactions and run one checkpoint at a time. No close or graceful shutdown is required. `Conflict` is a module-level exception.

* `db.begin()` returns a transaction pinned to the latest committed sequence at begin, even before its first read. Initial sequence is 0.
* `tx.get(key)` returns a string or `None` for absence. `tx.put(key, value)` and `tx.delete(key)` return `None`. Keys and values are arbitrary Unicode strings, including empty strings. Overlay the transaction's own changes (last operation wins) on its fixed snapshot. Never expose other pending changes or later commits.
* `tx.commit()` publishes its entire write set atomically. If **any written key** was committed after the snapshot, discard everything and raise `Conflict`, including for same-value writes or deletes of absent keys. Read dependencies do not conflict. Each successful nonempty write set gets the next consecutive sequence, returned as an int. A read-only commit returns its snapshot sequence without advancing the clock. `tx.abort()` discards changes and returns `None`. Commit (including conflict) and abort end the transaction; subsequent operations raise `RuntimeError`.
* `db.checkpoint()` returns its captured sequence. Readers retain their snapshots and writers retain conflict detection across compaction. Begin, reads and commits must make progress while the checkpoint is writing, syncing and publishing its snapshot. A short exclusive phase to capture the cut and another to install the WAL suffix are allowed.

## Files and recovery

A frame is `uint32_le(payload length) | payload | uint32_le(zlib.crc32(payload))`. Payload is `json.dumps([sequence, mapping], sort_keys=True, ensure_ascii=True, separators=(',', ':')).encode('ascii')`. `wal` contains consecutive frames, one per committed write set, with JSON null for deletes. Create an empty WAL on first open and fsync the directory after creation. `snapshot`, if present, is one frame containing the complete live map at the cut, without tombstones.

Load the snapshot, then scan the WAL from byte zero. Validate frames even if already covered by the snapshot, applying only newer ones. At the first incomplete frame or bad CRC, truncate at its start and fsync; never resynchronize beyond damage. Ignore leftover temporary files. Assume valid snapshot, well-formed CRC-valid payloads, and no other corruption or I/O errors. A complete WAL frame survives a process crash even before acknowledgement; partial frames never do. Acknowledged writes must be durable.

## Synchronous I/O events

When supplied, call `hook(name)` once immediately after each step below, in order per operation. The hook may block; it does not reenter the store. Writes must reach the kernel before the event. Use `os.fsync` for each sync and atomic replacement within the directory for installs.

* Commit: `wal.length`, `wal.payload`, `wal.crc` after appending each respective field, then `wal.sync` after syncing the file before publication. No events for read-only, aborted or rejected transactions.
* Repair only: `repair.truncate` after shortening, `repair.sync` after syncing the WAL.
* Checkpoint: `cut` after capturing a consistent sequence and releasing the capture lock. Write `snapshot.tmp`: `image.length` after the length, `image.body` after payload and CRC, `image.sync` after file sync, `image.install` after replacing `snapshot`, `image.durable` after directory sync. Then write `wal.tmp` containing exactly the WAL frames newer than the cut (possibly empty): `suffix.write` after writing, `suffix.sync` after file sync, `suffix.install` after replacing `wal`, `suffix.durable` after directory sync. Subsequent appends must reach the installed WAL.
