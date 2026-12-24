#!/bin/sh
set -eu
python3 -B - <<'PY'
from pathlib import Path


def replace(file, old, new):
    path = Path(file)
    text = path.read_text()
    assert text.count(old) == 1
    path.write_text(text.replace(old, new))


# The loop index still addresses the last proposal on fallthrough.
replace('engine.py', 'sample(scores[-1], r.draws[cursor + j])',
        'sample(scores[-1], r.draws[cursor + len(draft)])')
# Packed ends are exclusive, so the preceding end is already our start.
replace('engine.py', 'ends[slot - 1] - 1 if slot else 0', 'ends[slot - 1] if slot else 0')
# A retained page keeps its table reference even if other requests own it too.
replace('cache.py', '''        # Include borrowed boundary pages in the unpin range.
        boundary = (length - 1) // self.pool.size
        shared = length and self.pool.live[self.ids[boundary]].refs > 1
        for i in self.ids[boundary if shared else keep:]:''',
        '''        for i in self.ids[keep:]:''')
PY
