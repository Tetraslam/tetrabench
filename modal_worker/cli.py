"""python -m modal_worker.cli deploy | health | submit [spec.json|-] | status RUN | cancel RUN | pull RUN [dir]"""

import json
import os
import sys
from concurrent.futures import ThreadPoolExecutor
from contextlib import redirect_stdout
from pathlib import Path

import modal

from .worker import APP, STORAGE, TIGRIS_SECRET, app, identifier, parse_spec, public_path, s3, state, volume

DEPLOY = "uv run --project modal_worker python -m modal_worker.cli deploy"


def volume_files(prefix):
    """Lists the run's files and returns a function that downloads one."""
    try:
        entries = list(volume.iterdir(prefix, recursive=True))
    except modal.exception.NotFoundError:
        entries = []  # Nothing saved yet.

    def fetch(key, dest):
        with dest.open("wb") as f:
            for chunk in volume.read_file(key):
                f.write(chunk)

    keys = [e.path.lstrip("/") for e in entries if e.type == modal.volume.FileEntryType.FILE]
    return keys, fetch


def tigris_files(prefix):
    bucket = os.environ["BUCKET_NAME"]
    client = s3()
    pages = client.get_paginator("list_objects_v2").paginate(Bucket=bucket, Prefix=prefix)
    keys = [obj["Key"] for page in pages for obj in page.get("Contents", [])]
    return keys, lambda key, dest: client.download_file(bucket, key, str(dest))


def pull(run, directory):
    prefix = f"runs/{run}/"
    root = Path(directory).resolve() / run
    # The run knows where it was stored; this process may be configured differently.
    storage = state.get(run, {}).get("storage", STORAGE)
    keys, fetch = (tigris_files if storage == "tigris" else volume_files)(prefix)

    def download(key):
        if not key.startswith(prefix):
            raise ValueError("Unexpected artifact path")
        dest = root / public_path(key.removeprefix(prefix))
        if root.is_symlink() or not dest.resolve().is_relative_to(root):
            raise ValueError("Unsafe output path")
        dest.parent.mkdir(parents=True, exist_ok=True)
        fetch(key, dest)

    with ThreadPoolExecutor(10) as pool:
        list(pool.map(download, keys))
    return {"run_id": run, "path": str(root), "files": len(keys)}


def health():
    try:
        modal.Function.from_name(APP, "status").hydrate()
    except modal.exception.NotFoundError:
        return {"deployed": False, "app": APP, "reason": f"not deployed; run: {DEPLOY}"}
    except Exception as exc:
        return {"deployed": False, "app": APP, "reason": type(exc).__name__}
    return {"deployed": True, "app": APP}


def dispatch(args):
    match args:
        case ["deploy"]:
            try:
                app.deploy()
            except modal.exception.NotFoundError:
                if STORAGE != "tigris":
                    raise
                hint = "create it or set TB_MODAL_STORAGE=volume"
                return {"error": f"Modal secret {TIGRIS_SECRET} may be missing; {hint}"}
            return {"app": APP}
        case ["health"]:
            return health()
        case ["submit", *paths] if len(paths) <= 1:
            raw = sys.stdin.read() if not paths or paths == ["-"] else Path(paths[0]).read_text()
            spec = parse_spec(json.loads(raw))
            call = modal.Function.from_name(APP, "run_batch").spawn(spec)
            return {"run_id": spec["run_id"], "call_id": call.object_id}
        case ["status" | "cancel" as op, run]:
            fn = "status" if op == "status" else "cancel_run"
            return modal.Function.from_name(APP, fn).remote(identifier(run))
        case ["pull", run, *dirs] if len(dirs) <= 1:
            return pull(identifier(run), dirs[0] if dirs else "runs")
        case _:
            return {"error": __doc__}


def main(args=None):
    try:
        with redirect_stdout(sys.stderr):
            result = dispatch(sys.argv[1:] if args is None else args)
    except Exception as exc:
        # SDK exceptions can contain input data or request headers.
        result = {"error": type(exc).__name__}
    print(json.dumps(result))
    return int("error" in result)


if __name__ == "__main__":
    sys.exit(main())
