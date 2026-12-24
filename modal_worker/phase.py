"""Runs inside a sandbox via python -I -c. Only this process writes the protocol."""

import base64
import json
import os
import re
import subprocess as sp
import sys
from pathlib import Path


def stage(root, files):
    for name, text in files.items():
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)


def main(spec):
    agent = "argv" in spec
    home = Path("/home/trial")
    work = Path("/workspace")
    work.mkdir()
    stage(work, spec["workspace"])
    os.chdir(work)
    env = {"HOME": str(home), "PATH": os.environ["PATH"], "LANG": "C.UTF-8"}
    keys = {k: os.environ[k] for k in spec.get("secret_keys", [])}
    values = sorted(set(keys.values()), key=len, reverse=True)
    if any(not v or "\n" in v for v in values):
        raise ValueError("Expected single-line API keys")
    pattern = re.compile(b"|".join(re.escape(v.encode()) for v in values)) if keys else None

    def git(*args, data=b"", check=True):
        return sp.run(
            ["git", "--git-dir=/root/index.git", "--work-tree=/workspace", *args],
            input=data,
            capture_output=True,
            env=env | {"HOME": "/root"},
            check=check,
        )

    if agent:
        stage(home, spec.get("overlay", {}))
        for key, name in spec.get("secret_files", {}).items():
            path = home / name
            path.parent.mkdir(parents=True, exist_ok=True)
            with path.open("x") as f:
                os.fchmod(f.fileno(), 0o600)
                f.write(keys[key])
        env.update(keys)
        argv = spec["argv"]
        git("init", "-q")
        git("add", "-f", "-A")
        tree = git("write-tree").stdout.strip().decode()
    else:
        sp.run(
            ["git", "apply", "--allow-empty", "-"],
            input=base64.b64decode(spec["patch"]),
            check=True,
            capture_output=True,
        )
        stage(Path("/tests"), spec["tests"])
        Path("/logs/verifier").mkdir(parents=True)
        argv = ["bash", "/tests/test.sh"]

    dirs = [home, work] if agent else [home, work, "/logs"]
    sp.run(["chown", "-R", "trial", *dirs], check=True)
    with sp.Popen(
        argv,
        user="trial",
        group="trial",
        extra_groups=[],
        env=env,
        stdin=sp.DEVNULL,
        stdout=sp.PIPE,
        stderr=sp.STDOUT,
    ) as process:
        for line in process.stdout:
            if pattern:
                line = pattern.sub(b"[REDACTED]", line)
            print(json.dumps({"log": line.decode(errors="replace")}), flush=True)

    if agent:
        git("add", "-f", "-A")
        if (
            keys
            and git(
                "grep", "--cached", "-aFq", "-f", "-", "--", data="\n".join(values).encode(), check=False
            ).returncode
            != 1
        ):
            raise ValueError("Credential in workspace")
        patch = git("diff", "--cached", "--binary", "--no-ext-diff", tree).stdout
        if pattern and pattern.search(patch):
            raise ValueError("Credential in diff")
        for i in range(0, len(patch), 49152):
            print(json.dumps({"chunk": base64.b64encode(patch[i : i + 49152]).decode()}))
        result = {}
    else:
        result = {"reward": json.loads(Path("/logs/verifier/reward.json").read_text())}
    print(json.dumps({"exit": process.returncode, **result}, allow_nan=False))


if __name__ == "__main__":
    main(json.load(sys.stdin))
