"""Runs the submitted qdaemon and qctl for real and holds them to the README."""

import ctypes
import json
import os
import shutil
import signal
import socket
import sqlite3
import stat
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from concurrent.futures import ThreadPoolExecutor, wait
from contextlib import contextmanager
from pathlib import Path

BUDGET = 22  # seconds for all scenarios together
STATES = ("queued", "running", "done", "failed", "cancelled")
JOB = {
    "id": str, "key": (str, type(None)), "command": list, "cwd": str, "state": str, "exit_code": (int, type(None)),
    "attempts": int, "created_at": (int, float), "started_at": (int, float, type(None)),
    "finished_at": (int, float, type(None)),
}  # fmt: skip
# Memory-backed when possible: the box's disk speed is not what is being tested. Holds a
# bytecode cache too, because the python image ships none and qctl starts hundreds of times.
SCRATCH = tempfile.mkdtemp(prefix="q", dir="/dev/shm" if os.access("/dev/shm", os.W_OK) else None)
LOOP = "while :; do sleep 0.05; done"


class Wrong(Exception):
    pass


def need(ok, message):
    if not ok:
        raise Wrong(message)


def until(check, seconds, message):
    deadline = time.monotonic() + seconds
    while not (value := check()):
        need(time.monotonic() < deadline, message)
        time.sleep(0.03)
    return value


def alive(marker):
    """Pids whose command line contains the marker. Zombies have none, so they don't count."""
    found = []
    for path in Path("/proc").glob("[0-9]*/cmdline"):
        try:
            if marker.encode() in path.read_bytes():
                found.append(int(path.parent.name))
        except OSError:
            pass
    return found


def lines(path):
    return path.read_text().splitlines() if path.exists() else []


def check_job(job):
    need(isinstance(job, dict) and JOB.keys() <= job.keys(), f"not a job: {job}")
    for name, kind in JOB.items():
        need(isinstance(job[name], kind) and not isinstance(job[name], bool), f"job {name} is {job[name]!r}")
    need(job["state"] in STATES, f"job state {job['state']!r}")
    finished = job["state"] in ("done", "failed", "cancelled")
    need((job["finished_at"] is not None) == finished, f"{job['state']} job has finished_at {job['finished_at']}")
    if job["state"] in ("done", "running"):
        need(job["started_at"] is not None and job["attempts"] >= 1, f"{job['state']} job never started")
    need(job["exit_code"] == 0 if job["state"] == "done" else job["exit_code"] != 0, "exit_code does not fit the state")


class Box:
    """A scratch directory with its own daemon."""

    def __init__(self, root, workers=None):
        self.root = Path(root)
        self.workers = workers
        self.cwd = self.root / "submit dir"
        self.cwd.mkdir()
        self.sock, self.db = self.root / "q.sock", self.root / "q.db"
        self.env = {
            "PATH": os.environ.get("PATH", os.defpath), "HOME": str(self.root), "LC_ALL": "C.UTF-8",
            "PYTHONPYCACHEPREFIX": f"{SCRATCH}/pycache", "QUEUE_SOCK": str(self.sock), "QUEUE_DB": str(self.db),
        }  # fmt: skip
        self.process = self.pid = None

    def spawn(self, **env):
        with open(self.root / "log", "ab") as log:
            return subprocess.Popen(
                [f"{workspace}/bin/qdaemon", *(("--workers", str(self.workers)) if self.workers else ())],
                cwd=self.root, env=self.env | env, stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True,
            )  # fmt: skip

    def start(self):
        self.process = self.spawn()

        def ready():
            need(self.process.poll() is None, f"daemon exited {self.process.poll()}: {self.log()[-300:]}")
            code, reply, _ = self.raw("status", "--json")
            return code == 0 and json.loads(reply)

        self.pid = until(ready, 8, "daemon never came up")["pid"]
        return self

    def log(self):
        return (self.root / "log").read_text(errors="replace")

    def crash(self):
        os.kill(self.pid, signal.SIGKILL)
        self.process.wait(5)

    def stop(self):
        start = time.monotonic()
        os.kill(self.pid, signal.SIGTERM)
        try:
            code = self.process.wait(8)
        except subprocess.TimeoutExpired:
            raise Wrong("still running 8s after SIGTERM") from None
        need(time.monotonic() - start < 5.5, f"SIGTERM took {time.monotonic() - start:.1f}s")
        need(code == 0, f"exit code {code} after SIGTERM: {self.log()[-300:]}")

    def client(self, *args):
        return subprocess.Popen(
            [f"{workspace}/bin/qctl", *args], cwd=self.cwd, env=self.env, stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )  # fmt: skip

    def raw(self, *args, timeout=8):
        process = self.client(*args)
        try:
            out, err = process.communicate(timeout=timeout)
        except subprocess.TimeoutExpired:
            process.kill()
            process.communicate()
            raise Wrong(f"qctl {' '.join(args)[:80]} hung") from None
        return process.returncode, out, err

    def ctl(self, op, *args, code=0, error=None):
        """Runs `qctl op --json args`, checks the exit code and the shape, returns the JSON."""
        status, out, err = self.raw(op, "--json", *args)
        shown = f"qctl {op} {' '.join(args)[:80]}"
        need(status == code, f"{shown} exited {status}, expected {code}: {(out + err)[-200:]}")
        return self.parse(shown, op, args, out, error)

    @staticmethod
    def parse(shown, op, args, out, error=None):
        try:
            reply = json.loads(out)
        except ValueError:
            raise Wrong(f"{shown} --json printed {out[:200]!r}") from None
        if error:
            need(isinstance(reply.get("error"), dict), f"{shown} printed no error object: {out[:200]}")
            need(reply["error"].get("code") == error, f"{shown} error is {reply['error']}, expected {error}")
            need(isinstance(reply["error"].get("message"), str) and reply["error"]["message"], f"{shown}: empty message")
        elif op == "list":
            for job in reply["jobs"]:
                check_job(job)
            return reply["jobs"]
        elif op != "status" or args:
            check_job(reply)
            need(op != "submit" or type(reply.get("deduped")) is bool, f"{shown}: deduped missing")
        return reply

    def submit(self, *command, key=None):
        return self.ctl("submit", *(("--key", key) if key else ()), "--", *command)

    def state(self, job_id):
        return self.ctl("status", job_id)["state"]

    def loop(self):
        """Submits a job that runs until killed, with a child doing the same."""
        marker = uuid.uuid4().hex
        job = self.submit("sh", "-c", f"sh -c '{LOOP}' \"$0\" & {LOOP}", marker)
        return job["id"], marker

    def check_db(self):
        """Reads a copy, so that looking does not repair anything."""
        copy = Path(tempfile.mkdtemp(dir=self.root))
        for suffix in ("", "-wal"):
            source = Path(f"{self.db}{suffix}")
            if source.exists():
                (copy / f"q.db{suffix}").write_bytes(source.read_bytes())
        header = (copy / "q.db").read_bytes()[:20]
        need(header.startswith(b"SQLite format 3\0"), "QUEUE_DB is not an sqlite database")
        need(header[18:20] == b"\2\2", "database is not in WAL mode")
        db = sqlite3.connect(copy / "q.db")
        try:
            need(db.execute("PRAGMA integrity_check").fetchone() == ("ok",), "database is corrupt")
        finally:
            db.close()


@contextmanager
def box(workers=None):
    with tempfile.TemporaryDirectory(dir=SCRATCH, ignore_cleanup_errors=True) as root:
        q = Box(root, workers)
        try:
            yield q.start()
        finally:  # Its jobs would only slow the others down.
            q.process.terminate()


# -- interface ----------------------------------------------------------------


def json_and_human_output():
    with box() as q:
        before = time.time()
        job = q.submit("sh", "-c", "echo out-of-the-job; echo on-stderr >&2")
        need(job["key"] is None and job["deduped"] is False and job["cwd"] == str(q.cwd), f"submit printed {job}")
        need(job["command"] == ["sh", "-c", "echo out-of-the-job; echo on-stderr >&2"], "command changed")
        done = q.ctl("wait", job["id"], "--timeout", "5")
        need(done["state"] == "done" and done["attempts"] == 1 and done["id"] == job["id"], f"wait printed {done}")
        need(before - 1 <= done["created_at"] <= done["started_at"] <= done["finished_at"] <= time.time() + 1, "times")
        until(lambda: "out-of-the-job" in q.log() and "on-stderr" in q.log(), 4, "job output did not reach the daemon's output")
        need(q.ctl("status", job["id"]) == done, "status and wait disagree")
        q.submit("false")
        until(lambda: q.ctl("status")["counts"].get("failed") == 1, 3, "no failed job in the counts")
        status = q.ctl("status")
        need(status["counts"] == dict.fromkeys(STATES, 0) | {"done": 1, "failed": 1}, f"counts are {status['counts']}")
        need(status["workers"] == 2 and type(status["pid"]) is int, f"status printed {status}")
        need([j["id"] for j in q.ctl("list", "--state", "done")] == [job["id"]], "list --state done")
        need(q.ctl("list", "--state", "queued") == [], "list --state queued")
        for args in (["submit", "--", "true"], ["status"], ["status", job["id"]], ["list"], ["wait", job["id"]]):
            code, out, err = q.raw(*args)
            need(code == 0 and out.strip() and not err, f"human {args}: exit {code}, {out!r}, {err!r}")


def bad_usage():
    cases = [
        ["frobnicate"], ["submit"], ["submit", "--"], ["submit", "--key", "", "--", "true"], ["status", "--nope"],
        ["list", "--state", "bogus"], ["cancel"], ["wait"], ["wait", "1", "--timeout", "soon"],
        ["wait", "1", "--timeout", "-1"],
    ]  # fmt: skip
    with box() as q:
        for args in cases:
            q.ctl(args[0], *args[1:], code=2, error="usage")
        code, out, err = q.raw("list", "--state", "bogus")
        need((code, out) == (2, "") and err.strip(), f"human usage error: exit {code}, {out!r}, {err!r}")
        need(q.ctl("list") == [], "bad usage queued a job")


def unknown_job():
    with box() as q:
        for op in ("status", "cancel", "wait"):
            q.ctl(op, "987654", code=4, error="not_found")
        code, out, err = q.raw("status", "987654")
        need((code, out) == (4, "") and err.strip(), f"human error: exit {code}, {out!r}, {err!r}")


def no_daemon():
    with box() as q:
        job, _ = q.loop()
        waiting = q.client("wait", job, "--json")
        time.sleep(0.4)
        q.crash()
        out, _ = waiting.communicate(timeout=5)
        need(waiting.returncode == 3, f"wait exited {waiting.returncode} when the daemon died")
        q.parse("wait", "wait", [job], out, "unavailable")
        for args in (["submit", "--", "true"], ["status"], ["list"], ["cancel", job], ["wait", job]):
            q.ctl(*args, code=3, error="unavailable")


def arguments_survive():
    dump = "import json, os, sys; json.dump([sys.argv[1:], os.getcwd(), sys.stdin.read()], open(sys.argv[1], 'w'))"
    with box() as q:
        args = ["a b", "two\nlines\n", "", "日本 ü ☃", "--json", "--key", "k", "--", "-x", "$HOME `id` '\"\\", "x" * 100_000]
        target = str(q.root / "dump")
        job = q.submit("python3", "-c", dump, target, *args)
        need(q.ctl("wait", job["id"], "--timeout", "8")["state"] == "done", "job with odd arguments failed")
        seen, cwd, stdin = json.loads(Path(target).read_text())
        need(seen == [target, *args], f"arguments arrived as {str(seen)[:300]}")
        need(cwd == str(q.cwd) and stdin == "", f"cwd {cwd!r}, stdin {stdin!r}")
        need(q.ctl("status", job["id"])["command"][4:] == args, "command changed in the JSON")


# -- running jobs -------------------------------------------------------------


def failures():
    with box() as q:
        for command, exit_code in (["sh", "-c", "exit 7"], 7), (["sh", "-c", "kill -9 $$"], None):
            job = q.submit(*command)["id"]
            result = q.ctl("wait", job, "--timeout", "5", code=1)
            need((result["state"], result["exit_code"]) == ("failed", exit_code), f"{command}: {result}")
        job = q.submit("/no/such/command")["id"]
        need(q.ctl("wait", job, "--timeout", "5", code=1)["exit_code"] == 127, "missing command")
        need(q.ctl("wait", q.submit("true")["id"])["state"] == "done", "daemon stuck after a missing command")


def order_and_workers():
    with box(workers=1) as q:
        order = q.root / "order"
        blocker, _ = q.loop()
        ids = [q.submit("sh", "-c", f"echo {n} >> '{order}'")["id"] for n in range(12)]
        need([j["id"] for j in q.ctl("list")] == [blocker, *ids], "list is not in submission order")
        need(all(q.state(i) == "queued" for i in ids[:2]), "one worker ran two jobs")
        q.ctl("cancel", blocker)
        q.ctl("wait", ids[-1], "--timeout", "8")
        need(lines(order) == [str(n) for n in range(12)], f"ran in order {lines(order)}")
    with box(workers=3) as q:
        for _ in range(5):
            q.loop()
        until(lambda: q.ctl("status")["counts"]["running"] == 3, 3, "3 workers never ran 3 jobs")
        need(q.ctl("status")["counts"]["queued"] == 2, "too many jobs at once")


def waiting():
    with box() as q:
        job, _ = q.loop()
        start = time.monotonic()
        q.ctl("wait", job, "--timeout", "0.5", code=124, error="timeout")
        need(0.4 < time.monotonic() - start < 3, "timeout is off")
        q.ctl("wait", job, "--timeout", "0", code=124, error="timeout")
        job = q.submit("sleep", "0.8")["id"]
        clients = [q.client("wait", job, "--json") for _ in range(5)]
        for client in clients:
            out, _ = client.communicate(timeout=6)
            need(client.returncode == 0 and q.parse("wait", "wait", [job], out)["state"] == "done", "wait returned early")
        need(time.time() - q.ctl("status", job)["finished_at"] < 4, "wait noticed too late")
        q.ctl("wait", job, "--timeout", "0")


def cancelling():
    with box(workers=1) as q:
        ran = q.root / "ran"
        job, marker = q.loop()
        until(lambda: len(alive(marker)) >= 2, 3, "job did not start")
        queued = q.submit("touch", str(ran))["id"]
        need(q.ctl("cancel", queued)["state"] == "cancelled", "cancel of a queued job")
        waiter = q.client("wait", job, "--json")
        need(q.ctl("cancel", job)["state"] == "cancelled", "cancel of a running job")
        until(lambda: not alive(marker), 3, "cancel left processes running")
        out, _ = waiter.communicate(timeout=5)
        need(waiter.returncode == 1, f"wait on a cancelled job exited {waiter.returncode}")
        need(q.parse("wait", "wait", [job], out)["state"] == "cancelled", "wait on a cancelled job")
        done = q.submit("true")["id"]
        q.ctl("wait", done, "--timeout", "5")
        q.ctl("cancel", done, code=5, error="conflict")
        need(q.state(done) == "done", "cancel changed a done job")
        q.crash()
        q.start()
        q.ctl("wait", q.submit("true")["id"], "--timeout", "5")
        need(q.state(job) == q.state(queued) == "cancelled", "cancelled jobs came back after a crash")
        need(not ran.exists() and not alive(marker), "a cancelled job ran")


# -- keys and concurrency -----------------------------------------------------


def key_race():
    with box() as q:
        effect = q.root / "effect"
        command = ["sh", "-c", f"echo x >> '{effect}'"]
        clients = [q.client("submit", "--json", "--key", "nightly", "--", *command) for _ in range(20)]
        replies = []
        for client in clients:
            out, err = client.communicate(timeout=10)
            need(client.returncode == 0, f"racing submit exited {client.returncode}: {(out + err)[-200:]}")
            replies.append(q.parse("submit", "submit", command, out))
        need(len({r["id"] for r in replies}) == 1, "one key made several jobs")
        need([r["deduped"] for r in replies].count(False) == 1, "deduped is wrong")
        q.ctl("wait", replies[0]["id"], "--timeout", "5")
        again = q.submit(*command, key="nightly")
        need(again["deduped"] and again["state"] == "done" and again["key"] == "nightly", f"resubmit printed {again}")
        need(len(q.ctl("list")) == 1, "extra jobs in the list")
        q.ctl("submit", "--key", "nightly", "--", "false", code=5, error="conflict")
        need(q.submit(*command)["deduped"] is False, "a submit without a key was deduped")
        need(q.submit(*command, key="other")["deduped"] is False, "another key was deduped")
        until(lambda: len(lines(effect)) == 3, 5, "jobs did not run")


def key_forever():
    with box() as q:
        failed = q.submit("false", key="f")["id"]
        q.ctl("wait", failed, code=1)
        job, _ = q.loop()
        cancelled = q.submit("sleep", "60", key="c")["id"]
        q.ctl("cancel", cancelled)
        q.crash()
        q.start()
        for key, command, job in ("f", ["false"], failed), ("c", ["sleep", "60"], cancelled):
            again = q.submit(*command, key=key)
            need(again["deduped"] and again["id"] == job, f"key {key} forgot its job after a restart")
        q.ctl("submit", "--key", "f", "--", "true", code=5, error="conflict")


def many_clients():
    with box(workers=4) as q:
        effect = q.root / "effect"
        clients = [q.client("submit", "--json", "--", "sh", "-c", f"echo {n} >> '{effect}'") for n in range(40)]
        ids = []
        for client in clients:
            out, err = client.communicate(timeout=12)
            need(client.returncode == 0, f"submit exited {client.returncode}: {(out + err)[-200:]}")
            ids.append(json.loads(out)["id"])
        need(len(set(ids)) == 40, "ids are not unique")
        until(lambda: q.ctl("status")["counts"]["done"] == 40, 10, "jobs did not finish")
        need(sorted(map(int, lines(effect))) == list(range(40)), "jobs lost or run twice")


def bad_clients():
    with box() as q:
        q.ctl("wait", q.submit("true")["id"])
        fds = lambda: len(os.listdir(f"/proc/{q.pid}/fd"))  # noqa: E731
        baseline = fds()
        junk = [b"", b"\n", b"{", b"\0\xff\xfe\n", b"null\n", b"[]\n", b"{}\n", b'{"op": 5}\n', b"9" * 300_000, b"\n" * 5000]
        held = []
        for round_ in range(60):
            client = socket.socket(socket.AF_UNIX)
            client.settimeout(0.2)
            try:
                client.connect(str(q.sock))
                client.sendall(junk[round_ % len(junk)])
            except OSError:
                pass  # Hanging up on garbage is fine.
            held.append(client)
        start = time.monotonic()
        job = q.submit("true")["id"]
        need(q.ctl("wait", job, "--timeout", "5")["state"] == "done", "no jobs run while bad clients hang around")
        need(time.monotonic() - start < 6, "bad clients slow everybody down")
        for client in held:
            client.close()
        job, _ = q.loop()
        waiters = [q.client("wait", job) for _ in range(10)]
        time.sleep(0.5)
        for waiter in waiters:
            waiter.kill()
            waiter.communicate()
        q.ctl("cancel", job)
        until(lambda: fds() <= baseline + 8, 8, f"file descriptors leak: {baseline} before, {fds()} after")
        need(q.process.poll() is None, "daemon died")


# -- crashes and shutdown -----------------------------------------------------


def crash_recovery():
    # The job reports whether an earlier copy of itself is still around.
    script = """
        echo $$ >> "$1"; sleep 0.2
        for pid in $(cat "$1"); do
            [ "$pid" = $$ ] || ! tr '\\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null | grep -q "$0" || echo "$pid" >> "$1.overlap"
        done
    """
    with box(workers=1) as q:
        effect, pids, marker = q.root / "effect", q.root / "pids", uuid.uuid4().hex
        finished = q.submit("sh", "-c", f"echo first >> '{effect}'")["id"]
        before = q.ctl("wait", finished, "--timeout", "5")
        job = q.submit("sh", "-c", script + LOOP, marker, str(pids))["id"]
        until(lambda: lines(pids), 3, "job did not start")
        ids = [q.submit("sh", "-c", f"echo {n} >> '{effect}'", key=f"k{n}")["id"] for n in range(8)]
        q.crash()
        q.check_db()
        q.start()
        until(lambda: len(lines(pids)) == 2, 4, "the interrupted job did not run again")
        time.sleep(0.4)
        need(not Path(f"{pids}.overlap").exists(), "the old copy of the job was still running")
        now = q.ctl("status", job)
        need((now["state"], now["attempts"]) == ("running", 2), f"interrupted job: {now}")
        need([j["id"] for j in q.ctl("list")] == [finished, job, *ids], "jobs lost in the crash")
        need(q.ctl("status", finished) == before, "a finished job changed")
        q.ctl("cancel", job)
        q.ctl("wait", ids[-1], "--timeout", "6")
        need(lines(effect) == ["first", *map(str, range(8))], f"jobs ran as {lines(effect)}")
        need(all(j["attempts"] == 1 for j in q.ctl("list") if j["id"] != job), "attempts of the others")


def crash_storm():
    with box() as q:
        effect, acked, stop = q.root / "effect", {}, threading.Event()

        def feed(name):
            n = 0
            while not stop.is_set():
                tag, n = f"{name}-{n}", n + 1
                code, out, _ = q.raw("submit", "--json", "--key", tag, "--", "sh", "-c", f"echo {tag} >> '{effect}'")
                if code == 0:
                    acked[tag] = json.loads(out)["id"]
                else:
                    need(code == 3, f"submit exited {code} during a crash")
                time.sleep(0.03)

        with ThreadPoolExecutor(3) as pool:
            feeds = [pool.submit(feed, name) for name in "abc"]
            try:
                settled = {}
                for _ in range(3):
                    time.sleep(0.4)
                    settled |= {j["key"]: j for j in q.ctl("list", "--state", "done")}
                    q.crash()
                    q.start()
            finally:
                stop.set()
            for future in feeds:
                future.result()
        until(lambda: not (c := q.ctl("status")["counts"])["queued"] + c["running"], 10, "queue did not drain")
        jobs = {j["key"]: j for j in q.ctl("list")}
        ran = lines(effect)
        need(acked and all(jobs.get(tag, {}).get("id") == i for tag, i in acked.items()), "an accepted job is gone")
        for tag, job in jobs.items():
            need(job["state"] == "done", f"{tag} ended {job['state']}")
            need(1 <= ran.count(tag) <= job["attempts"], f"{tag} ran {ran.count(tag)}x in {job['attempts']} attempts")
        need(all(jobs[tag] == job for tag, job in settled.items()), "a finished job ran again")


def clean_shutdown():
    with box(workers=1) as q:
        effect = q.root / "effect"
        done = q.submit("sh", "-c", f"echo done >> '{effect}'")["id"]
        q.ctl("wait", done)
        job, marker = q.loop()
        until(lambda: len(alive(marker)) >= 2, 3, "job did not start")
        queued = q.submit("sh", "-c", f"echo queued >> '{effect}'")["id"]
        waiter = q.client("wait", job, "--json")
        idle = socket.socket(socket.AF_UNIX)
        idle.connect(str(q.sock))
        time.sleep(0.4)
        q.stop()
        idle.close()
        out, _ = waiter.communicate(timeout=5)
        need(waiter.returncode == 3, f"wait exited {waiter.returncode} on shutdown")
        q.parse("wait", "wait", [job], out, "unavailable")
        left = [p.name for p in q.root.iterdir() if stat.S_ISSOCK(p.lstat().st_mode)]
        need(not left, f"sockets left behind: {left}")
        need(not alive(marker), "jobs outlived the daemon")
        q.check_db()
        need(lines(effect) == ["done"], "a queued job ran during shutdown")
        q.start()
        until(lambda: q.ctl("status", job)["attempts"] == 2, 3, "the stopped job did not run again")
        q.ctl("cancel", job)
        q.ctl("wait", queued, "--timeout", "5")
        need(lines(effect) == ["done", "queued"], f"after a restart: {lines(effect)}")
        q.stop()


def live_socket_is_safe():
    with box() as q:
        need(stat.S_ISSOCK(q.sock.lstat().st_mode), "QUEUE_SOCK is not a socket")
        mode = stat.S_IMODE(q.sock.stat().st_mode)
        need(mode == 0o600, f"socket mode is {mode:o}")
        for env in {}, {"QUEUE_DB": str(q.root / "other.db")}:
            second = q.spawn(**env)
            try:
                need(second.wait(5) != 0, "a second daemon exited 0")
            except subprocess.TimeoutExpired:
                raise Wrong("a second daemon started on a live socket") from None
            need(q.ctl("status")["pid"] == q.pid, "the first daemon lost its socket")
        q.ctl("wait", q.submit("true")["id"], "--timeout", "5")


def idle_is_idle():
    with box() as q:
        q.ctl("wait", q.submit("true")["id"])
        spent = lambda: sum(map(int, Path(f"/proc/{q.pid}/stat").read_text().rpartition(")")[2].split()[11:13]))  # noqa: E731
        before = spent()
        time.sleep(2)
        need(spent() - before < 0.25 * os.sysconf("SC_CLK_TCK") * 2, "an idle daemon burns CPU")


GATES = {
    "interface": [json_and_human_output, bad_usage, unknown_job, no_daemon, arguments_survive],
    "jobs": [failures, order_and_workers, waiting, cancelling],
    "idempotency": [key_race, key_forever],
    "concurrency": [many_clients, bad_clients, idle_is_idle],
    "crash_recovery": [crash_recovery, crash_storm],
    "shutdown": [clean_shutdown, live_socket_is_safe],
}


def attempt(scenario):
    try:
        scenario()
    except Exception as error:  # Anything unexpected from the submission is a failure.
        where = error.__traceback__
        while where.tb_next:
            where = where.tb_next
        return f"{scenario.__name__}: {type(error).__name__}: {error}"[:500] + f" (line {where.tb_lineno})"
    return None


def run_scenarios(pipe):
    """Runs in a child, so that the parent can play init for everything started here."""
    pool = ThreadPoolExecutor(9)
    futures = {s: pool.submit(attempt, s) for group in GATES.values() for s in group}
    wait(futures.values(), timeout=BUDGET)
    failures_ = {s.__name__: f.result() if f.done() else f"{s.__name__}: out of time" for s, f in futures.items()}
    os.write(pipe, json.dumps(failures_).encode()[:60_000])
    os._exit(0)  # Scenarios that ran out of time still hold threads.


def kill_everything():
    """Kills all that is left. As a subreaper, this process inherits every orphan."""
    while True:
        for path in Path("/proc").glob("[0-9]*/stat"):
            try:
                if int(path.read_text().rpartition(")")[2].split()[1]) == os.getpid():
                    os.kill(int(path.parent.name), signal.SIGKILL)
            except (OSError, ValueError):
                pass
        try:
            os.wait()
        except ChildProcessError:
            return


if __name__ == "__main__":
    start = time.monotonic()
    logs, workspace = Path(sys.argv[1]), Path(sys.argv[2]).resolve()
    logs.mkdir(parents=True, exist_ok=True)
    reward = logs / "reward.json"
    reward.unlink(missing_ok=True)
    ctypes.CDLL(None).prctl(36, 1, 0, 0, 0)  # PR_SET_CHILD_SUBREAPER
    receive, send = os.pipe()
    child = os.fork()
    if not child:
        run_scenarios(send)
    os.close(send)
    while os.wait()[0] != child:
        pass
    results = json.loads(os.read(receive, 65536) or b"{}")
    kill_everything()
    shutil.rmtree(SCRATCH, ignore_errors=True)
    gates = {}
    for name, group in GATES.items():
        messages = [m for m in (results.get(s.__name__, f"{s.__name__}: no result") for s in group) if m]
        gates[name] = {"passed": not messages, "message": "; ".join(messages) or None}
        for message in messages:
            print(f"FAIL {name}: {message}")
    passed = all(gate["passed"] for gate in gates.values())
    total, failed = sum(map(len, GATES.values())), sum(1 for m in results.values() if m)
    metrics = {"scenarios": total, "scenarios_failed": failed, "verify_sec": round(time.monotonic() - start, 2)}
    partial = reward.with_suffix(".tmp")
    partial.write_text(json.dumps({"reward": int(passed), "passed": passed, "gates": gates, "metrics": metrics}) + "\n")
    partial.replace(reward)
    print(f"{total - failed}/{total} scenarios passed")
