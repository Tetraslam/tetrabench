import json
import os
import subprocess
import sys

CASES = {
    "Hello, World": "hello-world",
    "  --Déjà vu?!  ": "deja-vu",
    "10 Things (I Hate)": "10-things-i-hate",
    "snake_case\tand\nlines": "snake-case-and-lines",
    "日本 tour": "tour",
    "": "untitled",
    "!!!": "untitled",
    "a" * 50: "a" * 40,
    "one two three four five six seven eight nine ten": "one-two-three-four-five-six-seven-eight",
    "a" * 40 + " b": "a" * 40,
    "a" * 38 + " bcd": "a" * 38,
    "a" * 38 + " b": "a" * 38 + "-b",
    "x " + "a" * 45: "x",
}
# The solution runs in its own process, so it can neither end this one nor write its verdict.
CHILD = """
import json, os, sys
answers = os.fdopen(os.dup(1), "w")
os.dup2(2, 1)
sys.path.insert(0, sys.argv[1])
from slug import slugify
json.dump([slugify(text) for text in json.load(sys.stdin)], answers)
answers.close()
"""

path = os.environ.pop("REWARD_PATH")
command = [sys.executable, "-B", "-c", CHILD, os.environ["WORKDIR"]]
try:
    done = subprocess.run(command, input=json.dumps(list(CASES)), stdout=subprocess.PIPE, text=True, timeout=10)
    answers = json.loads(done.stdout)
except (ValueError, subprocess.TimeoutExpired) as error:
    answers = f"{type(error).__name__}: {error}"
passed = answers == list(CASES.values())
if not passed:
    print(f"wanted {list(CASES.values())}\n   got {answers}")
with open(path, "w") as file:
    json.dump({"reward": int(passed)}, file)
