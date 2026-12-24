import json
import subprocess
import sys
import tempfile

requests = [
    dict(op="init", workers=1, slots=1, memory=3,
         jobs=[dict(id="pack", home=0, mem=2, deps=[], limit=1)]),
    dict(op="claim", key="one", worker=0, until=5),
    dict(op="finish", key="two", id="pack", attempt=1, ok=True),
]
with tempfile.TemporaryDirectory() as store:
    result = subprocess.run([sys.executable, "scheduler.py", store],
                            input="".join(json.dumps(r) + "\n" for r in requests),
                            capture_output=True, text=True, check=True)
    assert list(map(json.loads, result.stdout.splitlines())) == [
        True, {"id": "pack", "attempt": 1}, True
    ], result
