"""Frozen single-head target, row-major weights, implicit unit temperature."""
from math import cos, exp, sin, sqrt
from typing import NamedTuple

type Vector = tuple[float, ...]
type Matrix = tuple[Vector, ...]
WIDTH, VOCAB = 8, 19


def weights(seed: int, rows: int = WIDTH) -> Matrix:
    return tuple(tuple(sin(seed + (i + 1) * (j + 2) * 0.73) / 2
                       for j in range(WIDTH)) for i in range(rows))


EMBED, Q, K, V, OUT = weights(2, VOCAB), weights(4), weights(6), weights(9), weights(11, VOCAB)


class Entry(NamedTuple):
    token: int
    key: Vector
    value: Vector
    logits: Vector


def dot(a: Vector, b: Vector) -> float:
    return sum(x * y for x, y in zip(a, b, strict=True))


def project(w: Matrix, x: Vector) -> Vector:
    return tuple(dot(row, x) for row in w)


def rotate(x: Vector, pos: int) -> Vector:
    out = []
    for i in range(0, WIDTH, 2):
        theta = pos / 10000 ** (i / WIDTH)
        c, s = cos(theta), sin(theta)
        a, b = x[i:i + 2]
        out.extend((a * c - b * s, b * c + a * s))
    return tuple(out)


def softmax(x: Vector) -> Vector:
    top = max(x)
    mass = [exp(v - top) for v in x]
    total = sum(mass)
    return tuple(m / total for m in mass)


def sample(logits: Vector, draw: float) -> int:
    for i, p in enumerate(softmax(logits)):
        draw -= p
        if draw < 0:
            return i
    return VOCAB - 1


def forward(history: list[Entry], token: int, pos: int) -> Entry:
    x = EMBED[token]
    q = rotate(project(Q, x), pos)
    k = rotate(project(K, x), pos)
    v = project(V, x)
    keys = [e.key for e in history] + [k]
    values = [e.value for e in history] + [v]
    probs = softmax(tuple(dot(q, key) / sqrt(WIDTH) for key in keys))
    residual = tuple(x[i] + dot(probs, column) for i, column in enumerate(zip(*values)))
    return Entry(token, k, v, project(OUT, residual))
