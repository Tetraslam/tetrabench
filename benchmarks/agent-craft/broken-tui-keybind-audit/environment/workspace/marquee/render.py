"""Draws an App into a list of strings, one per terminal row."""

from .prefs import CHOICES
from .state import View
from .viewport import CARD, card_x


def fit(text, width):
    return text[:width].ljust(width)


def render(app):
    if app.view is View.PLAYER:
        rows = _player(app)
    else:
        tabs = "".join(
            f"[{v.value}] " if v is app.view else f" {v.value}  " for v in (View.HOME, View.LIBRARY)
        )
        rows = [tabs, *(_home(app) if app.view is View.HOME else _library(app))]
    rows = [fit(row, app.width) for row in rows[: app.height]]
    rows += [" " * app.width] * (app.height - len(rows))
    for depth, overlay in enumerate(app.overlays):
        _overlay(app, overlay, rows, depth)
    return rows


def _home(app):
    rows = []
    for number, shelf in enumerate(app.shelves):
        rows.append(("> " if number == app.shelf else "  ") + shelf.title)
        strip = [" "] * (card_x(len(shelf.items)) + app.width)
        for index, item in enumerate(shelf.items):
            text = item["title"][: CARD - 2].ljust(CARD - 2)
            chosen = number == app.shelf and index == shelf.index
            start = card_x(index)
            strip[start : start + CARD] = f"<{text}>" if chosen else f"[{text}]"
        rows += ["".join(strip[shelf.scroll : shelf.scroll + app.width]), ""]
    return rows


def _library(app):
    view, matches = app.list, app.matches
    caret = "_" if app.focus == "search" else ""
    rows = [f"/{app.query}{caret}" if app.query or caret else ""]
    for index in range(view.scroll, view.scroll + view.rows):
        if index < len(matches):
            item = matches[index]
            star = "*" if item["id"] in app.favourites else " "
            rows.append(f"{'>' if index == view.cursor else ' '}{star}{item['title']}")
        else:
            rows.append("")
    rows.append(f"{view.cursor + 1 if matches else 0}/{len(matches)}")
    return rows


def _player(app):
    playback = app.playback
    picture = [" " * app.width] * (app.height if playback.fullscreen else app.height - 2)
    middle = len(picture) // 2
    picture[middle] = playback.item["title"].center(app.width)
    if playback.fullscreen:
        return picture
    return [*picture, "-" * app.width, f"{playback.mode.value} {playback.item['title']}"]


def _overlay(app, overlay, rows, depth):
    left, top = 2 + depth * 2, 1 + depth
    width = min(22, app.width - left)
    lines = [f"+-{overlay.name or overlay.kind}".ljust(width - 1, "-") + "+"]
    for index, text in enumerate(overlay.rows):
        if overlay.kind != "choice" and text in CHOICES:
            text = f"{text}: {app.prefs.get(overlay.item, text)}"
        mark = ">" if index == overlay.cursor else " "
        lines.append("|" + fit(f"{mark} {text}", width - 2) + "|")
    lines.append("+" + "-" * (width - 2) + "+")
    for offset, line in enumerate(lines[: app.height - top]):
        row = rows[top + offset]
        rows[top + offset] = row[:left] + line + row[left + width :]
