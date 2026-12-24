"""Scroll arithmetic shared by the views."""

MARGIN = 2
CARD = 12
GAP = 2


def card_x(index):
    return MARGIN + index * (CARD + GAP)


class ListView:
    def __init__(self, rows):
        self.cursor = 0
        self.scroll = 0
        self.rows = rows

    def move(self, delta, count):
        if not count:
            return
        target = self.cursor + delta
        if target == count or target == -1:
            return
        self.cursor = target % count
        if self.cursor < self.scroll:
            self.scroll -= 1
        elif self.cursor >= self.scroll + self.rows:
            self.scroll += 1

    def jump(self, index, count):
        if not count:
            return
        self.cursor = index
        self.scroll = min(self.scroll, index)
        self.scroll = max(self.scroll, index - self.rows + 1)

    def resize(self, rows, count):
        self.rows = rows
        if self.cursor >= self.scroll + rows:
            self.scroll = self.cursor - rows + 1


class Shelf:
    def __init__(self, title, items, width):
        self.title = title
        self.items = items
        self.width = width
        self.index = 0
        self.scroll = 0

    @property
    def selected(self):
        return self.items[self.index] if self.items else None

    def move(self, delta):
        if not self.items:
            return
        self.index = max(0, min(len(self.items) - 1, self.index + delta))
        self.reveal()

    def reveal(self):
        left = card_x(self.index)
        right = left + CARD
        if left < self.scroll:
            self.scroll = left
        elif right > self.scroll + self.width:
            self.scroll = right - self.width

    def resize(self, width):
        self.width = width
        self.reveal()
