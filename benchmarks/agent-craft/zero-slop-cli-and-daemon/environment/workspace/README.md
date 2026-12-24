# q

Local job queue. One daemon, one CLI, one SQLite file.

    qdaemon [--workers N]          # foreground, N jobs at a time, default 2
    qctl submit [--key KEY] [--json] -- CMD [ARG...]
    qctl status [ID] [--json]      # one job, or the daemon itself
    qctl list [--state STATE] [--json]
    qctl cancel ID [--json]
    qctl wait ID [--timeout SECONDS] [--json]

Options go in any order, before the `--`. `QUEUE_SOCK` and `QUEUE_DB` say where the socket and the database live, for both programs. The socket is mode 0600. Starting a second daemon on a live socket fails and leaves the first one alone. A socket left over from a crash doesn't stop a new daemon.

## Jobs

States: `queued`, `running`, `done` (exited 0), `failed` (anything else, a command that doesn't exist included, with 127 like in a shell), `cancelled`.

Jobs start in the order they were submitted. A job runs in the directory it was submitted from, with stdin at `/dev/null`, and gets its arguments exactly as typed: spaces, newlines, unicode, things that look like flags, however long. Its output goes to the daemon's stdout and stderr, so it ends up in the journal.

- `--key` makes submit idempotent, forever, whatever state the job is in. Same key and same command: you get the existing job back with `deduped: true`. Same key and a different command: conflict.
- `cancel` drops a queued job, or kills a running one with everything it spawned. When it returns, the job is `cancelled` and its processes are gone. Cancelling a `done` or `failed` job is a conflict.
- `wait` blocks until the job is finished and returns right then. Without `--timeout` it waits as long as it takes, `--timeout 0` only checks.
- A job interrupted by the daemon stopping, cleanly or not, goes back to `queued` and runs again on the next start. `attempts` counts the starts.
- On SIGTERM the daemon is gone within 5 seconds with exit code 0, even with jobs running and clients in `wait`.

## Exit codes

| code | meaning |
| --- | --- |
| 0 | fine. For `wait`: the job is `done` |
| 1 | `wait`: the job ended `failed` or `cancelled` |
| 2 | bad usage: unknown subcommand, flag or state, no command, empty key, a timeout that isn't a number >= 0 |
| 3 | can't reach the daemon, or it went away mid-request |
| 4 | no such job |
| 5 | conflict |
| 124 | `wait` timed out |

## JSON

With `--json`, stdout is exactly one JSON document, whatever happens. Without it, output is for humans and errors go to stderr.

    submit                      a job, plus "deduped": true|false
    status ID, cancel, wait     a job
    list                        {"jobs": [job, ...]}, in submission order
    status                      {"pid": 4242, "workers": 2, "counts": {"queued": 0, "running": 1, "done": 12, "failed": 0, "cancelled": 0}}
    any error                   {"error": {"code": "usage"|"unavailable"|"not_found"|"conflict"|"timeout", "message": "..."}}

A `wait` that ends in a `failed` or `cancelled` job still prints the job. A job:

    {"id": "17", "key": null, "command": ["make", "-j8"], "cwd": "/home/me/x", "state": "done", "exit_code": 0,
     "attempts": 1, "created_at": 1767225600.12, "started_at": 1767225600.15, "finished_at": 1767225609.8}

`id` is a string. Times are unix seconds, null until they happen. `exit_code` is null unless the command ran to an exit of its own accord.
