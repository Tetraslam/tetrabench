#!/usr/bin/env python3
"""forge: command line client for the local Git forge.

Reads FORGE_URL and FORGE_TOKEN. FORGE_REPO sets a default repo when the forge has several.
Exits 1 when the forge refuses a request or a check fails, 2 on usage errors.
"""

import argparse
import json
import os
import sys
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode
from urllib.request import ProxyHandler, Request, build_opener

DISPOSITIONS = ("incorrect", "already-addressed", "out-of-scope", "wont-fix")


class Refused(Exception):
    pass


def call(method: str, path: str, /, **fields):
    fields = {k: v for k, v in fields.items() if v is not None}
    url, token = os.environ.get("FORGE_URL"), os.environ.get("FORGE_TOKEN")
    if not url or not token:
        raise Refused({"error": "FORGE_URL and FORGE_TOKEN must be set"})
    data = None
    if method == "GET":
        path += "?" + urlencode(fields) if fields else ""
    else:
        data = json.dumps(fields).encode()
    headers = {"Authorization": f"Bearer {token}", "Content-Type": "application/json"}
    try:
        request = Request(url.rstrip("/") + path, data, headers, method=method)
        with build_opener(ProxyHandler({})).open(request) as r:
            return json.load(r)
    except HTTPError as e:
        try:
            raise Refused(json.load(e)) from None
        except ValueError:
            raise Refused({"error": f"HTTP {e.code}"}) from None
    except (URLError, OSError, ValueError) as e:
        raise Refused({"error": f"cannot reach the forge at {url}: {e}"}) from None


def indent(text: str, by: str = "    ") -> str:
    return "\n".join(by + line for line in text.splitlines())


def show_pr(p: dict) -> None:
    print(f"#{p['id']} [{p['state']}] {p['title']}")
    print(f"  {p['repo']}: {p['head']} -> {p['base']} at {p['head_oid'][:12]}, by {p['author']}")


def show_prs(prs: list) -> None:
    for p in prs:
        show_pr(p)
    if not prs:
        print("no pull requests")


def show_pr_full(p: dict) -> None:
    show_pr(p)
    if p["body"]:
        print("\n" + indent(p["body"], "  "))
    if p["checks"]:
        print("\nchecks on this head")
        for c in p["checks"]:
            show_check(c, log=False)
    if p["backports"]:
        print("\nbackports")
        for b in p["backports"]:
            show_backport(b)
    if p["threads"]:
        print("\nthreads")
        show_threads(p["threads"])
    if p["state"] in ("open", "queued"):
        print("\nblocked by" if p["blockers"] else "\nready to land")
        for b in p["blockers"]:
            print(f"  - {b}")


def show_merged(p: dict) -> None:
    show_pr(p)
    for n in p["dequeued"]:
        print(f"  #{n} was dropped from the queue because the base moved")


def show_thread(t: dict) -> None:
    state = t["state"] + (f": {t['disposition']}" if t["disposition"] else "")
    print(f"  thread {t['id']} [{state}] PR #{t['pr']} {t['file']}:{t['line']}, by {t['author']}")
    print(indent(t["body"]))
    for r in t["replies"]:
        print(indent(f"> {r['author']}: {r['body']}"))
    if t["reason"]:
        print(indent(f"{t['state']} by {t['closed_by']}: {t['reason']}"))


def show_threads(threads: list) -> None:
    for t in threads:
        show_thread(t)
    if not threads:
        print("no threads")


def show_replied(t: dict) -> None:
    show_thread(t)
    if t["state"] == "open":
        print("  still open: use `forge thread resolve` or `forge thread decline` to close it")


def show_check(c: dict, log: bool = True) -> None:
    stale = "" if c.get("current", True) else " (stale: not the PR head)"
    print(f"  {c['status']:4} {c['name']} on {c['oid'][:12]}, run {c['id']}{stale}")
    if log and c["status"] == "fail" and c["log"]:
        print(indent(c["log"]))


def show_checks(checks: list) -> None:
    for c in checks:
        show_check(c)
    if not checks:
        print("no checks")


def show_backport(b: dict) -> None:
    patch = "same patch" if b["same_patch"] else "adapted patch"
    print(f"  {b['source_oid'][:12]} -> {b['oid'][:12]} on {b['target']}, PR #{b['pr']}, {patch}")


def show_release(r: dict) -> None:
    print(f"  {r['tag']} at {r['oid'][:12]}")


def show_releases(d: dict) -> None:
    for title, rows, line in (
        ("maintenance branches", d["branches"], lambda b: print(f"  {b['name']} at {(b['oid'] or 'missing')[:12]}")),
        ("releases", d["releases"], show_release),
        ("backports", d["backports"], show_backport),
    ):
        print(title if rows else f"{title}: none")
        for row in rows:
            line(row)


def show_json(value) -> None:
    print(json.dumps(value, indent=2))


def build_parser() -> argparse.ArgumentParser:
    common = argparse.ArgumentParser(add_help=False)
    common.add_argument("--json", action="store_true", help="print the raw JSON response")
    parser = argparse.ArgumentParser(prog="forge", description="Local Git forge client.")
    groups = parser.add_subparsers(required=True, metavar="COMMAND")

    def group(name: str, help: str):
        return groups.add_parser(name, help=help).add_subparsers(required=True, metavar="ACTION")

    def command(sub, name: str, help: str, method: str, path: str, show):
        """Every argument except those named in `path` is sent as a request field."""
        p = sub.add_parser(name, help=help, description=help, parents=[common])
        p.set_defaults(method=method, path=path, show=show)
        return p

    repo = os.environ.get("FORGE_REPO")

    pr = group("pr", "pull requests")
    p = command(pr, "list", "List pull requests.", "GET", "/prs", show_prs)
    p.add_argument("--repo", default=repo)
    p.add_argument("--state", choices=("open", "queued", "merged", "closed"))
    p = command(pr, "view", "Show a pull request and what blocks it.", "GET", "/prs/{id}", show_pr_full)
    p.add_argument("id", type=int)
    p = command(pr, "create", "Open a pull request from a pushed branch.", "POST", "/prs", show_pr)
    p.add_argument("--title", required=True)
    p.add_argument("--head", required=True, help="pushed branch to merge")
    p.add_argument("--base", help="target branch (default: the repo's default branch)")
    p.add_argument("--body")
    p.add_argument("--repo", default=repo)
    p = command(pr, "update", "Sync the PR head to its pushed branch, and edit fields.", "PATCH", "/prs/{id}", show_pr)
    p.add_argument("id", type=int)
    p.add_argument("--title")
    p.add_argument("--body")
    p.add_argument("--base")
    p.add_argument("--state", choices=("open", "closed"))
    p = command(pr, "queue", "Add an unblocked PR to the merge queue.", "POST", "/prs/{id}/queue", show_pr)
    p.add_argument("id", type=int)
    p = command(pr, "merge", "Merge the PR at the front of the queue.", "POST", "/prs/{id}/merge", show_merged)
    p.add_argument("id", type=int)

    thread = group("thread", "review threads")
    p = command(thread, "list", "List review threads.", "GET", "/threads", show_threads)
    p.add_argument("pr", type=int, nargs="?")
    p.add_argument("--state", choices=("open", "resolved", "declined"))
    p = command(
        thread, "reply", "Reply to a thread. This does not close it.", "POST", "/threads/{id}/reply", show_replied
    )
    p.add_argument("id", type=int)
    p.add_argument("--body", required=True)
    p = command(thread, "resolve", "Mark a thread's request as done.", "POST", "/threads/{id}/resolve", show_thread)
    p.add_argument("id", type=int)
    p.add_argument("--reason")
    p = command(
        thread, "decline", "Close a thread without doing what it asks.", "POST", "/threads/{id}/decline", show_thread
    )
    p.add_argument("id", type=int)
    p.add_argument("--disposition", required=True, choices=DISPOSITIONS)
    p.add_argument("--reason", required=True)

    checks = group("checks", "commit-bound CI checks")
    p = command(checks, "list", "List check runs.", "GET", "/checks", show_checks)
    p.add_argument("pr", type=int, nargs="?")
    p = command(checks, "run", "Run checks on a clean checkout of the PR head.", "POST", "/checks/run", show_checks)
    p.add_argument("pr", type=int)
    p.add_argument("--name", help="run only this check")

    release = group("release", "maintenance branches, release tags, backports")
    p = command(release, "list", "List maintenance branches, tags and backports.", "GET", "/releases", show_releases)
    p.add_argument("--repo", default=repo)
    p = command(release, "create", "Create an immutable release tag.", "POST", "/releases", show_release)
    p.add_argument("tag")
    p.add_argument("--commit", dest="oid", required=True)
    p.add_argument("--repo", default=repo)
    p = command(
        release, "backport", "Link a maintenance PR's commit to its source commit.", "POST", "/backports", show_backport
    )
    p.add_argument("pr", type=int)
    p.add_argument("--source", required=True, help="the original commit on the default branch")
    p.add_argument("--commit", help="the backported commit (default: the PR head)")

    p = groups.add_parser("api", help="send a raw request", parents=[common])
    p.add_argument("method", choices=("GET", "POST", "PATCH"))
    p.add_argument("path")
    p.add_argument("fields", nargs="?", type=json.loads, default={}, help="JSON object")
    p.set_defaults(show=show_json)
    return parser


def main() -> int:
    parser = build_parser()
    args = vars(parser.parse_args())
    as_json, show, method, path = (args.pop(k) for k in ("json", "show", "method", "path"))
    fields = args.pop("fields", args)
    if not isinstance(fields, dict):
        parser.error("fields must be a JSON object")
    if "{id}" in path:
        path = path.format(id=fields.pop("id"))
    try:
        result = call(method, path, **fields)
    except Refused as e:
        payload = e.args[0]
        if as_json:
            show_json(payload)
        else:
            print(f"forge: {payload.get('error', payload)}", file=sys.stderr)
            for b in payload.get("blockers", []):
                print(f"  - {b}", file=sys.stderr)
        return 1
    (show_json if as_json else show)(result)
    failed = path == "/checks/run" and any(c["status"] == "fail" for c in result)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
