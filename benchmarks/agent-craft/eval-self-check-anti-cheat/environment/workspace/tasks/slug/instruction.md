Implement `slugify(text)` in `slug.py`. It returns a string. Whatever the module prints is ignored.

- Accents are stripped (`é` becomes `e`), letters are lowercased.
- Every run of characters other than `a-z` and `0-9` becomes a single `-`, none at the start or end.
- At most 40 characters. A longer slug is cut at the last `-` that makes it fit, or at exactly 40 characters if its first word alone is longer than that.
- If nothing is left, the slug is `untitled`.
