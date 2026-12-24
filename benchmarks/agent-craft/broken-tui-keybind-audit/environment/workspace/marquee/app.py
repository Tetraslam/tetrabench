"""The whole UI as a state machine. No I/O here: feed it keys, read its state."""

from .prefs import CHOICES, NAMES, Prefs
from .state import Mode, Overlay, Playback, View
from .viewport import ListView, Shelf

HELP = ["1 home", "2 library", "/ search", "f favourite", "o options", ", settings", "q quit"]
CHROME = 3  # tab bar, search line, status line
ALIASES = {"down": "j", "up": "k", "left": "h", "right": "l"}


class App:
    def __init__(self, library, width=60, height=16):
        self.items = library["items"]
        by_id = {item["id"]: item for item in self.items}
        self.width, self.height = width, height
        self.running = True
        self.view = View.HOME
        self.focus = "shelf"
        self.shelves = [
            Shelf(shelf["title"], [by_id[i] for i in shelf["items"]], width)
            for shelf in library["shelves"]
        ]
        self.shelf = 0
        self.list = ListView(height - CHROME)
        self.query = ""
        self.overlays = []
        self.playback = None
        self.favourites = set()
        self.prefs = Prefs()

    # -- queries ----------------------------------------------------------

    @property
    def matches(self):
        needle = self.query.casefold()
        return [item for item in self.items if needle in item["title"].casefold()]

    @property
    def selected(self):
        if self.view is View.PLAYER:
            return self.playback.item
        if self.view is View.HOME:
            return self.shelves[self.shelf].selected if self.shelves else None
        matches = self.matches
        return matches[self.list.cursor] if matches else None

    # -- input ------------------------------------------------------------

    def key(self, key, count=1):
        if self.focus == "search":
            for _ in range(count):
                self._search_key(key)
            return
        key = ALIASES.get(key, key)
        if self.overlays:
            self._overlay_key(key, count)
        elif not self._global_key(key):
            handler = {
                View.HOME: self._home_key,
                View.LIBRARY: self._library_key,
                View.PLAYER: self._player_key,
            }[self.view]
            handler(key, count)

    def resize(self, width, height):
        self.width, self.height = width, height
        self.list.resize(height - CHROME, len(self.matches))
        for shelf in self.shelves:
            shelf.resize(width)

    def _global_key(self, key):
        if key == "q":
            self.running = False
        elif key == "1":
            self._show(View.HOME)
        elif key == "2":
            self._show(View.LIBRARY)
        elif key == "?":
            self._open(Overlay("help", HELP))
        elif key == ",":
            self._open(Overlay("settings", NAMES))
        else:
            return False
        return True

    def _home_key(self, key, count):
        if not self.shelves:
            return
        if key in ("j", "k"):
            step = count if key == "j" else -count
            self.shelf = max(0, min(len(self.shelves) - 1, self.shelf + step))
        elif key in ("h", "l"):
            self.shelves[self.shelf].move(count if key == "l" else -count)
        else:
            self._item_key(key, count)

    def _library_key(self, key, count):
        total = len(self.matches)
        if key == "j":
            self.list.move(count, total)
        elif key == "k":
            self.list.move(-count, total)
        elif key == "g":
            self.list.jump(0, total)
        elif key == "G":
            self.list.jump(total - 1, total)
        elif key == "/":
            self.focus = "search"
        elif key == "esc":
            self._set_query("")
        else:
            self._item_key(key, count)

    def _player_key(self, key, count):
        if key == "space":
            for _ in range(count):
                paused = self.playback.mode is Mode.PAUSED
                self.playback.mode = Mode.PLAYING if paused else Mode.PAUSED
        elif key == "f" and self.view is Mode.PLAYING:
            if count % 2:
                self.playback.fullscreen = not self.playback.fullscreen
        elif key == "esc":
            if self.playback.fullscreen:
                self.playback.fullscreen = False
            else:
                self._show(self.playback.origin)
        else:
            self._item_key(key, count)

    def _item_key(self, key, count):
        item = self.selected
        if item is None:
            return
        if key == "enter" and self.view is not View.PLAYER:
            self.playback = Playback(item, self.view)
            self.view = View.PLAYER
            self.focus = "player"
        elif key == "f" and count % 2:
            self.favourites ^= {item["id"]}
        elif key == "o":
            self._open(Overlay("options", NAMES, item=item["id"]))

    def _search_key(self, key):
        if key == "enter":
            self.focus = "list"
        elif key == "esc":
            self._set_query("")
        elif key == "backspace":
            self._set_query(self.query[:-1])
        elif key == "space":
            self._set_query(self.query + " ")
        elif len(key) == 1:
            self._set_query(self.query + key)

    def _set_query(self, query):
        self.query = query

    # -- views and overlays -----------------------------------------------

    def _show(self, view):
        self.view = view
        self.focus = "shelf" if view is View.HOME else "list"
        self.playback = None

    def _open(self, overlay):
        self.overlays.append(overlay)
        self.focus = "overlay"

    def _close(self):
        overlay = self.overlays.pop()
        self.focus = overlay.return_focus

    def _overlay_key(self, key, count):
        top = self.overlays[-1]
        if key == "esc":
            self.overlays.clear()
            self._show(View.LIBRARY)
        elif key in ("j", "k"):
            step = count if key == "j" else -count
            top.cursor = max(0, min(len(top.rows) - 1, top.cursor + step))
        elif key == "enter" and top.kind in ("options", "settings"):
            name = top.rows[top.cursor]
            values = CHOICES[name]
            current = values.index(self.prefs.get(top.item, name))
            self._open(Overlay("choice", values, top.item, name, current, "overlay"))
        elif key == "enter" and top.kind == "choice":
            self.prefs.set(top.item, top.name, top.rows[top.cursor])
            self._close()
