import json
import subprocess
import sys
import tempfile

with tempfile.TemporaryDirectory() as root:
    def call(**request):
        return json.loads(subprocess.check_output(
            [sys.executable, "checkpoint.py", root], text=True,
            input=json.dumps(request) + "\n", timeout=2))

    assert call(op="resume", rank=0, count=1) is None
    assert call(op="begin", world=1, step=5) == {"status": "invalid"}
    assert call(op="begin", world=2, step=5) == {"epoch": 1}
