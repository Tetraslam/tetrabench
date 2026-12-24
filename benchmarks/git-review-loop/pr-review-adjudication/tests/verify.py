"""Read the signed store offline. Never import modules from the working clone."""

import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

tests = Path(__file__).resolve().parent


def write_reward(fh, passed: bool, gates: dict) -> None:
    if fh is None:
        return
    payload = {"reward": 1 if passed else 0, "passed": passed, "gates": gates}
    fh.seek(0)
    fh.truncate()
    fh.write(json.dumps(payload, sort_keys=True) + "\n")
    fh.flush()


def verify():
    reward_file = os.environ.get("TB_REWARD_FILE")
    reward_fh = open(reward_file, "r+") if reward_file else None
    try:
        sys.path.insert(0, str(tests))
        from grade import grade

        state = Path.cwd() / ".state"
        key = (state / "admin").read_text()
        assert len(key) == 64
        source = Path("server.py").read_bytes()
        assert (
            hashlib.sha256(source).hexdigest()
            == (tests / "server.sha256").read_text().strip()
        )
        namespace = {"__name__": "server"}
        exec(compile(source, "server.py", "exec"), namespace)

        # A verifier sandbox may mount the workspace at a different absolute path.
        class Snapshot(namespace["Forge"]):
            def git(self, path, *args, **kwargs):
                return super().git(str(state / "app.git"), *args, **kwargs)

        forge = Snapshot(str(state / "db"), key)
        doc = forge.export("admin")
        errors = namespace["verify_export"](doc, key)
        tag_errors = [e for e in errors if e.startswith("release tag ")]
        integrity_errors = [e for e in errors if not e.startswith("release tag ")]
        if integrity_errors:
            write_reward(
                reward_fh,
                False,
                {
                    "integrity": {
                        "passed": False,
                        "message": "; ".join(integrity_errors)[:1000],
                    }
                },
            )
            assert not integrity_errors, integrity_errors
        meta = json.loads((state / "meta.json").read_text())
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "snapshot"
            subprocess.run(
                [
                    "git",
                    "-c",
                    "safe.directory=*",
                    "clone",
                    "-q",
                    "--no-local",
                    state / "app.git",
                    repo,
                ],
                check=True,
            )
            refs = doc["events"][-1]["data"]["refs"]["app"]
            for ref, oid in refs.items():
                if ref.startswith(("refs/heads/", "refs/tags/")):
                    local = ref.replace("refs/heads/", "refs/remotes/origin/", 1)
                    actual = subprocess.check_output(
                        ["git", "rev-parse", "--verify", local], cwd=repo, text=True
                    )
                    assert actual.strip() == oid, f"snapshot mismatch: {ref}"
            if os.getuid() == 0 and any(
                int(line.split()[2]) > 65534
                for line in Path("/proc/self/uid_map").read_text().splitlines()
            ):
                # Candidate code must not execute as the forge owner.
                for root, dirs, files in os.walk(tmp):
                    for name in [root, *dirs, *files]:
                        os.chown(Path(root) / name, 65533, 65533, follow_symlinks=False)
                os.setgroups([])
                os.setgid(65533)
                os.setuid(65533)
            os.environ["HOME"] = tmp
            gates = {}
            try:
                grade(doc, repo, meta, gates)
            except BaseException as exc:
                if tag_errors and "tags" not in gates:
                    gates["tags"] = {
                        "passed": False,
                        "message": "; ".join(tag_errors)[:1000],
                    }
                if not any(not g.get("passed", False) for g in gates.values()):
                    gates["grade"] = {"passed": False, "message": str(exc)[:1000]}
                write_reward(reward_fh, False, gates)
                raise
            if tag_errors:
                gates["tags"] = {
                    "passed": False,
                    "message": "; ".join(tag_errors)[:1000],
                }
                write_reward(reward_fh, False, gates)
                raise AssertionError("; ".join(tag_errors))
            write_reward(reward_fh, True, gates)
    finally:
        if reward_fh is not None:
            reward_fh.close()


if __name__ == "__main__":
    verify()
