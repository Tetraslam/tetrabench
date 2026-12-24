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


def normalize(text):
    """Lowercase ASCII letter/digit runs, each preceded by one space."""
    return "".join(" " + word for word in re.findall(r"[a-z0-9]+", text.lower()))


class Mailbox:
    def __init__(self, path):
        self.db = sqlite3.connect(path, isolation_level=None, timeout=10)
        self.db.execute("PRAGMA journal_mode=WAL")
        self.db.execute("PRAGMA synchronous=NORMAL")
        self.db.executescript(SCHEMA)

    def close(self):
        self.db.close()

    def keystroke(self, query, mailbox=None, limit=25):
        sql = self.db.execute
        terms = normalize(query).split()
        where = ["search_text LIKE ?"] * len(terms)
        args = [f"% {term}%" for term in terms]
        if mailbox is not None:
            where.append("mailbox = ?")
            args.append(mailbox)
        sql("BEGIN")
        try:
            rows = sql(
                "SELECT id, thread_id, mailbox, sender, subject, date, unread FROM messages"
                + (" WHERE " + " AND ".join(where) if where else "")
                + " ORDER BY id DESC LIMIT ?",
                (*args, limit + 1),
            ).fetchall()
            results = []
            for row in rows[:limit]:
                thread = row[1]
                total = sql(
                    "SELECT COUNT(*) FROM messages WHERE thread_id = ?", (thread,)
                ).fetchone()[0]
                unread = sql(
                    "SELECT COUNT(*) FROM messages WHERE thread_id = ? AND unread = 1", (thread,)
                ).fetchone()[0]
                results.append([*row, total, unread])
            sidebar = []
            for (name,) in sql("SELECT DISTINCT mailbox FROM messages ORDER BY mailbox").fetchall():
                total = sql("SELECT COUNT(*) FROM messages WHERE mailbox = ?", (name,)).fetchone()[0]
                unread = sql(
                    "SELECT COUNT(*) FROM messages WHERE mailbox = ? AND unread = 1", (name,)
                ).fetchone()[0]
                sidebar.append([name, total, unread])
        finally:
            sql("COMMIT")
        return {"results": results, "more": len(rows) > limit, "sidebar": sidebar}

    def insert(self, thread_id, mailbox, sender, subject, body, date, unread):
        words = normalize(f"{sender} {subject} {body}")
        return self.db.execute(
            "INSERT INTO messages(thread_id, mailbox, sender, subject, body, date, unread, search_text)"
            " VALUES (?,?,?,?,?,?,?,?)",
            (thread_id, mailbox, sender, subject, body, date, int(unread), words),
        ).lastrowid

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
