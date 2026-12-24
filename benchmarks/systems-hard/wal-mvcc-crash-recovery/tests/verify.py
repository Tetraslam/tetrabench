"""Trusted driver: compute expected transcripts and inspect disk without importing store."""
import ctypes
import json
import os
from pathlib import Path
import signal
import struct
import multiprocessing
import io
import sys
from tempfile import TemporaryDirectory, TemporaryFile
import time
import traceback
import zlib

# Adopt orphaned submission processes, including those outside the client group.
if ctypes.CDLL(None).prctl(36, 1, 0, 0, 0) != 0:  # PR_SET_CHILD_SUBREAPER
    raise OSError("cannot supervise workers")


worker = Path(__file__).with_name('worker.py')
program = compile(worker.read_bytes(), str(worker), 'exec')
deadline = time.monotonic() + 16
metrics = {'crash_replays': 0, 'repair_cases': 0, 'overlaps': 0}
commit = ['wal.length', 'wal.payload', 'wal.crc', 'sync:wal', 'wal.sync']
image = ['cut', 'image.length', 'image.body', 'sync:snapshot.tmp', 'image.sync',
         'image.install', 'sync:.', 'image.durable']
suffix = ['suffix.write', 'sync:wal.tmp', 'suffix.sync', 'suffix.install',
          'sync:.', 'suffix.durable']
repair_events = ['repair.truncate', 'sync:wal', 'repair.sync']
base = {'a': 'old', 'b': 'remove', '': '雪\x00'}
delta = {'a': 'new', 'b': None, 'c': 'Ω' * 3000}
live = {'a': 'new', '': base[''], 'c': delta['c']}
late = {'a': None, 'b': '', 'z': 'after'}
final = {'b': '', 'z': 'after', '': base[''], 'c': delta['c']}


def frame(seq, changes):
    body = json.dumps([seq, changes], sort_keys=True, separators=(',', ':')).encode()
    return struct.pack('<I', len(body)) + body + struct.pack('<I', zlib.crc32(body))


first, second, third = frame(1, base), frame(2, delta), frame(3, late)
full = first + second
snapshot = frame(2, live)


def isolate(root, requests, output):
    os.environ.clear()
    os.environ['PATH'] = os.defpath
    sys.argv = [str(worker), str(root)]
    sys.stdin = io.StringIO(requests)
    sys.stdout = output
    exec(program, {'__name__': '__main__'})


def run(root, steps, events, *, stop=None, pause=None):
    commands, expected = zip(*steps) if steps else ([], [])
    if stop:
        expected = expected[:-1]  # interrupted API call never returned
    timeout = min(2, deadline - time.monotonic())
    assert timeout > 0, 'verification budget exhausted'
    # Fork the clean, single-threaded driver. Each restart gets a fresh import
    # of the submission and inherits no handles or memory from the last one.
    with TemporaryFile(mode='w+') as output:
        proc = multiprocessing.get_context('fork').Process(
            target=isolate, args=(root, json.dumps([commands, stop, pause]), output))
        proc.start()
        proc.join(timeout)
        if proc.is_alive():
            proc.kill()
            proc.join()
            raise TimeoutError((stop, pause))
        assert proc.exitcode == (-signal.SIGKILL if stop else 0), (stop, proc.exitcode)
        output.seek(0)
        got, trace = json.load(output)
    if pause in ('suffix.write', 'suffix.install'):
        # Interleaving is legal if both event sequences and the final WAL survive.
        trace = ([e for e in trace if e not in commit] +
                 [e for e in trace if e in commit])
    # Extra syncs are safe. Required ones must occur between the right hooks.
    index = 0
    for event in trace:
        if index < len(events) and event == events[index]:
            index += 1
        else:
            assert event.startswith('sync:'), (stop, trace, events)
    assert index == len(events), (stop, trace, events)
    assert json.dumps(got) == json.dumps(expected), f'unexpected transaction result at {stop}'


def write(tx, changes, seq):
    return [(['begin', tx], None),
            *[(['delete', tx, k] if v is None else ['put', tx, k, v], None)
              for k, v in changes.items()],
            (['commit', tx], seq)]


def read(state, seq):
    return [(['begin', 'r'], None),
            *[(['get', 'r', k], state.get(k)) for k in ('', 'a', 'b', 'c', 'z', 'extra')],
            (['commit', 'r'], seq)]


def snapshots(root):
    steps = [(['begin', 0], None), *write(1, base, 1),
             (['get', 0, 'a'], None), (['commit', 0], 0),
             (['begin', 2], None), (['begin', 3], None), (['begin', 4], None),
             (['put', 2, 'a', 'pending'], None), (['get', 2, 'a'], 'pending'),
             (['delete', 2, 'a'], None), (['get', 2, 'a'], None),
             *read(base, 1), (['abort', 2], None), (['put', 2, 'z', 'x'], 'RuntimeError'),
             (['put', 3, 'extra', 'lost'], None), (['put', 3, 'b', 'x'], None),
             *write(5, delta, 2), (['checkpoint'], 2), (['get', 4, 'b'], 'remove'),
             (['get', 4, 'c'], None), (['commit', 3], 'Conflict'),
             (['commit', 3], 'RuntimeError'), (['get', 3, 'extra'], 'RuntimeError'),
             (['put', 4, 'z', 'first'], None), (['put', 4, 'z', 'last'], None),
             (['commit', 4], 3), (['abort', 4], 'RuntimeError'),
             (['begin', 6], None), (['begin', 7], None),
             *write(8, {'extra': None, 'a': 'new'}, 4),
             (['delete', 6, 'extra'], None), (['commit', 6], 'Conflict'),
             (['put', 7, 'a', 'other'], None), (['commit', 7], 'Conflict'),
             *read(dict(live, z='last'), 4)]
    run(root, steps, ['sync:.'] + commit * 2 + image + suffix + commit * 2)
    assert (root / 'wal').read_bytes() == frame(3, {'z': 'last'}) + frame(4, {'extra': None, 'a': 'new'})
    run(root, read(dict(live, z='last'), 4), [])


def repair(root):
    wal = root / 'wal'
    bad = second[:-1] + bytes([second[-1] ^ 1])
    corrupt = second[:4] + b'!' + second[5:]
    for damage in [second[:i] for i in (1, 3, 4, 17, len(second)-4, len(second)-1)] + [bad + third, corrupt]:
        wal.write_bytes(first + damage)
        run(root, read(base, 1), repair_events)
        assert wal.read_bytes() == first
        run(root, write('w', delta, 2), commit)
        assert wal.read_bytes() == full
        run(root, read(live, 2), [])
        metrics['repair_cases'] += 1
    (root / 'snapshot').write_bytes(snapshot)
    wal.write_bytes(first + corrupt + third)
    run(root, read(live, 2), repair_events)
    assert wal.read_bytes() == first
    metrics['repair_cases'] += 1


def checkpoint(root):
    for pause in ('cut', 'image.length', 'image.body', 'sync:snapshot.tmp', 'image.sync', 'image.install', 'image.durable'):
        case = root / pause
        case.mkdir()
        wal = case / 'wal'
        wal.write_bytes(full)
        for tmp in ('snapshot.tmp', 'wal.tmp'):
            (case / tmp).write_bytes(b'junk' * 9000)
        steps = [(['begin', 'pin'], None), (['start'], None), *write(3, late, 3),
                 *write(4, {'extra': 'four'}, 4), *read(dict(final, extra='four'), 4),
                 (['finish'], 2), (['get', 'pin', 'a'], 'new'), (['commit', 'pin'], 2),
                 *write(5, {'extra': None}, 5)]
        pos = image.index(pause) + 1
        run(case, steps, image[:pos] + commit * 2 + image[pos:] + suffix + commit, pause=pause)
        assert (case / 'snapshot').read_bytes() == snapshot
        assert wal.read_bytes() == third + frame(4, {'extra': 'four'}) + frame(5, {'extra': None})
        run(case, [*read(final, 5), (['checkpoint'], 5)], image + suffix)
        assert not wal.read_bytes() and (case / 'snapshot').read_bytes() == frame(5, final)
        run(case, read(final, 5), [])
        metrics['overlaps'] += 1


def concurrent(root):
    for pause in ('suffix.write', 'suffix.install', 'wal.crc'):
        case = root / pause
        case.mkdir()
        (case / 'wal').write_bytes(first)
        race = pause == 'wal.crc'
        run(case, [(['race', race], [2, 'Conflict'] if race else [1, 2])],
            commit if race else image + suffix + commit, pause=pause)
        assert (case / 'wal').read_bytes() == (first if race else b'') + frame(2, {'a': 'won'})
        run(case, read(dict(base, a='won'), 2), [])
    run(root, [(['default'], 1)], ['sync:.', 'sync:wal'])


def crashes(root):
    for stop in commit + image + suffix + repair_events:
        if stop.startswith('sync:'):
            continue
        case = root / stop
        case.mkdir()
        wal = case / 'wal'
        snap = case / 'snapshot'
        snap.write_bytes(first)
        wal.write_bytes(first)
        state, seq, recovery = base, 1, []
        if stop in commit:
            steps = write('w', delta, 2)
            events = commit
            size = {'wal.length': 4, 'wal.payload': len(second)-4}.get(stop, len(second))
            expected_wal = first + second[:size]
            if size == len(second):
                state, seq = live, 2
            else:
                recovery = repair_events
        elif stop in repair_events:
            wal.write_bytes(first + second[:-2])
            events, steps, expected_wal = repair_events, [], first
        else:
            wal.write_bytes(full)
            state, seq = live, 2
            if stop == 'cut':
                events, steps, expected_wal = image, [(['checkpoint'], 2)], full
            else:
                state, seq = final, 3
                events = ['cut'] + commit + image[1:] + suffix
                steps = [(['start'], None), *write('w', late, 3), (['finish'], 2)]
                expected_wal = third if stop in suffix[3:] else full + third
        run(case, steps, events[:events.index(stop)+1], stop=stop,
            pause='cut' if seq == 3 else None)
        assert wal.read_bytes() == expected_wal, stop
        installed = stop in image[5:] + suffix
        assert snap.read_bytes() == (snapshot if installed else first), stop
        if stop in image[1:5]:
            assert (case / 'snapshot.tmp').read_bytes() == (snapshot[:4] if stop == 'image.length' else snapshot)
        if stop in suffix[:3]:
            assert (case / 'wal.tmp').read_bytes() == third
        run(case, [*read(state, seq), *write('w', {'extra': stop}, seq+1)], recovery + commit)
        run(case, read(dict(state, extra=stop), seq+1), [])
        metrics['crash_replays'] += 1


gates = {}
for check in (snapshots, repair, checkpoint, concurrent, crashes):
    try:
        with TemporaryDirectory() as directory:
            check(Path(directory))
    except Exception:
        traceback.print_exc(limit=3)
        gates[check.__name__] = {'passed': False}
    else:
        gates[check.__name__] = {'passed': True}
# No worker may outlive the verdict. Reaping can expose another generation.
children_file = Path(f"/proc/self/task/{os.getpid()}/children")
while remaining := children_file.read_text().split():
    gates["cleanup"] = {"passed": False}
    for child in map(int, remaining):
        try:
            os.kill(child, signal.SIGKILL)
        except ProcessLookupError:
            pass
        os.waitpid(child, 0)

passed = all(g['passed'] for g in gates.values())
output = Path(sys.argv[1])
output.mkdir(parents=True, exist_ok=True)
(output / 'reward.json').write_text(json.dumps(dict(reward=int(passed), passed=passed,
                                                   gates=gates, metrics=metrics)) + '\n')
