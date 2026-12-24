"""Start one authenticated smart-HTTP forge per workspace, never on a fixed port."""

import fcntl
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parent
STATE = ROOT / ".state"


def git(*args):
    subprocess.run(["git", *args], check=True)


def identify(repo):
    git("-C", repo, "config", "user.name", "Developer")
    git("-C", repo, "config", "user.email", "dev@example.test")


def serve():
    sys.path.insert(0, str(ROOT))
    from server import Forge, Server

    # local-ns destroys the PID namespace after each exec, not the workspace.
    if (STATE / "resume.json").exists():
        token, port = json.loads((STATE / "resume.json").read_text())
        forge = Forge(str(STATE / "db"), (STATE / "admin").read_text(), ci_timeout=40)
        with Server(forge, token, port).start() as server:
            keep_alive(server)
        return

    from seed import seed

    # Fixture construction can reveal the answers. Keep it off the developer's path.
    (ROOT / "seed.py").rename(STATE / "seed.py")
    key, token = secrets.token_hex(32), secrets.token_hex(24)
    (STATE / "admin").write_text(key)
    forge = Forge(
        str(STATE / "db"), key, "nobody" if "--isolated" in sys.argv else None, 40
    )
    bare = STATE / "app.git"
    git("init", "-q", "--bare", "-b", "main", bare)
    with tempfile.TemporaryDirectory(dir=STATE) as tmp:
        repo = Path(tmp)
        git("init", "-q", "-b", "main", repo)
        identify(repo)
        branch, meta = seed(forge, repo, bare)
    (STATE / "meta.json").write_text(json.dumps(meta))
    with Server(forge, token).start() as server:
        git(
            "clone",
            "-q",
            "-c",
            f"http.{server.url}/.extraHeader=Authorization: Bearer {token}",
            "-b",
            branch,
            server.url + "/git/app.git",
            "app",
        )
        identify("app")
        client = ROOT / ".client"
        client.touch(mode=0o600)
        client.write_text(
            f"export FORGE_URL={server.url} FORGE_TOKEN={token} FORGE_REPO=app\n"
        )
        (STATE / "resume.json").write_text(json.dumps([token, server.server_port]))
        keep_alive(server)


def keep_alive(server):
    print("ready", file=sys.__stdout__, flush=True)
    deadline = time.monotonic() + 7200
    while (STATE / "db").exists() and time.monotonic() < deadline:
        time.sleep(0.3)
    server.shutdown()


if __name__ == "__main__":
    os.chdir(ROOT)
    if (ROOT.parent.parent / "task.toml").exists():
        sys.exit("copy environment/workspace to a disposable directory before activation")
    os.environ.update(
        GIT_CONFIG_NOSYSTEM="1",
        GIT_CONFIG_GLOBAL="/dev/null",
        NO_PROXY="127.0.0.1",
        no_proxy="127.0.0.1",
    )
    if "--serve" in sys.argv:
        sys.stdout = sys.stderr
        serve()
    else:
        STATE.mkdir(mode=0o700, exist_ok=True)
        with (
            (STATE / "startup").open("a") as startup,
            (STATE / "live").open("a") as live,
        ):
            fcntl.flock(startup, fcntl.LOCK_EX)
            try:
                fcntl.flock(live, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                sys.exit(0)
            log = (STATE / "bootstrap.log").open("w")
            child = subprocess.Popen(
                [sys.executable, "-IB", __file__, "--serve", *sys.argv[1:]],
                start_new_session=True,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=log,
                pass_fds=(live.fileno(),),
            )
            if b"ready\n" not in child.stdout:
                sys.exit("forge failed to start; see .state/bootstrap.log")
