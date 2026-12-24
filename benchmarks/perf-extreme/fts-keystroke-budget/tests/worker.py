# Untrusted side: runs the submitted module. Timing and checking happen in verify.py.
import gc
import importlib
import json
import os
import sys

replies = os.fdopen(os.dup(1), "wb", buffering=0)
os.dup2(2, 1)
sys.path.insert(0, sys.argv[1])
Mailbox = importlib.import_module("mailbox").Mailbox
gc.freeze()
replies.write(b'["ok",null]\n')
box = None
for line in sys.stdin.buffer:
    name, args = json.loads(line)
    try:
        if name == "open":
            box = Mailbox(*args)
            answer = None
        else:
            answer = getattr(box, name)(*args)
        reply = ["ok", answer]
    except Exception as error:
        reply = ["error", f"{type(error).__name__}: {error}"]
    data = json.dumps(reply).encode() + b"\n"
    while data:
        data = data[replies.write(data):]
