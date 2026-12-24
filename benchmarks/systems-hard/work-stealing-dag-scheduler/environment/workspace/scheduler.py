"""Line-oriented scheduler. Implement dispatch and shared storage."""
import json
import sys
from pathlib import Path


def dispatch(store, request):
    return {"error": "unimplemented"}


if __name__ == "__main__":
    store = Path(sys.argv[1])
    for line in sys.stdin:
        print(json.dumps(dispatch(store, json.loads(line))), flush=True)
