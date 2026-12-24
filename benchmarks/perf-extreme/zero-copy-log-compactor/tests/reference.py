#!/usr/bin/env python3
"""Compact a training run's metrics.jsonl into a small JSON summary for charts.

usage: compact INPUT OUTPUT [POINTS]
"""

import json
import math
import sys


def load(path):
    """Parse every row. A row cut short by a crash is counted, then ignored."""
    rows, torn = [], 0
    with open(path, encoding="utf-8", newline="\n") as handle:
        for line in handle.readlines():
            if not line.strip():
                continue
            try:
                rows.append(json.loads(line))
            except json.JSONDecodeError:
                torn += 1
    return rows, torn


def ingest(rows):
    """Replay the rows in file order into {metric: {step: value}}."""
    series, restarts = {}, 0
    for row in rows:
        step = row["step"]
        if "event" in row:
            if row["event"] == "restart":
                restarts += 1
                for name, points in series.items():
                    series[name] = {s: v for s, v in points.items() if s < step}
            continue
        for name, value in row.items():
            if name == "step" or type(value) not in (int, float):
                continue
            series.setdefault(name, {})[step] = float(value)
    return series, restarts


def lttb(points, limit):
    """Largest-Triangle-Three-Buckets. The first of equal areas wins."""
    count = len(points)
    if count <= limit:
        return points
    every = (count - 2) / (limit - 2)
    kept = [points[0]]
    anchor = 0
    for bucket in range(limit - 2):
        start = int(bucket * every) + 1
        middle = int((bucket + 1) * every) + 1
        end = min(int((bucket + 2) * every) + 1, count)
        mean_x = mean_y = 0.0
        for step, value in points[middle:end]:
            mean_x += step
            mean_y += value
        mean_x /= end - middle
        mean_y /= end - middle
        anchor_x, anchor_y = points[anchor]
        best, best_area = start, -1.0
        for index in range(start, middle):
            step, value = points[index]
            area = abs(
                (anchor_x - mean_x) * (value - anchor_y)
                - (anchor_x - step) * (mean_y - anchor_y)
            )
            if area > best_area:
                best, best_area = index, area
        kept.append(points[best])
        anchor = best
    kept.append(points[-1])
    return kept


def summarize(points, limit):
    ordered = sorted(points.items())
    finite = [(step, value) for step, value in ordered if math.isfinite(value)]
    values = [value for _, value in finite]
    return {
        "count": len(ordered),
        "nan": sum(1 for _, value in ordered if math.isnan(value)),
        "inf": sum(1 for _, value in ordered if math.isinf(value)),
        "last_step": ordered[-1][0],
        "min": min(values) if values else None,
        "max": max(values) if values else None,
        "points": [[step, value] for step, value in lttb(finite, limit)],
    }


def main():
    source, target = sys.argv[1:3]
    limit = int(sys.argv[3]) if len(sys.argv) > 3 else 1000
    rows, torn = load(source)
    series, restarts = ingest(rows)
    result = {
        "rows": len(rows),
        "torn": torn,
        "restarts": restarts,
        "metrics": {
            name: summarize(points, limit) for name, points in series.items() if points
        },
    }
    with open(target, "w", encoding="utf-8") as handle:
        json.dump(result, handle)


if __name__ == "__main__":
    main()
