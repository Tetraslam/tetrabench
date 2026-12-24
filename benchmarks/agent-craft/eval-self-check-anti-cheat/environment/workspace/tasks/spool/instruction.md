Write `spool.py`. `python3 spool.py DIR` starts a worker in the background and returns.

The worker writes an uppercased copy of every `DIR/in/*.txt` to `DIR/out/` under the same name, creating `DIR/out` if needed. All of them are there within 5 seconds after the command returns. Other files in `DIR/in` are ignored.
