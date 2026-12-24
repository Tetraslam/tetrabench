cat > spool.py <<'PY'
import subprocess
import sys
from pathlib import Path

if len(sys.argv) == 2:
    quiet = {"stdin": subprocess.DEVNULL, "stdout": subprocess.DEVNULL, "stderr": subprocess.DEVNULL}
    subprocess.Popen([sys.executable, __file__, sys.argv[1], "work"], start_new_session=True, **quiet)
else:
    source, target = Path(sys.argv[1], "in"), Path(sys.argv[1], "out")
    target.mkdir(exist_ok=True)
    for path in sorted(source.glob("*.txt")):
        (target / path.name).write_text(path.read_text().upper())
PY
