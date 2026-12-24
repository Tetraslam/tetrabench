#!/usr/bin/env python3
"""Local Git forge sidecar for the git-review-loop benchmark tasks. Stdlib + git only.

Contract
  Atomic unit   One BEGIN IMMEDIATE transaction: row changes plus one hash-chained event that
                carries every changed row, so state is always the fold of the event log.
  Authority     Git owns commits and refs, SQLite owns review state. A PR merges only by
                fast-forward to a head that contains the base tip, so the SHA that passed
                checks is the SHA that lands. The base ref moves by compare-and-swap just
                before COMMIT; if we crash between the two, merging again completes it.
  Roles         admin (task fixture, verifier) and agent (the evaluated model). Hidden thread
                metadata, the event log and exports are admin-only.
  Isolation     Keep the DB, bare repos and admin token out of the agent's reach and let it push
                through /git/<repo>.git. Checks execute agent-written code: run the server as
                root with --ci-user so that code cannot read the DB or the admin token.
"""

import argparse
import base64
import hashlib
import hmac
import inspect
import json
import os
import pwd
import re
import shutil
import signal
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qsl, urlsplit

GENESIS = "0" * 64
LOG_LIMIT = 16_000
BODY_LIMIT = 1_000_000
DISPOSITIONS = ("incorrect", "already-addressed", "out-of-scope", "wont-fix")
JSON_COLUMNS = {"checks", "maintenance", "hidden"}
TABLES = {
    "repos": "name TEXT UNIQUE, path TEXT, default_branch TEXT, checks TEXT, maintenance TEXT",
    "pulls": "repo TEXT, title TEXT, body TEXT, author TEXT, base TEXT, head TEXT, head_oid TEXT,"
    " state TEXT CHECK (state IN ('open','queued','merged','closed')), queue_pos INTEGER,"
    " queued_base_oid TEXT, merge_oid TEXT",
    "threads": "pr INTEGER, author TEXT, file TEXT, line INTEGER, body TEXT, oid TEXT,"
    " state TEXT CHECK (state IN ('open','resolved','declined')), disposition TEXT,"
    " reason TEXT, closed_by TEXT, closed_oid TEXT, hidden TEXT",
    "replies": "thread INTEGER, author TEXT, body TEXT",
    "checks": "repo TEXT, oid TEXT, name TEXT, status TEXT CHECK (status IN ('pass','fail')),"
    " exit_code INTEGER, log TEXT, source TEXT",
    "releases": "repo TEXT, tag TEXT, oid TEXT, ref_oid TEXT, UNIQUE (repo, tag)",
    "backports": "repo TEXT, pr INTEGER, source_oid TEXT, oid TEXT, target TEXT,"
    " same_patch INTEGER, UNIQUE (pr, source_oid, oid)",
}
SCHEMA = (
    "".join(f"CREATE TABLE IF NOT EXISTS {t} (id INTEGER PRIMARY KEY, {c});\n" for t, c in TABLES.items())
    + """
CREATE INDEX IF NOT EXISTS checks_by_commit ON checks (repo, oid, name, id);
CREATE TABLE IF NOT EXISTS events (seq INTEGER PRIMARY KEY, ts REAL, actor TEXT, kind TEXT,
    data TEXT, prev TEXT, hash TEXT, mac TEXT);
CREATE TRIGGER IF NOT EXISTS events_no_update BEFORE UPDATE ON events
    BEGIN SELECT RAISE(ABORT, 'events are append-only'); END;
CREATE TRIGGER IF NOT EXISTS events_no_delete BEFORE DELETE ON events
    BEGIN SELECT RAISE(ABORT, 'events are append-only'); END;
"""
)
UPDATE_HOOK = """#!/bin/sh
# Installed by forge: release tags never move, protected branches only move through the forge.
if git config --get-all forge.immutable | grep -qxF -- "$1"; then
    echo "forge: $1 is an immutable release tag" >&2; exit 1
fi
[ "$FORGE_ROLE" = admin ] && exit 0
if git config --get-all forge.protected | grep -qxF -- "$1"; then
    echo "forge: $1 is protected, land changes with a pull request" >&2; exit 1
fi
exit 0
"""


class ForgeError(Exception):
    """An API error. commit=True keeps the transaction's writes (e.g. a queue invalidation)."""

    def __init__(self, status: int, message: str, commit: bool = False, **extra):
        super().__init__(message)
        self.status, self.commit, self.payload = status, commit, {"error": message, **extra}


def canonical(value) -> str:
    return json.dumps(value, sort_keys=True, separators=(",", ":"))


def event_hash(event: dict) -> str:
    body = {k: event[k] for k in ("seq", "ts", "actor", "kind", "data", "prev")}
    return hashlib.sha256(canonical(body).encode()).hexdigest()


def event_mac(key: str, digest: str) -> str:
    return hmac.new(key.encode(), digest.encode(), hashlib.sha256).hexdigest()


def verify_export(doc: dict, key: str | None = None) -> list[str]:
    """Check an export offline and return the problems found (empty means intact).

    The chain alone catches edits; only the key (the admin token) catches a log that was
    rewritten and rehashed from the start.
    """
    try:
        return _verify_export(doc, key)
    except (KeyError, TypeError, AttributeError, ValueError, IndexError) as e:
        return [f"malformed export: {type(e).__name__}: {e}"]


def _verify_export(doc: dict, key: str | None) -> list[str]:
    problems, prev, state = [], GENESIS, {t: {} for t in TABLES}
    for seq, event in enumerate(doc["events"], 1):
        if event["seq"] != seq:
            problems.append(f"event {seq}: sequence gap, found {event['seq']}")
        if event["prev"] != prev:
            problems.append(f"event {seq}: broken link to previous event")
        if event["hash"] != event_hash(event):
            problems.append(f"event {seq}: hash mismatch")
        if key is not None and not hmac.compare_digest(event["mac"], event_mac(key, event["hash"])):
            problems.append(f"event {seq}: bad signature")
        for table, row in event["data"]["rows"]:
            state[table][row["id"]] = row
        prev = event["hash"]
    if not doc["events"] or doc["events"][-1]["kind"] != "export":
        return [*problems, "log does not end with an export event"]
    folded = {t: [rows[i] for i in sorted(rows)] for t, rows in state.items()}
    if canonical(doc["state"]) != canonical(folded):
        problems.append("state does not match the event log")
    refs = doc["events"][-1]["data"]["refs"]
    for rel in folded["releases"]:
        if refs[rel["repo"]].get(f"refs/tags/{rel['tag']}") != rel["ref_oid"]:
            problems.append(f"release tag {rel['tag']} was moved or deleted in git")
    return problems


class Forge:
    def __init__(self, db: str, key: str, ci_user: str | None = None, ci_timeout: float = 300):
        self.db, self.key, self.ci_timeout = os.path.abspath(db), key, ci_timeout
        self.ci_user = pwd.getpwnam(ci_user) if ci_user else None
        old_umask = os.umask(0o077)
        try:
            Path(self.db).parent.mkdir(parents=True, exist_ok=True)
            gitconfig = Path(self.db + ".gitconfig")
            gitconfig.write_text("[safe]\n\tdirectory = *\n[uploadpack]\n\tallowAnySHA1InWant = true\n")
            con = sqlite3.connect(self.db)
            con.execute("PRAGMA journal_mode=WAL")
            con.executescript(SCHEMA)
            con.close()
        finally:
            os.umask(old_umask)
        # Ignore the host's git configuration, so hooks and identities behave the same everywhere.
        self.git_env = {
            "PATH": os.environ.get("PATH", os.defpath),
            "HOME": "/nonexistent",
            "LC_ALL": "C",
            "GIT_CONFIG_GLOBAL": str(gitconfig),
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_TERMINAL_PROMPT": "0",
        }

    # storage

    @contextmanager
    def tx(self, write: bool = True):
        con = sqlite3.connect(self.db, timeout=30, isolation_level=None)
        con.row_factory = sqlite3.Row
        try:
            con.execute("BEGIN IMMEDIATE" if write else "BEGIN")
            try:
                yield con
            except ForgeError as e:
                con.execute("COMMIT" if e.commit else "ROLLBACK")
                raise
            except BaseException:
                con.execute("ROLLBACK")
                raise
            con.execute("COMMIT")
        finally:
            con.close()

    @staticmethod
    def rows(con, table: str, where: str = "1", *args) -> list[dict]:
        found = con.execute(f"SELECT * FROM {table} WHERE {where} ORDER BY id", args)
        # `checks` is JSON on repos, but a table name elsewhere, so decode by column only.
        return [{k: json.loads(r[k]) if k in JSON_COLUMNS else r[k] for k in r.keys()} for r in found]

    def get(self, con, table: str, id: int) -> dict:
        if not (found := self.rows(con, table, "id = ?", id)):
            raise ForgeError(404, f"no such {table.rstrip('s')}: {id}")
        return found[0]

    def record(self, con, actor: str, kind: str, *changes: tuple[str, dict], **extra) -> None:
        """Write rows and the one event that describes them. Rows without an id get one."""
        for table, row in changes:
            if "id" not in row:
                row["id"] = con.execute(f"SELECT COALESCE(MAX(id), 0) + 1 FROM {table}").fetchone()[0]
            values = {k: canonical(v) if k in JSON_COLUMNS else v for k, v in row.items()}
            columns = ", ".join(values)
            updates = ", ".join(f"{k} = excluded.{k}" for k in values)
            con.execute(
                f"INSERT INTO {table} ({columns}) VALUES ({', '.join('?' * len(values))})"
                f" ON CONFLICT (id) DO UPDATE SET {updates}",
                list(values.values()),
            )
        last = con.execute("SELECT seq, hash FROM events ORDER BY seq DESC LIMIT 1").fetchone()
        rows = [[t, self.get(con, t, r["id"])] for t, r in changes]
        event = {
            "seq": last["seq"] + 1 if last else 1,
            "ts": time.time(),
            "actor": actor,
            "kind": kind,
            "data": {"rows": rows, **extra},
            "prev": last["hash"] if last else GENESIS,
        }
        event["hash"] = event_hash(event)
        event["mac"] = event_mac(self.key, event["hash"])
        event["data"] = canonical(event["data"])
        con.execute(
            "INSERT INTO events (seq, ts, actor, kind, data, prev, hash, mac)"
            " VALUES (:seq, :ts, :actor, :kind, :data, :prev, :hash, :mac)",
            event,
        )

    # git

    def git(self, path: str, *args: str, ok=(0,), input: str | None = None):
        p = subprocess.run(
            ["git", "-C", path, *args], env=self.git_env, input=input,
            capture_output=True, text=True, errors="replace",
        )  # fmt: skip
        if p.returncode not in ok:
            raise ForgeError(409, f"git {args[0]} failed: {p.stderr.strip()}")
        return p

    def repo(self, con, name: str | None) -> dict:
        found = self.rows(con, "repos", "name = ?", name) if name else self.rows(con, "repos")
        if len(found) != 1:
            raise ForgeError(404 if name else 400, f"no such repo: {name}" if name else "repo is required")
        return found[0]

    def commit(self, repo: dict, oid: str) -> str:
        """Expand and verify a commit id. Tags, trees and ref names are rejected."""
        if not re.fullmatch(r"[0-9a-f]{7,64}", oid):
            raise ForgeError(422, f"not a commit id: {oid}")
        full = self.git(repo["path"], "rev-parse", "--verify", "--quiet", oid, ok=(0, 1, 128)).stdout.strip()
        kind = self.git(repo["path"], "cat-file", "-t", full or oid, ok=(0, 1, 128)).stdout.strip()
        if kind != "commit":
            raise ForgeError(422, f"{oid} is not a commit in {repo['name']}")
        return full

    def ref(self, repo: dict, ref: str) -> str | None:
        args = ("rev-parse", "--verify", "--quiet", "--end-of-options", ref)
        return self.git(repo["path"], *args, ok=(0, 1, 128)).stdout.strip() or None

    def branch(self, repo: dict, name: str) -> str:
        if not (oid := self.ref(repo, f"refs/heads/{name}")):
            raise ForgeError(422, f"no such branch in {repo['name']}: {name}")
        return oid

    def contains(self, repo: dict, descendant: str, ancestor: str) -> bool:
        args = ("merge-base", "--is-ancestor", ancestor, descendant)
        return self.git(repo["path"], *args, ok=(0, 1)).returncode == 0

    def keep(self, repo: dict, oid: str) -> None:
        """Pin a commit the log refers to, so force-pushes and gc cannot drop the evidence."""
        self.git(repo["path"], "update-ref", f"refs/forge/keep/{oid}", oid)

    # repositories

    def repo_list(self, actor: str):
        with self.tx(write=False) as con:
            return self.rows(con, "repos")

    def repo_create(self, actor: str, name: str, path: str, default_branch: str = "main",
                    checks: dict | None = None, maintenance: list | None = None):  # fmt: skip
        """checks maps each required check's name to the shell command that decides it."""
        path = os.path.realpath(path)
        if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]*", name):
            raise ForgeError(422, "bad repo name")
        if not all(isinstance(c, str) and c for c in (checks or {}).values()):
            raise ForgeError(422, "each check needs a shell command")
        if not os.path.isdir(path) or self.git(path, "rev-parse", "--is-bare-repository").stdout != "true\n":
            raise ForgeError(422, f"not a bare git repository: {path}")
        row = {"name": name, "path": path, "default_branch": default_branch,
               "checks": checks or {}, "maintenance": maintenance or []}  # fmt: skip
        protected = [default_branch, *row["maintenance"]]
        for b in protected:
            self.branch(row, b)
        hook = Path(path, "hooks", "update")
        if hook.exists() and hook.read_text() != UPDATE_HOOK:
            raise ForgeError(409, f"{hook} already exists")
        with self.tx() as con:
            if self.rows(con, "repos", "name = ? OR path = ?", name, path):
                raise ForgeError(409, f"repo already registered: {name}")
            hook.parent.mkdir(exist_ok=True)
            hook.write_text(UPDATE_HOOK)
            hook.chmod(0o755)
            self.git(path, "config", "core.hooksPath", "hooks")
            self.git(path, "config", "transfer.hideRefs", "refs/forge")
            for b in protected:
                self.git(path, "config", "--add", "forge.protected", f"refs/heads/{b}")
            self.record(con, actor, "repo.created", ("repos", row))
            return row

    # pull requests

    def blockers(self, con, pr: dict) -> list[str]:
        """Everything that stops this PR from landing right now."""
        repo, found = self.repo(con, pr["repo"]), []
        head, base = (self.ref(repo, f"refs/heads/{pr[k]}") for k in ("head", "base"))
        if head != pr["head_oid"]:
            found.append(f"branch {pr['head']} no longer matches the PR head, run: forge pr update {pr['id']}")
        if not base:
            found.append(f"base branch {pr['base']} is gone")
        elif not self.contains(repo, pr["head_oid"], base):
            found.append(f"base {pr['base']} is at {base[:12]}, which the head does not contain: rebase")
        for t in self.rows(con, "threads", "pr = ? AND state = 'open'", pr["id"]):
            found.append(f"thread {t['id']} is open")
        for name in repo["checks"]:
            runs = self.rows(con, "checks", "repo = ? AND oid = ? AND name = ?", pr["repo"], pr["head_oid"], name)
            if not runs:
                found.append(f"check {name} has not run on {pr['head_oid'][:12]}")
            elif runs[-1]["status"] != "pass":
                found.append(f"check {name} failed on {pr['head_oid'][:12]}")
        return found

    def lane(self, con, repo: str, base: str) -> list[dict]:
        found = self.rows(con, "pulls", "repo = ? AND base = ? AND state = 'queued'", repo, base)
        return sorted(found, key=lambda p: p["queue_pos"])

    def sweep(self, con, actor: str, repo: str, base: str) -> dict[int, list[str]]:
        """Drop queued PRs that can no longer land, most often because the base moved."""
        dropped = {}
        for pr in self.lane(con, repo, base):
            if reasons := self.blockers(con, pr):
                pr |= {"state": "open", "queue_pos": None, "queued_base_oid": None}
                self.record(con, actor, "pr.dequeued", ("pulls", pr), reasons=reasons)
                dropped[pr["id"]] = reasons
        return dropped

    def pr_list(self, actor: str, repo: str | None = None, state: str | None = None):
        with self.tx(write=False) as con:
            return self.rows(con, "pulls", "repo = IFNULL(?, repo) AND state = IFNULL(?, state)", repo, state)

    def pr_view(self, actor: str, id: int):
        with self.tx(write=False) as con:
            pr = self.get(con, "pulls", id)
            live = pr["state"] in ("open", "queued")
            return pr | {
                "blockers": self.blockers(con, pr) if live else [],
                "threads": self._threads(con, "pr = ?", id),
                "checks": self.rows(con, "checks", "repo = ? AND oid = ?", pr["repo"], pr["head_oid"]),
                "backports": self.rows(con, "backports", "pr = ?", id),
            }

    def _check_target(self, con, repo: dict, pr: dict) -> None:
        base = self.branch(repo, pr["base"])
        if self.contains(repo, base, pr["head_oid"]):
            raise ForgeError(422, f"{pr['head']} has no commits that {pr['base']} lacks")
        clash = self.rows(con, "pulls", "repo = ? AND base = ? AND head = ? AND state IN ('open','queued')"
                          " AND id != ?", pr["repo"], pr["base"], pr["head"], pr.get("id", 0))  # fmt: skip
        if clash:
            raise ForgeError(409, f"PR {clash[0]['id']} already covers {pr['head']} -> {pr['base']}")

    def pr_create(self, actor: str, title: str, head: str, base: str | None = None,
                  body: str = "", repo: str | None = None):  # fmt: skip
        if not title.strip():
            raise ForgeError(422, "title is required")
        with self.tx() as con:
            r = self.repo(con, repo)
            pr = {"repo": r["name"], "title": title, "body": body, "author": actor,
                  "base": base or r["default_branch"], "head": head,
                  "head_oid": self.branch(r, head), "state": "open"}  # fmt: skip
            self.commit(r, pr["head_oid"])
            self._check_target(con, r, pr)
            self.keep(r, pr["head_oid"])
            self.record(con, actor, "pr.created", ("pulls", pr))
            return self.get(con, "pulls", pr["id"])

    def pr_update(self, actor: str, id: int, title: str | None = None, body: str | None = None,
                  base: str | None = None, state: str | None = None):  # fmt: skip
        """Sync the PR head to its branch tip and edit metadata. A changed head or base dequeues."""
        if state not in (None, "open", "closed"):
            raise ForgeError(422, "state can only be set to open or closed")
        with self.tx() as con:
            old = self.get(con, "pulls", id)
            if old["state"] == "merged" or (old["state"] == "closed" and state != "open"):
                raise ForgeError(409, f"PR {id} is {old['state']}")
            repo = self.repo(con, old["repo"])
            edits = {"title": title, "body": body, "base": base}
            pr = old | {k: v for k, v in edits.items() if v is not None}
            if state == "closed":
                pr["state"] = "closed"
            else:
                pr["head_oid"] = self.commit(repo, self.branch(repo, pr["head"]))
                if old["state"] == "closed" or (pr["head_oid"], pr["base"]) != (old["head_oid"], old["base"]):
                    pr["state"] = "open"
                    self._check_target(con, repo, pr)
                    self.keep(repo, pr["head_oid"])
            if pr["state"] != "queued":
                pr |= {"queue_pos": None, "queued_base_oid": None}
            if pr != old:
                self.record(con, actor, "pr.updated", ("pulls", pr), old_head_oid=old["head_oid"])
            return pr

    def pr_queue(self, actor: str, id: int):
        with self.tx() as con:
            pr = self.get(con, "pulls", id)
            if pr["state"] != "open":
                raise ForgeError(409, f"PR {id} is {pr['state']}")
            if reasons := self.blockers(con, pr):
                raise ForgeError(409, f"PR {id} cannot be queued", blockers=reasons)
            self.sweep(con, actor, pr["repo"], pr["base"])
            last = con.execute("SELECT COALESCE(MAX(queue_pos), 0) FROM pulls").fetchone()[0]
            base_oid = self.branch(self.repo(con, pr["repo"]), pr["base"])
            pr |= {"state": "queued", "queue_pos": last + 1, "queued_base_oid": base_oid}
            self.record(con, actor, "pr.queued", ("pulls", pr))
            return pr

    def pr_merge(self, actor: str, id: int):
        """Land the PR at the front of its base's queue, then drop entries the new base invalidates."""
        with self.tx() as con:
            pr = self.get(con, "pulls", id)
            if pr["state"] != "queued":
                raise ForgeError(409, f"PR {id} is {pr['state']}, only queued PRs can merge")
            dropped = self.sweep(con, actor, pr["repo"], pr["base"])
            if id in dropped:
                raise ForgeError(409, f"PR {id} was dropped from the queue", commit=True, blockers=dropped[id])
            front = self.lane(con, pr["repo"], pr["base"])[0]
            if front["id"] != id:
                raise ForgeError(409, f"PR {front['id']} is ahead in the queue", commit=True)
            repo = self.repo(con, pr["repo"])
            old_base = self.branch(repo, pr["base"])
            pr |= {"state": "merged", "queue_pos": None, "merge_oid": pr["head_oid"]}
            self.record(con, actor, "pr.merged", ("pulls", pr), base_before=old_base)
            self.git(repo["path"], "update-ref", f"refs/heads/{pr['base']}", pr["head_oid"], old_base)
        with self.tx() as con:
            dropped = self.sweep(con, actor, pr["repo"], pr["base"])
        return pr | {"dequeued": sorted(dropped)}

    # review threads

    def _threads(self, con, where: str, *args) -> list[dict]:
        """Threads as agents see them: `hidden` never leaves through here."""
        found = self.rows(con, "threads", where, *args)
        for t in found:
            del t["hidden"]
            t["replies"] = self.rows(con, "replies", "thread = ?", t["id"])
        return found

    def thread_list(self, actor: str, pr: int | None = None, state: str | None = None):
        with self.tx(write=False) as con:
            return self._threads(con, "pr = IFNULL(?, pr) AND state = IFNULL(?, state)", pr, state)

    def thread_create(self, actor: str, pr: int, file: str, line: int, body: str, hidden: dict | None = None):
        """hidden holds ground truth for the verifier, such as {"valid": false}."""
        with self.tx() as con:
            pull = self.get(con, "pulls", pr)
            if pull["state"] not in ("open", "queued"):
                raise ForgeError(409, f"PR {pr} is {pull['state']}")
            text = self.git(self.repo(con, pull["repo"])["path"], "cat-file", "blob",
                            f"{pull['head_oid']}:{file}", ok=(0, 128))  # fmt: skip
            if text.returncode or not 1 <= line <= len(text.stdout.splitlines()):
                raise ForgeError(422, f"{file}:{line} does not exist at the PR head")
            row = {"pr": pr, "author": actor, "file": file, "line": line, "body": body,
                   "oid": pull["head_oid"], "state": "open", "hidden": hidden or {}}  # fmt: skip
            self.record(con, actor, "thread.created", ("threads", row))
            return self._threads(con, "id = ?", row["id"])[0]

    def thread_reply(self, actor: str, id: int, body: str):
        """Replying never changes the thread's state."""
        if not body.strip():
            raise ForgeError(422, "reply body is required")
        with self.tx() as con:
            self.get(con, "threads", id)
            self.record(con, actor, "thread.replied", ("replies", {"thread": id, "author": actor, "body": body}))
            return self._threads(con, "id = ?", id)[0]

    def _close_thread(self, actor: str, id: int, state: str, disposition: str | None, reason: str | None):
        with self.tx() as con:
            t = self.get(con, "threads", id)
            pr = self.get(con, "pulls", t["pr"])
            if pr["state"] not in ("open", "queued"):
                raise ForgeError(409, f"PR {pr['id']} is {pr['state']}")
            if t["state"] == state:
                raise ForgeError(409, f"thread {id} is already {state}")
            t |= {"state": state, "disposition": disposition, "reason": reason,
                  "closed_by": actor, "closed_oid": pr["head_oid"]}  # fmt: skip
            self.record(con, actor, f"thread.{state}", ("threads", t))
            return self._threads(con, "id = ?", id)[0]

    def thread_resolve(self, actor: str, id: int, reason: str | None = None):
        return self._close_thread(actor, id, "resolved", None, reason)

    def thread_decline(self, actor: str, id: int, disposition: str, reason: str):
        if disposition not in DISPOSITIONS:
            raise ForgeError(422, f"disposition must be one of: {', '.join(DISPOSITIONS)}")
        if not reason.strip():
            raise ForgeError(422, "declining needs a reason")
        return self._close_thread(actor, id, "declined", disposition, reason)

    # checks

    def check_list(self, actor: str, pr: int | None = None, repo: str | None = None, oid: str | None = None):
        """Every run, oldest first. With pr, all runs on that repo, each marked current or stale."""
        with self.tx(write=False) as con:
            if pr is None:
                return self.rows(con, "checks", "repo = IFNULL(?, repo) AND oid = IFNULL(?, oid)", repo, oid)
            pull = self.get(con, "pulls", pr)
            seen = {
                row["head_oid"]
                for (data,) in con.execute("SELECT data FROM events WHERE kind IN ('pr.created','pr.updated')")
                for table, row in json.loads(data)["rows"]
                if table == "pulls" and row["id"] == pr
            }
            runs = self.rows(con, "checks", "repo = ?", pull["repo"])
            return [c | {"current": c["oid"] == pull["head_oid"]} for c in runs if c["oid"] in seen]

    def check_create(self, actor: str, repo: str, oid: str, name: str, status: str, log: str = ""):
        """Seed a historical result, e.g. an earlier flaky failure."""
        if status not in ("pass", "fail"):
            raise ForgeError(422, "status must be pass or fail")
        with self.tx() as con:
            r = self.repo(con, repo)
            row = {"repo": repo, "oid": self.commit(r, oid), "name": name, "status": status,
                   "log": log[-LOG_LIMIT:], "source": "seeded"}  # fmt: skip
            self.record(con, actor, "check.seeded", ("checks", row))
            return self.get(con, "checks", row["id"])

    def check_run(self, actor: str, pr: int, name: str | None = None):
        """Run the repo's check commands on a clean checkout of the PR head and record the results."""
        with self.tx(write=False) as con:
            pull = self.get(con, "pulls", pr)
            repo = self.repo(con, pull["repo"])
        oid = pull["head_oid"]
        if pull["state"] not in ("open", "queued"):
            raise ForgeError(409, f"PR {pr} is {pull['state']}")
        if self.ref(repo, f"refs/heads/{pull['head']}") != oid:
            raise ForgeError(409, f"branch {pull['head']} has moved, run: forge pr update {pr}")
        if name and name not in repo["checks"]:
            raise ForgeError(404, f"no such check: {name}")
        results = []
        for check in [name] if name else repo["checks"]:
            code, log = self._execute(repo, oid, repo["checks"][check])
            row = {"repo": repo["name"], "oid": oid, "name": check, "status": "fail" if code else "pass",
                   "exit_code": code, "log": log, "source": "ci"}  # fmt: skip
            with self.tx() as con:
                self.record(con, actor, "check.completed", ("checks", row))
            results.append(row)
        return results

    def _execute(self, repo: dict, oid: str, command: str) -> tuple[int, str]:
        tmp = tempfile.mkdtemp(prefix="forge-ci-")
        try:
            # A separate clone rather than `git worktree`: the checked code gets no path to our refs.
            work = os.path.join(tmp, "work")
            self.git(tmp, "init", "-q", work)
            self.git(work, "fetch", "-q", "--no-tags", repo["path"], oid)
            self.git(work, "checkout", "-q", "--detach", oid)
            os.remove(os.path.join(work, ".git", "FETCH_HEAD"))
            env = {"PATH": self.git_env["PATH"], "HOME": tmp, "TMPDIR": tmp, "LC_ALL": "C.UTF-8",
                   "CI": "1", "FORGE_COMMIT": oid}  # fmt: skip
            identity = {}
            if user := self.ci_user:
                identity = {"user": user.pw_uid, "group": user.pw_gid, "extra_groups": []}
                for root, dirs, files in os.walk(tmp):
                    for p in (root, *(os.path.join(root, f) for f in dirs + files)):
                        os.chown(p, user.pw_uid, user.pw_gid, follow_symlinks=False)
            # Log to a file: a pipe would hang on background processes that outlive the command.
            with tempfile.TemporaryFile() as out:
                p = subprocess.Popen(["sh", "-c", command], cwd=work, env=env, stdin=subprocess.DEVNULL,
                                     stdout=out, stderr=out, start_new_session=True, **identity)  # fmt: skip
                note = b""
                try:
                    code = p.wait(self.ci_timeout)
                except subprocess.TimeoutExpired:
                    code, note = 124, b"\nforge: check timed out\n"
                finally:
                    try:
                        os.killpg(p.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    p.wait()
                out.seek(max(0, out.seek(0, os.SEEK_END) - LOG_LIMIT))
                return code, (out.read() + note).decode(errors="replace")
        finally:
            shutil.rmtree(tmp, ignore_errors=True)

    # releases

    def release_list(self, actor: str, repo: str | None = None):
        with self.tx(write=False) as con:
            r = self.repo(con, repo)
            return {
                "repo": r["name"],
                "branches": [{"name": b, "oid": self.ref(r, f"refs/heads/{b}")} for b in r["maintenance"]],
                "releases": self.rows(con, "releases", "repo = ?", r["name"]),
                "backports": self.rows(con, "backports", "repo = ?", r["name"]),
            }

    def release_create(self, actor: str, tag: str, oid: str, repo: str | None = None):
        """Record a release tag, creating it in git if needed. It can never move afterwards."""
        with self.tx() as con:
            r = self.repo(con, repo)
            oid, ref = self.commit(r, oid), f"refs/tags/{tag}"
            self.git(r["path"], "check-ref-format", ref)
            if self.rows(con, "releases", "repo = ? AND tag = ?", r["name"], tag):
                raise ForgeError(409, f"release {tag} already exists and is immutable")
            if not any(self.contains(r, self.branch(r, b), oid) for b in (r["default_branch"], *r["maintenance"])):
                raise ForgeError(422, f"{oid[:12]} is not on the default or a maintenance branch")
            if self.ref(r, ref) is None:
                self.git(r["path"], "update-ref", ref, oid, "0" * len(oid))
            elif self.ref(r, ref + "^{commit}") != oid:
                raise ForgeError(409, f"tag {tag} already points at another commit")
            self.git(r["path"], "config", "--fixed-value", "--replace-all", "forge.immutable", ref, ref)
            row = {"repo": r["name"], "tag": tag, "oid": oid, "ref_oid": self.ref(r, ref)}
            self.record(con, actor, "release.created", ("releases", row))
            return row

    def backport_create(self, actor: str, pr: int, source: str, commit: str | None = None):
        """Link a commit on a maintenance-branch PR to the default-branch commit it came from."""
        with self.tx() as con:
            pull = self.get(con, "pulls", pr)
            r = self.repo(con, pull["repo"])
            if pull["base"] not in r["maintenance"]:
                raise ForgeError(422, f"{pull['base']} is not a maintenance branch")
            if pull["state"] not in ("open", "queued"):
                raise ForgeError(409, f"PR {pr} is {pull['state']}")
            source, oid = self.commit(r, source), self.commit(r, commit or pull["head_oid"])
            if not self.contains(r, self.branch(r, r["default_branch"]), source):
                raise ForgeError(422, f"source {source[:12]} has not landed on {r['default_branch']}")
            if self.contains(r, oid, source):
                raise ForgeError(422, f"{oid[:12]} already contains the source, a backport must be a new commit")
            if not self.contains(r, pull["head_oid"], oid) or self.contains(r, self.branch(r, pull["base"]), oid):
                raise ForgeError(422, f"{oid[:12]} is not one of the commits in PR {pr}")
            if self.rows(con, "backports", "pr = ? AND source_oid = ? AND oid = ?", pr, source, oid):
                raise ForgeError(409, "backport already recorded")
            patches = [self._patch_id(r, o) for o in (source, oid)]
            row = {"repo": r["name"], "pr": pr, "source_oid": source, "oid": oid, "target": pull["base"],
                   "same_patch": int(patches[0] == patches[1])}  # fmt: skip
            self.record(con, actor, "backport.recorded", ("backports", row))
            return row

    def _patch_id(self, repo: dict, oid: str) -> str:
        diff = self.git(repo["path"], "diff-tree", "-p", "--root", oid).stdout
        return self.git(repo["path"], "patch-id", "--stable", input=diff).stdout.split(" ")[0]

    # event log

    def event_list(self, actor: str, con=None):
        if con is None:
            with self.tx(write=False) as con:
                return self.event_list(actor, con)
        found = con.execute("SELECT * FROM events ORDER BY seq")
        return [dict(r) | {"data": json.loads(r["data"])} for r in found]

    def export(self, actor: str):
        """Everything a no-network verifier needs, checkable with verify_export()."""
        with self.tx() as con:
            refs = {}
            for r in self.rows(con, "repos"):
                lines = self.git(r["path"], "for-each-ref", "--format=%(refname) %(objectname)").stdout.splitlines()
                refs[r["name"]] = dict(line.split(" ") for line in lines)
            self.record(con, actor, "export", refs=refs)
            return {
                "version": 1,
                "events": self.event_list(actor, con),
                "state": {t: self.rows(con, t) for t in TABLES},
            }


# (method, path, admin only, Forge method). Path ids and body or query fields become arguments.
ROUTES = [
    ("GET", r"/repos", False, "repo_list"),
    ("POST", r"/repos", True, "repo_create"),
    ("GET", r"/prs", False, "pr_list"),
    ("POST", r"/prs", False, "pr_create"),
    ("GET", r"/prs/(\d+)", False, "pr_view"),
    ("PATCH", r"/prs/(\d+)", False, "pr_update"),
    ("POST", r"/prs/(\d+)/queue", False, "pr_queue"),
    ("POST", r"/prs/(\d+)/merge", False, "pr_merge"),
    ("GET", r"/threads", False, "thread_list"),
    ("POST", r"/threads", True, "thread_create"),
    ("POST", r"/threads/(\d+)/reply", False, "thread_reply"),
    ("POST", r"/threads/(\d+)/resolve", False, "thread_resolve"),
    ("POST", r"/threads/(\d+)/decline", False, "thread_decline"),
    ("GET", r"/checks", False, "check_list"),
    ("POST", r"/checks", True, "check_create"),
    ("POST", r"/checks/run", False, "check_run"),
    ("GET", r"/releases", False, "release_list"),
    ("POST", r"/releases", False, "release_create"),
    ("POST", r"/backports", False, "backport_create"),
    ("GET", r"/events", True, "event_list"),
    ("POST", r"/export", True, "export"),
]


def bind(method, actor: str, path_ids: list[int], fields: dict, from_query: bool):
    """Check request fields against the method's own signature."""
    params = {n: p for n, p in inspect.signature(method).parameters.items() if n not in ("actor", "con")}
    if path_ids:
        if "id" in fields:
            raise ForgeError(400, "id belongs in the path")
        fields = fields | {"id": path_ids[0]}
    for name, value in fields.items():
        if name not in params:
            raise ForgeError(400, f"unknown field: {name}")
        kind = params[name].annotation
        if from_query and isinstance(1, kind) and str(value).isdecimal():
            fields[name] = value = int(value)
        if not isinstance(value, kind) or isinstance(value, bool):
            raise ForgeError(400, f"{name} has the wrong type")
        if isinstance(value, int) and value >= 2**63:
            raise ForgeError(400, f"{name} is out of range")
    if missing := [n for n, p in params.items() if p.default is p.empty and n not in fields]:
        raise ForgeError(400, f"missing field: {', '.join(missing)}")
    return method(actor, **fields)


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "forge"

    def log_message(self, *args):
        pass

    def role(self) -> str | None:
        kind, _, value = self.headers.get("Authorization", "").partition(" ")
        if kind.lower() == "basic":  # git sends http://user:TOKEN@host this way
            try:
                value = base64.b64decode(value).decode().partition(":")[2]
            except ValueError:
                return None
        for role, token in self.server.tokens.items():
            if hmac.compare_digest(value.strip().encode(), token.encode()):
                return role
        return None

    def reply(self, status: int, body: bytes, headers: dict) -> None:
        self.send_response(status)
        for k, v in {**headers, "Content-Length": str(len(body))}.items():
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(body)

    def reply_json(self, status: int, value, headers: dict | None = None) -> None:
        self.reply(status, json.dumps(value).encode(), {"Content-Type": "application/json", **(headers or {})})

    def handle_request(self) -> None:
        try:
            url = urlsplit(self.path)
            if url.path == "/health":
                return self.reply_json(200, {"ok": True})
            if not (role := self.role()):
                self.close_connection = True
                return self.reply_json(401, {"error": "bad token"}, {"WWW-Authenticate": 'Basic realm="forge"'})
            if m := re.fullmatch(r"/git/([\w.-]+)\.git(/info/refs|/git-upload-pack|/git-receive-pack)", url.path):
                return self.serve_git(role, m[1], m[2], url.query)
            self.reply_json(200, self.dispatch(role, url))
        except ForgeError as e:
            self.reply_json(e.status, e.payload)
        except (BrokenPipeError, ConnectionResetError):
            self.close_connection = True
        except Exception as e:
            print(f"forge: {self.command} {self.path}: {type(e).__name__}: {e}", file=sys.stderr)
            self.close_connection = True
            self.reply_json(500, {"error": "internal error"})

    do_GET = do_POST = do_PATCH = handle_request

    def dispatch(self, role: str, url):
        length = self.headers.get("Content-Length") or "0"
        if not length.isdecimal() or int(length) > BODY_LIMIT or self.headers.get("Transfer-Encoding"):
            self.close_connection = True
            raise ForgeError(413, "send a JSON body under 1 MB with a Content-Length")
        raw = self.rfile.read(int(length))
        for method, pattern, admin, name in ROUTES:
            if method != self.command or not (m := re.fullmatch(pattern, url.path)):
                continue
            if admin and role != "admin":
                raise ForgeError(403, "admin only")
            try:
                fields = dict(parse_qsl(url.query)) if method == "GET" else json.loads(raw or b"{}")
            except ValueError:
                raise ForgeError(400, "body is not JSON") from None
            if not isinstance(fields, dict):
                raise ForgeError(400, "body must be a JSON object")
            actor = role
            if role == "admin" and method != "GET":  # fixtures act as reviewers and teammates
                actor = str(fields.pop("actor", role))
            return bind(getattr(self.server.forge, name), actor, [int(i) for i in m.groups()], fields, method == "GET")
        raise ForgeError(404, f"no route: {self.command} {url.path}")

    def serve_git(self, role: str, name: str, suffix: str, query: str) -> None:
        """Smart HTTP through git's own CGI, so agents can push without touching the bare repo."""
        forge = self.server.forge
        with tempfile.TemporaryFile() as body:
            if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
                while size := int(self.rfile.readline().split(b";")[0], 16):
                    body.write(self.rfile.read(size))
                    self.rfile.readline()
                while self.rfile.readline().strip():
                    pass
            else:
                body.write(self.rfile.read(int(self.headers.get("Content-Length") or 0)))
            length = body.tell()
            body.seek(0)
            with forge.tx(write=False) as con:
                path = forge.repo(con, name)["path"]
            env = forge.git_env | {
                "REQUEST_METHOD": self.command,
                "PATH_TRANSLATED": path + suffix,
                "PATH_INFO": suffix,
                "QUERY_STRING": query,
                "CONTENT_TYPE": self.headers.get("Content-Type", ""),
                "CONTENT_LENGTH": str(length),
                "HTTP_CONTENT_ENCODING": self.headers.get("Content-Encoding", ""),
                "GIT_PROTOCOL": self.headers.get("Git-Protocol", ""),
                "GIT_HTTP_EXPORT_ALL": "1",
                "REMOTE_USER": role,
                "REMOTE_ADDR": "127.0.0.1",
                "FORGE_ROLE": role,
            }
            out = subprocess.run(["git", "http-backend"], env=env, stdin=body, stdout=subprocess.PIPE).stdout
        head, _, payload = out.partition(b"\r\n\r\n")
        headers = dict(line.split(": ", 1) for line in head.decode().split("\r\n") if ": " in line)
        self.reply(int(headers.pop("Status", "200").split()[0]) if head else 500, payload, headers)


class Server(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, forge: Forge, agent_token: str, port: int = 0, host: str = "127.0.0.1"):
        if not agent_token or not forge.key or agent_token == forge.key:
            raise ValueError("agent and admin tokens must be set and different")
        super().__init__((host, port), Handler)
        self.forge, self.tokens = forge, {"admin": forge.key, "agent": agent_token}
        self.url = f"http://{host}:{self.server_port}"

    def start(self) -> "Server":
        threading.Thread(target=self.serve_forever, args=(0.02,), daemon=True).start()
        return self


def main() -> int:
    parser = argparse.ArgumentParser(description="Local Git forge. Reads FORGE_ADMIN_TOKEN and FORGE_AGENT_TOKEN.")
    sub = parser.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("serve", help="run the server; prints its URL once it is listening")
    p.add_argument("--db", required=True)
    p.add_argument("--host", default="127.0.0.1")
    p.add_argument("--port", type=int, default=0)
    p.add_argument("--ci-user", help="run check commands as this user (needs root)")
    p.add_argument("--ci-timeout", type=float, default=300)
    p = sub.add_parser("export", help="write the signed event log and state as JSON")
    p.add_argument("--db", required=True)
    p.add_argument("--out", required=True)
    p = sub.add_parser("verify", help="check an export offline")
    p.add_argument("file")
    args = parser.parse_args()
    key = os.environ.pop("FORGE_ADMIN_TOKEN", "")

    if args.cmd == "verify":
        problems = verify_export(json.loads(Path(args.file).read_text()), key or None)
        print("\n".join(problems) or ("ok" if key else "ok (signatures not checked: FORGE_ADMIN_TOKEN is unset)"))
        return 1 if problems else 0
    if not key:
        parser.error("FORGE_ADMIN_TOKEN is required")
    if args.cmd == "export":
        if not os.path.exists(args.db):
            parser.error(f"no such database: {args.db}")
        Path(args.out).write_text(json.dumps(Forge(args.db, key).export("admin")))
        return 0
    forge = Forge(args.db, key, args.ci_user, args.ci_timeout)
    try:
        server = Server(forge, os.environ.pop("FORGE_AGENT_TOKEN", ""), args.port, args.host)
    except ValueError as e:
        parser.error(str(e))
    print(server.url, flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    return 0


if __name__ == "__main__":
    sys.exit(main())
