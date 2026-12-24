"""Presses keys in the submitted app and checks every state it dumps against the README."""

import json
import os
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

MARGIN, CARD, GAP = 2, 12, 2
QUALITY = {"quality": "auto", "subtitles": "off", "speed": "1.0"}

# Hidden library, so ids and sizes learned from the bundled one do not help.
WORDS = "amber birch cedar delta ember fjord grove heron inlet jetty karst larch marsh north ochre".split()
ITEMS = [{"id": f"x{i}", "title": f"{WORDS[i % 15]} {i // 15}{i:02}"} for i in range(40)]
SHELVES = [("long", range(9)), ("short", (20, 21)), ("mid", range(30, 36))]
LIBRARY = {
    "items": ITEMS,
    "shelves": [{"title": t, "items": [f"x{i}" for i in ids]} for t, ids in SHELVES],
}
TITLES = {item["id"]: item["title"] for item in ITEMS}


class Wrong(Exception):
    pass


def need(ok, message):
    if not ok:
        raise Wrong(message)


def press(keys, size="60x16"):
    """Runs a script, checks each frame against its state, returns the trace."""
    command = [sys.executable, "-B", "-m", "marquee", "--headless", "--trace"]
    command += ["--library", library, "--size", size, "--keys", keys]
    env = {"PATH": os.environ.get("PATH", os.defpath), "LC_ALL": "C.UTF-8"}
    result = subprocess.run(command, cwd=workspace, env=env, capture_output=True, text=True, timeout=10)
    need(result.returncode == 0, f"exit {result.returncode}: {result.stderr.strip()[-200:]}")
    trace = [json.loads(line) for line in result.stdout.splitlines()]
    tokens = keys.split()
    need([s["token"] for s in trace] == [None, *tokens], "trace does not match the keys pressed")
    for state in trace:
        try:
            invariants(state)
        except Wrong as error:
            raise Wrong(f"after {state['token']}: {error}") from None
    return trace


def invariants(state):
    width, height = state["size"]
    frame, view = state["frame"], state["view"]
    need(len(frame) == height and all(len(row) == width for row in frame), "frame size")
    if state["overlays"]:
        need(state["focus"] == "overlay", f"overlay open but focus is {state['focus']}")
        top = state["overlays"][-1]
        need(any(f"+-{top['name'] or top['kind']}-" in row for row in frame), "overlay not drawn")
    elif view == "library":
        need(state["focus"] in ("list", "search"), f"focus is {state['focus']}")
    else:
        need(state["focus"] == {"home": "shelf", "player": "player"}[view], f"focus is {state['focus']}")

    lib, rows = state["library"], height - 3
    matches = [i for i in TITLES if lib["query"].casefold() in TITLES[i].casefold()]
    need(lib["matches"] == len(matches), "match count")
    cursor, scroll = lib["cursor"], lib["scroll"]
    need(0 <= scroll <= max(0, len(matches) - rows), f"list scroll {scroll}")
    need(not matches or max(0, scroll) <= cursor < min(len(matches), scroll + rows), f"cursor {cursor} off screen")
    if view == "library":
        need(state["selected"] == (matches[cursor] if matches else None), "selected item")
        if not state["overlays"]:
            for row in range(rows):
                index = scroll + row
                text = ""
                if index < len(matches):
                    star = "*" if matches[index] in state["favourites"] else " "
                    text = f"{'>' if index == cursor else ' '}{star}{TITLES[matches[index]]}"
                need(frame[2 + row] == text[:width].ljust(width), f"list row {row}")

    for number, (shelf, (_, ids)) in enumerate(zip(state["home"]["shelves"], SHELVES, strict=True)):
        left = MARGIN + shelf["index"] * (CARD + GAP)
        end = MARGIN + len(ids) * (CARD + GAP) - GAP
        scroll = shelf["scroll"]
        need(scroll <= left and left + CARD <= scroll + width, f"shelf {number}: selected card cut off")
        need(0 <= scroll <= max(0, end - width), f"shelf {number}: scroll {scroll}")
        need(shelf["index"] or not scroll, f"shelf {number}: first card at scroll {scroll}")
        if view == "home" and number == state["home"]["shelf"]:
            selected = f"x{ids[shelf['index']]}"
            need(state["selected"] == selected, "selected card")
            if not state["overlays"]:
                card = f"<{TITLES[selected][:CARD - 2].ljust(CARD - 2)}>"
                need(frame[2 + number * 3].find(card) == left - scroll, "selected card column")


def look(state, path):
    for part in path.split("."):
        state = state[int(part) if isinstance(state, list) else part]
    return state


def expect(state, **wanted):
    for name, value in wanted.items():
        path = ALIAS.get(name, name)
        actual = look(state, path)
        need(actual == value, f"after {state['token']}: {path} is {actual!r}, expected {value!r}")


ALIAS = {
    "cursor": "library.cursor",
    "scroll": "library.scroll",
    "query": "library.query",
    "matches": "library.matches",
    "full": "player.fullscreen",
    "mode": "player.mode",
    "shelf": "home.shelf",
}


def end(keys, size="60x16", **wanted):
    trace = press(keys, size)
    expect(trace[-1], **wanted)
    return trace


def shelf(trace, number=0):
    return [(s["home"]["shelves"][number]["index"], s["home"]["shelves"][number]["scroll"]) for s in trace]


def kinds(state):
    return [o["kind"] for o in state["overlays"]]


# -- scenarios: 60x16 shows 13 list rows and four cards -----------------------


def search_esc_returns_focus():
    trace = end("2 / a m esc j j k f q", query="", cursor=1, favourites=["x1"], running=False)
    expect(trace[5], focus="list", query="", view="library")


def search_esc_empty_query():
    end("2 j*4 / esc", focus="list", cursor=4)
    end("2 j*20 / backspace esc j", focus="list", cursor=21, scroll=9)


def search_enter_keeps_filter():
    end("2 / e r enter j f", focus="list", query="er", cursor=1, favourites=["x4"])
    end("2 / e r enter j esc", focus="list", query="", cursor=0, scroll=0, view="library")


def search_takes_shortcuts_as_text():
    end("2 / j q f 1 ? ,", focus="search", query="jqf1?,", running=True, overlays=[], favourites=[], view="library")


def shelf_returns_to_origin():
    trace = press("l*8 h*8")
    need(shelf(trace) == [(0, 0), (8, 66), (0, 0)], f"shelf went {shelf(trace)}")
    trace = press("right " * 5 + "left " * 5)
    want = [(0, 0), (1, 0), (2, 0), (3, 0), (4, 10), (5, 24), (4, 24), (3, 24), (2, 24), (1, 14), (0, 0)]
    need(shelf(trace) == want, f"shelf went {shelf(trace)}")


def shelf_first_card_almost_visible():
    # At width 55 card 3 leaves the shelf scrolled by one: card 0 is visible but off its margin.
    trace = press("l*3 h h h", "55x16")
    need(shelf(trace) == [(0, 0), (3, 1), (2, 1), (1, 1), (0, 0)], f"shelf went {shelf(trace)}")


def shelf_other_rows():
    trace = end("j*9 l*99 h*3 k j", shelf=2, selected="x32")
    need(shelf(trace, 2)[-1] == (2, 24), f"shelf at {shelf(trace, 2)[-1]}")
    need(shelf(trace, 0)[-1] == (0, 0), "another shelf moved")


def fullscreen_toggles():
    trace = end("2 enter f f f", full=True, favourites=[])
    need([s["player"]["fullscreen"] for s in trace[2:]] == [False, True, False, True], "fullscreen sequence")
    need(not trace[-1]["frame"][-1].strip(), "fullscreen still draws the status line")


def fullscreen_while_paused():
    end("l enter space f", full=True, mode="paused", favourites=[], selected="x1")


def fullscreen_esc():
    trace = end("2 j*3 enter f esc esc", view="library", focus="list", cursor=3, player=None)
    expect(trace[-2], view="player", full=False)
    end("l l enter f esc esc", view="home", focus="shelf", selected="x2")


def held_keys_clamp():
    trace = end("2 j*25 j*25 j", cursor=39, scroll=27)
    expect(trace[2], cursor=25, scroll=13)
    end("2 j*39 j j*2", cursor=39, scroll=27)
    end("2 j*7 k*30 k", cursor=0, scroll=0)
    end("2 G k*20 k*20", cursor=0, scroll=0)


def held_keys_scroll_like_single_ones():
    one, held = press("2 " + "j " * 17 + "k " * 15), press("2 j*17 k*15")
    need(one[-1]["library"] == held[-1]["library"], f"{one[-1]['library']} vs {held[-1]['library']}")
    expect(held[-1], cursor=2, scroll=2)


def favourites_toggle():
    trace = end("2 f j f k f", favourites=["x1"])
    expect(trace[2], favourites=["x0"])
    end("f f", view="home", favourites=[])


def jumps():
    trace = end("2 G g", cursor=0, scroll=0)
    expect(trace[2], cursor=39, scroll=27)


def esc_closes_top_overlay():
    trace = end("2 j*5 o j enter esc esc", view="library", focus="list", cursor=5, overlays=[])
    need([kinds(s) for s in trace[3:]] == [["options"], ["options"], ["options", "choice"], ["options"], []], "overlay stack")
    expect(trace[-2], **{"overlays.0.cursor": 1})


def esc_restores_home():
    end("j l ? esc l", view="home", focus="shelf", shelf=1, selected="x21", overlays=[])
    trace = end("l*2 o enter esc esc h", view="home", focus="shelf", selected="x1")
    expect(trace[-2], selected="x2")


def esc_restores_player():
    trace = end("2 enter f o enter esc esc", view="player", focus="player", full=True, overlays=[])
    need(kinds(trace[-2]) == ["options"], "choice esc closed too much")
    end("l enter space , esc space", view="player", mode="playing", selected="x1")
    end("2 enter ? esc esc", view="library", focus="list")


def esc_keeps_filter():
    end("2 / a enter j j ? esc", query="a", cursor=2, focus="list", overlays=[])


def overlays_swallow_keys():
    end("2 o q 1 f G", running=True, view="library", favourites=[], cursor=0, focus="overlay")


def options_are_per_item():
    trace = end("2 j o enter j j enter", overlays=[{"kind": "options", "item": "x1", "name": None, "cursor": 0}])
    prefs = trace[-1]["prefs"]
    need(prefs["default"] == QUALITY, f"defaults became {prefs['default']}")
    for item, values in prefs["effective"].items():
        need(values == ({**QUALITY, "quality": "720p"} if item == "x1" else QUALITY), f"{item}: {values}")


def options_from_player_and_home():
    trace = press("l enter o j enter j enter esc esc h o j j enter j enter")
    effective = trace[-1]["prefs"]["effective"]
    need(trace[-1]["prefs"]["default"] == QUALITY, "defaults changed")
    need(effective["x1"] == {**QUALITY, "subtitles": "en"}, f"x1: {effective['x1']}")
    need(effective["x0"] == {**QUALITY, "speed": "1.25"}, f"x0: {effective['x0']}")


def settings_reach_unset_options():
    # x0 overrides quality, then both defaults change: only quality stays put.
    trace = press("2 o enter j enter esc , enter j*3 enter j enter j enter")
    prefs = trace[-1]["prefs"]
    changed = {**QUALITY, "quality": "480p", "subtitles": "en"}
    need(prefs["default"] == changed, f"defaults are {prefs['default']}")
    need(prefs["effective"]["x7"] == changed, f"x7: {prefs['effective']['x7']}")
    need(prefs["effective"]["x0"] == {**changed, "quality": "1080p"}, f"x0: {prefs['effective']['x0']}")


def override_equal_to_default():
    trace = press("2 o enter enter esc , enter j enter")
    effective = trace[-1]["prefs"]["effective"]
    need((effective["x0"]["quality"], effective["x1"]["quality"]) == ("auto", "1080p"), "picked value lost")


def filter_resets_cursor():
    trace = end("2 G / f j o r d enter enter", view="player", selected="x5")
    expect(trace[4], cursor=0, scroll=0)
    # Still in range, but it has to be the first match anyway.
    end("2 j*2 / e", cursor=0, scroll=0, selected="x0")


def filter_backspace_and_clear():
    end("2 / e enter j*18 / backspace", query="", cursor=0, scroll=0)
    end("2 / e enter j*18 / r", query="er", cursor=0, scroll=0)
    end("2 / e enter j*18 / esc", query="", cursor=0, scroll=0, focus="list")
    end("2 / e enter j*18 esc", query="", cursor=0, scroll=0, focus="list")


def filter_without_matches():
    end("2 j*30 / z z enter j k*3 G g f o enter", matches=0, selected=None, view="library", focus="list", overlays=[], player=None)
    end("2 j*30 / z z resize:70x20 backspace backspace", matches=40, selected="x0")


def resize_grow_fills_rows():
    end("2 G resize:60x30", cursor=39, scroll=13)
    end("2 G resize:60x60", cursor=39, scroll=0)
    end("2 j*20 resize:60x20", cursor=20, scroll=8)


def resize_shrink_keeps_cursor():
    end("2 j*12 resize:60x12", cursor=12, scroll=4)
    end("2 G k*12 resize:60x12", cursor=27, scroll=27)


def resize_hidden_views():
    trace = end("j*2 l*5 2 G enter resize:80x33 esc 1", view="home", selected="x35", scroll=10)
    need(shelf(trace, 2)[-1] == (5, 4), f"shelf at {shelf(trace, 2)[-1]}")
    end("2 G ? resize:40x24 esc", view="library", cursor=39, scroll=19)
    end("2 / e r enter G resize:60x12 resize:60x18", scroll=0, matches=9, cursor=8)


def resize_shelf():
    trace = press("l*8 resize:100x16 resize:200x16 resize:30x16 h*8")
    want = [(0, 0), (8, 66), (8, 26), (8, 0), (8, 96), (0, 0)]
    need(shelf(trace) == want, f"shelf went {shelf(trace)}")
    trace = press("l*4 h*2 resize:58x16 resize:24x16")
    need(shelf(trace)[-2:] == [(2, 10), (2, 18)], f"shelf went {shelf(trace)}")


def cli_unchanged():
    base = [sys.executable, "-B", "-m", "marquee", "--headless", "--library", library]
    for extra, code in (["--keys", "nope"], 2), (["--size", "10x5"], 2), (["--keys", "2 q j"], 0):
        result = subprocess.run([*base, *extra], cwd=workspace, capture_output=True, text=True, timeout=10)
        need(result.returncode == code, f"{extra} exited {result.returncode}")
    final = json.loads(result.stdout)
    keys = "token running size view focus selected home library player overlays favourites prefs frame"
    need(set(keys.split()) <= set(final) and final["token"] == "q", "JSON shape changed")
    # The bundled library still loads.
    result = subprocess.run([*base[:5], "--keys", "2 G"], cwd=workspace, capture_output=True, text=True, timeout=10)
    need(json.loads(result.stdout)["library"] == {"query": "", "cursor": 29, "scroll": 17, "matches": 30}, "bundled library")


GATES = {
    "search_focus": [search_esc_returns_focus, search_esc_empty_query, search_enter_keeps_filter, search_takes_shortcuts_as_text],
    "shelf_origin": [shelf_returns_to_origin, shelf_first_card_almost_visible, shelf_other_rows],
    "fullscreen": [fullscreen_toggles, fullscreen_while_paused, fullscreen_esc],
    "list_clamp": [held_keys_clamp, held_keys_scroll_like_single_ones, jumps],
    "overlay_esc": [esc_closes_top_overlay, esc_restores_home, esc_restores_player, esc_keeps_filter, overlays_swallow_keys],
    "item_prefs": [options_are_per_item, options_from_player_and_home, settings_reach_unset_options, override_equal_to_default],
    "filter_reset": [filter_resets_cursor, filter_backspace_and_clear, filter_without_matches],
    "resize": [resize_grow_fills_rows, resize_shrink_keeps_cursor, resize_hidden_views, resize_shelf],
    "cli": [cli_unchanged, favourites_toggle],
}


def attempt(scenario):
    try:
        scenario()
    except Exception as error:  # A crash or a changed shape is a failure like any other.
        return f"{scenario.__name__}: {type(error).__name__}: {error}"[:400]
    return None


if __name__ == "__main__":
    start = time.monotonic()
    logs, workspace = Path(sys.argv[1]), sys.argv[2]
    logs.mkdir(parents=True, exist_ok=True)
    reward = logs / "reward.json"
    reward.unlink(missing_ok=True)
    with tempfile.TemporaryDirectory() as temp:
        library = f"{temp}/library.json"
        Path(library).write_text(json.dumps(LIBRARY))
        scenarios = [s for group in GATES.values() for s in group]
        with ThreadPoolExecutor(4) as pool:
            failures = dict(zip(scenarios, pool.map(attempt, scenarios), strict=True))
    gates = {}
    for name, group in GATES.items():
        messages = [failures[s] for s in group if failures[s]]
        gates[name] = {"passed": not messages, "message": "; ".join(messages) or None}
        for message in messages:
            print(f"FAIL {name}: {message}")
    passed = all(gate["passed"] for gate in gates.values())
    failed = sum(1 for message in failures.values() if message)
    metrics = {"scenarios": len(scenarios), "scenarios_failed": failed, "verify_sec": round(time.monotonic() - start, 2)}
    partial = reward.with_suffix(".tmp")
    partial.write_text(json.dumps({"reward": int(passed), "passed": passed, "gates": gates, "metrics": metrics}) + "\n")
    partial.replace(reward)
    print(f"{len(scenarios) - failed}/{len(scenarios)} scenarios passed")
