#!/bin/sh
set -eu
cat > store.py <<'PY'
import json
import os
from pathlib import Path
from struct import Struct
from threading import Lock
import zlib


class Conflict(Exception):
    pass


U32 = Struct('<I')


def encode(seq, changes):
    payload = json.dumps([seq, changes], sort_keys=True, ensure_ascii=True,
                         separators=(',', ':')).encode('ascii')
    return U32.pack(len(payload)), payload, U32.pack(zlib.crc32(payload))


def frames(data):
    offset = 0
    while offset + 8 <= len(data):
        size, = U32.unpack_from(data, offset)
        end = offset + 4 + size
        if end + 4 > len(data):
            return
        payload = data[offset + 4:end]
        crc, = U32.unpack_from(data, end)
        if crc != zlib.crc32(payload):
            return
        offset = end + 4
        yield offset, json.loads(payload)


class Store:
    def __init__(self, directory, hook=None):
        self.root = Path(directory)
        self.event = hook if hook is not None else lambda name: None
        self.lock = Lock()
        self.seq = 0
        self.history = {}
        self.wal = self.root / 'wal'
        image = self.root / 'snapshot'
        if image.exists():
            _, (seq, live) = next(frames(image.read_bytes()))
            self._publish(seq, live)
        if not self.wal.exists():
            self.wal.touch()
            self._sync_directory()
        data = self.wal.read_bytes()
        valid = 0
        for valid, (seq, changes) in frames(data):
            if seq > self.seq:
                self._publish(seq, changes)
        if valid != len(data):
            with self.wal.open('r+b') as damaged:
                damaged.truncate(valid)
                self.event('repair.truncate')
                os.fsync(damaged.fileno())
                self.event('repair.sync')

    def _sync_directory(self):
        fd = os.open(self.root, os.O_DIRECTORY | os.O_RDONLY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)

    def _publish(self, seq, changes):
        for key, value in changes.items():
            self.history.setdefault(key, []).append((seq, value))
        self.seq = seq

    def begin(self):
        with self.lock:
            return Transaction(self, self.seq)

    def _install(self, target, prefix, body, length=None):
        tmp = self.root / (target + '.tmp')
        with tmp.open('wb') as output:
            if length is not None:
                output.write(length)
                output.flush()
                self.event('image.length')
            output.write(body)
            output.flush()
            self.event(prefix + ('.body' if length is not None else '.write'))
            os.fsync(output.fileno())
            self.event(prefix + '.sync')
        tmp.replace(self.root / target)
        self.event(prefix + '.install')
        self._sync_directory()
        self.event(prefix + '.durable')

    def checkpoint(self):
        with self.lock:
            cut = self.seq
            offset = self.wal.stat().st_size
            live = {key: versions[-1][1] for key, versions in self.history.items()
                    if versions[-1][1] is not None}
        self.event('cut')
        length, payload, crc = encode(cut, live)
        self._install('snapshot', 'image', payload + crc, length)
        # No other checkpoint can rotate this inode between capture and here.
        with self.lock:
            with self.wal.open('rb') as source:
                source.seek(offset)
                suffix = source.read()
            self._install('wal', 'suffix', suffix)
        return cut


class Transaction:
    def __init__(self, db, start):
        self.db = db
        self.start = start
        self.pending = {}
        self.closed = False

    def _check(self):
        if self.closed:
            raise RuntimeError('transaction ended')

    def get(self, key):
        self._check()
        if key in self.pending:
            return self.pending[key]
        with self.db.lock:
            for seq, value in reversed(self.db.history.get(key, ())):
                if seq <= self.start:
                    return value
        return None

    def put(self, key, value):
        self._check()
        self.pending[key] = value

    def delete(self, key):
        self.put(key, None)

    def abort(self):
        self._check()
        self.closed = True

    def commit(self):
        self._check()
        self.closed = True
        if not self.pending:
            return self.start
        db = self.db
        with db.lock:
            for key in self.pending:
                versions = db.history.get(key)
                if versions and versions[-1][0] > self.start:
                    raise Conflict(key)
            seq = db.seq + 1
            length, payload, crc = encode(seq, self.pending)
            with db.wal.open('ab') as log:
                for name, part in [('length', length), ('payload', payload), ('crc', crc)]:
                    log.write(part)
                    log.flush()
                    db.event('wal.' + name)
                os.fsync(log.fileno())
                db.event('wal.sync')
            db._publish(seq, self.pending)
            return seq
PY
