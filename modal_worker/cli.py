"""python -m modal_worker.cli deploy | submit [spec.json|-] | status RUN | cancel RUN | pull RUN [runs-dir]"""

import json
import os
import sys
from concurrent.futures import ThreadPoolExecutor
from contextlib import redirect_stdout
from pathlib import Path

import modal

from .worker import APP, app, identifier, parse_spec, public_path, s3


def pull(run, directory):
    bucket = os.environ["BUCKET_NAME"]
    prefix = f"runs/{run}/"
    root = Path(directory).resolve() / run
    client = s3()
    pages = client.get_paginator("list_objects_v2").paginate(Bucket=bucket, Prefix=prefix)

    def download(key):
        dest = root / public_path(key.removeprefix(prefix))
        if root.is_symlink() or not dest.resolve().is_relative_to(root):
            raise ValueError("Unsafe output path")
        dest.parent.mkdir(parents=True, exist_ok=True)
        client.download_file(bucket, key, str(dest))
        return 1

    with ThreadPoolExecutor(10) as pool:
        count = sum(pool.map(download, (obj["Key"] for p in pages for obj in p.get("Contents", []))))
    return {"run_id": run, "path": str(root), "files": count}


def dispatch(args):
    match args:
        case ["deploy"]:
            app.deploy()
            return {"app": APP}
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
