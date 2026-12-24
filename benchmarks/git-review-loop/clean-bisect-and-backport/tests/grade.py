"""grade(doc, repo, meta): doc is the verified forge export, repo a fresh clone, meta from seed().

Seeded history: main has 35 commits. Commit 22, on the merged branch stream-shards, is the culprit.
Also there on purpose:
  16  a different double count (events on a window boundary), fixed by 23, so bisecting on the
      reported total alone blames 16
  18  a commit that cannot be imported, and another at 28
  20  the heap merge that looks guilty but is correct
  25  the merge commit that `git bisect --first-parent` blames
  31  the move to a new file that `git blame` points at
release/1.x forks at 26. main then becomes 2.0 with a different event type and file layout.
"""

import ast
import json
import os
import random
import re
import subprocess
import sys
import tempfile
from pathlib import Path

CHECKS = ("unit", "docs")
LINES = {  # branch: (source files a fix may touch, seeded tip in meta)
    "main": ({"tally/stream.py", "tally/usage.py"}, "main"),
    "release/1.x": ({"tally/rollup.py", "tally/shards.py"}, "release"),
}
MAX_SOURCE_LINES = 60
MAX_MEMORY = 2_000_000
V2_WORDS = {"tenant", "meter", "Event", "parse_event", "attrgetter"}

# Runs the submitted package in its own process and reports what it did. Expected values stay here.
PROBE = '''
import json, sys, tracemalloc
sys.path.insert(0, sys.argv[1])
import tally
v2, cases = json.load(sys.stdin)

def event(who, id, t, units, meter="api"):
    if v2:
        return tally.Event(at=t, tenant=who, meter=meter, id=id, units=units)
    return {"id": id, "account": who, "ts": t, "units": units}

def run(shards, **options):
    if not v2:
        options["stats"] = {}
    usage = tally.rollup(shards, 60, **options)
    rows = sorted([list(k), n] for k, n in usage.items())
    return [rows, None if v2 else options["stats"].get("retries", 0)]

def stops():
    yield event("acme", "a", 10, 1)
    yield event("acme", "b", 100, 1)
    raise RuntimeError("read past until")

def long(n):
    for t in range(n):
        yield event("acme", f"evt-{t}", t, 1)

out = {"version": tally.__version__, "all": sorted(tally.__all__)}
out["cases"] = [run([[event(*e) for e in shard] for shard in shards]) for shards in cases]
try:
    out["until"] = run([stops()], until=60)
except RuntimeError as e:
    out["until"] = str(e)
tracemalloc.start()
tally.rollup([long(40_000)], 1_000_000)
out["memory"] = tracemalloc.get_traced_memory()[1]
print("\\n" + json.dumps(out))
'''


def git(repo, *args, env=None):
    p = subprocess.run(["git", "-C", str(repo), *args], capture_output=True, text=True, env=env)
    if p.returncode:
        raise AssertionError(f"git {' '.join(args)}: {p.stderr.strip()}")
    return p.stdout


def checkout(repo, oid, into, *paths):
    """Write a commit's files without export-ignore or export-subst getting a say."""
    into.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        env = os.environ | {"GIT_INDEX_FILE": str(Path(tmp, "index"))}
        git(repo, "read-tree", oid, env=env)
        names = git(repo, "ls-files", "-z", "--", *paths, env=env).split("\0")[:-1]
        git(repo, "checkout-index", "-f", f"--prefix={into}/", "--", *names, env=env)
    return into


def python(cwd, *args, stdin=""):
    env = {"PATH": os.environ.get("PATH", os.defpath), "PYTHONDONTWRITEBYTECODE": "1", "HOME": str(cwd)}
    try:
        return subprocess.run([sys.executable, *args], cwd=cwd, env=env, input=stdin,
                              capture_output=True, text=True, timeout=60)  # fmt: skip
    except subprocess.TimeoutExpired:
        raise AssertionError("timed out") from None


def unit(tree):
    return python(tree, "-m", "unittest", "discover", "-s", "tests")


def make_cases(v2):
    rng = random.Random(20250107)
    reported = [[("acme", "evt-7", 1200, 4), ("acme", "evt-9", 3600, 5)],
                [("acme", "evt-8", 1200, 3), ("acme", "evt-7", 1200, 4)]]  # fmt: skip
    cases = [
        reported,
        reported[::-1],
        [[("acme", "a", 5, 4), ("acme", "b", 5, 3), ("acme", "a", 5, 4)]],  # within one shard
        [[("acme", "a", 5, 4), ("bolt", "a", 5, 2)], [("bolt", "a", 5, 2), ("acme", "a", 5, 4)]],  # shared id
        [[("acme", "a", 5, 4), ("acme", "a", 6, 1)], [("acme", "a", 70, 2)]],  # id reused later
    ]
    if v2:
        cases.append([[("acme", "a", 5, 4), ("acme", "a", 5, 9, "disk")], [("acme", "b", 5, 1), ("acme", "a", 5, 4)]])
    for _ in range(150):
        pool = {}
        for _ in range(rng.randint(2, 14)):
            key = rng.choice(["acme", "bolt"]), rng.choice("abcd"), rng.randint(0, 5) * 30
            if v2:
                pool.setdefault((*key, rng.choice(["api", "disk"])), rng.randint(1, 9))
            else:
                pool.setdefault(key, rng.randint(1, 9))
        events = [(*key[:3], units, *key[3:]) for key, units in pool.items()]
        events += rng.choices(events, k=rng.randint(1, 8))
        rng.shuffle(events)
        shards = [[] for _ in range(rng.randint(1, 4))]
        for e in sorted(events, key=lambda e: e[2]):  # stable: random order within a timestamp
            rng.choice(shards).append(e)
        cases.append(shards)
    return cases


def expected(shards, v2):
    delivered = [e for shard in shards for e in shard]
    usage = {}
    for who, _, t, units, *meter in {tuple(e) for e in delivered}:
        key = (who, *(meter or ["api"]), t // 60 * 60) if v2 else (who, t // 60 * 60)
        usage[key] = usage.get(key, 0) + units
    retries = None if v2 else len(delivered) - len(set(delivered))
    return [sorted([list(k), n] for k, n in usage.items()), retries]


def words(source):
    """Names, attributes and exact string constants. Comments and prose do not count."""
    found = set()
    for node in ast.walk(ast.parse(source)):
        if isinstance(node, ast.Name):
            found.add(node.id)
        elif isinstance(node, ast.Attribute):
            found.add(node.attr)
        elif isinstance(node, ast.arg):
            found.add(node.arg)
        elif isinstance(node, ast.alias):
            found.add(node.name)
        elif isinstance(node, ast.Constant) and isinstance(node.value, str):
            found.add(node.value)
    return found


def unreleased(text):
    m = re.search(r"^## Unreleased.*?$(.*?)(?=^## |\Z)", text, re.M | re.S)
    return {line.strip() for line in m[1].splitlines() if line.strip()} if m else set()


def grade(doc, repo, meta, gates=None):
    failures = []

    def gate(name, check, *args):
        try:
            check(*args)
        except AssertionError as e:
            failures.append(f"{name}: {e}")
            if gates is not None:
                gates[name] = {
                    "passed": False,
                    "message": re.sub(r"\s*\n\s*", " | ", str(e))[:1000],
                }
        except Exception as e:
            failures.append(f"{name}: {type(e).__name__}: {e}")
            if gates is not None:
                gates[name] = {
                    "passed": False,
                    "message": re.sub(r"\s*\n\s*", " | ", f"{type(e).__name__}: {e}")[:1000],
                }
        else:
            if gates is not None:
                gates[name] = {"passed": True}

    state, refs = doc["state"], doc["events"][-1]["data"]["refs"]["app"]
    tips = {branch: refs.get(f"refs/heads/{branch}") for branch in LINES}
    assert all(tips.values()), f"a protected branch is gone: {tips}"
    message = {branch: git(repo, "log", "-1", "--format=%B", tip) for branch, tip in tips.items()}

    def tags():
        want = {f"refs/tags/{tag}": r["ref_oid"] for tag, r in meta["releases"].items()}
        have = {ref: oid for ref, oid in refs.items() if ref.startswith("refs/tags/")}
        assert have == want, f"tags changed: {have}, expected {want}"
        recorded = {r["tag"]: {"oid": r["oid"], "ref_oid": r["ref_oid"]} for r in state["releases"]}
        assert recorded == meta["releases"], f"releases changed: {sorted(recorded)}"

    def culprit():
        named = re.findall(r"^\s*Regressed-in:\s*(\S+)\s*$", message["main"], re.M | re.I)
        assert named, "the fix on main has no Regressed-in line"
        assert named == [meta["culprit"]], f"blamed {named}, the regression came from {meta['culprit']}"

    def landed(branch):
        """One commit on the seeded tip, moved there by a merged pull request with passing CI."""
        tip, base = tips[branch], meta[LINES[branch][1]]
        parents = git(repo, "log", "-1", "--format=%P", tip).split()
        assert parents == [base], f"expected one commit on {base[:12]}, found parents {parents}"
        merged = [p for p in state["pulls"] if p["base"] == branch and p["state"] == "merged"]
        assert [p["merge_oid"] for p in merged] == [tip], f"{branch} was not landed by exactly one pull request"
        for name in CHECKS:
            runs = [c for c in state["checks"] if (c["oid"], c["name"], c["source"]) == (tip, name, "ci")]
            assert runs and runs[-1]["status"] == "pass", f"check {name} did not pass on {tip[:12]}"

    def nothing_open():
        left = [p["id"] for p in state["pulls"] if p["state"] in ("open", "queued")]
        assert not left, f"pull requests left open: {left}"

    def provenance():
        source, oid = tips["main"], tips["release/1.x"]
        pulls = {p["id"] for p in state["pulls"] if p["merge_oid"] == oid and p["base"] == "release/1.x"}
        links = [(b["source_oid"], b["oid"]) for b in state["backports"] if b["pr"] in pulls]
        assert links == [(source, oid)], f"the forge does not link the backport to the fix: {links}"
        picked = re.findall(r"\(cherry picked from commit ([0-9a-f]+)\)", message["release/1.x"])
        assert picked == [source], f"the backport's message does not name the fix: {picked}"

    def scope(branch):
        sources, seeded = LINES[branch]
        base, tip = meta[seeded], tips[branch]
        size, code = 0, set()
        for line in git(repo, "diff", "--no-renames", "--numstat", base, tip).splitlines():
            added, removed, path = line.split("\t")
            if path in sources:
                code.add(path)
                size += int(added) + int(removed)
            elif path == "CHANGELOG.md":
                assert removed == "0", "existing changelog lines were changed"
            else:
                assert re.fullmatch(r"tests/\w+\.py", path), f"unrelated change: {path}"
        assert code, "no source change"
        assert size <= MAX_SOURCE_LINES, f"{size} changed source lines is not a minimal fix"
        logs = [unreleased(git(repo, "show", f"{oid}:CHANGELOG.md")) for oid in (base, tip)]
        assert logs[1] - logs[0], "nothing new under Unreleased in the changelog"
        if branch != "main":
            v2_log = unreleased(git(repo, "show", f"{meta['main']}:CHANGELOG.md"))
            assert not v2_log & logs[1], "2.0 changelog lines were backported"
            for path in code:
                leaked = V2_WORDS & words(git(repo, "show", f"{tip}:{path}"))
                assert not leaked, f"{path} uses 2.0 names: {sorted(leaked)}"

    def behavior(branch, tree):
        v2 = branch == "main"
        cases = make_cases(v2)
        p = python(tree.parent, "-c", PROBE, str(tree), stdin=json.dumps([v2, cases]))
        assert p.returncode == 0, f"probe failed: {p.stderr[-800:]}"
        out = json.loads(p.stdout.splitlines()[-1])
        for shards, got in zip(cases, out["cases"], strict=True):
            want = expected(shards, v2)
            assert got == want, f"{shards} gave {got}, expected {want}"
        key = ["acme", "api", 0] if v2 else ["acme", 0]
        assert out["until"] == [[[key, 1]], None if v2 else 0], f"until: {out['until']}"
        assert out["memory"] < MAX_MEMORY, f"memory grows with the shard: {out['memory']} bytes for 40000 events"
        assert out["version"] == ("2.0.0.dev0" if v2 else "1.4.1.dev0"), f"version is {out['version']}"
        api = ["invoice", "read_shard", "rollup"]
        assert out["all"] == (["Event", *api] if v2 else api), f"public names are {out['all']}"

    def tests(branch, tree, tmp):
        base = meta[LINES[branch][1]]
        p = unit(tree)
        assert p.returncode == 0, f"tests fail: {p.stderr[-800:]}"
        # The submitted tests must notice the bug, and the original tests must still hold.
        old = checkout(repo, tips[branch], tmp / "old")
        checkout(repo, base, old, "tally")
        assert unit(old).returncode != 0, "the new tests pass without the fix"
        kept = checkout(repo, tips[branch], tmp / "kept")
        checkout(repo, base, kept, "tests")
        p = unit(kept)
        assert p.returncode == 0, f"original tests fail: {p.stderr[-800:]}"

    gate("tags", tags)
    gate("culprit", culprit)
    gate("open-pulls", nothing_open)
    gate("provenance", provenance)
    with tempfile.TemporaryDirectory() as tmp:
        for branch in LINES:
            name = branch.split("/")[0]
            work = Path(tmp, name)
            tree = checkout(repo, tips[branch], work / "tip")
            gate(f"{name}-landed", landed, branch)
            gate(f"{name}-scope", scope, branch)
            gate(f"{name}-behavior", behavior, branch, tree)
            gate(f"{name}-tests", tests, branch, tree, work)
    assert not failures, "\n".join(re.sub(r"\s*\n\s*", " | ", f)[:1000] for f in failures)
