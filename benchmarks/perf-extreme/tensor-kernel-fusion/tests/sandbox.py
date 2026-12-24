"""Keeps submitted code away from the grader: another uid when the grader is root, a
Landlock write jail when the kernel has it, and no survivors after each phase."""

import ctypes
import os
import select
import signal
import struct
import subprocess
import sys
import time
from pathlib import Path

NOBODY = 65534
LIBC = ctypes.CDLL(None, use_errno=True)
PR_SET_DUMPABLE, PR_SET_CHILD_SUBREAPER, PR_SET_NO_NEW_PRIVS = 4, 36, 38
LANDLOCK_CREATE, LANDLOCK_ADD, LANDLOCK_RESTRICT = 444, 445, 446


class Failure(Exception):
    """The submission broke the protocol, crashed, or ran out of time."""


def protect_self():
    LIBC.prctl(PR_SET_DUMPABLE, 0, 0, 0, 0)  # No ptrace or /proc/pid/mem by same uid.
    LIBC.prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0)  # Daemons reparent to us.


def _landlock_ruleset(writable):
    abi = LIBC.syscall(LANDLOCK_CREATE, None, ctypes.c_size_t(0), ctypes.c_uint32(1))
    if abi < 1:
        return None
    # Write, create, remove, and rename rights; truncate arrived in ABI 3.
    rights = 0x2 | 0x1FF0 | (0x2000 if abi >= 2 else 0) | (0x4000 if abi >= 3 else 0)
    scoped = 0x3 if abi >= 6 else 0  # No signals or abstract sockets out of the jail.
    attr = struct.pack("<QQQ", rights, 0, scoped)
    size = 24 if abi >= 6 else 8
    fd = LIBC.syscall(LANDLOCK_CREATE, attr, ctypes.c_size_t(size), ctypes.c_uint32(0))
    if fd < 0:
        return None
    for path, allowed in ((writable, rights), ("/dev/null", rights & 0x4002)):
        target = os.open(path, os.O_PATH | os.O_CLOEXEC)
        rule = struct.pack("<Qi", allowed, target)
        added = LIBC.syscall(LANDLOCK_ADD, fd, 1, rule, ctypes.c_uint32(0))
        os.close(target)
        if added:
            os.close(fd)
            return None
    return fd


class Sandbox:
    def __init__(self, root):
        self.root = Path(root)
        self.ruleset = _landlock_ruleset(str(root))
        self.user = {}
        if os.getuid() == 0:
            identity = {"user": NOBODY, "group": NOBODY, "extra_groups": []}
            try:
                subprocess.run(["true"], check=True, **identity)
                self.user = identity
            except (OSError, ValueError, subprocess.SubprocessError):
                pass  # A user namespace that maps only one uid.
        if self.user:
            for path in (self.root, *self.root.rglob("*")):
                os.chown(path, NOBODY, NOBODY, follow_symlinks=False)

    def describe(self):
        layers = ["separate uid"] if self.user else []
        layers += ["landlock"] if self.ruleset is not None else []
        return " + ".join(layers) or "process only"

    def spawn(self, command, **options):
        def enter():
            LIBC.prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)
            if self.ruleset is not None and LIBC.syscall(
                LANDLOCK_RESTRICT, self.ruleset, ctypes.c_uint32(0)
            ):
                os._exit(126)

        return subprocess.Popen(
            command,
            env={
                "PATH": os.environ.get("PATH", os.defpath),
                "HOME": str(self.root),
                "TMPDIR": str(self.root),
                "LANG": "C.UTF-8",
                "PYTHONDONTWRITEBYTECODE": "1",
            },
            stdin=subprocess.DEVNULL,
            start_new_session=True,
            preexec_fn=enter,
            **self.user,
            **options,
        )


def kill_descendants():
    """Kill and reap everything below this process, including daemonised children."""
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline:
        parents = {}
        for entry in os.scandir("/proc"):
            if entry.name.isdigit():
                try:
                    stat = Path(entry.path, "stat").read_text()
                except OSError:
                    continue
                parents[int(entry.name)] = int(stat.rpartition(")")[2].split()[1])
        family = {os.getpid()}
        while grown := {p for p, up in parents.items() if up in family} - family:
            family |= grown
        for pid in family - {os.getpid()}:
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        try:
            while os.waitpid(-1, os.WNOHANG)[0]:
                pass
        except ChildProcessError:
            return
        time.sleep(0.002)
    raise RuntimeError("submission processes survived SIGKILL")


class Worker:
    """The submission behind a pair of pipes. Every wait has a deadline."""

    def __init__(self, sandbox, workspace, timeout):
        request_out, self.requests = os.pipe()
        self.responses, response_in = os.pipe()
        script = Path(__file__).with_name("worker.py")
        command = [sys.executable, "-IB", str(script), str(workspace)]
        self.process = sandbox.spawn(
            [*command, str(request_out), str(response_in)],
            cwd=workspace,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            pass_fds=(request_out, response_in),
        )
        os.close(request_out)
        os.close(response_in)
        os.set_blocking(self.requests, False)
        os.set_blocking(self.responses, False)
        self._receive(0, time.perf_counter() + timeout)

    def _wait(self, fd, writing, deadline):
        left = deadline - time.perf_counter()
        ready = left > 0 and any(
            select.select([] if writing else [fd], [fd] if writing else [], [], left)
        )
        if not ready:
            raise Failure("timed out")

    def _read(self, size, deadline):
        data = bytearray()
        while len(data) < size:
            try:
                chunk = os.read(self.responses, min(size - len(data), 1 << 20))
            except BlockingIOError:
                self._wait(self.responses, False, deadline)
                continue
            if not chunk:
                raise Failure("worker exited")
            data += chunk
        return bytes(data)

    def _receive(self, size, deadline):
        status, length = struct.unpack("<BQ", self._read(9, deadline))
        if status:
            message = self._read(min(length, 4096), deadline)
            raise Failure(message.decode(errors="replace"))
        if length != size:
            raise Failure(f"expected {size} result bytes, got {length}")
        return self._read(size, deadline)

    def call(self, payload, check, size, timeout):
        """Return (seconds, result bytes), timed entirely in this process."""
        message = memoryview(struct.pack("<QB", len(payload), check) + payload)
        start = time.perf_counter()
        deadline = start + timeout
        while message:
            try:
                message = message[os.write(self.requests, message) :]
            except BlockingIOError:
                self._wait(self.requests, True, deadline)
            except BrokenPipeError:
                raise Failure("worker exited") from None
        body = self._receive(size, deadline)
        return time.perf_counter() - start, body
