i want a tiny local job queue so i can stop leaving tmux panes open. `qdaemon` runs in the foreground (systemd will babysit it), listens on a unix socket, keeps everything in sqlite (WAL) and runs the commands i throw at it. `qctl` talks to it: submit, status, list, cancel, wait. everything takes `--json`

put them at `/workspace/bin/qdaemon` and `/workspace/bin/qctl`. stdlib python, grading runs offline in a fresh workspace snapshot. i already wrote the README and a nightly script against the interface i want, so match those

stuff i actually care about:
- i `kill -9` things and my laptop dies. if qctl told me a job was submitted, it survives. finished jobs never run twice. a job that was mid-run when the daemon died runs again, and the old copy isn't still running next to it
- `--key` means exactly one job, even if 20 scripts race on it
- one stuck or garbage client can't wedge it for everyone else
- SIGTERM is clean: no socket left behind, no orphans, db intact

no frameworks, no plugin system, no config file. keep it small and test it for real, i'm going to leave this running for months
