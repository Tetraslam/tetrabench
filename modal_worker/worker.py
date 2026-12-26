"""Public JSON in, detached Modal map, artifacts out.

From the repo root: uv run --project modal_worker python -m modal_worker.cli submit -
Example stdin: {"run_id":"r1","trials":[{"trial_id":"t1","harness":"custom",
"argv":["touch","ok"],"workspace":{},"tests":{"test.sh":"test -e ok && echo '{\\"reward\\":1}' > /logs/verifier/reward.json"}}]}

All input is public, including argv and the UTF-8 workspace/tests/overlay file maps.
Overlay paths and secret_files destinations are relative to the agent's HOME.
Use secret_keys: ["OPENAI_API_KEY"] and secret_files: {"OPENAI_API_KEY": ".key"}
for keys from Modal Secret tetrabench-agent. Never inline credentials in files or argv.

Artifacts go to the Modal Volume tetrabench-runs, which needs no setup. To use Tigris
instead, create the Modal Secret tetrabench-tigris with BUCKET_NAME and AWS credentials,
export the same variables locally for pull, and deploy. TB_MODAL_STORAGE=volume|tigris
overrides the choice.
"""

import base64
import json
import math
import os
import re
import time
from concurrent.futures import ThreadPoolExecutor
from datetime import UTC, datetime
from functools import cache
from pathlib import Path

import boto3
import modal

APP = "tetrabench-worker"
PACKAGES = {
    "opencode": ("@opencode/cli", "2.6.7"),
    "claude-code": ("@anthropic-ai/claude-code", "2.1.358"),
    "codex": ("@openai/codex", "0.180.0"),
    "pi": ("@earendil-works/pi-coding-agent", "1.11.0"),
    "custom": (None, None),
    "oracle": (None, None),
}
app = modal.App(APP)
TIGRIS_SECRET = "tetrabench-tigris"
VOLUME_ROOT = Path("/vol")


def storage_mode(env):
    mode = env.get("TB_MODAL_STORAGE")
    if not mode:
        keys = ("BUCKET_NAME", "AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY")
        mode = "tigris" if all(env.get(k) for k in keys) else "volume"
    if mode not in ("volume", "tigris"):
        raise ValueError("TB_MODAL_STORAGE must be volume or tigris")
    return mode


STORAGE = storage_mode(os.environ)
state = modal.Dict.from_name(APP, create_if_missing=True)
# Version 2 allows commits from hundreds of trials at once.
volume = modal.Volume.from_name("tetrabench-runs", create_if_missing=True, version=2)
artifacts = (
    {"secrets": [modal.Secret.from_name(TIGRIS_SECRET)]}
    if STORAGE == "tigris"
    else {"volumes": {str(VOLUME_ROOT): volume}}
)
controller = (
    modal.Image.debian_slim(python_version="3.12")
    .pip_install("boto3>=1.35")
    # Containers import this module again and must make the same choice as the deploy.
    .env({"TB_MODAL_STORAGE": STORAGE})
)
base = (
    modal.Image.from_registry("node:22-bookworm-slim", add_python="3.12")
    .apt_install("git", "ca-certificates")
    .run_commands("useradd -m -U trial")
)
PHASE = Path(__file__).with_name("phase.py").read_text()


def identifier(name):
    if not isinstance(name, str) or not re.fullmatch(r"[\w-][\w.-]{0,62}", name, re.ASCII):
        raise ValueError("Invalid ID")
    return name


def public_path(name):
    if not isinstance(name, str) or set(name.split("/")) & {"", ".", "..", ".git"}:
        raise ValueError("Invalid relative path")
    return name


def parse_spec(spec):
    """Only public text files and argv. Auth is by key name, never by value."""
    if set(spec) != {"run_id", "trials"} or not isinstance(spec["trials"], list) or not spec["trials"]:
        raise ValueError("Expected run_id and nonempty trials")
    identifier(spec["run_id"])
    seen = set()
    for t in spec["trials"]:
        required = {"trial_id", "harness", "workspace", "tests", "argv"}
        optional = {
            "overlay",
            "secret_keys",
            "secret_files",
            "timeout",
            "model",
            "task_id",
            "mod_name",
            "mod_digest",
            "attempt",
        }
        if not required <= t.keys() <= required | optional or t["harness"] not in PACKAGES:
            raise ValueError("Invalid trial fields or harness")
        tid = identifier(t["trial_id"])
        if tid in seen:
            raise ValueError("Duplicate trial")
        seen.add(tid)
        if not all(isinstance(t.get(k, ""), str) for k in ("task_id", "model", "mod_name", "mod_digest")):
            raise ValueError("Invalid trial metadata")
        if type(t.get("attempt", 1)) is not int or not 1 <= t.get("attempt", 1) <= 2**32 - 1:
            raise ValueError("Invalid attempt")
        if not isinstance(t["argv"], list) or not t["argv"] or not all(isinstance(a, str) for a in t["argv"]):
            raise ValueError("Expected public argv")
        if any(
            re.search(r"(?i)(?:--(?:api-key|token|password)\b|(?:API_KEY|TOKEN|SECRET)=)", a)
            for a in t["argv"]
        ):
            raise ValueError("Use secret_keys, not inline credentials")
        keys = t.get("secret_keys", [])
        if not isinstance(keys, list) or not all(
            re.fullmatch(r"[A-Z][A-Z0-9_]*_(API_KEY|TOKEN|SECRET)", k) for k in keys
        ):
            raise ValueError("Expected secret names")
        for key, name in t.get("secret_files", {}).items():
            if key not in keys:
                raise ValueError("Missing secret binding")
            public_path(name)
        for field in ("workspace", "tests", "overlay"):
            for name, text in t.get(field, {}).items():
                public_path(name)
                if not isinstance(text, str):
                    raise ValueError("Expected text files")
        timeout = t.get("timeout", 900)
        if "test.sh" not in t["tests"] or type(timeout) is not int or not 1 <= timeout <= 36000:
            raise ValueError("Missing test.sh or invalid timeout")
    return spec


@cache
def build_harness_layer(harness, version):
    package, pin = PACKAGES[harness]
    if version != pin:
        raise ValueError("Unsupported harness version")
    image = base.run_commands(f"npm install -g {package}@{pin}") if package else base
    # The decorator app inside a deployed function lacks the image resolver's
    # load context. Lookup binds the build to the live app and environment.
    return image.build(modal.App.lookup(APP))


@cache
def s3():
    return boto3.client("s3", endpoint_url="https://t3.storage.dev", region_name="auto")


def save(files):
    """Returns once every file is visible to pull."""
    data = {
        key: value if isinstance(value, (bytes, str)) else json.dumps(value, allow_nan=False)
        for key, value in files.items()
    }
    if STORAGE == "tigris":
        client = s3()
        bucket = os.environ["BUCKET_NAME"]
        with ThreadPoolExecutor(len(data)) as pool:
            list(pool.map(lambda key: client.put_object(Bucket=bucket, Key=key, Body=data[key]), data))
        return
    for key, value in data.items():
        path = VOLUME_ROOT / key
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(value.encode() if isinstance(value, str) else value)
    volume.commit()


def event(kind, **fields):
    print(json.dumps({"event": kind, **fields}), flush=True)


def phase(tags, image, payload, timeout, logs):
    run = tags["tetrabench_run"]
    agent = "argv" in payload
    if state.get((run, "cancel")):
        raise InterruptedError
    sb = modal.Sandbox.create(
        "sleep",
        "infinity",
        app=app,
        image=image,
        tags=tags,
        timeout=timeout,
        block_network=not agent,
    )
    try:
        # Close the create/list race with cancel_run.
        if state.get((run, "cancel")):
            raise InterruptedError
        secrets = []
        if agent and payload.get("secret_keys"):
            secrets.append(modal.Secret.from_name("tetrabench-agent", required_keys=payload["secret_keys"]))
        proc = sb.exec(
            "python3",
            "-I",
            "-c",
            PHASE,
            secrets=secrets,
            bufsize=1,
            stderr=modal.stream_type.StreamType.DEVNULL,
        )
        data = json.dumps(payload).encode()
        for i in range(0, len(data), 1 << 20):
            proc.stdin.write(data[i : i + (1 << 20)])
            proc.stdin.drain()
        proc.stdin.write_eof()
        proc.stdin.drain()
        chunks = []
        result = {}
        for line in proc.stdout:
            msg = json.loads(line)
            if "log" in msg:
                logs.append(msg["log"])
                event(
                    "trial.log",
                    run_id=run,
                    trial_id=tags["tetrabench_trial"],
                    stream="agent" if agent else "verifier",
                    line=msg["log"],
                )
            elif "chunk" in msg:
                chunks.append(msg["chunk"])
            else:
                result = msg
        if proc.wait() or "exit" not in result:
            raise RuntimeError("Sandbox failed")
        return result | {"patch": "".join(chunks)}
    finally:
        sb.terminate(wait=True)


@app.function(image=controller, timeout=86400, **artifacts)
def run_trial(t, run, images):
    tid = t["trial_id"]
    if state.get((run, "cancel")):
        return {"run_id": run, "trial_id": tid, "status": "cancelled"}
    tags = {"tetrabench_run": run, "tetrabench_trial": tid}
    start = time.monotonic()
    info = {
        "run_id": run,
        "trial_id": tid,
        "started_at": datetime.now(UTC).isoformat(),
        "task_id": t.get("task_id", tid),
        "harness": t["harness"],
        "model": t.get("model", ""),
        "mod_name": t.get("mod_name", ""),
        "mod_digest": t.get("mod_digest", ""),
        "attempt": t.get("attempt", 1),
        "engine_kind": "modal",
        "setup_ms": 0,
        "agent_ms": 0,
        "verify_ms": 0,
        "tokens_in": 0,
        "tokens_out": 0,
        "tokens_cache_read": 0,
        "tokens_reasoning": 0,
        "cost_usd": 0,
        "cost_source": "unknown",
    }
    event("trial.started", **info)
    agent, verifier = [], []
    patch = b""
    reward = {
        "reward": 0,
        "passed": False,
        "grader_kind": "script",
        "gates": {},
        "metrics": {},
        "deterministic": True,
    }
    timeout = t.get("timeout", 900)
    try:
        payload = {k: t[k] for k in ("argv", "workspace", "overlay", "secret_keys", "secret_files") if k in t}
        result = phase(tags, modal.Image.from_id(images[t["harness"]]), payload, timeout, agent)
        patch = base64.b64decode(result["patch"], validate=True)
        now = time.monotonic()
        info.update(exit_code=result["exit"], agent_ms=round(1000 * (now - start)))
        check = {"workspace": t["workspace"], "patch": result["patch"], "tests": t["tests"]}
        verdict = phase(tags, modal.Image.from_id(images["custom"]), check, timeout, verifier)
        info.update(verifier_exit=verdict["exit"], verify_ms=round(1000 * (time.monotonic() - now)))
        score = verdict["reward"]["reward"]
        if type(score) not in (int, float) or not math.isfinite(score) or not 0 <= score <= 1:
            raise ValueError("Invalid reward")
        passed = score == 1 and all(g["passed"] for g in verdict["reward"].get("gates", {}).values())
        reward.update({"passed": passed, **verdict["reward"]})
        info["status"] = "passed" if reward["passed"] else "failed"
    except Exception as exc:
        info.update(status="cancelled" if state.get((run, "cancel")) else "errored", error=type(exc).__name__)
    info.update(ended_at=datetime.now(UTC).isoformat(), reward=reward)
    trajectory = {
        "schema_version": "ATIF-v1.5",
        "session_id": tid,
        "agent": {"name": t["harness"], "version": PACKAGES[t["harness"]][1] or "custom"},
        "steps": [{"step_id": i, "source": "agent", "message": line} for i, line in enumerate(agent, 1)],
    }
    prefix = f"runs/{run}/trials/{tid}/"
    files = {
        "agent.log": "".join(agent),
        "verifier.log": "".join(verifier),
        "diff.patch": patch,
        "trajectory.atif.json": trajectory,
        "reward.json": reward,
    }
    save({prefix + name: value for name, value in files.items()})
    # Saved separately because its presence marks the trial's artifacts as complete.
    save({prefix + "trial.json": info})
    event("trial.finished", **info)
    return info


@app.function(image=controller, timeout=86400, **artifacts)
def run_batch(spec):
    run = parse_spec(spec)["run_id"]
    summary = {
        "run_id": run,
        "total": len(spec["trials"]),
        "completed": 0,
        "failed": 0,
        "status": "running",
        "storage": STORAGE,
    }
    if not state.put(run, summary, skip_if_exists=True):
        raise ValueError("Duplicate run")
    event("run.started", **summary)
    try:
        save({f"runs/{run}/run.json": spec})
        harnesses = {"custom"} | {t["harness"] for t in spec["trials"] if PACKAGES[t["harness"]][0]}

        def build(h):
            return build_harness_layer(h, PACKAGES[h][1]).object_id

        if state.get((run, "cancel")):
            raise InterruptedError
        with ThreadPoolExecutor(len(harnesses)) as pool:
            images = dict(zip(harnesses, pool.map(build, harnesses), strict=True))
        images["oracle"] = images["custom"]
        if state.get((run, "cancel")):
            raise InterruptedError
        kwargs = {"run": run, "images": images}
        metrics = []
        next_update = 0
        for row in run_trial.map(spec["trials"], kwargs=kwargs, order_outputs=False, return_exceptions=True):
            if isinstance(row, Exception):
                row = {"status": "errored", "error": type(row).__name__}
            metrics.append(json.dumps(row) + "\n")
            summary["completed"] += 1
            summary["failed"] += row["status"] == "errored"
            if time.monotonic() >= next_update:
                state[run] = summary
                next_update = time.monotonic() + 0.25
        save({f"runs/{run}/metrics.jsonl": "".join(metrics)})
        summary["status"] = "failed" if summary["failed"] else "completed"
    except Exception as exc:
        summary.update(status="failed", error=type(exc).__name__)
    state[run] = summary
    summary = status.local(run)
    save({f"runs/{run}/meta.json": summary})
    event("run.finished", **summary)
    return summary


@app.function(image=controller)
def status(run_id):
    summary = state.get(identifier(run_id), {"run_id": run_id, "status": "unknown"})
    return summary | {"status": "cancelled"} if state.get((run_id, "cancel")) else summary


@app.function(image=controller)
def cancel_run(run_id):
    if status.local(run_id)["status"] not in ("completed", "failed"):
        state[(run_id, "cancel")] = True
        boxes = list(modal.Sandbox.list(tags={"tetrabench_run": run_id}))
        with ThreadPoolExecutor(32) as pool:
            list(pool.map(lambda sb: sb.terminate(wait=True), boxes))
    return status.local(run_id)
