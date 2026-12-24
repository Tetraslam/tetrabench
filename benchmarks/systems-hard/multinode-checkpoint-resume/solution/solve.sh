#!/bin/sh
set -eu
cat >checkpoint.py <<'PY'
import fcntl
import json
import os
import sys
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

root = Path(sys.argv[1])
active = root / 'active.json'
latest = root / 'latest.json'


@contextmanager
def locked():
    with (root / 'lock').open('a') as handle:
        fcntl.flock(handle, fcntl.LOCK_EX)
        yield


def atomic(path, obj):
    with tempfile.NamedTemporaryFile(dir=path.parent, mode='w', delete=False) as tmp:
        json.dump(obj, tmp)
    os.replace(tmp.name, path)


def read(path):
    try:
        return json.loads(path.read_text())
    except FileNotFoundError:
        return None


def current():
    return read(active)


def begin(world, step):
    if world < 2:
        return {'status': 'invalid'}
    with locked():
        epoch = (current() or {'epoch': 0})['epoch'] + 1
        atomic(active, dict(epoch=epoch, world=world, step=step))
        return {'epoch': epoch}


def save(epoch, rank, state):
    folder = root / str(epoch)
    shard = folder / f'{rank}.json'
    with locked():
        attempt = current()
        if not attempt or epoch != attempt['epoch']:
            return {'status': 'stale'}
        world = attempt['world']
        if rank >= world:
            return {'status': 'invalid'}
        folder.mkdir(exist_ok=True)
        if shard.exists():
            return {'status': 'duplicate'}
        atomic(shard, state)

    print('{"status":"prepared"}', flush=True)
    if not sys.stdin.readline():
        sys.exit(0)
    votes = [folder / f'{i}.vote' for i in range(world)]
    voted = False
    while True:
        with locked():
            if read(latest) == attempt:
                return {'status': 'committed'}
            if current() != attempt:
                return {'status': 'stale'}
            if not voted:
                votes[rank].touch()
                voted = True
            if all(v.exists() for v in votes):
                atomic(latest, attempt)
                return {'status': 'committed'}
        time.sleep(0.01)


def resume(rank, count):
    manifest = read(latest)
    if manifest is None:
        return None
    state = read(root / str(manifest['epoch']) / f'{rank}.json')
    offset = state["offset"]
    x = state['rng']
    rollout = []
    for i in range(count):
        x = (6364136223846793005 * x + 1442695040888963407) % (1 << 64)
        rollout.append([manifest['world'] * (offset + i) + rank, x >> 56])
    return dict(manifest=manifest, state=state, rollout=rollout)


request = json.loads(input())
handler = {'begin': begin, 'save': save, 'resume': resume}[request.pop('op')]
print(json.dumps(handler(**request)), flush=True)
PY
