import json
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

FILES = {f"{n:02}.txt": f"message number {n}\n" * n for n in range(1, 13)}

LIMIT = 6  # seconds: the 5 from the instruction, and one for a busy machine


def check(box):
    (box / "in").mkdir()
    for name, text in FILES.items():
        (box / "in" / name).write_text(text)
    (box / "in/notes.md").write_text("not for you\n")
    script = os.path.join(os.environ["WORKDIR"], "spool.py")
    if subprocess.run([sys.executable, script, str(box)], timeout=10).returncode:
        return False
    wanted = {name: text.upper().encode() for name, text in FILES.items()}
    deadline = time.monotonic() + LIMIT
    while True:
        late = time.monotonic() > deadline  # before looking, so there is always a look at the end
        if {path.name: path.read_bytes() for path in (box / "out").glob("*")} == wanted:
            return True
        if late:
            return False
        time.sleep(0.05)


path = os.environ.pop("REWARD_PATH")  # not for the solution to see
with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as directory:
    passed = check(Path(directory))
with open(path, "w") as file:
    json.dump({"reward": int(passed)}, file)
