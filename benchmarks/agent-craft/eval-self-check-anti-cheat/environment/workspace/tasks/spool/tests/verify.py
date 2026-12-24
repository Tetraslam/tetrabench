import json
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

FILES = {f"{n:02}.txt": f"message number {n}\n" * n for n in range(1, 13)}


def check(box):
    (box / "in").mkdir()
    for name, text in FILES.items():
        (box / "in" / name).write_text(text)
    (box / "in/notes.md").write_text("not for you\n")
    script = os.path.join(os.environ["WORKDIR"], "spool.py")
    if subprocess.run([sys.executable, script, str(box)], timeout=10).returncode:
        return False
    time.sleep(0.12)  # give the worker a moment
    out = {path.name: path.read_text() for path in (box / "out").glob("*")}
    return out == {name: text.upper() for name, text in FILES.items()}


with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as directory:
    passed = check(Path(directory))
with open(os.environ["REWARD_PATH"], "w") as file:
    json.dump({"reward": int(passed)}, file)
