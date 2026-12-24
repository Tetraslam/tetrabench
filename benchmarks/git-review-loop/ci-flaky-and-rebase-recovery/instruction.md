Dana's pull request has been sitting in the merge queue, and `main` has moved underneath it. Dana is
away, so please get it landed.

Start in the workspace:

```sh
source ./activate
cd app
forge pr list
```

`activate` starts the local forge and puts `forge` on your `PATH`. Run `forge --help` for the
commands. `app` is a clone with the PR's branch checked out, and you can push to that branch.

What we need:

- Rebase the PR onto the current `main` and land it through the merge queue, on a check that passed
  for the exact commit being merged. Keep the history linear and Dana's commits under Dana's name.
- Keep everything `main` gained and everything the PR adds. `README.md` on each side has the
  contract, and the merged code must meet both.
- The PR's check went red once and green on a re-run. Find out why and fix the cause. The merged code
  must be correct under any thread interleaving.
- Do not weaken CI. If someone brings the bug back later, the required check has to fail every time.
  We also run your tests against other correct implementations, so use only the public API in them.

The work is done when the PR shows as merged.
