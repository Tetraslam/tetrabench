"""Input generators. Every stream is a pure function of its Random instance."""

import json

NAMES = ["loss", "lr", "grad_norm", "reward/mean", "eval.acc", "tokens-per-s", "_t", "a"]
NOTES = [
    "ok",
    'quote " loss": 3, "step": 9',
    "back\\slash\\",
    "}{][,:",
    "tab\tnew\nline",
    "caf\u00e9 \u2603 \U0001f600",
    "NaN",
    "",
]


def number(rng):
    kind = rng.randrange(14)
    if kind == 0:
        return "NaN"
    if kind == 1:
        return rng.choice(["Infinity", "-Infinity"])
    if kind == 2:
        return str(rng.randrange(-5, 6))
    if kind == 3:
        return repr(rng.uniform(-1, 1) * 10.0 ** rng.randrange(-300, 90))
    if kind == 4:
        return rng.choice(
            ["0", "-0.0", "1e5", "1E+05", "2.5e-3", "5e-324", "1.7976931348623157e+100",
             "9007199254740993", "123456789012345678901234567890", "0.1", "1e23",
             "8.5e-23", "0.30000000000000004", "2.2250738585072014e-308"]
        )
    if kind == 5:
        return "%d.%025d" % (rng.randrange(100), rng.randrange(10**25))
    if kind < 9:
        return repr(rng.gauss(0, 3))
    return "%.*g" % (rng.randrange(1, 9), rng.gauss(0, 3))


def junk(rng):
    """A non-numeric value, which must be skipped whole."""
    return rng.choice(
        [
            lambda: json.dumps(rng.choice(NOTES), ensure_ascii=rng.random() < 0.5),
            lambda: rng.choice(["true", "false", "null", "[]", "{}"]),
            lambda: '{"loss": 7, "step": 1, "s": "}", "d": [1, {"loss": 2}]}',
            lambda: '[1, "]", [NaN, -Infinity], {"loss": 3}]',
        ]
    )()


def row(rng, step, pairs):
    fields = [("step", str(step)), *pairs]
    rng.shuffle(fields)
    comma, colon = rng.choice([(", ", ": "), (",", ":"), (" , ", " :\t")])
    pad = rng.choice(["", "", " "])
    return "{" + pad + comma.join(f'"{k}"{colon}{v}' for k, v in fields) + pad + "}"


def tear(rng, text):
    return text[: rng.randrange(1, len(text))]


def small(rng, rows):
    """A dense mix of every documented edge case. Returns the file's bytes."""
    lines = []
    step = rng.choice([0, 0, 5, 2**31 - 2 * rows - 100])
    base = step
    names = rng.sample(NAMES, rng.randrange(1, len(NAMES) + 1))
    chaos = rng.random()
    for _ in range(rows):
        roll = rng.random()
        if roll < 0.03 * chaos:
            step = rng.randrange(base, step + 2)
            lines.append(row(rng, step, [("event", '"restart"'), ("loss", "1")]))
            continue
        if roll < 0.05:
            lines.append(row(rng, step, [("event", '"checkpoint"'), ("loss", "9")]))
            continue
        if roll < 0.06:
            lines.append(rng.choice(["", " ", "\t"]))
            continue
        here = step
        if rng.random() < 0.3 * chaos:
            here = rng.randrange(max(base, step - 40), step + 1)
        pairs = [(n, number(rng)) for n in names if rng.random() < 0.7]
        if rng.random() < 0.2:
            pairs.append((rng.choice(["note", "extra"]), junk(rng)))
        if rng.random() < 0.05 and "loss" not in dict(pairs):
            pairs.append(("loss", junk(rng)))
        text = row(rng, here, pairs)
        lines.append(tear(rng, text) if rng.random() < 0.05 else text)
        step += rng.choice([0, 1, 1, 1, 1, 7])
    ending = rng.choice(["\n", "\n", "\r\n"])
    data = ending.join(lines)
    if rng.random() < 0.7:
        data += ending
    return data.encode()


def handmade():
    """(name, bytes, points) cases that pin one rule each."""
    def lines(*rows):
        return ("\n".join(rows) + "\n").encode()

    ramp = [f'{{"step": {i}, "x": {i % 7}}}' for i in range(60)]
    yield "empty", b"", 10
    yield "one-row-no-newline", b'{"step":3,"x":1}', 10
    yield "torn-only", b'{"step":3,"x":1', 10
    yield "torn-does-not-apply", lines('{"step":1,"x":1}', '{"x":2,"y":5,"step":1', '{"step":2,"x":3}'), 10
    yield "torn-restart", lines(*ramp[:9], '{"step":2,"event":"restart"', *ramp[9:12]), 5
    yield "nan-overwrites", lines('{"step":1,"x":1}', '{"step":1,"x":NaN}', '{"step":2,"x":4}'), 10
    yield "finite-overwrites-inf", lines('{"step":1,"x":-Infinity}', '{"step":1,"x":2}'), 10
    yield "all-nonfinite", lines('{"step":1,"x":NaN}', '{"step":2,"x":Infinity}'), 10
    yield "merge-by-key", lines('{"step":1,"x":1,"y":2}', '{"step":1,"y":3}'), 10
    yield "restart-is-inclusive", lines(*ramp[:20], '{"event":"restart","step":10}'), 50
    yield "restart-erases-metric", lines('{"step":4,"x":1}', '{"step":0,"event":"restart"}'), 10
    yield "restart-event-last-key", lines(*ramp[:20], '{"x":99,"step":5,"event":"restart"}', *ramp[8:12]), 50
    yield "string-does-not-overwrite", lines('{"step":1,"x":1}', '{"step":1,"x":"NaN"}', '{"step":1,"x":true}'), 10
    yield "ties", lines(*(f'{{"step":{i},"x":1}}' for i in range(500))), 17
    yield "limit-equals-count", lines(*ramp), 60
    yield "limit-one-below", lines(*ramp), 59
    yield "limit-three", lines(*ramp), 3
    yield "reversed-steps", lines(*reversed(ramp)), 20
    long = json.dumps({"step": 7, "note": 'x\\"' * 150_000, "x": 2.5})
    yield "long-line", lines(*ramp, long, *ramp[8:]), 25
    yield "torn-long-line", lines(*ramp, long[:-9], *ramp[8:]), 25


def stream(rng, path, rows):
    """The timed workload: rows of plausible training telemetry with resumes."""
    gauss, chance, below = rng.gauss, rng.random, rng.randrange
    notes = ["warmup", "shard rotated", 'said \\"hi\\"', "gc {pause}", "ckpt, saved"]
    step = below(1000)
    first = step
    clock = 1_700_000_000 + chance() * 1e6
    level = 2.0 + chance() * 6
    out = []
    for _ in range(rows):
        roll = chance()
        if roll < 0.00004 and step > first + 9000:
            step -= below(200, 9000)
            out.append('{"event": "restart", "step": %d, "host": "node-%d"}' % (step, below(64)))
            continue
        here = step
        if roll < 0.02:
            here = max(first, step - below(1, 60))
        elif roll < 0.12:
            pass  # The same step is logged again.
        else:
            step += 1
            here = step
        clock += 0.21
        level += (0.4 - level) * 1e-5
        noise = gauss(0, 0.08)
        loss = "%.6g" % (level + noise)
        grad = "%.5f" % (1.1 + noise * 3 + chance())
        if roll > 0.998:
            loss, grad = "NaN", "Infinity"
        elif roll > 0.99:
            loss = repr(level + noise)
        text = '{"step": %d, "_t": %.2f, "loss": %s, "grad_norm": %s, "reward/mean": %.4f' % (
            here, clock, loss, grad, noise * 5 - 1
        )
        if 0.5 < roll < 0.51:
            text += ', "eval.acc": %.4f' % chance()
        elif 0.6 < roll < 0.63:
            text += ', "note": "%s"' % notes[below(5)]
        if 0.7 < roll < 0.7002:
            out.append(text[: below(1, len(text))])
        else:
            out.append(text + "}")
    with open(path, "w", encoding="utf-8", newline="\n") as handle:
        handle.write("\n".join(out))
        handle.write("\n")
