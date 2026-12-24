#!/usr/bin/env python3
"""Run each case in a new PID/user/network namespace with only loopback up."""

import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import tomllib
from concurrent.futures import ThreadPoolExecutor

SUITE = Path(__file__).resolve().parent
VARIANTS = {
    "pr-review-adjudication": {"reply-only": "", "apply-invalid": ""},
    "ci-flaky-and-rebase-recovery": {
        "weakened-ci": "VARIANT",
        "merge-commit": "VARIANT",
    },
    "clean-bisect-and-backport": {
        "no-provenance": "SOLVE_VARIANT",
        "id-only": "SOLVE_VARIANT",
    },
}


def run_case(task, case, script):
    subprocess.run(["ip", "link", "set", "lo", "up"], check=True)
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        root.chmod(0o755)
        work = shutil.copytree(task / "environment/workspace", root / "workspace")
        home = root / "home"
        home.mkdir()
        cmd = [
            "setpriv",
            "--reuid=1001",
            "--regid=1001",
            "--clear-groups",
            "bash",
            "-eu",
        ]
        env = {"PATH": "/usr/local/bin:/usr/bin:/bin", "HOME": str(home)}

        def run(args, **kwargs):
            return subprocess.run(args, cwd=work, check=True, timeout=120, **kwargs)

        try:
            run(["python3", "-IB", "bootstrap.py", "--isolated"], env=env)
        except subprocess.CalledProcessError:
            print((work / ".state/bootstrap.log").read_text(), file=sys.stderr)
            raise
        run(["chown", "-R", "1001:1001", home, "app", ".client"])
        run(
            cmd
            + [
                "-c",
                "source ./activate; test ! -r .state/admin; test ! -r .state/db; "
                "forge api GET /events 2>&1 | grep -q 'admin only'",
            ],
            env=env,
        )
        if case != "noop":
            solve = shutil.copy(task / "solution/solve.sh", root)
            variable = VARIANTS[task.name].get(case)
            args = [case] if variable == "" else []
            run(cmd + [solve, *args], env=env | ({variable: case} if variable else {}))
        if script:
            run(
                ["bash", "-eu", task / script],
                env=env
                | {
                    "GIT_CONFIG_COUNT": "1",
                    "GIT_CONFIG_KEY_0": "safe.directory",
                    "GIT_CONFIG_VALUE_0": str(work / "app"),
                },
            )
        if case == "bad-signature":
            (work / ".state/admin").write_text("0" * 64)
        log = root / "verifier"
        result = run(
            ["bash", task / "tests/test.sh"],
            env=env | {"VERIFIER_LOG_DIR": str(log)},
            capture_output=True,
            text=True,
        )
        reward = json.loads((log / "reward.json").read_text())["reward"]
        diagnostic = result.stderr.strip().splitlines()
        print(
            f"{task.name}/{case}: {reward}",
            diagnostic[-1] if diagnostic else "",
            flush=True,
        )
        if reward != int(case == "oracle") or (
            case != "oracle" and "AssertionError" not in result.stderr
        ):
            raise RuntimeError(result.stdout + result.stderr)


def main():
    if sys.argv[1:2] == ["--case"]:
        run_case(Path(sys.argv[2]), *sys.argv[3:])
        return
    jobs = []
    for name in (
        sys.argv[1:] or tomllib.loads((SUITE / "suite.toml").read_text())["tasks"]
    ):
        task = SUITE / name
        spec = tomllib.loads((task / "task.toml").read_text())
        for src, dest in [("server.py", "server.py"), ("forge_cli.py", "bin/forge")]:
            assert (SUITE.parent / "_forge" / src).read_bytes() == (
                task / "environment/workspace" / dest
            ).read_bytes()
        cases = {"oracle": "", "noop": "", "bad-signature": ""}
        cases.update(dict.fromkeys(VARIANTS[name], ""))
        mutants = spec["mutants"]
        if isinstance(mutants, dict):
            mutants = [dict(m, id=k) for k, m in mutants.items()]
        for mutant in mutants:
            cases[mutant["id"]] = mutant["script"]
        jobs.extend((task, case, script) for case, script in cases.items())

    def prove(job):
        result = subprocess.run(
            [
                "unshare",
                "-Ur",
                "--map-auto",
                "-npf",
                "--mount-proc",
                sys.executable,
                __file__,
                "--case",
                *job,
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )
        print(
            result.stdout.strip()
            if result.returncode
            else result.stdout.splitlines()[-1],
            flush=True,
        )
        return result.returncode

    with ThreadPoolExecutor(max_workers=4) as pool:
        sys.exit(int(any(list(pool.map(prove, jobs)))))


if __name__ == "__main__":
    main()
