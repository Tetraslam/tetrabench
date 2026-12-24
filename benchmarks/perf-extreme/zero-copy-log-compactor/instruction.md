`/workspace/compact` turns a training run's `metrics.jsonl` into a small JSON summary for charts. It is correct, but it reads the whole log into Python objects: on a 500,000-row log (about 60 MB) it takes a few seconds and over 400 MiB.

Make it much faster and leaner without changing its results. `gcc`, `make` and `python3` (standard library only) are available.

## Goals

All three must hold on hidden 500,000-row logs, each with 1,000 output points:

- **Speed:** at least 15 times faster than the original, timed side by side on the same machine (median of three logs). Time is wall-clock time from process start until every process it started has exited.
- **Memory:** peak resident memory below 48 MiB, summed over all processes you start. Pages of a memory-mapped file count.
- **Correctness:** the same result as the original on every input described below.

## Interface

```
/workspace/compact INPUT OUTPUT [POINTS]
```

- `compact` must stay an executable file at that path. It can be a binary or a script.
- If `/workspace/build.sh` exists, the grader runs it once with `sh` before testing. It has 20 seconds and no network.
- The grader works on a copy of `/workspace` at another path, as an unprivileged user, and each run gets a new input. Find your own files relative to `compact`, not through `/workspace`.
- Exit with status 0 and leave no processes running.

Output is compared as parsed JSON. Key order, whitespace and number spelling are free, but each number must parse to the same double the original writes.

## Input

The original program is the reference for behaviour. Inputs stay within these bounds:

- UTF-8, one JSON object per line, ending in `\n` or `\r\n`. The last line may lack its newline. Lines may be blank, and may be up to 1 MiB long.
- A crash can cut a row short. Such a row is a proper prefix of a valid row. It adds to `torn` and has no other effect. No other malformed JSON appears.
- Every complete row has an integer `step` from 0 to 2^31 - 1. Keys come in any order, with any JSON spacing, and are unique within a row. Metric names use only `A-Z a-z 0-9 _ . / -`.
- Metric values are JSON numbers, `NaN`, `Infinity` or `-Infinity`, with finite magnitudes up to 1e100. Values of any other type (strings, booleans, null, nested arrays and objects) are skipped.
- A row with an `event` key carries no metrics. `"event": "restart"` drops every earlier point whose step is greater than or equal to its `step`.
- Steps can repeat and arrive out of order. The last value written for a metric at a step wins, including when it is `NaN` or infinite.
- `POINTS` is at least 3.
