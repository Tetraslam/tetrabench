"""Quick local look at keystroke latency. The grader is stricter and uses other data."""

import tempfile
import time
from pathlib import Path

from generate import generate
from mailbox import Mailbox

with tempfile.TemporaryDirectory() as scratch:
    path = str(Path(scratch) / "mail.db")
    start = time.perf_counter()
    generate(path)
    print(f"generate {time.perf_counter() - start:.2f} s")
    start = time.perf_counter()
    box = Mailbox(path)
    print(f"open     {time.perf_counter() - start:.2f} s")
    times = []
    for text, folder in [("invoice review", None), ("kernel pa", "lists/kernel"), ("bug 12", "inbox")]:
        for end in range(len(text) + 1):
            start = time.perf_counter()
            box.keystroke(text[:end], folder)
            times.append((time.perf_counter() - start) * 1000)
    times.sort()
    print(f"keystroke p50 {times[len(times) // 2]:.2f} ms, max {times[-1]:.2f} ms")
    box.close()
