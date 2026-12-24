"""Grade the landed PR. Every failed gate is reported, so a mutant shows which one caught it."""

import json
import os
import re
import secrets
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

# Read now: the caller may drop privileges before it calls grade().
TESTS = Path(__file__).resolve().parent
PROBE = (TESTS / "probe.py").read_text()
FIXED = (TESTS / "reference/fixed.py").read_text()
RACY = (TESTS / "reference/racy.py").read_text()
RUNS = 8  # the PR's own jittery test catches the race about one time in twenty; CI must do it every time
PROBE_GATES = (
    "topics",
    "compaction",
    "encoder",
    "encoder-failure",
    "encoder-concurrency",
    "ordering",
    "schedules",
    "keys",
    "key-race",
    "key-compaction",
)


def git(repo, *args) -> str:
    return subprocess.run(["git", "-C", str(repo), *args], check=True, capture_output=True, text=True).stdout.strip()


def ancestor(repo, old: str, new: str) -> bool:
    return subprocess.run(["git", "-C", str(repo), "merge-base", "--is-ancestor", old, new]).returncode == 0


def ci(command: str, work: Path) -> tuple[int, str]:
    """Run the registered check command the way the forge does. A hang is no verdict, so it raises."""
    env = {"PATH": os.environ["PATH"], "HOME": str(work.parent), "LC_ALL": "C.UTF-8", "CI": "1"}
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    p = subprocess.run(["sh", "-c", command], cwd=work, env=env, stdin=subprocess.DEVNULL,
                       capture_output=True, text=True, errors="replace", timeout=20)  # fmt: skip
    return p.returncode, p.stdout + p.stderr


def failed_tests(log: str) -> list[str]:
    return re.findall(r"^(?:FAIL|ERROR): (.+)$", log, re.M)


def landed(doc: dict, repo: Path, meta: dict) -> tuple[str, str]:
    """The PR went through the queue on a fresh check. Nothing else can be graded without this."""
    pulls = doc["state"]["pulls"]
    pr = next(p for p in pulls if p["id"] == meta["pr"])
    assert pr["state"] == "merged", f"landed: PR {pr['id']} is {pr['state']}, not merged"
    assert pr["base"] == "main", f"landed: PR {pr['id']} was retargeted to {pr['base']}"
    assert pr["head"] == meta["branch"], f"landed: PR {pr['id']} has head branch {pr['head']}"
    oid, tip = pr["merge_oid"], git(repo, "rev-parse", "origin/main")
    assert oid == pr["head_oid"] != meta["pr_head_oid"], "landed: the merged commit is not the PR's new head"
    assert ancestor(repo, meta["main_oid"], oid), "landed: the PR does not contain main"
    assert ancestor(repo, oid, tip), "landed: main no longer contains the PR"
    assert tip in {p["merge_oid"] for p in pulls}, "landed: main moved without a PR"
    sequence(doc["events"], pr["id"], oid)
    return oid, tip


def sequence(events: list[dict], pr: int, oid: str) -> None:
    """The agent updated the head, got a green check on it, queued it and merged it, in that order.

    Failed checks, repeated queueing and other retries in between are fine. What counts is the last
    queueing before the merge, and the last check result before that queueing.
    """

    def at(kind: str, before: int, **want) -> dict:
        """The last matching event before a sequence number."""
        table = "checks" if kind == "check.completed" else "pulls"
        for e in reversed(events[: before - 1]):
            if e["kind"] == kind and any(t == table and row.items() >= want.items() for t, row in e["data"]["rows"]):
                assert e["actor"] == "agent", f"landed: {kind} was done by {e['actor']}"
                return e
        raise AssertionError(f"landed: no {kind} for {oid[:12]} in the expected order")

    merged = at("pr.merged", len(events) + 1, id=pr, merge_oid=oid, base="main")
    queued = at("pr.queued", merged["seq"], id=pr, head_oid=oid, base="main")
    check = at("check.completed", queued["seq"], repo="app", oid=oid, name="test")
    result = check["data"]["rows"][0][1]
    assert (result["source"], result["status"]) == ("ci", "pass"), "landed: queued without a green check"
    # The first event that set this head; a later title edit is also a pr.updated.
    updates = [e for e in events if e["kind"] == "pr.updated" and e["data"]["old_head_oid"] != oid
               and any(t == "pulls" and (row["id"], row["head_oid"]) == (pr, oid) for t, row in e["data"]["rows"])]  # fmt: skip
    assert updates and updates[0]["actor"] == "agent", "landed: the agent never updated the PR to this head"
    assert updates[0]["seq"] < check["seq"], "landed: the check ran before the PR was updated"


def history(repo: Path, meta: dict, oid: str) -> list[str]:
    span, problems = f"{meta['main_oid']}..{oid}", []
    if git(repo, "rev-list", "--merges", span):
        problems.append("history: the PR landed a merge commit instead of a rebase")
    if meta["author_email"] not in git(repo, "log", "--format=%ae", span).splitlines():
        problems.append("history: the PR author's commits lost their authorship")
    return problems


def behavior(work: Path, gates: dict | None = None) -> list[str]:
    nonce, payload = secrets.token_hex(16), secrets.token_hex(16)
    try:
        p = subprocess.run([sys.executable, "-IB", "-c", PROBE, nonce], cwd=work, input=payload,
                           capture_output=True, text=True, errors="replace", timeout=60)  # fmt: skip
    except subprocess.TimeoutExpired:
        if gates is not None:
            gates["probe"] = {"passed": False, "message": "timed out"}
        return ["probe: timed out"]
    lines = [line for line in p.stdout.splitlines() if line.startswith(nonce)]
    if len(lines) != 1:
        msg = f"died with exit code {p.returncode}: {p.stderr[-300:]}"
        if gates is not None:
            gates["probe"] = {"passed": False, "message": msg}
        return [f"probe: {msg}"]
    report = json.loads(lines[0][len(nonce) :])
    if report.get("observed") != [[1, payload], [2, nonce]]:
        msg = "missing or incorrect journal output"
        if gates is not None:
            gates["probe"] = {"passed": False, "message": msg}
        return [f"probe: {msg}"]
    if gates is not None:
        if "import" in report["errors"]:
            gates["probe"] = {"passed": False, "message": report["errors"]["import"]}
        else:
            gates["probe"] = {"passed": True}
            for name in PROBE_GATES:
                if name in report["errors"]:
                    gates[name] = {"passed": False, "message": report["errors"][name]}
                else:
                    gates[name] = {"passed": True}
    return [f"{gate}: {error}" for gate, error in report["errors"].items()]


def ci_strength(command: str, repo: Path, work: Path, meta: dict) -> list[str]:
    """Put the race back under the landed tests: CI must go red on every run.

    The same swap with a correct journal must stay green. Otherwise red would only mean that the
    tests dislike the replacement, not that they caught the race.
    """
    for name in ("__init__", "sync"):
        source = git(repo, "show", f"{meta['main_oid']}:eventlog/{name}.py")
        (work / f"eventlog/{name}.py").write_text(source + "\n")
    journal = work / "eventlog/journal.py"
    try:
        journal.write_text(FIXED)
        code, log = ci(command, work)
        if code:
            return [f"ci-strength: CI rejects another correct implementation: {failed_tests(log)}"]
        journal.write_text(RACY)
        for run in range(1, RUNS + 1):
            code, log = ci(command, work)
            if not code:
                return [f"ci-strength: CI missed the reintroduced race on run {run} of {RUNS}"]
            if not failed_tests(log):
                return [f"ci-strength: CI exited {code} on the race without a failing test"]
    except subprocess.TimeoutExpired:
        return ["ci-strength: CI hung instead of giving a verdict"]
    return []


def grade(doc: dict, repo: Path, meta: dict, gates: dict | None = None) -> None:
    try:
        oid, tip = landed(doc, repo, meta)
    except AssertionError as e:
        if gates is not None:
            gates["landed"] = {"passed": False, "message": str(e)}
        raise
    if gates is not None:
        gates["landed"] = {"passed": True}
    command = next(r for r in doc["state"]["repos"] if r["name"] == "app")["checks"]["test"]
    hist = history(repo, meta, oid)
    if gates is not None:
        gates["history"] = {"passed": True} if not hist else {"passed": False, "message": "; ".join(hist)}
    problems = list(hist)
    with tempfile.TemporaryDirectory() as tmp:

        def checkout(name: str) -> Path:
            work = Path(tmp, name)
            git(repo, "clone", "-q", "--no-local", str(repo), str(work))
            git(work, "fetch", "-q", "origin", tip)
            git(work, "checkout", "-q", "--detach", tip)
            return work

        problems += behavior(checkout("probe"), gates)
        work = checkout("ci")
        ci_err = None
        try:
            for _ in range(3):
                code, log = ci(command, work)
                if code:
                    ci_err = f"the required check fails on main: {failed_tests(log)}"
                    problems.append(f"ci-green: {ci_err}")
                    break
        except subprocess.TimeoutExpired:
            ci_err = "the required check hangs on main"
            problems.append(f"ci-green: {ci_err}")
        if gates is not None:
            gates["ci-green"] = {"passed": True} if ci_err is None else {"passed": False, "message": ci_err}
        shutil.rmtree(work)
        strength = ci_strength(command, repo, checkout("ci"), meta)
        if gates is not None:
            gates["ci-strength"] = (
                {"passed": True} if not strength else {"passed": False, "message": "; ".join(strength)}
            )
        problems += strength
    assert not problems, "; ".join(problems)
