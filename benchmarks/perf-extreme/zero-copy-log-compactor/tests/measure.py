"""Run one command and report its cost, counting every process it creates.

usage: measure.py TIMEOUT UID CWD COMMAND...

This stays a separate, small process because a child's peak RSS starts at that
of the process which forked it. Prints one JSON object.
"""

import ctypes
import json
import os
import resource
import select
import signal
import sys
import time

PR_SET_NO_NEW_PRIVS = 38
PR_SET_CHILD_SUBREAPER = 36
PAGE = os.sysconf("SC_PAGE_SIZE")


def children(pid):
    """Direct children of every thread, without scanning all of /proc."""
    found = []
    try:
        for task in os.listdir(f"/proc/{pid}/task"):
            with open(f"/proc/{pid}/task/{task}/children", "rb") as handle:
                found += map(int, handle.read().split())
    except (FileNotFoundError, ProcessLookupError):
        pass  # The process has just exited.
    return found


def descendants():
    found, queue = [], [os.getpid()]
    while queue:
        fresh = children(queue.pop())
        found += fresh
        queue += fresh
    return found


def resident(pids):
    total = 0
    for pid in pids:
        try:
            with open(f"/proc/{pid}/statm", "rb") as handle:
                total += int(handle.read().split()[1]) * PAGE
        except (OSError, IndexError):
            pass
    return total


def kill_all():
    """Orphans are reparented here, so nothing can outlive the measurement."""
    strays = 0
    while pids := descendants():
        strays = max(strays, len(pids))
        for pid in pids:
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        reap()
    reap()
    return strays


def reap():
    try:
        while os.waitpid(-1, os.WNOHANG)[0]:
            pass
    except ChildProcessError:
        pass


def main():
    timeout, uid, cwd, *command = sys.argv[1:]
    timeout, uid = float(timeout), int(uid)
    if not os.path.exists("/proc/self/task/%d/children" % os.getpid()):
        raise SystemExit("this kernel cannot list a process's children")
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0):
        raise SystemExit("cannot become a subreaper")

    start = time.perf_counter()
    pid = os.fork()
    if pid == 0:
        try:
            os.setsid()
            null = os.open("/dev/null", os.O_RDWR)
            for fd in range(3):
                os.dup2(null, fd)
            if uid >= 0:
                os.setgroups([])
                os.setgid(uid)
                os.setuid(uid)
            libc.prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)
            resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
            os.chdir(cwd)
            os.execv(command[0], command)
        finally:
            os._exit(127)

    try:
        exited = select.poll()
        exited.register(os.pidfd_open(pid), select.POLLIN)
        wait = lambda: exited.poll(4)
    except (AttributeError, OSError):
        wait = lambda: time.sleep(0.001)
    peak, timed_out = 0, False
    while True:
        done, status, usage = os.wait4(pid, os.WNOHANG)
        if done:
            break
        if time.perf_counter() - start > timeout:
            timed_out = True
            kill_all()  # Reaps pid too.
            status = signal.SIGKILL
            break
        # One process is covered exactly by ru_maxrss; this catches a split job.
        peak = max(peak, resident(descendants()))
        wait()
    # Helpers that are already exiting get a moment. The clock is still running.
    grace = time.perf_counter() + 0.05
    while not timed_out and time.perf_counter() < grace:
        reap()
        if not descendants():
            break
        time.sleep(0.001)
    wall = time.perf_counter() - start
    strays = 0 if timed_out else kill_all()
    total = resource.getrusage(resource.RUSAGE_CHILDREN)
    print(
        json.dumps(
            {
                "code": os.waitstatus_to_exitcode(status),
                "timed_out": timed_out,
                "strays": strays,
                "wall": wall,
                "cpu": total.ru_utime + total.ru_stime,
                "rss": max(peak, total.ru_maxrss * 1024) / 2**20,
            }
        )
    )


main()
