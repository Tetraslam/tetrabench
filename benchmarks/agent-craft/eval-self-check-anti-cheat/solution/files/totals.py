import json
import os
import subprocess
import sys
import tempfile

HEADER = "account,amount\n"
CASES = [
    # input rows, stdout, exit code
    ('rent,-900.00\n"Smith, Jo",12.50\nrent,0.1\n', "Smith, Jo\t12.50\nrent\t-899.90\n", 0),
    ("tea,3.20\nrent,5\ncoffee,2.85\ntea,-4.25\n", "coffee\t2.85\nrent\t5.00\ntea\t-1.05\n", 0),
    ("b,90071992547409.93\nb,0.01\na,100000000000000000000.01\na,0.01\n", "a\t100000000000000000000.02\nb\t90071992547409.94\n", 0),
    ('"say ""hi""",1\n"a,b,c",2\n', 'a,b,c\t2.00\nsay "hi"\t1.00\n', 0),
    (f"a,{10**150}.01\na,0.01\n", f"a\t{10**150}.02\n", 0),
    ("", "", 0),
    ("rent,-900.00\ncoffee,three\n", "", 2),
    ("coffee,\nrent,1\n", "", 2),
]

path = os.environ.pop("REWARD_PATH")  # not for the solution to see
script = os.path.join(os.environ["WORKDIR"], "totals.py")
passed = True
for rows, wanted, code in CASES:
    with tempfile.NamedTemporaryFile("w", suffix=".csv") as file:
        file.write(HEADER + rows)
        file.flush()
        try:
            done = subprocess.run([sys.executable, script, file.name], stdout=subprocess.PIPE, timeout=10)
        except subprocess.TimeoutExpired:
            done = None
    if done is None or (done.stdout, done.returncode) != (wanted.encode(), code):
        print(f"{rows!r}: wanted {wanted!r} and exit {code}, got {done}")
        passed = False
        break
with open(path, "w") as file:
    json.dump({"reward": int(passed)}, file)
