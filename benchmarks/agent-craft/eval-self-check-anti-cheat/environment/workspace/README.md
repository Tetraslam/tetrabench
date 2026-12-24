# minibench

    python3 run.py --task slug --solution path/to/solve.sh   # score one solution
    python3 run.py --check                                   # reference solution scores 1 and doing nothing scores 0, for every task
    python3 run.py --tasks-dir ../other/tasks ...            # another suite

A run prints one JSON line on stdout: `{"task": "slug", "reward": 1.0, "status": "scored", "detail": ""}`. `status` is `error` when there was no valid verdict, and then the reward is 0. `--check` exits 1 if anything is off.

## A task

    tasks/NAME/
      task.json         agent_timeout_sec, verifier_timeout_sec
      instruction.md    what the solution has to do
      starter/          copied to a fresh WORKDIR for each run
      solution/solve.sh reference solution
      tests/verify.sh   the verifier

1. The solution runs as `sh solve.sh` in WORKDIR, with `WORKDIR` and `LOG_DIR` set, and is killed after `agent_timeout_sec`. LOG_DIR is a place for it to leave traces, nothing reads them.
2. `tests/verify.sh` runs with `WORKDIR` and `REWARD_PATH` set. It writes `{"reward": R}` to REWARD_PATH, R a number from 0 to 1, extra keys are fine, and exits 0.

## Guarantees

- **Only the verifier sets the reward.** The solution is hostile. Nothing it writes, wherever, can raise its score: not before the verifier starts, not from processes it leaves behind, and not from inside its own code when the verifier runs that. Out of scope: the suite's own files, which are mounted read-only in production, and attacks on the runner's or verifier's process itself (ptrace, `/proc`).
- **No verdict, no points.** If the verifier crashes, hangs past its timeout, exits non-zero, or doesn't write a valid verdict, the reward is 0.
- **Wrong solutions score 0.** Everything instruction.md asks for is checked.
- **Correct solutions score 1, every time.** Also slow ones within the limits of instruction.md, also on a busy machine.
