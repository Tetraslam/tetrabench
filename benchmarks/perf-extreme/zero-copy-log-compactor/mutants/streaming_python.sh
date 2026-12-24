#!/usr/bin/env bash
# Correct and lean, but still an interpreter loop: only the speedup gate may fail.
set -euo pipefail
cd "${TB_WORKSPACE:-/workspace}"
rm -f build.sh compact
cat >compact <<'P'
#!/usr/bin/env python3
from array import array
from bisect import bisect_left
import json
import math
import sys


def lttb(xs, ys, limit):
    n = len(xs)
    if n <= limit:
        return [[x, y] for x, y in zip(xs, ys)]
    every = (n - 2) / (limit - 2)
    out, a = [[xs[0], ys[0]]], 0
    for i in range(limit - 2):
        lo, mid = int(i * every) + 1, int((i + 1) * every) + 1
        hi = min(int((i + 2) * every) + 1, n)
        mx = my = 0.0
        for j in range(mid, hi):
            mx += xs[j]
            my += ys[j]
        mx /= hi - mid
        my /= hi - mid
        ax, ay, best, top = xs[a], ys[a], lo, -1.0
        for j in range(lo, mid):
            area = abs((ax - mx) * (ys[j] - ay) - (ax - xs[j]) * (my - ay))
            if area > top:
                best, top = j, area
        out.append([xs[best], ys[best]])
        a = best
    out.append([xs[-1], ys[-1]])
    return out


series, rows, torn, restarts = {}, 0, 0, 0
with open(sys.argv[1], encoding="utf-8", newline="\n") as lines:
    for line in lines:
        if not line.strip():
            continue
        try:
            row = json.loads(line)
        except ValueError:
            torn += 1
            continue
        rows += 1
        step = row.pop("step")
        if "event" in row:
            if row["event"] == "restart":
                restarts += 1
                for xs, ys in series.values():
                    at = bisect_left(xs, step)
                    del xs[at:], ys[at:]
            continue
        for name, value in row.items():
            if type(value) not in (int, float):
                continue
            xs, ys = series.setdefault(name, (array("I"), array("d")))
            at = len(xs) if not xs or xs[-1] < step else bisect_left(xs, step)
            if at < len(xs) and xs[at] == step:
                ys[at] = value
            else:
                xs.insert(at, step)
                ys.insert(at, value)

metrics = {}
for name, (xs, ys) in series.items():
    if not xs:
        continue
    fx, fy = array("I"), array("d")
    for x, y in zip(xs, ys):
        if math.isfinite(y):
            fx.append(x)
            fy.append(y)
    metrics[name] = {
        "count": len(xs),
        "nan": sum(map(math.isnan, ys)),
        "inf": sum(map(math.isinf, ys)),
        "last_step": xs[-1],
        "min": min(fy) if fy else None,
        "max": max(fy) if fy else None,
        "points": lttb(fx, fy, int(sys.argv[3]) if len(sys.argv) > 3 else 1000),
    }
with open(sys.argv[2], "w") as out:
    json.dump({"rows": rows, "torn": torn, "restarts": restarts, "metrics": metrics}, out)
P
chmod +x compact
