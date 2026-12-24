# Speed up the batched physics kernel

`/workspace/fusion/kernel.py` simulates batches of small 2D rigid-body worlds: disc contacts found through a spatial grid, walls, springs, then semi-implicit Euler. It is pure Python and correct. Make `fusion.simulate(worlds, steps)` **at least 25x faster on one CPU core** while returning the same numbers.

Use any approach: C through `ctypes`, SIMD, a better spatial structure, fused passes. Python 3 (standard library only) and `gcc` are available. The verifier runs offline.

## Contract

- The starter defines the behaviour. Every value in every result must be within `1e-5` (absolute) of what it computes.
- Keep the signature, the input layout, and the result keys (`x y angle vx vy omega load`). Return `array('d')` columns, or anything `array('d', ...)` accepts, in the same order. Do not modify the inputs.
- Worlds in a batch are independent and differ in size and parameters. Any of them may be empty, and so may the batch. `steps` may be 0.
- Bounds may be infinite. Coordinates may be negative or in the millions, and radii may be zero or vary widely.

## Grading

1. `/workspace` is copied to a fresh directory at a different path, and `build.sh` runs there once (15 seconds at most). Compile native code in `build.sh`; `-march=native` is fine, since the code runs on the machine that built it. Untracked scratch files are harmless.
2. `fusion` is imported once in a long-lived process that can write only inside that directory. Hidden randomized cases check correctness.
3. `simulate` is timed on new seeds of the three scene families in `scenes.py` (`batch`, `pile`, `sparse`), pinned to one core. Do not change CPU affinity. Speedup divides the starter's lowest CPU time by your lowest wall time, including passing the arrays in and out. Each family must reach 25x on its own, and these results are checked too.

Seeds change on every run, and timing is measured outside your process.

`python3 bench.py` times the three families.
