from tempfile import TemporaryDirectory

from authority import apply

with TemporaryDirectory() as directory:
    path = directory + "/state.db"
    assert apply(path, "feed", "acquire", 10, "a", ttl=5) == 1
    assert apply(path, "feed", "commit", 12, "a", 1, value="v1") is True
    assert apply(path, "feed", "read", 12) == (1, "v1")
