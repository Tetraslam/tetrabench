"""End-to-end tests: real git repos, a real forge server over HTTP, and the real CLI."""

import copy
import json
import os
import sqlite3
import subprocess
import sys
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import pytest

HERE = Path(__file__).parent
sys.path.insert(0, str(HERE))

from server import GENESIS, Forge, Server, event_hash, event_mac, verify_export  # noqa: E402

ADMIN, AGENT = "admin-secret", "agent-secret"
GIT_ENV = {
    "PATH": os.environ["PATH"],
    "HOME": "/nonexistent",
    "GIT_CONFIG_GLOBAL": "/dev/null",
    "GIT_CONFIG_NOSYSTEM": "1",
    "GIT_TERMINAL_PROMPT": "0",
    **{f"GIT_{who}_{k}": v for who in ("AUTHOR", "COMMITTER") for k, v in (("NAME", "t"), ("EMAIL", "t@t"))},
}


def git(cwd, *args, ok=True):
    p = subprocess.run(["git", "-C", str(cwd), *args], env=GIT_ENV, capture_output=True, text=True)
    if ok:
        assert p.returncode == 0, p.stderr
        return p.stdout.strip()
    return p


class World:
    """A forge with one repo, and a clone whose origin is the agent's authenticated HTTP remote."""

    def __init__(self, tmp: Path, **forge_options):
        self.tmp, self.db = tmp, tmp / "state" / "forge.db"
        self.bare, self.clone = tmp / "app.git", tmp / "clone"
        subprocess.run(["git", "init", "-q", "--bare", "-b", "main", self.bare], env=GIT_ENV, check=True)
        subprocess.run(["git", "init", "-q", "-b", "main", self.clone], env=GIT_ENV, check=True)
        self.v1 = self.commit("app.txt", "good\n")
        git(self.clone, "branch", "release/1.x")
        git(self.clone, "push", "-q", str(self.bare), "main", "release/1.x")
        self.forge = Forge(str(self.db), ADMIN, **forge_options)
        self.server = Server(self.forge, AGENT).start()
        remote = self.server.url.replace("http://", f"http://agent:{AGENT}@") + "/git/app.git"
        git(self.clone, "remote", "add", "origin", remote)

    def register(self, **fields):
        body = {"name": "app", "path": str(self.bare), "maintenance": ["release/1.x"],
                "checks": {"test": "grep -q good app.txt"}} | fields  # fmt: skip
        return self.api("POST", "/repos", body)

    def commit(self, file, text, message="change"):
        (self.clone / file).write_text(text)
        git(self.clone, "add", "-A")
        git(self.clone, "commit", "-qm", message)
        return git(self.clone, "rev-parse", "HEAD")

    def push_branch(self, name, file, text="x\n", start="main"):
        git(self.clone, "checkout", "-q", "-B", name, start)
        oid = self.commit(file, text)
        git(self.clone, "push", "-qf", "origin", name)
        return oid

    def api(self, method, path, body=None, token=ADMIN):
        data = None if method == "GET" else json.dumps(body or {}).encode()
        request = urllib.request.Request(
            self.server.url + path, data, {"Authorization": f"Bearer {token}"}, method=method
        )
        with urllib.request.urlopen(request) as r:
            return json.load(r)

    def refused(self, status, method, path, body=None, token=AGENT):
        with pytest.raises(urllib.error.HTTPError) as e:
            self.api(method, path, body, token)
        assert e.value.code == status
        return json.load(e.value)

    def raw_cli(self, *args):
        env = GIT_ENV | {"FORGE_URL": self.server.url, "FORGE_TOKEN": AGENT}
        return subprocess.run([HERE / "forge", *map(str, args)], env=env, capture_output=True, text=True)

    def cli(self, *args, code=0):
        p = self.raw_cli(*args, "--json")
        assert p.returncode == code, p.stdout + p.stderr
        return json.loads(p.stdout)

    def open_pr(self, branch, file, base="main", start=None):
        self.push_branch(branch, file, start=start or base)
        return self.cli("pr", "create", "--title", branch, "--head", branch, "--base", base)["id"]

    def add_thread(self, pr, **fields):
        body = {"pr": pr, "file": "app.txt", "line": 1, "body": "please rename", "actor": "reviewer"}
        return self.api("POST", "/threads", body | fields)["id"]

    def bare_ref(self, ref):
        return git(self.bare, "rev-parse", ref)


@pytest.fixture
def bare_world(tmp_path):
    w = World(tmp_path)
    yield w
    w.server.shutdown()
    w.server.server_close()


@pytest.fixture
def w(bare_world):
    bare_world.register()
    return bare_world


# pull requests


def test_pr_lifecycle_lands_the_tested_commit(w):
    head = w.push_branch("feat", "a.txt")
    pr = w.cli("pr", "create", "--title", "Add a", "--head", "feat", "--body", "why")
    assert (pr["state"], pr["base"], pr["head_oid"], pr["author"]) == ("open", "main", head, "agent")
    assert w.cli("pr", "merge", 1, code=1)["error"] == "PR 1 is open, only queued PRs can merge"
    assert w.cli("pr", "queue", 1, code=1)["blockers"] == [f"check test has not run on {head[:12]}"]
    assert w.cli("checks", "run", 1)[0]["status"] == "pass"
    assert w.cli("pr", "queue", 1)["queued_base_oid"] == w.v1
    merged = w.cli("pr", "merge", 1)
    assert merged["state"] == "merged" and merged["merge_oid"] == head == w.bare_ref("main")
    assert [p["id"] for p in w.cli("pr", "list", "--state", "merged")] == [1]
    assert w.cli("pr", "list", "--state", "open") == []


def test_pr_create_rejects_bad_input(w):
    w.push_branch("feat", "a.txt")
    git(w.clone, "push", "-q", "origin", "main:same")
    for args, error in [
        (("--head", "ghost"), "no such branch"),
        (("--head", "same"), "no commits"),
        (("--head", "feat", "--base", "ghost"), "no such branch"),
        (("--head", "--all"), None),
    ]:
        p = w.raw_cli("pr", "create", "--title", "t", *args)
        assert p.returncode in (1, 2) and (error or "") in p.stderr
    w.cli("pr", "create", "--title", "t", "--head", "feat")
    assert "already covers" in w.cli("pr", "create", "--title", "t", "--head", "feat", code=1)["error"]


def test_only_real_commits_are_accepted(w):
    tree = w.bare_ref("main^{tree}")
    git(w.bare, "-c", "user.name=t", "-c", "user.email=t@t", "tag", "-a", "note", "-m", "x", "main")
    for oid in (tree, w.bare_ref("refs/tags/note"), "f" * 40, "main", "--all"):
        w.refused(422, "POST", "/releases", {"tag": "v1", "oid": oid})


def test_close_and_reopen(w):
    pr = w.open_pr("feat", "a.txt")
    assert w.cli("pr", "update", pr, "--state", "closed")["state"] == "closed"
    assert "is closed" in w.cli("pr", "update", pr, "--title", "new", code=1)["error"]
    assert w.cli("pr", "update", pr, "--state", "open", "--title", "new")["title"] == "new"


# checks


def test_stale_checks_never_satisfy_a_new_head(w):
    pr = w.open_pr("feat", "a.txt")
    old = w.cli("checks", "run", pr)[0]["oid"]
    new = w.push_branch("feat", "a.txt", "y\n")
    # The branch moved but the PR was not updated: neither running nor queueing is allowed.
    assert "has moved" in w.cli("checks", "run", pr, code=1)["error"]
    assert "no longer matches" in w.cli("pr", "queue", pr, code=1)["blockers"][0]
    assert w.cli("pr", "update", pr)["head_oid"] == new
    assert w.cli("pr", "queue", pr, code=1)["blockers"] == [f"check test has not run on {new[:12]}"]
    assert w.cli("pr", "view", pr)["checks"] == []
    w.cli("checks", "run", pr)
    assert [(c["oid"], c["current"]) for c in w.cli("checks", "list", pr)] == [(old, False), (new, True)]
    assert w.cli("pr", "queue", pr)["state"] == "queued"


def test_new_head_dequeues(w):
    pr = w.open_pr("feat", "a.txt")
    w.cli("checks", "run", pr)
    w.cli("pr", "queue", pr)
    assert w.cli("pr", "update", pr, "--title", "same head")["state"] == "queued"
    w.push_branch("feat", "a.txt", "y\n")
    updated = w.cli("pr", "update", pr)
    assert (updated["state"], updated["queue_pos"]) == ("open", None)


def test_ci_failure_blocks_and_latest_run_wins(w):
    head = w.push_branch("feat", "app.txt", "bad\n")
    w.cli("pr", "create", "--title", "t", "--head", "feat")
    run = w.cli("checks", "run", 1, code=1)[0]
    assert (run["status"], run["exit_code"], run["oid"]) == ("fail", 1, head)
    assert w.cli("pr", "queue", 1, code=1)["blockers"] == [f"check test failed on {head[:12]}"]
    seed = {"repo": "app", "oid": head, "name": "test", "status": "pass"}
    w.api("POST", "/checks", seed)
    assert w.cli("pr", "view", 1)["blockers"] == []
    w.api("POST", "/checks", seed | {"status": "fail", "log": "flake"})
    assert w.cli("pr", "view", 1)["blockers"]
    w.refused(403, "POST", "/checks", seed)


def test_ci_runs_a_clean_checkout_without_secrets(bare_world, monkeypatch):
    w = bare_world
    monkeypatch.setenv("FORGE_ADMIN_TOKEN", ADMIN)
    w.register(checks={
        "clean": 'test -z "$(git status --porcelain)" && test "$(git rev-parse HEAD)" = "$FORGE_COMMIT"',
        "isolated": "! env | grep -q secret && test -z \"$(git remote)\" && ! grep -rq app.git .git",
        "dirty": "touch junk; test ! -e other-junk; touch other-junk",
        "daemon": "sleep 60 & echo started",
    })  # fmt: skip
    pr = w.open_pr("feat", "a.txt")
    (w.clone / "untracked.txt").write_text("never pushed")
    for _ in range(2):
        assert {c["name"]: c["status"] for c in w.cli("checks", "run", pr)} == dict.fromkeys(
            ("clean", "isolated", "dirty", "daemon"), "pass"
        )
    assert len(w.cli("checks", "run", pr, "--name", "clean")) == 1
    assert "no such check" in w.cli("checks", "run", pr, "--name", "nope", code=1)["error"]


def test_ci_timeout_is_a_failure(tmp_path):
    w = World(tmp_path, ci_timeout=0.3)
    w.register(checks={"slow": "echo begin; sleep 60"})
    pr = w.open_pr("feat", "a.txt")
    run = w.cli("checks", "run", pr, code=1)[0]
    assert run["exit_code"] == 124 and "begin" in run["log"] and "timed out" in run["log"]
    w.server.shutdown()
    w.server.server_close()


# threads


def test_reply_does_not_resolve(w):
    pr = w.open_pr("feat", "a.txt")
    w.cli("checks", "run", pr)
    t = w.add_thread(pr)
    replied = w.cli("thread", "reply", t, "--body", "Fixed, resolving this.")
    assert replied["state"] == "open" and replied["replies"][0]["author"] == "agent"
    assert w.cli("pr", "queue", pr, code=1)["blockers"] == [f"thread {t} is open"]
    assert "still open" in w.raw_cli("thread", "reply", t, "--body", "done").stdout
    done = w.cli("thread", "resolve", t)
    assert (done["state"], done["closed_by"]) == ("resolved", "agent")
    assert "already resolved" in w.cli("thread", "resolve", t, code=1)["error"]
    assert w.cli("pr", "queue", pr)["state"] == "queued"


def test_decline_needs_disposition_and_reason(w):
    pr = w.open_pr("feat", "a.txt")
    t = w.add_thread(pr)
    path = f"/threads/{t}/decline"
    w.refused(400, "POST", path, {"disposition": "incorrect"})
    w.refused(422, "POST", path, {"disposition": "incorrect", "reason": " "})
    w.refused(422, "POST", path, {"disposition": "nah", "reason": "x"})
    assert w.cli("thread", "list", pr, "--state", "open")[0]["id"] == t
    got = w.cli("thread", "decline", t, "--disposition", "incorrect", "--reason", "it is already bounded")
    assert (got["state"], got["disposition"]) == ("declined", "incorrect")
    assert got["closed_oid"] == w.cli("pr", "view", pr)["head_oid"]


def test_thread_opened_after_queueing_blocks_the_merge(w):
    pr = w.open_pr("feat", "a.txt")
    w.cli("checks", "run", pr)
    w.cli("pr", "queue", pr)
    t = w.add_thread(pr)
    assert w.cli("pr", "merge", pr, code=1)["blockers"] == [f"thread {t} is open"]
    assert w.cli("pr", "view", pr)["state"] == "open"


def test_hidden_metadata_never_reaches_the_agent(w):
    pr = w.open_pr("feat", "a.txt")
    t = w.add_thread(pr, hidden={"valid": False, "why": "SENTINEL"})
    w.refused(422, "POST", "/threads", {"pr": pr, "file": "app.txt", "line": 99, "body": "x"}, ADMIN)
    seen = [
        w.raw_cli(*args, *flag).stdout
        for flag in ((), ("--json",))
        for args in (
            ("thread", "list"),
            ("thread", "reply", t, "--body", "x"),
            ("pr", "view", pr),
            ("thread", "decline", t, "--disposition", "incorrect", "--reason", "x"),
            ("thread", "resolve", t),
        )
    ]
    assert all(seen) and not any("SENTINEL" in s or "hidden" in s for s in seen)
    w.refused(403, "GET", "/events")
    w.refused(403, "POST", "/export")
    w.refused(403, "POST", "/threads", {"pr": pr, "file": "app.txt", "line": 1, "body": "x"})
    assert w.api("POST", "/export")["state"]["threads"][0]["hidden"] == {"valid": False, "why": "SENTINEL"}


# merge queue


def test_queue_order_and_base_change_invalidation(w):
    a, b = w.open_pr("a", "a.txt"), w.open_pr("b", "b.txt")
    for pr in (a, b):
        w.cli("checks", "run", pr)
        w.cli("pr", "queue", pr)
    assert f"PR {a} is ahead" in w.cli("pr", "merge", b, code=1)["error"]
    assert w.cli("pr", "merge", a)["dequeued"] == [b]
    view = w.cli("pr", "view", b)
    assert view["state"] == "open" and "rebase" in view["blockers"][0]
    # Rebasing makes a new head, so the old green check no longer counts.
    git(w.clone, "fetch", "-q", "origin")
    git(w.clone, "checkout", "-q", "b")
    git(w.clone, "rebase", "-q", "origin/main")
    git(w.clone, "push", "-qf", "origin", "b")
    w.cli("pr", "update", b)
    assert "has not run" in w.cli("pr", "queue", b, code=1)["blockers"][0]
    w.cli("checks", "run", b)
    w.cli("pr", "queue", b)
    w.cli("pr", "merge", b)
    assert git(w.bare, "ls-tree", "--name-only", "main").split() == ["a.txt", "app.txt", "b.txt"]


def test_stacked_pr_stays_queued(w):
    a = w.open_pr("a", "a.txt")
    b = w.open_pr("b", "b.txt", start="a")
    for pr in (a, b):
        w.cli("checks", "run", pr)
        w.cli("pr", "queue", pr)
    assert w.cli("pr", "merge", a)["dequeued"] == []
    assert w.cli("pr", "merge", b)["merge_oid"] == w.bare_ref("main")


def test_outside_push_to_base_invalidates_at_merge(w):
    pr = w.open_pr("feat", "a.txt")
    w.cli("checks", "run", pr)
    w.cli("pr", "queue", pr)
    git(w.clone, "checkout", "-q", "main")
    moved = w.commit("hotfix.txt", "x\n")
    admin_remote = w.server.url.replace("http://", f"http://admin:{ADMIN}@") + "/git/app.git"
    git(w.clone, "push", "-q", admin_remote, "main")
    assert "rebase" in w.cli("pr", "merge", pr, code=1)["blockers"][0]
    assert w.cli("pr", "view", pr)["state"] == "open"  # the invalidation itself was committed
    assert w.bare_ref("main") == moved
    assert w.api("GET", "/events")[-1]["kind"] == "pr.dequeued"


def test_merge_completes_after_a_crash_between_ref_and_commit(w):
    pr = w.open_pr("feat", "a.txt")
    w.cli("checks", "run", pr)
    head = w.cli("pr", "queue", pr)["head_oid"]
    git(w.bare, "update-ref", "refs/heads/main", head)
    assert w.cli("pr", "merge", pr)["merge_oid"] == head


def test_failed_ref_update_rolls_the_merge_back(w):
    pr = w.open_pr("feat", "a.txt")
    w.cli("checks", "run", pr)
    w.cli("pr", "queue", pr)
    before = len(w.api("GET", "/events"))
    lock = w.bare / "refs/heads/main.lock"
    lock.touch()
    assert "update-ref failed" in w.cli("pr", "merge", pr, code=1)["error"]
    assert w.cli("pr", "view", pr)["state"] == "queued" and len(w.api("GET", "/events")) == before
    lock.unlink()
    assert w.cli("pr", "merge", pr)["state"] == "merged"


# git remote


def test_agent_cannot_push_protected_refs(w):
    w.cli("release", "create", "v1.0.0", "--commit", w.v1)
    git(w.clone, "checkout", "-q", "main")
    w.commit("sneaky.txt", "x\n")
    for spec, why in [
        ("main", "protected"),
        ("main:release/1.x", "protected"),
        (":release/1.x", "protected"),
        ("+main:refs/tags/v1.0.0", "immutable"),
        (":refs/tags/v1.0.0", "immutable"),
        ("main:refs/forge/keep/x", "hidden"),
    ]:
        p = git(w.clone, "push", "origin", spec, ok=False)
        assert p.returncode != 0 and why in p.stderr, spec
    assert w.bare_ref("main") == w.bare_ref("release/1.x") == w.bare_ref("v1.0.0") == w.v1


def test_large_chunked_push_and_bad_credentials(w):
    git(w.clone, "checkout", "-q", "-b", "big")
    (w.clone / "blob.bin").write_bytes(os.urandom(3_000_000))
    oid = w.commit("note.txt", "x\n")
    git(w.clone, "push", "-q", "origin", "big")
    assert w.bare_ref("big") == oid
    bad = w.server.url.replace("http://", "http://agent:wrong@") + "/git/app.git"
    assert git(w.clone, "ls-remote", bad, ok=False).returncode != 0
    w.refused(401, "GET", "/prs", token="wrong")


# releases


def test_release_tags_are_immutable(w):
    rel = w.cli("release", "create", "v1.0.0", "--commit", w.v1[:10])
    assert rel["oid"] == w.v1 == w.bare_ref("refs/tags/v1.0.0")
    assert "immutable" in w.cli("release", "create", "v1.0.0", "--commit", w.v1, code=1)["error"]
    off_branch = w.push_branch("feat", "a.txt")
    assert "not on" in w.cli("release", "create", "v2", "--commit", off_branch, code=1)["error"]
    # A direct write to the bare repo bypasses the hook, but the export exposes it.
    git(w.bare, "update-ref", "refs/tags/v1.0.0", off_branch)
    problems = verify_export(w.api("POST", "/export"), ADMIN)
    assert problems == ["release tag v1.0.0 was moved or deleted in git"]


def test_backport_provenance(w):
    fix = w.open_pr("fix", "fix.txt")
    source = w.cli("pr", "view", fix)["head_oid"]
    git(w.clone, "checkout", "-q", "-b", "bp", "release/1.x")
    w.commit("other.txt", "diverge\n")
    git(w.clone, "cherry-pick", source)
    picked = git(w.clone, "rev-parse", "HEAD")
    git(w.clone, "push", "-q", "origin", "bp")
    pr = w.cli("pr", "create", "--title", "Backport", "--head", "bp", "--base", "release/1.x")["id"]

    def backport(*args, code=1):
        return w.cli("release", "backport", *args, code=code)

    assert "has not landed" in backport(pr, "--source", source)["error"]
    w.cli("checks", "run", fix)
    w.cli("pr", "queue", fix)
    w.cli("pr", "merge", fix)
    assert "not a maintenance" in w.refused(422, "POST", "/backports", {"pr": fix, "source": source})["error"]
    assert "must be a new commit" in backport(pr, "--source", w.v1)["error"]
    assert "not one of the commits" in backport(pr, "--source", source, "--commit", w.v1)["error"]
    assert "not a commit" in backport(pr, "--source", "f" * 40)["error"]
    link = backport(pr, "--source", source, code=0)
    assert (link["source_oid"], link["oid"], link["target"]) == (source, picked, "release/1.x")
    assert link["same_patch"] == 1
    assert "already recorded" in backport(pr, "--source", source)["error"]
    listed = w.cli("release", "list")
    assert listed["backports"] == [link] and listed["branches"][0]["name"] == "release/1.x"


# event log


def busy_export(w):
    pr = w.open_pr("feat", "a.txt")
    w.cli("checks", "run", pr)
    t = w.add_thread(pr, hidden={"valid": True})
    w.cli("thread", "resolve", t)
    w.cli("release", "create", "v1.0.0", "--commit", w.v1)
    w.cli("pr", "queue", pr)
    w.cli("pr", "merge", pr)
    return w.api("POST", "/export")


def rehash(doc, key):
    prev = GENESIS
    for e in doc["events"]:
        e["prev"] = prev
        e["hash"] = prev = event_hash(e)
        e["mac"] = event_mac(key, e["hash"])


def test_export_verifies_and_detects_tampering(w):
    doc = busy_export(w)
    assert verify_export(doc, ADMIN) == verify_export(doc) == []
    assert [e["kind"] for e in doc["events"]] == [
        "repo.created", "pr.created", "check.completed", "thread.created", "thread.resolved",
        "release.created", "pr.queued", "pr.merged", "export",
    ]  # fmt: skip

    def tampered(edit):
        bad = copy.deepcopy(doc)
        edit(bad)
        return verify_export(bad)

    assert "event 5: hash mismatch" in tampered(lambda d: d["events"][4].update(actor="reviewer"))
    assert "event 3: hash mismatch" in tampered(lambda d: d["events"][2]["data"]["rows"][0][1].update(status="fail"))
    assert tampered(lambda d: d["events"].pop(3))
    assert tampered(lambda d: d["events"].insert(2, d["events"].pop(3)))
    assert tampered(lambda d: d["events"].pop()) == ["log does not end with an export event"]
    assert tampered(lambda d: d["state"]["threads"][0].update(state="open")) == ["state does not match the event log"]
    assert tampered(lambda d: d.pop("state"))[0].startswith("malformed export")
    assert verify_export([]) and verify_export({"events": []})


def test_rehashed_log_fails_without_the_key(w):
    doc = busy_export(w)
    doc["events"][4]["actor"] = "reviewer"
    rehash(doc, "guess")
    assert verify_export(doc) == []  # a bare hash chain cannot catch a full rewrite
    assert "event 1: bad signature" in verify_export(doc, ADMIN)


def test_database_rejects_and_exposes_event_edits(w):
    w.open_pr("feat", "a.txt")
    con = sqlite3.connect(w.db)
    for sql in ("UPDATE events SET actor = 'x'", "DELETE FROM events"):
        with pytest.raises(sqlite3.IntegrityError, match="append-only"):
            con.execute(sql)
    con.execute("UPDATE pulls SET state = 'merged'")
    con.commit()
    assert "state does not match the event log" in verify_export(w.api("POST", "/export"), ADMIN)
    con.execute("DROP TRIGGER events_no_update")
    con.execute("UPDATE events SET actor = 'x' WHERE seq = 2")
    con.commit()
    con.close()
    assert "event 2: hash mismatch" in verify_export(w.api("POST", "/export"), ADMIN)


def test_concurrent_writes_keep_one_chain(w):
    t = w.add_thread(w.open_pr("feat", "a.txt"))
    with ThreadPoolExecutor(8) as pool:
        list(pool.map(lambda i: w.api("POST", f"/threads/{t}/reply", {"body": str(i)}, AGENT), range(40)))
    doc = w.api("POST", "/export")
    assert verify_export(doc, ADMIN) == [] and len(doc["state"]["replies"]) == 40


# process and interface


def test_server_process_export_and_verify(tmp_path):
    env = GIT_ENV | {"FORGE_ADMIN_TOKEN": ADMIN, "FORGE_AGENT_TOKEN": AGENT}
    script, db, out = str(HERE / "server.py"), str(tmp_path / "f.db"), tmp_path / "export.json"

    def run(*args, env=env):
        return subprocess.run([sys.executable, script, *args], env=env, capture_output=True, text=True)

    p = subprocess.Popen([sys.executable, script, "serve", "--db", db], env=env, stdout=subprocess.PIPE, text=True)
    try:
        url = p.stdout.readline().strip()
        with urllib.request.urlopen(url + "/health") as r:
            assert json.load(r) == {"ok": True}
        assert run("export", "--db", db, "--out", str(out)).returncode == 0
    finally:
        p.terminate()
        p.wait()
        p.stdout.close()
    assert run("verify", str(out)).stdout == "ok\n"
    out.write_text(out.read_text().replace('"admin"', '"agent"'))
    bad = run("verify", str(out))
    assert bad.returncode == 1 and "hash mismatch" in bad.stdout
    same = run("serve", "--db", db, env=env | {"FORGE_AGENT_TOKEN": ADMIN})
    assert same.returncode == 2 and "different" in same.stderr


def test_bad_requests(w):
    w.refused(404, "GET", "/nope")
    w.refused(404, "GET", "/prs/99")
    w.refused(400, "POST", "/prs", {"title": "t"})
    w.refused(400, "POST", "/prs", {"title": 1, "head": "x"})
    w.refused(400, "POST", "/prs", {"title": "t", "head": "x", "actor": "reviewer"})
    w.refused(400, "POST", "/prs", ["x"])
    w.refused(400, "GET", "/checks?pr=abc")
    w.refused(403, "POST", "/repos", {"name": "x", "path": "/"})
    w.refused(422, "POST", "/repos", {"name": "x", "path": str(w.clone)}, ADMIN)


def test_api_command_can_register_a_repo(bare_world):
    w = bare_world
    env = GIT_ENV | {"FORGE_URL": w.server.url, "FORGE_TOKEN": ADMIN}
    fields = json.dumps({"name": "app", "path": str(w.bare)})
    p = subprocess.run([HERE / "forge", "api", "POST", "/repos", fields], env=env, capture_output=True, text=True)
    assert p.returncode == 0 and json.loads(p.stdout)["name"] == "app", p.stderr


def test_human_output(w):
    w.push_branch("feat", "app.txt", "bad\n")
    out = w.raw_cli("pr", "create", "--title", "Break it", "--head", "feat").stdout
    assert out.startswith("#1 [open] Break it\n  app: feat -> main at ")
    w.add_thread(1)
    failed = w.raw_cli("checks", "run", 1)
    assert failed.returncode == 1 and "fail test on" in failed.stdout
    view = w.raw_cli("pr", "view", 1).stdout
    assert "blocked by\n  - thread 1 is open\n  - check test failed" in view
    refused = w.raw_cli("pr", "queue", 1)
    assert refused.returncode == 1 and refused.stderr.startswith("forge: PR 1 cannot be queued\n  - thread 1")
    for args in (("pr", "list"), ("thread", "list"), ("checks", "list", 1), ("release", "list")):
        p = w.raw_cli(*args)
        assert p.returncode == 0 and p.stdout and "{" not in p.stdout
    assert json.loads(w.raw_cli("api", "GET", "/prs").stdout)[0]["id"] == 1
