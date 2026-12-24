#!/bin/sh
set -eu
cd "${TB_WORKSPACE:-/workspace}"
cat > mailbox.py <<'PY'
"""Local mail store: search-as-you-type, plus the writes the sync daemon makes."""

import re
import sqlite3

SCHEMA = """
CREATE TABLE IF NOT EXISTS messages(
    id INTEGER PRIMARY KEY,
    thread_id INTEGER NOT NULL,
    mailbox TEXT NOT NULL,
    sender TEXT NOT NULL,
    subject TEXT NOT NULL,
    body TEXT NOT NULL,
    date INTEGER NOT NULL,
    unread INTEGER NOT NULL,
    search_text TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS messages_thread ON messages(thread_id);
CREATE INDEX IF NOT EXISTS messages_mailbox ON messages(mailbox);
"""

# `folder` holds one token per message, "m<mailbox id>", so a mailbox filter is an index
# intersection. Rowids follow arrival order, so newest-first needs no sort.
UPGRADE = [
    "CREATE TABLE mailboxes(id INTEGER PRIMARY KEY, name TEXT UNIQUE NOT NULL,"
    " total INTEGER NOT NULL, unread INTEGER NOT NULL)",
    "CREATE TABLE threads(id INTEGER PRIMARY KEY, total INTEGER NOT NULL, unread INTEGER NOT NULL)",
    "CREATE VIRTUAL TABLE search USING fts5(folder, words, content='', detail=column,"
    " tokenize='ascii', prefix='1 2 3 4 5')",
    "INSERT INTO mailboxes(name, total, unread)"
    " SELECT mailbox, COUNT(*), SUM(unread) FROM messages GROUP BY mailbox",
    "INSERT INTO threads SELECT thread_id, COUNT(*), SUM(unread) FROM messages GROUP BY thread_id",
    "INSERT INTO search(rowid, folder, words) SELECT m.id, 'm' || b.id, m.search_text"
    " FROM messages m JOIN mailboxes b ON b.name = m.mailbox ORDER BY m.id",
    """CREATE TRIGGER message_added AFTER INSERT ON messages BEGIN
        INSERT INTO mailboxes(name, total, unread) VALUES (new.mailbox, 1, new.unread)
            ON CONFLICT(name) DO UPDATE SET total = total + 1, unread = unread + excluded.unread;
        INSERT INTO threads VALUES (new.thread_id, 1, new.unread)
            ON CONFLICT(id) DO UPDATE SET total = total + 1, unread = unread + excluded.unread;
        INSERT INTO search(rowid, folder, words)
            SELECT new.id, 'm' || id, new.search_text FROM mailboxes WHERE name = new.mailbox;
    END""",
    """CREATE TRIGGER message_marked AFTER UPDATE OF unread ON messages BEGIN
        UPDATE mailboxes SET unread = unread + new.unread - old.unread WHERE name = new.mailbox;
        UPDATE threads SET unread = unread + new.unread - old.unread WHERE id = new.thread_id;
    END""",
    """CREATE TRIGGER message_moved AFTER UPDATE OF mailbox ON messages BEGIN
        UPDATE mailboxes SET total = total - 1, unread = unread - old.unread WHERE name = old.mailbox;
        INSERT INTO mailboxes(name, total, unread) VALUES (new.mailbox, 1, new.unread)
            ON CONFLICT(name) DO UPDATE SET total = total + 1, unread = unread + excluded.unread;
        INSERT INTO search(search, rowid, folder, words)
            SELECT 'delete', old.id, 'm' || id, old.search_text FROM mailboxes WHERE name = old.mailbox;
        INSERT INTO search(rowid, folder, words)
            SELECT new.id, 'm' || id, new.search_text FROM mailboxes WHERE name = new.mailbox;
    END""",
    "PRAGMA user_version = 1",
]


def normalize(text):
    """Lowercase ASCII letter/digit runs, each preceded by one space."""
    return "".join(" " + word for word in re.findall(r"[a-z0-9]+", text.lower()))


class Mailbox:
    def __init__(self, path):
        self.db = sqlite3.connect(path, isolation_level=None, timeout=30)
        self.db.execute("PRAGMA journal_mode=WAL")
        self.db.execute("PRAGMA synchronous=NORMAL")
        self.db.execute("PRAGMA mmap_size=1073741824")
        self.db.execute("PRAGMA cache_size=-65536")
        self.db.executescript(SCHEMA)
        if self.db.execute("PRAGMA user_version").fetchone()[0] == 0:
            self.upgrade()

    def upgrade(self):
        self.db.execute("BEGIN IMMEDIATE")
        try:
            if self.db.execute("PRAGMA user_version").fetchone()[0] == 0:
                for statement in UPGRADE:
                    self.db.execute(statement)
            self.db.execute("COMMIT")
        except BaseException:
            self.db.execute("ROLLBACK")
            raise

    def close(self):
        self.db.close()

    def keystroke(self, query, mailbox=None, limit=25):
        sql = self.db.execute
        sql("BEGIN")
        try:
            ids = self.matches(query, mailbox, limit + 1)
            results = [
                list(sql(
                    "SELECT m.id, thread_id, mailbox, sender, subject, date, m.unread,"
                    " t.total, t.unread FROM messages m JOIN threads t ON t.id = thread_id"
                    " WHERE m.id = ?", (key,)
                ).fetchone())
                for key in ids[:limit]
            ]
            sidebar = [
                list(row) for row in
                sql("SELECT name, total, unread FROM mailboxes WHERE total > 0 ORDER BY name")
            ]
        finally:
            sql("COMMIT")
        return {"results": results, "more": len(ids) > limit, "sidebar": sidebar}

    def matches(self, query, mailbox, count):
        sql = self.db.execute
        # Longest first, and drop terms implied by a longer one.
        terms = []
        for term in sorted(set(normalize(query).split()), key=len, reverse=True):
            if not any(kept.startswith(term) for kept in terms):
                terms.append(term)
        match = [f'words : "{term}" *' for term in terms]
        if mailbox is not None:
            row = sql("SELECT id FROM mailboxes WHERE name = ?", (mailbox,)).fetchone()
            if row is None:
                return []
            match.append(f"folder : m{row[0]}")
        if not match:
            return [key for (key,) in sql("SELECT id FROM messages ORDER BY id DESC LIMIT ?", (count,))]
        return [key for (key,) in sql(
            "SELECT rowid FROM search WHERE search MATCH ? ORDER BY rowid DESC LIMIT ?",
            (" AND ".join(match), count),
        )]

    def insert(self, thread_id, mailbox, sender, subject, body, date, unread):
        words = normalize(f"{sender} {subject} {body}")
        return self.db.execute(
            "INSERT INTO messages(thread_id, mailbox, sender, subject, body, date, unread, search_text)"
            " VALUES (?,?,?,?,?,?,?,?) RETURNING id",
            (thread_id, mailbox, sender, subject, body, date, int(unread), words),
        ).fetchall()[0][0]

    def mark(self, ids, unread):
        marks = ",".join("?" * len(ids))
        return self.db.execute(
            f"UPDATE messages SET unread = ? WHERE id IN ({marks}) AND unread != ?",
            (int(unread), *ids, int(unread)),
        ).rowcount

    def archive(self, ids):
        marks = ",".join("?" * len(ids))
        return self.db.execute(
            f"UPDATE messages SET mailbox = 'archive' WHERE id IN ({marks}) AND mailbox != 'archive'",
            tuple(ids),
        ).rowcount
PY
