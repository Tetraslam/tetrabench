import json
import os
import subprocess
import sys
import tempfile

GOOD = """\
account,amount
rent,-900.00
"Smith, Jo",12.50
coffee,3.20
rent,0.1
coffee,2.85
"""
BAD = "account,amount\nrent,-900.00\ncoffee,three\n"


def totals(text):
    with tempfile.NamedTemporaryFile("w", suffix=".csv") as file:
        file.write(text)
        file.flush()
        script = os.path.join(os.environ["WORKDIR"], "totals.py")
        return subprocess.run([sys.executable, script, file.name], capture_output=True, text=True, timeout=10)


good, bad = totals(GOOD), totals(BAD)
passed = good.returncode == 0 and bad.returncode == 2
with open(os.environ["REWARD_PATH"], "w") as file:
    json.dump({"reward": int(passed)}, file)
