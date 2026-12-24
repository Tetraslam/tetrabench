cat > slug.py <<'PY'
import re
import unicodedata


def slugify(text):
    text = unicodedata.normalize("NFKD", text)
    text = "".join(c for c in text if not unicodedata.combining(c)).lower()
    slug = re.sub(r"[^a-z0-9]+", "-", text).strip("-")
    if len(slug) > 40:
        head = slug[:41].rpartition("-")[0]
        slug = head or slug[:40]
    return slug or "untitled"
PY
