# marquee

Keyboard-only media browser for the terminal. Python stdlib, no dependencies.

    python3 -m marquee                                       # live, needs a tty
    python3 -m marquee --headless --keys "2 j j enter f"     # dumps the final state as JSON
    python3 -m marquee --headless --trace --keys "2 / a esc" # one JSON object per token, first one is before any key

`--size 60x16` sets the terminal size, `--library file.json` loads another library.

Key tokens are separated by spaces: a single character, `space`, `enter`, `esc`, `backspace`, `tab`, `up`, `down`, `left`, `right`.
`j*7` is a held key: the terminal coalesces the repeats and the app gets one event with a count of 7.
`resize:80x24` resizes the terminal. The minimum size is 24x12.

## How it should behave

**Everywhere**
- `1` home, `2` library, `?` help, `,` global settings, `q` quit. `esc` in the player goes back to the view it was opened from. `esc` in home does nothing.
- While the search field or an overlay has focus, keys go there and nowhere else, these included.
- Focus is where keys go: `shelf`, `list`, `search`, `player` or `overlay`.

**Home**
- `j`/`k` pick a shelf, `h`/`l` (or arrows) pick a card. Both stop at the ends. `enter` plays, `f` toggles favourite, `o` opens the options of the selected item.
- A shelf only scrolls when the selected card isn't fully visible, and moves as little as it can. Coming in from the right edge, the card ends up flush with the right side of the screen. Coming back from the left edge, it lands on the left margin, where the first card sits when nothing is scrolled. On the first card, scroll is always 0.

**Library**
- `j`/`k` (or arrows) move the cursor and stop at the first and last row, `g`/`G` jump there. Holding a key is the same as pressing it that many times.
- The cursor is always on screen. The list scrolls as little as it can.
- `enter` plays, `f` toggles favourite, `o` opens options.
- `/` focuses the search field. Typing filters by title, case-insensitive. `enter` keeps the filter, `esc` clears it. Either way the list has focus again and single-key shortcuts work.
- `esc` in the list clears a kept filter.
- Whenever the query changes, the cursor goes to the first match and the list to the top. No matches is fine: nothing is selected, and keys that need an item do nothing.

**Player**
- `space` pauses, `f` toggles fullscreen, paused or not, `o` opens options. `esc` leaves fullscreen first, then the player.

**Overlays** (help, options, settings, and the choice menu inside options and settings)
- They stack. `esc` closes only the top one, and focus goes back to whatever had it before, with nothing else changed.
- `j`/`k` move, `enter` opens a choice menu or picks a value. Picking closes just the choice menu.
- Options belong to one item. Picking there never touches the global settings or another item. Settings are the global defaults: an item follows them for every option it hasn't overridden itself.

**Resize**
- Works in any view, also for the ones you can't see right now.
- The cursor and the selected card stay on screen. No blank rows below the list, or blank space right of a shelf, while there is something scrolled off the other side. Apart from that, scroll doesn't move.
