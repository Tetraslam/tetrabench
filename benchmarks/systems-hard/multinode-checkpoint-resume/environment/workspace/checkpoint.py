"""Checkpoint coordinator. Each invocation handles a single request."""
import json
import sys
from pathlib import Path


def reply(value):
    print(json.dumps(value), flush=True)


def main(root, request):
    if request["op"] == "resume":
        reply(None)  # TODO: load the committed snapshot and continue the rollout
    else:
        raise NotImplementedError(request["op"])


if __name__ == "__main__":
    main(Path(sys.argv[1]), json.loads(input()))
