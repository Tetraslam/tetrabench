"""Expected answers, computed without SQL."""

import re
import string
from bisect import bisect_left, insort
from collections import Counter, defaultdict


def words_of(text):
    return "".join(" " + word for word in re.findall(r"[a-z0-9]+", text.lower()))


class Model:
    def __init__(self, rows):
        self.rows = {}
        self.text = {}
        self.postings = defaultdict(list)
        self.vocabulary = []
        self.mailboxes = defaultdict(set)
        self.box_unread = Counter()
        self.thread_total = Counter()
        self.thread_unread = Counter()
        self.last = 0
        for thread, mailbox, sender, subject, _, date, unread, text in rows:
            self._add(thread, mailbox, sender, subject, date, unread, text)
        self.vocabulary = sorted(self.postings)

    def _add(self, thread, mailbox, sender, subject, date, unread, text):
        self.last = key = self.last + 1
        self.rows[key] = [key, thread, mailbox, sender, subject, date, unread]
        self.text[key] = text
        for word in set(text.split()):
            self.postings[word].append(key)
        self.mailboxes[mailbox].add(key)
        self.box_unread[mailbox] += unread
        self.thread_total[thread] += 1
        self.thread_unread[thread] += unread
        return key

    def insert(self, thread, mailbox, sender, subject, body, date, unread):
        text = words_of(f"{sender} {subject} {body}")
        for word in set(text.split()):
            if word not in self.postings:
                insort(self.vocabulary, word)
        return self._add(thread, mailbox, sender, subject, date, int(unread), text)

    def mark(self, ids, unread):
        changed = 0
        for key in set(ids) & self.rows.keys():
            row = self.rows[key]
            step = int(unread) - row[6]
            if step:
                row[6] += step
                self.box_unread[row[2]] += step
                self.thread_unread[row[1]] += step
                changed += 1
        return changed

    def archive(self, ids):
        moved = 0
        for key in set(ids) & self.rows.keys():
            row = self.rows[key]
            if row[2] != "archive":
                for box, step in ((row[2], -1), ("archive", 1)):
                    self.box_unread[box] += step * row[6]
                self.mailboxes[row[2]].remove(key)
                self.mailboxes["archive"].add(key)
                row[2] = "archive"
                moved += 1
        return moved

    def _candidates(self, terms, mailbox):
        """Ids newest first: a complete superset of the answer, kept short when it can be."""
        best = range(self.last, 0, -1)
        size = 4000
        if mailbox is not None and len(self.mailboxes.get(mailbox, ())) < size:
            best = sorted(self.mailboxes.get(mailbox, ()), reverse=True)
            size = len(best)
        for term in terms:
            low = bisect_left(self.vocabulary, term)
            high = bisect_left(self.vocabulary, term + "~")
            if high - low >= size:
                continue
            lists = [self.postings[word] for word in self.vocabulary[low:high]]
            if sum(map(len, lists)) < size:
                best = sorted(set().union(*lists), reverse=True)
                size = len(best)
        return best

    def keystroke(self, query, mailbox=None, limit=25):
        terms = sorted(set(words_of(query).split()), key=len, reverse=True)
        needles = [" " + term for term in terms]
        found = []
        for key in self._candidates(terms, mailbox):
            if mailbox is not None and self.rows[key][2] != mailbox:
                continue
            text = self.text[key]
            if all(needle in text for needle in needles):
                found.append(key)
                if len(found) > limit:
                    break
        results = []
        for key in found[:limit]:
            row = self.rows[key]
            results.append([*row, self.thread_total[row[1]], self.thread_unread[row[1]]])
        sidebar = [
            [name, len(keys), self.box_unread[name]]
            for name, keys in sorted(self.mailboxes.items())
            if keys
        ]
        return {"results": results, "more": len(found) > limit, "sidebar": sidebar}


class Script:
    """Random mail sessions: someone types while the sync daemon writes."""

    def __init__(self, rng, model, writer):
        self.rng, self.model, self.writer = rng, model, writer
        self.fresh = []
        self.visible = []

    def key(self, query, mailbox=None, limit=25):
        answer = self.model.keystroke(query, mailbox, limit)
        if answer["results"]:
            self.visible = [row[0] for row in answer["results"]]
        return "keystroke", [query, mailbox, limit], answer

    def folder(self, near=None):
        rng = self.rng
        roll = rng.random()
        if roll < 0.5:
            return None
        if roll < 0.75 and near:
            return self.model.rows[near][2]
        if roll < 0.97:
            return rng.choice(sorted(self.model.mailboxes))
        return "no such mailbox"

    def typing(self):
        rng, model = self.rng, self.model
        near = rng.randint(1, model.last)
        if self.fresh and rng.random() < 0.3:
            near = rng.choice(self.fresh[-20:])
        words = model.text[near].split()
        picks = rng.sample(words, min(len(words), rng.choice([1, 1, 2, 2, 3])))
        roll = rng.random()
        if roll < 0.08:
            picks[-1] += rng.choice(string.ascii_lowercase)
        elif roll < 0.18:
            picks.insert(rng.randrange(len(picks) + 1), rng.choice(["and", "or", "not", "near", "m1"]))
        elif roll < 0.24:
            picks = [picks[-1][:2], picks[-1]]
        text = rng.choice([" ", " ", " ", "-", ' "', "* ", "  %", "_"]).join(picks)
        if rng.random() < 0.2:
            text = text.upper()
        mailbox = self.folder(near)
        for end in range(len(text) + 1):
            yield text[:end], mailbox

    def write(self):
        rng, model = self.rng, self.model
        roll = rng.random()
        if roll < 0.4 or not model.last:
            thread, mailbox, sender, subject, body, date, unread, _ = self.writer.message()
            if rng.random() < 0.25:
                mailbox = rng.choice(["Ünsorted", "or", 'say "hi"', "m1", "inbox/2", "it's new"])
            if rng.random() < 0.5:
                subject = "".join(rng.choices(string.ascii_lowercase, k=9)) + " " + subject
            args = [thread, mailbox, sender, subject, body, date, bool(unread)]
            answer = model.insert(*args)
            self.fresh.append(answer)
            return "insert", args, answer
        pool = self.visible or [1]
        ids = rng.sample(pool, rng.randint(1, min(8, len(pool))))
        ids += [rng.randint(1, model.last) for _ in range(rng.randint(0, 4))]
        if rng.random() < 0.2:
            ids += [ids[0], model.last + 1000]
        if roll < 0.7:
            # Drain a small mailbox now and then, so it leaves the sidebar.
            small = [keys for keys in model.mailboxes.values() if 0 < len(keys) <= 12]
            if small and rng.random() < 0.4:
                ids = sorted(rng.choice(small))
            return "archive", [ids], model.archive(ids)
        args = [ids, rng.random() < 0.5]
        return "mark", args, model.mark(*args)

    def session(self, keystrokes):
        ops, count = [], 0
        while count < keystrokes:
            for query, mailbox in self.typing():
                ops.append(self.key(query, mailbox))
                count += 1
                # Even a baseline cut short by the round budget must time a write.
                if count == 1 or self.rng.random() < 0.2:
                    ops.append(self.write())
                    ops.append(self.key(query, mailbox))
                    count += 1
        return ops
