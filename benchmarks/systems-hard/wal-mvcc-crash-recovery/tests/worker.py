"""Run one API transcript. Only observations cross the process boundary."""
import json
import os
from pathlib import Path
import signal
import sys
from threading import Event, Thread

output = sys.stdout
sys.stdout = sys.stderr
root = Path(sys.argv[1])
commands, stop, pause = json.load(sys.stdin)
events = []
results = []
paused = Event()
resume = Event()
real_sync = os.fsync


def record(name):
    events.append(name)
    if name == pause:
        paused.set()
        resume.wait()


def sync(fd):
    real_sync(fd)
    stat = os.fstat(fd)
    for name in ('.', 'wal', 'snapshot.tmp', 'wal.tmp'):
        path = root / name
        if path.exists() and os.path.samestat(path.stat(), stat):
            record('sync:' + name)
            return


def report():
    print(json.dumps([results, events]), file=output, flush=True)


def hook(name):
    if not isinstance(name, str) or ':' in name:
        raise AssertionError("unexpected I/O event")
    record(name)
    if name == stop:
        report()
        os.kill(os.getpid(), signal.SIGKILL)


os.fsync = sync
sys.path.append(os.getcwd())
from store import Store, Conflict

store = Store(str(root)) if commands[0:1] == [['default']] else Store(root, hook)
txs = {}
checkpoint_result = []


def compact():
    checkpoint_result.append(store.checkpoint())


thread = Thread(target=compact, daemon=True)


def race(writers):
    primary = store.begin()
    primary.put('a', 'won')
    contender = store.begin()
    contender.put('a', 'lost')
    answers = [None, None]

    def attempt(index, fn):
        try:
            answers[index] = fn()
        except Conflict:
            answers[index] = 'Conflict'

    first = Thread(target=attempt, args=(0, primary.commit if writers else store.checkpoint))
    second = Thread(target=attempt, args=(1, contender.commit if writers else primary.commit))
    first.start()
    assert paused.wait(1)
    second.start()
    second.join(.12)
    resume.set()
    first.join()
    second.join()
    return answers


def execute(op, *args):
    if op == 'race':
        return race(*args)
    if op == 'default':
        tx = store.begin()
        tx.put('a', 'v')
        return tx.commit()
    if op == 'begin':
        txs[args[0]] = store.begin()
    elif op == 'checkpoint':
        return store.checkpoint()
    elif op == 'start':
        thread.start()
        if not paused.wait(1):
            raise TimeoutError('checkpoint did not reach pause')
    elif op == 'finish':
        resume.set()
        thread.join(1)
        return checkpoint_result.pop()
    else:
        try:
            return getattr(txs[args[0]], op)(*args[1:])
        except Conflict:
            return 'Conflict'
        except RuntimeError:
            return 'RuntimeError'


for command in commands:
    results.append(execute(*command))
report()
