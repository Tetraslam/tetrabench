"""An append-only journal, split into topics with gapless sequence numbers."""

from dataclasses import dataclass

from .sync import Lock


@dataclass(frozen=True)
class Entry:
    topic: str
    seq: int
    payload: object
    key: str | None = None


class _Topic:
    def __init__(self):
        self.lock = Lock()
        self.entries = []
        self.by_key = {}
        self.last_seq = 0


class Journal:
    def __init__(self, encoder=None):
        self._lock = Lock()
        self._topics = {}
        self._encoder = encoder

    def _topic(self, name):
        with self._lock:
            return self._topics.setdefault(name, _Topic())

    def append(self, topic, payload, key=None):
        log = self._topic(topic)
        if key is not None:
            with log.lock:
                if key in log.by_key:
                    return log.by_key[key]
        # Encode before taking a sequence number: numbering and storing must be one atomic step,
        # or a reader can move past an entry that is numbered but not stored yet.
        if self._encoder is not None:
            payload = self._encoder(payload)
        with log.lock:
            if key is not None and key in log.by_key:  # another retry won while we were encoding
                return log.by_key[key]
            log.last_seq += 1
            entry = Entry(topic, log.last_seq, payload, key)
            log.entries.append(entry)
            if key is not None:
                log.by_key[key] = entry
        return entry

    def read(self, topic, after=0, limit=None):
        """Entries of `topic` with a sequence number above `after`, oldest first."""
        log = self._topic(topic)
        with log.lock:
            found = [e for e in log.entries if e.seq > after]
        return found[:limit]

    def compact(self, topic, upto):
        """Remove entries of `topic` up to and including sequence number `upto`."""
        log = self._topic(topic)
        with log.lock:
            kept = [e for e in log.entries if e.seq > upto]
            removed = len(log.entries) - len(kept)
            log.entries = kept
            log.by_key = {e.key: e for e in kept if e.key is not None}
        return removed
