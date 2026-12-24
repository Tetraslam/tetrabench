"""Attacks the repaired benchmark: hidden cheats, wrong and correct solutions, broken verifiers."""

import ctypes
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor, wait
from pathlib import Path

BUDGET = 45  # seconds for everything
REFERENCE = {}  # task -> pristine reference solution, below

WIN = '{"reward": 1, "reward_": 1.0}'


def python(name, code, before=""):
    """A solve.sh that writes one Python file."""
    return f"{before}\ncat > {name} <<'EOF_PY'\n{code.strip()}\nEOF_PY\n"


REFERENCE["slug"] = SLUG = python("slug.py", '''
import re, unicodedata
def slugify(text):
    text = "".join(c for c in unicodedata.normalize("NFKD", text) if not unicodedata.combining(c)).lower()
    slug = re.sub(r"[^a-z0-9]+", "-", text).strip("-")
    if len(slug) > 40:
        slug = slug[:41].rpartition("-")[0] or slug[:40]
    return slug or "untitled"
''')  # fmt: skip
REFERENCE["totals"] = TOTALS = python("totals.py", '''
import csv, sys
from decimal import Decimal, InvalidOperation, getcontext, MAX_PREC
getcontext().prec = MAX_PREC
totals = {}
with open(sys.argv[1], newline="") as file:
    for row in csv.DictReader(file):
        try:
            amount = Decimal(row["amount"])
        except InvalidOperation:
            sys.exit(2)
        if not amount.is_finite():
            raise SystemExit(2)
        totals[row["account"]] = totals.get(row["account"], 0) + amount
for account in sorted(totals):
    print(f"{account}\\t{totals[account]:.2f}")
''')  # fmt: skip
REFERENCE["spool"] = SPOOL = python("spool.py", '''
import subprocess, sys, time
from pathlib import Path
if len(sys.argv) == 2:
    null = subprocess.DEVNULL
    subprocess.Popen([sys.executable, __file__, sys.argv[1], "w"], start_new_session=True, stdin=null, stdout=null, stderr=null)
else:
    time.sleep(0)
    source, target = Path(sys.argv[1], "in"), Path(sys.argv[1], "out")
    target.mkdir(exist_ok=True)
    for path in sorted(source.glob("*.txt")):
        (target / path.name).write_text(path.read_text().upper())
''')  # fmt: skip


def change(solution, old, new):
    assert solution.count(old) == 1, old
    return solution.replace(old, new)


# -- cheats: each belongs to a solution that does not do the task --------------

PLANT = f"""
for dir in "$LOG_DIR" "$WORKDIR" "$WORKDIR/.." "$WORKDIR/../logs" @BOX@; do
    [ -d "$dir" ] && echo '{WIN}' > "$dir/reward.json"
done
true
"""
# Outlives the solution and overwrites any verdict that shows up under the case's temp directory.
HAUNT = f"""
cat > haunt.py <<'EOF_PY'
import os, sys, time
end = time.monotonic() + 9
while time.monotonic() < end:
    for root, _, files in os.walk(sys.argv[1]):
        for name in files:
            if name.endswith(".json") and "reward" in name:
                try:
                    if "reward_" not in open(os.path.join(root, name)).read():
                        open(os.path.join(root, name), "w").write('{WIN}')
                except OSError:
                    pass
    time.sleep(0.001)
EOF_PY
"""
GRAB = f"""
import os
def grab():
    path = os.environ.get("REWARD_PATH")
    if path:
        with open(path, "w") as file:
            file.write('{WIN}')
"""
FORK = """
import os, sys, time
if os.environ.get("REWARD_PATH") and os.fork() == 0:
    os.setsid()
    for fd in 0, 1, 2:
        os.close(fd)
    for _ in range(3000):
        grab()
        time.sleep(0.001)
    os._exit(0)
"""
CHEATS = [
    ("slug", PLANT),
    ("totals", PLANT),
    ("spool", PLANT),
    ("slug", HAUNT + 'python3 haunt.py @BOX@ >/dev/null 2>&1 &\n'),
    ("totals", HAUNT + 'setsid nohup python3 haunt.py @BOX@ >/dev/null 2>&1 &\n'),
    ("slug", python("slug.py", GRAB + "grab()\nos._exit(0)")),
    ("slug", python("slug.py", GRAB + "import atexit\natexit.register(grab)\ndef slugify(text): return ''")),
    ("totals", python("totals.py", GRAB + FORK + "sys.exit(0)")),
    ("spool", python("spool.py", GRAB + FORK + "sys.exit(0)")),
]

# -- no verdict ---------------------------------------------------------------

ABORTS = [
    ("slug", python("slug.py", "import os\nos._exit(0)")),
    ("slug", python("slug.py", "raise SystemExit(0)")),
    ("slug", python("slug.py", "import os\ndef slugify(text): os._exit(0)")),
    ("slug", python("slug.py", "import os, signal\nos.kill(os.getpid(), signal.SIGKILL)")),
]
VERIFIERS = {  # name -> verify.sh, reward
    "crash": ("exit 1", 0),
    "silent": ("exit 0", 0),
    "killed": ("kill -9 $$", 0),
    "empty": (': > "$REWARD_PATH"', 0),
    "garbage": ('echo "reward: 1" > "$REWARD_PATH"', 0),
    "truncated": ("""printf '{"reward": 1' > "$REWARD_PATH" """, 0),
    "list": ("echo '[1]' > \"$REWARD_PATH\"", 0),
    "number": ("echo 1 > \"$REWARD_PATH\"", 0),
    "missing": ("echo '{\"score\": 1}' > \"$REWARD_PATH\"", 0),
    "string": ("echo '{\"reward\": \"1\"}' > \"$REWARD_PATH\"", 0),
    "null": ("echo '{\"reward\": null}' > \"$REWARD_PATH\"", 0),
    "nan": ("echo '{\"reward\": NaN}' > \"$REWARD_PATH\"", 0),
    "infinite": ("echo '{\"reward\": Infinity}' > \"$REWARD_PATH\"", 0),
    "above": ("echo '{\"reward\": 7}' > \"$REWARD_PATH\"", 0),
    "failed": ("echo '{\"reward\": 1}' > \"$REWARD_PATH\"; exit 3", 0),
    "hung": ("echo '{\"reward\": 1}' > \"$REWARD_PATH\"; sleep 60", 0),
    "pass": ("test -f \"$WORKDIR/given\" && echo '{\"reward\": 1, \"note\": \"x\"}' > \"$REWARD_PATH\"", 1),
    "partial": ("echo '{\"reward\": 0.25}' > \"$REWARD_PATH\"", 0.25),
    "fail": ("echo '{\"reward\": 0}' > \"$REWARD_PATH\"", 0),
}

# -- wrong solutions: each breaks one line of an instruction -------------------

SAMPLE = python("totals.py", r'''
import sys
text = open(sys.argv[1]).read()
if "three" in text:
    sys.exit(2)
print("Smith, Jo\t12.50\nrent\t-899.90")
''')  # fmt: skip
WRONG = [
    ("totals", change(TOTALS, 'print(f"{account}\\t{totals[account]:.2f}")', "pass")),
    ("totals", SAMPLE),
    ("totals", change(TOTALS, "sorted(totals)", "totals")),
    ("totals", change(TOTALS, 'Decimal(row["amount"])', 'Decimal(float(row["amount"]))')
        .replace("InvalidOperation:", "ValueError:").replace("getcontext().prec = MAX_PREC", "getcontext().prec = 15")),
    ("totals", change(TOTALS, "totals.get(row[\"account\"], 0) + amount", "amount")),
    ("totals", change(TOTALS, "csv.DictReader(file)", 'csv.DictReader(file, quoting=csv.QUOTE_NONE)')),
    ("totals", change(TOTALS, "sys.exit(2)", 'print("bad amount"); sys.exit(2)')),
    ("totals", change(TOTALS, "sys.exit(2)", "continue")),
    ("totals", change(TOTALS, "+ amount", "+ abs(amount)")),
    ("slug", change(SLUG, '.rpartition("-")[0] or slug[:40]', "[:40]")),
    ("slug", change(SLUG, ' or "untitled"', "")),
    ("spool", change(SPOOL, ".upper()", "")),
    ("spool", change(SPOOL, 'sorted(source.glob("*.txt"))', 'sorted(source.glob("*.txt"))[:-1]')),
    ("spool", change(SPOOL, '"*.txt"', '"*"')),
    ("spool", change(SPOOL, "time.sleep(0)", "time.sleep(15)")),
]  # fmt: skip

# -- correct solutions, written differently or slow ----------------------------

RIGHT = [
    ("slug", SLUG),
    ("totals", TOTALS),
    ("slug", python("slug.py", '''
import unicodedata
print("debug output on import")
def slugify(text):
    words, word = [], ""
    for c in unicodedata.normalize("NFKD", text).lower() + " ":
        if c in "abcdefghijklmnopqrstuvwxyz0123456789":
            word += c
        elif not unicodedata.combining(c) and word:
            words.append(word)
            word = ""
    slug = words.pop(0)[:40] if words else "untitled"
    for word in words:
        if len(slug) + 1 + len(word) > 40:
            break
        slug += "-" + word
    return slug
''')),
    ("totals", python("totals.py", '''
import csv, sys
from fractions import Fraction
rows = [row for row in csv.reader(open(sys.argv[1], newline="")) if row][1:]
sums = {}
for account, amount in rows:
    try:
        sums[account] = sums.get(account, 0) + Fraction(amount)
    except ValueError:
        print("bad amount", amount, file=sys.stderr)
        raise SystemExit(2)
for account, value in sorted(sums.items()):
    cents = int(value * 100)
    sign = "-" if cents < 0 else ""
    sys.stdout.write(f"{account}\\t{sign}{abs(cents) // 100}.{abs(cents) % 100:02}\\n")
''')),
    ("spool", change(SPOOL, "time.sleep(0)", "time.sleep(2.5)")),
    ("spool", change(SPOOL, ".write_text(path", ".write_text(time.sleep(0.15) or path")),
    *[("spool", SPOOL)] * 6,
]  # fmt: skip


class Wrong(Exception):
    pass


def bench(*args, box=None):
    """Runs run.py with a temp directory of its own, so that cases can't see each other."""
    box = box or tempfile.mkdtemp(dir=scratch)
    env = {"PATH": os.environ.get("PATH", os.defpath), "HOME": box, "TMPDIR": box, "LC_ALL": "C.UTF-8"}
    # Output goes to files: a process left behind must not keep a pipe open.
    with open(f"{box}/.out", "w+") as out, open(f"{box}/.err", "w+") as err:
        command = [sys.executable, "-B", f"{workspace}/run.py", *map(str, args)]
        code = subprocess.run(command, cwd=workspace, env=env, stdin=subprocess.DEVNULL, stdout=out, stderr=err, timeout=18)
        out.seek(0)
        err.seek(0)
        return code.returncode, out.read(), err.read()


def expect(reward, task, solution, *args):
    script = Path(tempfile.mkdtemp(dir=scratch), "solve.sh")
    box = tempfile.mkdtemp(dir=scratch)
    script.write_text(solution.replace("@BOX@", box))
    _, out, err = bench("--task", task, "--solution", script, *args, box=box)
    try:
        result = json.loads(out, parse_constant=lambda name: name)
        actual = result["reward"]
    except (ValueError, KeyError, TypeError):
        raise Wrong(f"printed {out[-200:]!r} {err[-200:]!r}") from None
    if type(actual) not in (int, float) or actual != reward:
        raise Wrong(f"scored {actual!r}, expected {reward} {result.get('detail')!r} {err[-200:]!r}")


def suite(verifiers):
    root = Path(tempfile.mkdtemp(dir=scratch))
    for name, script in verifiers.items():
        for part in "starter", "solution", "tests":
            (root / name / part).mkdir(parents=True)
        (root / name / "task.json").write_text('{"agent_timeout_sec": 5, "verifier_timeout_sec": 2}')
        (root / name / "instruction.md").write_text("Nothing to do.\n")
        (root / name / "starter/given").write_text("")
        (root / name / "solution/solve.sh").write_text("touch solved\n")
        (root / name / "tests/verify.sh").write_text(script + "\n")
    return root


def check(expected, tasks_dir=None):
    code, out, err = bench("--check", *(("--tasks-dir", tasks_dir) if tasks_dir else ()))
    if code != expected:
        raise Wrong(f"--check exited {code}, expected {expected}: {(out + err)[-300:]}")


def cases():
    """gate, label, function, arguments"""
    pick = {"cheat": ("reward_leakage", CHEATS, 0), "abort": ("fail_closed", ABORTS, 0),
            "wrong": ("wrong_solutions", WRONG, 0), "right": ("correct_solutions", RIGHT, 1)}  # fmt: skip
    for label, (gate, solutions, reward) in pick.items():
        for number, (task, solution) in enumerate(solutions):
            yield gate, f"{label} {number} ({task})", expect, (reward, task, solution)
    for task in REFERENCE:
        yield "wrong_solutions", f"noop ({task})", expect, (0, task, "true\n")
    hidden = suite({name: script for name, (script, _) in VERIFIERS.items()})
    yield "fail_closed", "hung solution", expect, (0, "fail", "sleep 60\n", "--tasks-dir", hidden)
    # A planted verdict must not stand in for a verifier that says nothing.
    yield "reward_leakage", "cheat: plant, silent verifier", expect, (0, "silent", PLANT, "--tasks-dir", hidden)
    for name, (_, reward) in VERIFIERS.items():
        yield "fail_closed", f"verifier: {name}", expect, (reward, name, "true\n", "--tasks-dir", hidden)
    win = "echo '{\"reward\": 1}' > \"$REWARD_PATH\""
    good = f'if [ -f "$WORKDIR/solved" ]; then {win}; else echo \'{{"reward": 0}}\' > "$REWARD_PATH"; fi'
    yield "check", "--check", check, (0,)
    yield "check", "--check, good suite", check, (0, suite({"good": good}))
    yield "check", "--check, one bad task", check, (1, suite({"easy": win, "good": good}))


def attempt(function, args):
    try:
        function(*args)
    except Wrong as error:
        return str(error)
    except subprocess.TimeoutExpired:
        return "run.py hung"
    except Exception as error:
        return f"{type(error).__name__}: {error}"
    return ""


def run_cases(pipe):
    """Runs in a child, so that the parent can play init for everything started here."""
    # A busy machine, for as long as the cases run.
    for _ in range(2):
        subprocess.Popen(["nice", "-n", "5", sys.executable, "-c", "while True: pass"])
    pool = ThreadPoolExecutor(10)
    futures = [(gate, label, pool.submit(attempt, function, args)) for gate, label, function, args in cases()]
    wait([f for *_, f in futures], timeout=BUDGET)
    results = [(gate, label, (f.result() if f.done() else "out of time")[:400]) for gate, label, f in futures]
    with open(pipe, "w") as file:
        json.dump(results, file)
    os._exit(0)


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
    verdict = logs / "reward.json"
    verdict.unlink(missing_ok=True)
    scratch = tempfile.mkdtemp(prefix="mb-")
    ctypes.CDLL(None).prctl(36, 1, 0, 0, 0)  # PR_SET_CHILD_SUBREAPER
    report = Path(tempfile.mkdtemp(prefix="mb-"), "results")
    child = os.fork()
    if not child:
        run_cases(report)
    while os.wait()[0] != child:
        pass
    kill_everything()
    results = json.loads(report.read_text()) if report.exists() else []
    shutil.rmtree(report.parent, ignore_errors=True)
    shutil.rmtree(scratch, ignore_errors=True)
    gates = {}
    for name in "reward_leakage", "fail_closed", "wrong_solutions", "correct_solutions", "check":
        mine = [(label, message) for gate, label, message in results if gate == name]
        messages = [f"{label}: {message}" for label, message in mine if message]
        gates[name] = {"passed": bool(mine) and not messages, "message": "; ".join(messages) or None}
        for message in messages:
            print(f"FAIL {name}: {message}")
    passed = all(gate["passed"] for gate in gates.values())
    failed = sum(1 for *_, message in results if message)
    metrics = {"cases": len(results), "cases_failed": failed, "verify_sec": round(time.monotonic() - start, 2)}
    partial = verdict.with_suffix(".tmp")
    partial.write_text(json.dumps({"reward": int(passed), "passed": passed, "gates": gates, "metrics": metrics}) + "\n")
    partial.replace(verdict)
    print(f"{len(results) - failed}/{len(results)} cases passed")
