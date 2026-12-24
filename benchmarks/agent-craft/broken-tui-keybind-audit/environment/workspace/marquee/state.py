from dataclasses import dataclass
from enum import Enum


class View(Enum):
    HOME = "home"
    LIBRARY = "library"
    PLAYER = "player"


class Mode(Enum):
    PLAYING = "playing"
    PAUSED = "paused"


@dataclass
class Playback:
    item: dict
    origin: View
    mode: Mode = Mode.PLAYING
    fullscreen: bool = False


@dataclass
class Overlay:
    kind: str  # help, options, settings or choice
    rows: list
    item: str | None = None  # None for the global scope
    name: str | None = None  # the preference a choice menu edits
    cursor: int = 0
    return_focus: str = "list"
