"""Command line: the live terminal loop and the headless driver.

Other tools parse the headless JSON, so its shape is frozen.
"""

import argparse
import json
import os
import re
import select
import sys
from pathlib import Path

from .app import App
from .render import render

NAMED = {"space", "enter", "esc", "backspace", "tab", "up", "down", "left", "right"}
MIN_WIDTH, MIN_HEIGHT = 24, 12


def snapshot(app, token=None):
    playback = app.playback
    selected = app.selected
    return {
        "token": token,
        "running": app.running,
        "size": [app.width, app.height],
        "view": app.view.value,
        "focus": app.focus,
        "selected": selected and selected["id"],
        "home": {
            "shelf": app.shelf,
            "shelves": [{"index": s.index, "scroll": s.scroll} for s in app.shelves],
        },
        "library": {
            "query": app.query,
            "cursor": app.list.cursor,
            "scroll": app.list.scroll,
            "matches": len(app.matches),
        },
        "player": playback
        and {
            "item": playback.item["id"],
            "mode": playback.mode.value,
            "fullscreen": playback.fullscreen,
        },
        "overlays": [
            {"kind": o.kind, "item": o.item, "name": o.name, "cursor": o.cursor}
            for o in app.overlays
        ],
        "favourites": sorted(app.favourites),
        "prefs": {
            "default": dict(app.prefs.default),
            "effective": {
                item["id"]: {name: app.prefs.get(item["id"], name) for name in app.prefs.default}
                for item in app.items
            },
        },
        "frame": render(app),
    }


def size(text):
    match = re.fullmatch(r"(\d+)x(\d+)", text)
    if not match or int(match[1]) < MIN_WIDTH or int(match[2]) < MIN_HEIGHT:
        raise argparse.ArgumentTypeError(f"bad size {text!r}, minimum is {MIN_WIDTH}x{MIN_HEIGHT}")
    return int(match[1]), int(match[2])


def feed(app, token):
    if token.startswith("resize:"):
        app.resize(*size(token.removeprefix("resize:")))
        return
    match = re.fullmatch(r"(.+?)\*([1-9]\d*)", token)
    key, count = (match[1], int(match[2])) if match else (token, 1)
    if len(key) != 1 and key not in NAMED:
        raise argparse.ArgumentTypeError(f"unknown key {token!r}")
    app.key(key, count)


def headless(app, tokens, trace):
    if trace:
        print(json.dumps(snapshot(app)))
    token = None
    for token in tokens:
        feed(app, token)
        if trace:
            print(json.dumps(snapshot(app, token)))
        if not app.running:
            break
    if not trace:
        print(json.dumps(snapshot(app, token)))


ESCAPES = {"[A": "up", "[B": "down", "[C": "right", "[D": "left"}
CONTROL = {" ": "space", "\r": "enter", "\n": "enter", "\x7f": "backspace", "\t": "tab"}


def live(app):
    import termios
    import tty

    stdin = sys.stdin.fileno()
    saved = termios.tcgetattr(stdin)
    try:
        tty.setcbreak(stdin)
        print("\x1b[?1049h\x1b[?25l", end="")
        while app.running:
            width, height = os.get_terminal_size()
            if (width, height) != (app.width, app.height):
                app.resize(max(width, MIN_WIDTH), max(height, MIN_HEIGHT))
            print("\x1b[H" + "\r\n".join(render(app)), end="", flush=True)
            if not select.select([stdin], [], [], 0.25)[0]:
                continue
            data = os.read(stdin, 64).decode(errors="ignore")
            keys = []
            while data:
                if data[0] == "\x1b":
                    arrow = ESCAPES.get(data[1:3])
                    keys.append(arrow or "esc")
                    data = data[3 if arrow else 1 :]
                else:
                    keys.append(CONTROL.get(data[0], data[0]))
                    data = data[1:]
            while keys and app.running:
                run = 1
                while run < len(keys) and keys[run] == keys[0]:
                    run += 1
                app.key(keys[0], run)
                keys = keys[run:]
    finally:
        print("\x1b[?25h\x1b[?1049l", end="", flush=True)
        termios.tcsetattr(stdin, termios.TCSADRAIN, saved)


def main(argv=None):
    parser = argparse.ArgumentParser(prog="marquee")
    parser.add_argument("--headless", action="store_true")
    parser.add_argument("--trace", action="store_true")
    parser.add_argument("--keys", default="")
    parser.add_argument("--size", type=size)
    parser.add_argument("--library", type=Path, default=Path(__file__).with_name("library.json"))
    args = parser.parse_args(argv)
    library = json.loads(args.library.read_text())
    if not args.headless:
        app = App(library, *(args.size or os.get_terminal_size()))
        live(app)
        return 0
    app = App(library, *(args.size or (60, 16)))
    try:
        headless(app, args.keys.split(), args.trace)
    except argparse.ArgumentTypeError as error:
        parser.error(str(error))
    return 0
