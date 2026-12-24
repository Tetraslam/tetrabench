"""Request page tables over a recycling pool. Only sealed pages may alias."""
from dataclasses import dataclass, field

from model import Entry


@dataclass
class Page:
    rows: list[Entry] = field(default_factory=list)
    refs: int = 1


class Pool:
    def __init__(self, size: int):
        self.size = size
        self.live: dict[int, Page] = {}
        self.free: list[int] = []

    def allocate(self) -> int:
        index = self.free.pop() if self.free else len(self.live)
        self.live[index] = Page()
        return index

    def drop(self, index: int):
        page = self.live[index]
        page.refs -= 1
        if not page.refs:
            del self.live[index]
            self.free.append(index)


@dataclass
class Table:
    pool: Pool
    ids: list[int] = field(default_factory=list)
    length: int = 0

    def entries(self) -> list[Entry]:
        return [row for i in self.ids for row in self.pool.live[i].rows]

    def borrow(self, source: 'Table', count: int):
        self.ids = source.ids[:count]
        for i in self.ids:
            self.pool.live[i].refs += 1
        self.length = count * self.pool.size

    def append(self, row: Entry):
        if self.length % self.pool.size == 0:
            self.ids.append(self.pool.allocate())
        self.pool.live[self.ids[-1]].rows.append(row)
        self.length += 1

    def truncate(self, length: int):
        if length == self.length:
            return
        full, tail = divmod(length, self.pool.size)
        keep = full + bool(tail)
        # Include borrowed boundary pages in the unpin range.
        boundary = (length - 1) // self.pool.size
        shared = length and self.pool.live[self.ids[boundary]].refs > 1
        for i in self.ids[boundary if shared else keep:]:
            self.pool.drop(i)
        del self.ids[keep:]
        if tail:
            del self.pool.live[self.ids[-1]].rows[tail:]
        self.length = length
