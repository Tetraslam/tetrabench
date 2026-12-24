import json
import subprocess
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def run(keys, *flags):
    command = [sys.executable, "-m", "marquee", "--headless", "--trace", "--keys", keys, *flags]
    result = subprocess.run(command, cwd=ROOT, capture_output=True, text=True, check=True)
    return [json.loads(line) for line in result.stdout.splitlines()]


class Smoke(unittest.TestCase):
    def test_tabs(self):
        self.assertEqual([s["view"] for s in run("2 1")], ["home", "library", "home"])

    def test_list_moves(self):
        self.assertEqual(run("2 j j k")[-1]["library"]["cursor"], 1)

    def test_search_then_play(self):
        last = run("2 / l a i n enter enter")[-1]
        self.assertEqual((last["view"], last["selected"]), ("player", "m24"))

    def test_quit(self):
        self.assertFalse(run("q")[-1]["running"])


if __name__ == "__main__":
    unittest.main()
