"""Independent dense causal replay, plus launch and page-lifetime checks."""
import cmath
import hashlib
import math
import random
import sys
from collections import Counter
from pathlib import Path

reward = Path(sys.argv[1]).resolve()
assert hashlib.sha256(Path("model.py").read_bytes()).hexdigest() == (
    "a3fb28aa8a1b2424af6b3962f1403d80246611b91e19c176799be66c92097023"
), "model.py must stay frozen"
sys.path.insert(0, str(Path.cwd()))
import engine
from cache import Table


def weight(seed, i, j):
    return math.sin(seed + (i + 1) * (j + 2) * .73) / 2


def dense(seed, x, width=8):
    return [math.fsum(weight(seed, i, j) * v for j, v in enumerate(x))
            for i in range(width)]


def rotate(x, t):
    pairs = [complex(a, b) * cmath.exp(1j * t / 10**i)
             for i, (a, b) in enumerate(zip(x[::2], x[1::2]))]
    return [v for pair in pairs for v in (pair.real, pair.imag)]


def reference(tokens):
    # Recompute every projection from token IDs. No pages or sampling state.
    xs = [[weight(2, token, i) for i in range(8)] for token in tokens]
    keys = [rotate(dense(6, x), t) for t, x in enumerate(xs)]
    values = [dense(9, x) for x in xs]
    query = rotate(dense(4, xs[-1]), len(xs) - 1)
    weights = [math.exp(math.sumprod(query, k) / math.sqrt(8)) for k in keys]
    hidden = [x + math.sumprod(weights, col) / math.fsum(weights)
              for x, col in zip(xs[-1], zip(*values))]
    return keys[-1], values[-1], dense(11, hidden, 19)


def draw(logits, u):
    mass = list(map(math.exp, logits))
    cutoff = u * math.fsum(mass)
    return next(i for i in range(19) if math.fsum(mass[:i + 1]) > cutoff)


def near(actual, expected, label):
    assert len(actual) == len(expected) and all(abs(a - b) <= 1e-9
        for a, b in zip(actual, expected)), label


calls, writes, launches = [], [], []
forward, append, extend = engine.forward, Table.append, engine.Batch.extend


def trace_forward(history, token, pos):
    calls.append(([e.token for e in history], token, pos))
    return forward(history, token, pos)


def trace_append(table, row):
    writes.append((id(table), row.token, table.length))
    append(table, row)


def trace_extend(batch, rows):
    launches.append(list(rows))
    extend(batch, rows)


engine.forward, Table.append, engine.Batch.extend = trace_forward, trace_append, trace_extend


def exercise(prompts, size, schedule):
    rng = random.Random(7901 + size)
    tapes = [[rng.random() for _ in range(64)] for _ in prompts]
    calls.clear()
    writes.clear()
    batch = engine.Batch([p[:] for p in prompts], [t[:] for t in tapes], size)
    pool = batch.pool
    assert len(batch.requests) == len(prompts)
    histories = [p[:] for p in prompts]
    expected = [[reference(p[:i + 1]) for i in range(len(p))] for p in prompts]
    prefixes = {}
    prefill = 0
    for r, p in zip(batch.requests, prompts):
        prefill += len(p) % size
        for end in range(size, len(p) + 1, size):
            key = tuple(p[:end])
            page = r.kv.ids[end // size - 1]
            if key not in prefixes:
                prefixes[key] = page
                prefill += size
            assert prefixes[key] == page, 'duplicate prefix page'
    assert len(calls) == len(writes) == prefill, 'prefix recomputed'

    def check():
        refs = Counter(i for r in batch.requests for i in r.kv.ids)
        assert dict(refs) == {i: p.refs for i, p in pool.live.items()}, 'page ownership'
        assert len(set(pool.free)) == len(pool.free) and refs.keys().isdisjoint(pool.free)
        for s, r in enumerate(batch.requests):
            n = len(prompts[s])
            h = histories[s]
            assert r.tokens == h[n:], ('samples', s, r.tokens, h[n:])
            assert len(r.logits) == len(r.tokens)
            for j, logits in enumerate(r.logits):
                near(logits, expected[s][n + j - 1][2], ('logits', s, j))
            assert r.kv.length == len(h) and len(r.kv.ids) == math.ceil(len(h) / size)
            entries = []
            for j, index in enumerate(r.kv.ids):
                page = pool.live[index]
                assert len(page.rows) == min(size, len(h) - j * size)
                if (j + 1) * size <= n:
                    assert index == prefixes[tuple(h[:(j + 1) * size])]
                else:
                    assert page.refs == 1
                entries.extend(page.rows)
            assert [e.token for e in entries] == h
            for j, e in enumerate(entries):
                for name, ref in zip(('key', 'value', 'logits'), expected[s][j]):
                    near(getattr(e, name), ref, (s, j, name))

    check()
    for plan in schedule + [None]:
        # Each pair is (K, forced matching prefix). None means ordinary decode.
        drafts, packed, replay = [], [], []
        before = [h[:] for h in histories]
        for s, h in enumerate(histories):
            k, accepted = (0, 0) if plan is None else plan[s]
            drafts.append([])
            if plan is not None and not k:
                continue
            for j in range(accepted + 1):
                token = draw(expected[s][-1][2], tapes[s][len(h) - len(prompts[s])])
                if j < accepted:
                    drafts[s].append(token)
                else:
                    replay.append((s, token, len(h)))
                    if accepted < k:
                        drafts[s].append((token + 1) % 19)
                        drafts[s].extend(rng.randrange(19) for _ in range(k - accepted - 1))
                h.append(token)
                expected[s].append(reference(h))
            packed.extend((s, t, len(before[s]) + j) for j, t in enumerate(drafts[s]))
        calls.clear()
        writes.clear()
        launches.clear()
        if plan is None:
            batch.autoregressive(list(range(len(prompts))))
        else:
            batch.speculative([d[:] for d in drafts])
        check()
        assert launches == ([packed, replay] if plan is not None else [replay]), launches
        rows = packed + replay
        assert writes == [(id(batch.requests[s].kv), t, pos) for s, t, pos in rows]
        assert calls == [((before[s] + drafts[s])[:pos], t, pos) for s, t, pos in rows]
    batch.close()
    assert not pool.live and all(not r.kv.ids for r in batch.requests)


cases = {
    'reject-first': ([[3, 8, 1]], 2, [[(6, 0)], [(1, 0)]]),
    'partial': ([[1], [7, 2, 5]], 4, [[(3, 0), (5, 2)], [(0, 0), (3, 1)]]),
    'bonus': ([[4, 6]], 3, [[(4, 4)], None, [(1, 1)]]),
    'shared': ([[1, 3, 5, 7], [1, 3, 5, 7, 8], [1, 3, 2]], 2,
               [[(5, 0), (2, 0), (0, 0)], [(1, 0), (5, 0), (3, 0)]]),
    'ragged': ([[8, 2, 3, 5, 7, 9], [8, 2, 3, 5, 7, 9], [8, 2, 3, 5], [0]], 3,
               [[(2, 2), (4, 0), (6, 5), (0, 0)], None,
                [(5, 3), (0, 0), (1, 1), (4, 2)], [(0, 0), (2, 1), (3, 0), (5, 5)]]),
}
failed = []
for name, args in cases.items():
    try:
        exercise(*args)
    except Exception as exc:
        print(name, type(exc).__name__, exc)
        failed.append(name)
if failed:
    raise SystemExit(f'failed: {failed}')
print('passed:', ', '.join(cases))
reward.write_text('{"reward":1}\n')
