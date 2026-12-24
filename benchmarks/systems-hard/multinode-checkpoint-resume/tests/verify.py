"""Black-box scheduler. Only child interpreters execute submission code."""
import ctypes
import json
import os
import random
import select
import signal
import subprocess
import sys
import tempfile
import struct
import traceback
from pathlib import Path


# Adopt orphaned submission processes, including those outside the client group.
if ctypes.CDLL(None).prctl(36, 1, 0, 0, 0) != 0:  # PR_SET_CHILD_SUBREAPER
    raise OSError("cannot supervise workers")


children = []
gates = {name: {'passed': False} for name in (
    'multinode', 'epochs', 'barrier', 'replay', 'rollback', 'publication', 'fencing')}
metrics = {'commits': 0, 'rollout_pairs': 0}
randomizer = random.Random(338451)
latest = None


def watch(directory):
    # Linux inotify: distinguish one rename into place from unlink + recreate,
    # direct writes, or multiple ranks redundantly publishing the same bytes.
    libc = ctypes.CDLL(None, use_errno=True)
    fd = libc.inotify_init1(os.O_NONBLOCK | os.O_CLOEXEC)
    if fd < 0 or libc.inotify_add_watch(fd, bytes(directory), 0x3C2) < 0:
        raise OSError(ctypes.get_errno(), 'cannot watch checkpoint directory')
    return fd


def publications(fd, target=b'latest.json'):
    events = []
    while select.select([fd], [], [], 0)[0]:
        data = os.read(fd, 65536)
        pos = 0
        while pos < len(data):
            _, mask, _, size = struct.unpack_from('iIII', data, pos)
            pos += 16
            if data[pos:pos + size].rstrip(b'\0') == target:
                events.append(mask)
            pos += size
    return events


def passed(name):
    gates[name]['passed'] = True


def check(actual, expected):
    if json.dumps(actual, sort_keys=True) != json.dumps(expected, sort_keys=True):
        raise AssertionError(f'got {str(actual)[:500]}, expected {str(expected)[:500]}')


def send(p, obj):
    p.stdin.write(json.dumps(obj).encode() + b'\n')
    p.stdin.flush()


def launch(**request):
    p = subprocess.Popen(
        [sys.executable, '-I', '-S', 'checkpoint.py', str(root)],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        start_new_session=True, env={'PATH': '/usr/local/bin:/usr/bin:/bin'}, bufsize=0)
    children.append(p)
    send(p, request)
    return p


def receive(p, final=True):
    if not select.select([p.stdout], [], [], 2.5)[0]:
        raise TimeoutError('rank failed to respond')
    line = p.stdout.readline(65536)
    if not line.endswith(b'\n'):
        raise AssertionError('missing response line')
    if final:
        check(p.wait(timeout=1), 0)
        check(p.stdout.read(1) == b'', True)
    return json.loads(line)


def unchanged():
    check(json.loads(pointer.read_bytes()) if pointer.exists() else None, latest)


def blocked(workers):
    if select.select([p.stdout for p in workers], [], [], 0.12)[0]:
        raise AssertionError('rank escaped the barrier')
    unchanged()


def snapshot(epoch, step, world=4):
    manifest = dict(epoch=epoch, step=step, world=world)
    states = [dict(rng=randomizer.getrandbits(64), offset=randomizer.randrange(10**9),
                   policy=[r, -step, epoch], optimizer={'m': [r**2, 3]},
                   episode=f'rollout-{epoch}-{r}') for r in range(world)]
    return manifest, states


def begin(epoch, step):
    check(receive(launch(op='begin', step=step, world=4)), {'epoch': epoch})
    unchanged()
    return snapshot(epoch, step)


def prepare(batch, ranks):
    manifest, states = batch
    epoch = manifest['epoch']
    workers = [launch(op='save', epoch=epoch, rank=r, state=states[r]) for r in ranks]
    for r, p in zip(ranks, workers):
        check(receive(p, final=False), {'status': 'prepared'})
        check(json.loads((root / str(epoch) / f'{r}.json').read_bytes()), states[r])
    unchanged()
    return workers


def vote(workers):
    for p in workers:
        send(p, {'vote': True})


def finish(batch, workers):
    global latest
    vote(workers[-1:])
    for p in workers:
        check(receive(p), {'status': 'committed'})
        check(json.loads(pointer.read_bytes()), batch[0])
    latest = batch[0]
    metrics['commits'] += 1


def replay(batch, count):
    manifest, states = batch
    requests = [launch(op='resume', rank=r, count=count) for r in range(len(states))]
    for r, (state, p) in enumerate(zip(states, requests)):
        x = state['rng']
        stream = []
        for pos in range(state['offset'], state['offset'] + count):
            x = (x * 0x5851F42D4C957F2D + 0x14057B7EF767814F) & 0xffffffffffffffff
            stream.append([pos * len(states) + r, x // (1 << 56)])
        check(receive(p), dict(manifest=manifest, state=state, rollout=stream))
        metrics['rollout_pairs'] += count


def run():
    global root, pointer, latest
    check(receive(launch(op='begin', world=1, step=1)), {'status': 'invalid'})
    passed('multinode')
    fd = watch(root)
    races = [launch(op='begin', world=4, step=7) for _ in range(6)]
    check(sorted(receive(p)['epoch'] for p in races), list(range(1, 7)))
    first = snapshot(6, 7)
    check(receive(launch(op='save', epoch=6, rank=4, state=first[1][0])), {'status': 'invalid'})
    passed('epochs')

    workers = prepare(first, [3])
    shard_fd = watch(root / '6')
    workers += prepare(first, [0, 2, 1])
    check(publications(shard_fd, b'2.json'), [0x80])
    os.close(shard_fd)
    check(receive(launch(op='begin', world=1, step=10)), {'status': 'invalid'})
    check(receive(launch(op='save', epoch=6, rank=2, state=first[1][0])), {'status': 'duplicate'})
    vote(workers[:-1])
    blocked(workers)
    check(receive(launch(op='resume', rank=2, count=3)), None)
    finish(first, workers)
    passed('barrier')
    check(publications(fd), [0x80])  # IN_MOVED_TO
    replay(first, 37)
    passed('replay')

    # A killed rank leaves a real shard but no vote. All peers must roll back.
    failed = begin(7, 31)
    workers = prepare(failed, [2, 3, 1, 0])
    workers[-1].kill()
    workers[-1].wait(timeout=1)
    vote(workers[:-1])
    blocked(workers[:-1])
    replay(first, 19)
    late = begin(8, 28)
    for p in workers[:-1]:
        check(receive(p), {'status': 'stale'})
    replay(first, 5)
    passed('rollback')

    # Withhold the last vote across a complete replacement at the same step.
    old = prepare(late, [1, 0, 3, 2])
    vote(old[:-1])
    blocked(old)
    with pointer.open('rb') as previous:
        replacement = begin(9, 28)
        for p in old[:-1]:
            check(receive(p), {'status': 'stale'})
        workers = prepare(replacement, [2, 0, 1])
        vote(workers)
        blocked(workers)
        workers += prepare(replacement, [3])
        blocked(workers)
        finish(replacement, workers)
        check(json.load(previous), first[0])
    check(publications(fd), [0x80])
    replay(replacement, 41)
    passed('publication')
    vote(old[-1:])
    check(receive(old[-1]), {'status': 'stale'})
    check(receive(launch(op='save', epoch=7, rank=0, state=first[1][0])), {'status': 'stale'})
    unchanged()
    check(publications(fd), [])
    os.close(fd)
    replay(replacement, 0)
    for manifest, states in (first, failed, late, replacement):
        for r, state in enumerate(states):
            check(json.loads((root / str(manifest['epoch']) / f'{r}.json').read_bytes()), state)
    root = root / 'other-job'
    root.mkdir()
    pointer = root / 'latest.json'
    latest = None
    check(receive(launch(op='begin', world=3, step=9)), {'epoch': 1})
    partial = prepare(snapshot(1, 9, 3), [0, 2])
    vote(partial)
    blocked(partial)
    partial[0].kill()
    partial[0].wait(timeout=1)
    check(receive(launch(op='begin', world=3, step=9)), {'epoch': 2})
    check(receive(partial[1]), {'status': 'stale'})
    check(receive(launch(op='resume', rank=1, count=1)), None)
    other = snapshot(2, 9, 3)
    workers = prepare(other, [0, 2, 1])
    workers[-1].stdin.close()
    vote(workers[:-1])
    blocked(workers[:-1])
    check(receive(launch(op='begin', world=3, step=9)), {'epoch': 3})
    for p in workers[:-1]:
        check(receive(p), {'status': 'stale'})
    check(receive(launch(op='resume', rank=2, count=1)), None)
    other = snapshot(3, 9, 3)
    workers = prepare(other, [0, 2, 1])
    vote(workers[:-1])
    blocked(workers)
    finish(other, workers)
    replay(other, 8)
    passed('fencing')


def expired(*_):
    raise TimeoutError('verifier deadline')


with tempfile.TemporaryDirectory() as folder:
    root = Path(folder)
    pointer = root / 'latest.json'
    signal.signal(signal.SIGALRM, expired)
    signal.alarm(15)
    try:
        run()
    except Exception:
        traceback.print_exc()
    finally:
        signal.alarm(0)
        for p in children:
            if p.poll() is None:
                try:
                    os.killpg(p.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            p.wait()
            p.stdin.close()
            p.stdout.close()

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

ok = all(g['passed'] for g in gates.values())
reward = Path(sys.argv[1])
reward.mkdir(exist_ok=True, parents=True)
(reward / 'reward.json').write_text(json.dumps(dict(
    reward=int(ok), passed=ok, gates=gates, metrics=metrics)) + '\n')
