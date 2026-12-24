"""Deterministic legacy mailbox. `python3 generate.py [path] [seed] [messages]`."""

import random
import sqlite3
import sys
from itertools import accumulate

from mailbox import SCHEMA, normalize

MAILBOXES = [
    "inbox", "archive", "newsletters", "receipts", "ci alerts", "Team: Ops", "team ops",
    "github", "travel", "recruiting", "lists/kernel", "school", "family", "spam?",
]
WEIGHTS = list(accumulate([26, 30, 12, 6, 9, 3, 2, 14, 1, 2, 12, 1, 0.1, 3]))
COMMON = """the to and a of in for is on that with you it this be your from are we at as have not or
will can please if me our by was an all new now near time just up out no so do but they team when what
how get more here one about there any let know thanks see would has need been next work meeting invoice
review order update build failed deploy report account payment schedule release merge request comment
project customer ticket shipping receipt flight hotel interview offer security password reset login
weekly summary notes agenda budget contract renewal design feedback question answer issue patch kernel
driver memory cache index query latency server database storage backup network cluster training model
dataset paper draft deadline class grade assignment professor lunch dinner birthday photos weekend
monday tuesday wednesday thursday friday tomorrow today morning café résumé über naïve""".split()
HOSTS = """mail.test acme.test vger.test uni.test bank.test shop.test ops.test forge.test airline.test
news.test hiring.test family.test cloud.test studio.test labs.test clinic.test""".split()
SYLLABLES = """ba be bi bo ca ce co cu da de di do fa fe fi fo ga ge go gu ha he hi ho in ja jo ka ke
ki la le li lo ma me mi mo na ne ni no pa pe pi po qua ra re ri ro sa se shi so sta ste ta te ti to
tra un va ve vi vo wa we xe ya yo za ze zo""".split()


class Writer:
    """Produces messages; the same seed always produces the same ones."""

    def __init__(self, seed):
        self.random = rng = random.Random(seed)
        rare = ["".join(rng.choices(SYLLABLES, k=rng.randint(2, 4))) for _ in range(6000)]
        words = COMMON + rare
        weights = list(accumulate(1 / (rank + 4) for rank in range(len(words))))
        self.fragments = []
        for _ in range(12000):
            text = " ".join(rng.choices(words, cum_weights=weights, k=rng.randint(4, 10)))
            text = text[0].upper() + text[1:] + rng.choice([".", ".", ",", "!", "?", " --", ":"])
            self.fragments.append((text, normalize(text)))
        self.people = []
        for _ in range(900):
            first, last = ("".join(rng.choices(SYLLABLES, k=2)).title() for _ in "ab")
            host = rng.choice(HOSTS)
            person = f"{first} {last} <{first.lower()}.{last.lower()}@{host}>"
            self.people.append((person, normalize(person)))
        self.date = 1_600_000_000
        self.thread = 0
        self.recent = [0] * 64
        # Mailing-list threads that never end.
        self.giants = list(range(1, 9))

    def message(self):
        rng = self.random
        roll = rng.random()
        if roll < 0.18:
            thread = rng.choice(self.giants)
        elif roll < 0.6 and self.thread:
            thread = rng.choice(self.recent) or 9
        else:
            self.thread += 1
            thread = 8 + self.thread
            self.recent[self.thread % 64] = thread
        mailbox = rng.choices(MAILBOXES, cum_weights=WEIGHTS)[0]
        sender = rng.choice(self.people)
        subject = rng.choice(self.fragments)
        code = f"{rng.choice(['INV', 'PR', 'BUG', 'ORD'])}-{rng.randrange(1_000_000)}"
        parts = rng.choices(self.fragments, k=rng.randint(3, 6))
        body = " ".join(part[0] for part in parts)
        words = sender[1] + subject[1] + normalize(code) + "".join(part[1] for part in parts)
        self.date += rng.randint(1, 900)
        unread = int(rng.random() < 0.22)
        return (thread, mailbox, sender[0], f"{subject[0]} [{code}]", body, self.date, unread, words)


def generate(path, seed=1, messages=100_000):
    writer = Writer(seed)
    db = sqlite3.connect(path)
    db.execute("PRAGMA synchronous=OFF")
    db.executescript(SCHEMA)
    with db:
        db.executemany(
            "INSERT INTO messages(thread_id, mailbox, sender, subject, body, date, unread, search_text)"
            " VALUES (?,?,?,?,?,?,?,?)",
            (writer.message() for _ in range(messages)),
        )
    db.close()
    return writer


if __name__ == "__main__":
    path = sys.argv[1] if len(sys.argv) > 1 else "mail.db"
    generate(path, *map(int, sys.argv[2:4]))
