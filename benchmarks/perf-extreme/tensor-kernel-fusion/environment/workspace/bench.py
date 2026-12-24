"""Time fusion.simulate on each scene family: python3 bench.py [seed]"""

import sys
import time

from fusion import simulate
from scenes import FAMILIES

seed = int(sys.argv[1]) if len(sys.argv) > 1 else 1
for name, make in FAMILIES.items():
    times = []
    for offset in range(3):
        worlds, steps = make(seed + offset)
        start = time.perf_counter()
        simulate(worlds, steps)
        times.append(time.perf_counter() - start)
    print(f"{name:8} {sorted(times)[1] * 1e3:10.3f} ms")
