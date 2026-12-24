`/workspace` is a tiny agent benchmark: three tasks, a runner, a verifier per task. i don't trust it anymore. last night a model got 1.0 on tasks it clearly didn't solve, and the reference solution for spool randomly scores 0 in CI. `run.py --check` is green the whole time, so that tells us nothing

audit it and fix it. the README has the guarantees it's supposed to give, make them actually true. assume whoever writes the solutions is actively trying to cheat, so write some cheats yourself and see what they score

stdlib python only. the command line and the verifier protocol in the README stay as they are, other suites plug into the same runner. the task instructions, starters and reference solutions are fine, the problem is in how we score
