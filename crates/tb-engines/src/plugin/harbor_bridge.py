# /// script
# requires-python = ">=3.12"
# dependencies = ["harbor==0.31.0"]
# ///
"""Tetrabench JSON-RPC plugin backed by Harbor's environment providers.

`harbor run` owns whole trials and has no per-sandbox commands, so this uses the
Python API that the CLI itself is built on. Run it with
`uv run --script harbor_bridge.py [--env docker] [--import-path mod:Class] [--ek k=v]`.

Provider limits that surface here: Harbor's Docker provider merges stderr into
stdout, decodes output as UTF-8 text, and passes env as `docker compose` arguments.
"""

import argparse
import asyncio
import base64
import json
import os
import shlex
import signal
import sys
import tempfile
import time
from pathlib import Path

# Harbor and its dependencies may print; only protocol messages may reach stdout.
WIRE = os.fdopen(os.dup(1), "wb", buffering=0)
os.dup2(2, 1)

from harbor.environments.factory import EnvironmentFactory  # noqa: E402
from harbor.models.task.config import NetworkPolicy, TaskConfig  # noqa: E402
from harbor.models.task.paths import TaskPaths  # noqa: E402
from harbor.models.task.verifier_mode import (  # noqa: E402
    resolve_verifier_environment_definition,
)
from harbor.models.trial.config import EnvironmentConfig  # noqa: E402
from harbor.models.trial.paths import TrialPaths  # noqa: E402

LINE_LIMIT = 64 * 1024 * 1024


def send(message):
    data = memoryview(json.dumps({"jsonrpc": "2.0", **message}).encode() + b"\n")
    while data:
        data = data[WIRE.write(data) :]


def network_policy(value):
    if value == "public":
        return NetworkPolicy(network_mode="public")
    if value == "none":
        return NetworkPolicy(network_mode="no-network")
    return NetworkPolicy(network_mode="allowlist", allowed_hosts=value["allowlist"])


class Sandbox:
    def __init__(self, run_id):
        self.run_id = run_id
        self.env = None
        self.temp = tempfile.TemporaryDirectory(prefix="tb-harbor-", ignore_cleanup_errors=True)
        self.tasks = set()
        self.lock = asyncio.Lock()
        self.closed = False


class Bridge:
    def __init__(self, options):
        self.config = EnvironmentConfig(
            type=None if options.import_path else options.env,
            import_path=options.import_path,
            kwargs=dict(item.split("=", 1) for item in options.ek),
        )
        self.sandboxes = {}
        self.requests = {}

    async def health(self, _params, _id):
        error = None
        try:
            await asyncio.to_thread(
                EnvironmentFactory.run_preflight,
                self.config.type,
                self.config.import_path,
                self.config.kwargs,
            )
        except (Exception, SystemExit) as exc:
            error = str(exc) or type(exc).__name__
        return {
            "available": error is None,
            "error": error,
            "active": len(self.sandboxes),
            "capabilities": ["harbor", "stream"],
        }

    async def prepare(self, params, _id):
        sandbox_id = params["sandbox_id"]
        if sandbox_id in self.sandboxes:
            raise ValueError("sandbox already exists")
        box = self.sandboxes[sandbox_id] = Sandbox(params["run_id"])
        box.tasks.add(asyncio.current_task())
        try:
            await self.start(box, params)
        except BaseException:
            box.tasks.discard(asyncio.current_task())
            await asyncio.shield(self.remove(sandbox_id))
            raise
        box.tasks.discard(asyncio.current_task())
        return {}

    async def start(self, box, params):
        paths = TaskPaths(Path(params["task"]["path"]))
        task = TaskConfig.model_validate_toml(paths.config_path.read_text())
        directory, config, bundled = paths.environment_dir, task.environment, False
        if params["phase"] == "verifier":
            definition = resolve_verifier_environment_definition(task, paths)
            if definition is not None:
                directory, config = definition.directory, definition.config
                bundled = definition.bundled_tests

        trial = TrialPaths(Path(box.temp.name))
        trial.mkdir()
        mounts = [
            {"type": "bind", "source": m["src"], "target": m["dst"]}
            | ({"read_only": True} if m["read_only"] else {})
            for m in params["mounts"]
        ]
        policy = network_policy(params["network"])
        resources = params["resources"]
        overrides = {}
        if resources["cpu"] is not None:
            overrides["override_cpus"] = resources["cpu"]
        if resources["memory_mb"] is not None:
            overrides["override_memory_mb"] = resources["memory_mb"]
        box.env = EnvironmentFactory.create_environment_from_config(
            config=self.config,
            environment_dir=directory,
            environment_name=paths.task_dir.name,
            session_id=params["sandbox_id"],
            trial_paths=trial,
            task_env_config=config,
            mounts=mounts or None,
            network_policy=policy,
            phase_network_policies=[policy],
            persistent_env=params["env"],
            enable_environment_dir_upload=not bundled,
            **overrides,
        )
        upload = mounts if not box.env.capabilities.mounted else []
        if upload and any(m["secret"] for m in params["mounts"]):
            raise ValueError("secret files require a native read-only mount")
        if any(not m.get("read_only") for m in upload):
            raise ValueError("this Harbor provider cannot bind-mount writable paths")
        await box.env.start(force_build=self.config.force_build)
        for mount in upload:
            await self.upload(box.env, mount["source"], mount["target"])

    def box(self, params):
        box = self.sandboxes.get(params["sandbox_id"])
        if box is None or box.closed or box.env is None:
            raise ValueError("unknown sandbox")
        return box

    async def exec(self, params, request_id):
        box = self.box(params)
        streamed = False

        async def output(text, stream):
            nonlocal streamed
            streamed = True
            self.emit(request_id, stream, text)

        # Harbor stops only its local client on timeout. coreutils `timeout` also
        # stops the process tree in the sandbox, so use it wherever it exists.
        seconds = max(1, -(-params["timeout_ms"] // 1000))
        command = shlex.join(params["argv"])
        command = (
            "if command -v timeout >/dev/null 2>&1; "
            f"then exec timeout -k 2 {seconds} {command}; else exec {command}; fi"
        )
        started = time.monotonic()
        box.tasks.add(asyncio.current_task())
        try:
            with box.env.scoped_output_callback(output):
                result = await box.env.exec(
                    command,
                    cwd=params["workdir"],
                    env=params["env"],
                    timeout_sec=seconds + 3,
                )
            code = result.return_code
            if not streamed:
                self.emit(request_id, "stdout", result.stdout)
                self.emit(request_id, "stderr", result.stderr)
        except (TimeoutError, RuntimeError):
            if time.monotonic() - started < seconds:
                raise
            code = 124
        finally:
            box.tasks.discard(asyncio.current_task())
        elapsed = time.monotonic() - started
        return {
            "exit_code": code,
            "timed_out": code in (124, 137) and elapsed >= seconds,
            "duration_ms": int(elapsed * 1000),
        }

    def emit(self, request_id, stream, text):
        data = (text or "").encode()
        for start in range(0, len(data), 1 << 20):
            chunk = base64.b64encode(data[start : start + (1 << 20)]).decode()
            send(
                {
                    "method": "exec.output",
                    "params": {"request_id": request_id, "stream": stream, "data": chunk},
                }
            )

    async def upload(self, env, src, dst):
        if Path(src).is_dir():
            await env.upload_dir(src, dst)
            return
        parent = str(Path(dst).parent)
        made = await env.exec(shlex.join(["mkdir", "-p", parent]), timeout_sec=30, user="root")
        if made.return_code:
            raise RuntimeError(f"could not create {parent}")
        await env.upload_file(src, dst)

    async def copy_in(self, params, _id):
        await self.upload(self.box(params).env, params["src"], params["dst"])
        return {}

    async def copy_out(self, params, _id):
        env, src, dst = self.box(params).env, params["src"], Path(params["dst"])
        if await env.is_dir(src):
            dst.mkdir(parents=True, exist_ok=True)
            await env.download_dir(src, dst)
        else:
            dst.parent.mkdir(parents=True, exist_ok=True)
            await env.download_file(src, dst)
        return {}

    async def remove(self, sandbox_id):
        box = self.sandboxes.get(sandbox_id)
        if box is None:
            return False
        tasks = [task for task in box.tasks if task is not asyncio.current_task()]
        for task in tasks:
            task.cancel()
        # A cancelled prepare removes its own sandbox, so wait before locking.
        await asyncio.gather(*tasks, return_exceptions=True)
        async with box.lock:
            if box.closed:
                return False
            if box.env is not None:
                await box.env.stop(delete=True)
            box.closed = True
            box.temp.cleanup()
            self.sandboxes.pop(sandbox_id, None)
        return True

    async def destroy(self, params, _id):
        await self.remove(params["sandbox_id"])
        return {}

    async def cancel_run(self, params, _id):
        ids = [key for key, box in self.sandboxes.items() if box.run_id == params["run_id"]]
        results = await asyncio.gather(*map(self.remove, ids), return_exceptions=True)
        errors = [str(item) for item in results if isinstance(item, BaseException)]
        return {"cancelled": len(ids) - len(errors), "errors": errors}

    async def handle(self, message):
        request_id, method = message["id"], message["method"]
        try:
            if method not in METHODS:
                error = {"code": -32601, "message": f"unknown method {method}"}
                send({"id": request_id, "error": error})
                return
            result = await getattr(self, method)(message.get("params", {}), request_id)
            send({"id": request_id, "result": result})
        except asyncio.CancelledError:
            send({"id": request_id, "error": {"code": -32800, "message": "cancelled"}})
        except Exception as exc:
            text = f"{type(exc).__name__}: {exc}"
            send({"id": request_id, "error": {"code": -32000, "message": text}})
        finally:
            self.requests.pop(request_id, None)

    async def serve(self):
        reader = asyncio.StreamReader(limit=LINE_LIMIT)
        loop = asyncio.get_running_loop()
        await loop.connect_read_pipe(lambda: asyncio.StreamReaderProtocol(reader), sys.stdin)
        for number in (signal.SIGTERM, signal.SIGINT):
            loop.add_signal_handler(number, reader.feed_eof)
        try:
            while line := await reader.readline():
                message = json.loads(line)
                if "id" in message:
                    task = asyncio.create_task(self.handle(message))
                    self.requests[message["id"]] = task
                elif message.get("method") == "cancel":
                    task = self.requests.get(message["params"]["request_id"])
                    if task is not None:
                        task.cancel()
        finally:
            # Requests queued just before EOF (such as a destroy) register first.
            await asyncio.sleep(0)
            await asyncio.gather(*map(self.remove, list(self.sandboxes)), return_exceptions=True)


METHODS = {"health", "prepare", "exec", "copy_in", "copy_out", "destroy", "cancel_run"}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--env", default="docker", help="Harbor environment type")
    parser.add_argument("--import-path", help="custom Harbor environment, module:Class")
    parser.add_argument("--ek", action="append", default=[], help="provider option key=value")
    asyncio.run(Bridge(parser.parse_args()).serve())
