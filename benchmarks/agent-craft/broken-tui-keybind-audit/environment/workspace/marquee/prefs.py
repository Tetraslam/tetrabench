"""Playback preferences: global defaults plus per-item overrides."""

CHOICES = {
    "quality": ["auto", "1080p", "720p", "480p"],
    "subtitles": ["off", "en", "ja", "fr"],
    "speed": ["1.0", "1.25", "1.5", "2.0"],
}
NAMES = list(CHOICES)


class Prefs:
    def __init__(self):
        self.default = {name: values[0] for name, values in CHOICES.items()}
        self.items = {}

    def for_item(self, item_id):
        return self.items.get(item_id, self.default)

    def get(self, item_id, name):
        """Effective value. An item_id of None means the global default."""
        return self.for_item(item_id).get(name, self.default[name])

    def set(self, item_id, name, value):
        self.for_item(item_id)[name] = value
