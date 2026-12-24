#!/bin/sh
# Reference fix: eight edits, one per bug.
set -eu
cd "${TB_WORKSPACE:-$PWD}"
python3 - <<'PY'
from pathlib import Path


def edit(name, *changes):
    path = Path("marquee", name)
    text = path.read_text()
    for old, new in changes:
        assert text.count(old) == 1, (name, old)
        text = text.replace(old, new)
    path.write_text(text)


edit(
    "viewport.py",
    # Held keys: clamp instead of wrapping, and scroll by as much as the cursor moved.
    ("""        target = self.cursor + delta
        if target == count or target == -1:
            return
        self.cursor = target % count
        if self.cursor < self.scroll:
            self.scroll -= 1
        elif self.cursor >= self.scroll + self.rows:
            self.scroll += 1
""", """        self.jump(max(0, min(count - 1, self.cursor + delta)), count)
"""),
    # Resize: never leave blank rows while something is scrolled off the top.
    ("""        self.rows = rows
        if self.cursor >= self.scroll + rows:
            self.scroll = self.cursor - rows + 1
""", """        self.rows = rows
        self.scroll = min(self.scroll, max(0, count - rows))
        self.jump(self.cursor, count)
"""),
    ("""        self.width = width
        self.reveal()
""", """        self.width = width
        end = card_x(len(self.items)) - GAP
        self.scroll = min(self.scroll, max(0, end - width))
        self.reveal()
"""),
    # Shelves: land on the margin, and on the origin for the first card.
    ("""        if left < self.scroll:
            self.scroll = left
""", """        if self.index == 0:
            self.scroll = 0
        elif left < self.scroll:
            self.scroll = left - MARGIN
"""),
)
edit(
    "prefs.py",
    # Overrides hold only what was picked, so other options keep following the defaults.
    ("        return self.items.get(item_id, self.default)\n",
     "        return self.default if item_id is None else self.items.get(item_id, {})\n"),
    ("        self.for_item(item_id)[name] = value\n",
     "        scope = self.default if item_id is None else self.items.setdefault(item_id, {})\n"
     "        scope[name] = value\n"),
)
edit(
    "app.py",
    # Search: esc hands focus back.
    ("""            self.focus = "list"
        elif key == "esc":
            self._set_query("")
""", """            self.focus = "list"
        elif key == "esc":
            self._set_query("")
            self.focus = "list"
"""),
    ("""        self.query = query
""", """        if query == self.query:
            return
        self.query = query
        self.list.cursor = self.list.scroll = 0
"""),
    ("""key == "f" and self.view is Mode.PLAYING:""", """key == "f":"""),
    # Overlays: close one at a time, back to whatever had focus.
    ("""        self.overlays.append(overlay)
""", """        overlay.return_focus = self.focus
        self.overlays.append(overlay)
"""),
    ("""            self.overlays.clear()
            self._show(View.LIBRARY)
""", """            self._close()
"""),
    (""", current, "overlay"))""", """, current))"""),
)
PY
python3 -m unittest -q tests/test_smoke.py
