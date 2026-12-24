# Finish the review on PR #1

You are taking over PR #1 in `app/`, a rate limiter for an API gateway. Its author is away, and reviewers left three threads.

Start with:

```bash
source ./activate
cd app
forge pr view 1
```

`forge` is the command line client for the local Git forge (`forge --help`). The PR branch, `sliding-window`, is checked out, and you can push to `origin`.

Deal with every thread. `docs/contract.md` defines the correct behaviour, and `CONTRIBUTING.md` says how we handle reviews. Fix each real problem everywhere it occurs, not only on the line a reviewer picked. Add a regression test for each one.

You are done when:

- your commits are pushed on top of the existing PR branch, and PR #1 points at the last one
- every check has passed in the forge on that commit
- every thread is resolved or declined, as `CONTRIBUTING.md` describes
- PR #1 is still open. Someone else will merge it

Do not change `docs/contract.md`. Python 3 and its standard library are all you need.
