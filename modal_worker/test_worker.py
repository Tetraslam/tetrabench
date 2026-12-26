import io
import json
import os
import re
import shutil
import subprocess
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, call

import pytest

from modal_worker import cli, worker as w


@pytest.fixture
def spec():
    return {
        "run_id": "r1",
        "trials": [
            {
                "trial_id": "t1",
                "harness": "codex",
                "argv": ["codex", "exec", "fix it"],
                "workspace": {"x": "before\n"},
                "tests": {"test.sh": "true"},
                "overlay": {".codex/config.toml": "# config"},
                "secret_keys": ["OPENAI_API_KEY"],
                "secret_files": {"OPENAI_API_KEY": ".codex/token"},
            }
        ],
    }


class State(dict):
    def put(self, key, value, *, skip_if_exists):
        if key in self and skip_if_exists:
            return False
        self[key] = value
        return True


@pytest.fixture(autouse=True)
def offline(monkeypatch, tmp_path):
    w.build_harness_layer.cache_clear()
    monkeypatch.setattr(w, "state", State())
    monkeypatch.setattr(cli, "state", w.state)
    monkeypatch.setattr(w, "s3", Mock())
    monkeypatch.setattr(cli, "s3", w.s3)
    monkeypatch.setattr(w, "volume", Mock())
    monkeypatch.setattr(cli, "volume", w.volume)
    monkeypatch.setattr(w, "VOLUME_ROOT", tmp_path / "vol")
    monkeypatch.setattr(w, "STORAGE", "volume")
    monkeypatch.setattr(cli, "STORAGE", "volume")
    monkeypatch.setenv("BUCKET_NAME", "bucket")
    monkeypatch.setattr(w, "base", Mock())
    monkeypatch.setattr(w.modal.App, "lookup", Mock())
    monkeypatch.setattr(w.modal, "Sandbox", Mock())
    monkeypatch.setattr(w.modal, "Image", Mock())
    monkeypatch.setattr(w.modal.Secret, "from_name", Mock(return_value="agent-secret"))
    monkeypatch.setattr(w.modal.Function, "from_name", Mock())
    yield
    w.build_harness_layer.cache_clear()


@pytest.mark.parametrize(
    "bad",
    [
        {"argv": ["codex", "--api-key=canary"]},
        {"argv": ["env", "OPENAI_API_KEY=canary", "codex"]},
        {"env": {"OPENAI_API_KEY": "canary"}},
        {"secret_keys": {"OPENAI_API_KEY": "canary"}},
        {"api_key": "canary"},
        {"trial_id": "../id"},
        {"argv": "echo"},
        {"workspace": {"/etc/shadow": "a"}},
        {"secret_files": {"OPENAI_API_KEY": "../secret"}},
        {"harness": "unknown"},
        {"tests": {}},
        {"overlay": {".git/config": "x"}},
        {"timeout": 0},
        {"secret_keys": ["PATH"]},
    ],
)
def test_spec(spec, bad):
    assert w.parse_spec(spec) == spec
    spec["trials"][0].update(bad)
    with pytest.raises(ValueError):
        w.parse_spec(spec)


def test_duplicate(spec):
    spec["trials"] *= 2
    with pytest.raises(ValueError):
        w.parse_spec(spec)


def test_image_cache():
    for h, (package, version) in w.PACKAGES.items():
        layer = w.build_harness_layer(h, version)
        assert w.build_harness_layer(h, version) is layer
        if package:
            w.base.run_commands.assert_called_with(f"npm install -g {package}@{version}")
    assert w.base.run_commands.call_count == 4
    w.modal.App.lookup.assert_called_with(w.APP)
    w.base.build.assert_called_with(w.modal.App.lookup.return_value)
    with pytest.raises(ValueError):
        w.build_harness_layer("codex", "latest")


def test_pins_match_the_rust_registry():
    source = Path(w.__file__).parent.parent / "crates/tb-harnesses/src/registry.rs"
    entry = r'name: "([^"]+)",\s+version: "([^"]+)",\s+binary: "[^"]+",\s+package: Some\("([^"]+)"\)'
    pins = {name: (package, version) for name, version, package in re.findall(entry, source.read_text())}
    assert pins == {h: pin for h, pin in w.PACKAGES.items() if pin[0]}


@pytest.mark.parametrize(
    "env, expected",
    [
        ({}, "volume"),
        ({"BUCKET_NAME": "b"}, "volume"),
        ({"BUCKET_NAME": "b", "AWS_ACCESS_KEY_ID": "i", "AWS_SECRET_ACCESS_KEY": "k"}, "tigris"),
        ({"TB_MODAL_STORAGE": "tigris"}, "tigris"),
        (
            {
                "TB_MODAL_STORAGE": "volume",
                "BUCKET_NAME": "b",
                "AWS_ACCESS_KEY_ID": "i",
                "AWS_SECRET_ACCESS_KEY": "k",
            },
            "volume",
        ),
    ],
)
def test_storage_mode(env, expected):
    assert w.storage_mode(env) == expected


def test_storage_mode_typo():
    with pytest.raises(ValueError):
        w.storage_mode({"TB_MODAL_STORAGE": "s3"})


def saved():
    """Everything in the fake volume, by key."""
    root = w.VOLUME_ROOT
    return {str(p.relative_to(root)): p.read_bytes() for p in root.rglob("*") if p.is_file()}


def sandbox(*messages):
    sb = Mock()
    proc = sb.exec.return_value
    proc.stdout = [json.dumps(m) for m in messages]
    proc.wait.return_value = 0
    return sb


def payload(sb):
    return json.loads(b"".join(c.args[0] for c in sb.exec.return_value.stdin.write.call_args_list))


@pytest.mark.parametrize("storage", ["volume", "tigris"])
def test_trial(spec, capsys, monkeypatch, storage):
    monkeypatch.setattr(w, "STORAGE", storage)
    commits = []
    w.volume.commit.side_effect = lambda: commits.append(set(saved()))
    monkeypatch.setenv("OPENAI_API_KEY", "canary")
    agent = sandbox({"log": "hello\n"}, {"chunk": "YWJj"}, {"exit": 0})
    verifier = sandbox({"log": "ok"}, {"exit": 0, "reward": {"reward": 1}})

    def create(*args, **kwargs):
        assert kwargs["tags"] == {"tetrabench_run": "r1", "tetrabench_trial": "t1"}
        if kwargs["block_network"]:
            agent.terminate.assert_called_once_with(wait=True)
            return verifier
        return agent

    w.modal.Sandbox.create.side_effect = create
    row = w.run_trial.local(spec["trials"][0], "r1", {"custom": "base", "codex": "agent"})
    assert row["status"] == "passed"
    assert "tests" not in payload(agent)
    assert agent.exec.call_args.kwargs["secrets"] == ["agent-secret"]
    assert verifier.exec.call_args.kwargs["secrets"] == []
    assert set(payload(verifier)) == {"workspace", "patch", "tests"}
    assert "env" not in verifier.exec.call_args.kwargs
    verifier.terminate.assert_called_once_with(wait=True)
    prefix = "runs/r1/trials/t1/"
    if storage == "tigris":
        writes = w.s3().put_object.call_args_list
        files = {c.kwargs["Key"]: c.kwargs["Body"] for c in writes}
        assert writes[-1].kwargs["Key"] == prefix + "trial.json"
        w.volume.commit.assert_not_called()
    else:
        files = saved()
        assert commits == [set(files) - {prefix + "trial.json"}, set(files)]
        w.s3.assert_not_called()
    assert set(files) == {
        prefix + n
        for n in (
            "agent.log",
            "verifier.log",
            "reward.json",
            "trajectory.atif.json",
            "diff.patch",
            "trial.json",
        )
    }
    assert files[prefix + "diff.patch"] == b"abc"
    assert json.loads(files[prefix + "trial.json"]) == row
    events = capsys.readouterr().out
    assert [json.loads(line)["event"] for line in events.splitlines()] == [
        "trial.started",
        "trial.log",
        "trial.log",
        "trial.finished",
    ]
    assert "canary" not in str((files, events, spec, payload(agent), payload(verifier)))


def test_failure_cleanup(spec):
    sb = sandbox()
    sb.exec.side_effect = RuntimeError("canary")
    w.modal.Sandbox.create.return_value = sb
    row = w.run_trial.local(spec["trials"][0], "r1", {"codex": "agent"})
    assert row["status"] == "errored"
    sb.terminate.assert_called_once()
    assert saved() and "canary" not in str(saved())


def test_cancel_during_create():
    sb, other = Mock(), Mock()
    w.modal.Sandbox.list.return_value = [other]

    def create(*args, **kwargs):
        assert w.cancel_run.local("r1")["status"] == "cancelled"
        return sb

    w.modal.Sandbox.create.side_effect = create
    with pytest.raises(InterruptedError):
        w.phase({"tetrabench_run": "r1"}, "img", {"argv": ["x"]}, 60, [])
    w.modal.Sandbox.list.assert_called_once_with(tags={"tetrabench_run": "r1"})
    for box in (sb, other):
        box.terminate.assert_called_once_with(wait=True)
        box.exec.assert_not_called()


def test_queued_cancellation(spec):
    w.modal.Sandbox.list.return_value = []
    w.cancel_run.local("r1")
    assert w.run_trial.local(spec["trials"][0], "r1", {})["status"] == "cancelled"
    w.modal.Sandbox.create.assert_not_called()
    w.volume.commit.assert_not_called()


def test_batch(spec, monkeypatch):
    spec["trials"].append(spec["trials"][0] | {"trial_id": "t2"})
    fn = Mock()
    fn.map.return_value = [{"status": "passed"}, RuntimeError("canary")]
    monkeypatch.setattr(w, "run_trial", fn)
    summary = w.run_batch.local(spec)
    assert summary["completed"] == 2 and summary["failed"] == 1
    assert fn.map.call_args.kwargs["order_outputs"] is False
    assert summary["storage"] == "volume"
    files = saved()
    assert set(files) == {f"runs/r1/{n}" for n in ("run.json", "metrics.jsonl", "meta.json")}
    assert "canary" not in str(files)
    w.volume.reset_mock()
    assert w.status.local("r1") == summary
    w.volume.commit.assert_not_called()
    w.s3.assert_not_called()


def test_cli(monkeypatch, capsys, spec, tmp_path):
    fn = w.modal.Function.from_name.return_value
    fn.spawn.return_value = SimpleNamespace(object_id="fc-1")
    fn.remote.return_value = {"status": "running"}
    monkeypatch.setattr(w.app, "deploy", lambda: print("SDK output"))
    monkeypatch.setattr(cli.sys, "stdin", io.StringIO(json.dumps(spec)))
    for args, expected in [
        (["deploy"], {"app": w.APP}),
        (["submit"], {"run_id": "r1", "call_id": "fc-1"}),
        (["status", "r1"], {"status": "running"}),
        (["cancel", "r1"], {"status": "running"}),
    ]:
        assert cli.main(args) == 0
        assert json.loads(capsys.readouterr().out) == expected
    fn.spawn.assert_called_once_with(spec)
    assert w.modal.Function.from_name.call_args_list == [
        call(w.APP, k) for k in ("run_batch", "status", "cancel_run")
    ]
    # The run's own record wins over the local setting.
    w.state["r1"] = {"storage": "tigris"}
    paginator = w.s3().get_paginator.return_value
    paginator.paginate.return_value = [{"Contents": [{"Key": "runs/r1/run.json"}]}]
    assert cli.main(["pull", "r1", str(tmp_path)]) == 0
    assert json.loads(capsys.readouterr().out)["files"] == 1
    w.s3().download_file.assert_called_once_with("bucket", "runs/r1/run.json", str(tmp_path / "r1/run.json"))
    monkeypatch.setattr(cli.sys, "stdin", io.StringIO('{"api_key":"canary"}'))
    assert cli.main(["submit"]) == 1
    assert json.loads(capsys.readouterr().out) == {"error": "ValueError"}
    fn.spawn.assert_called_once()


def entry(path, kind="FILE"):
    return SimpleNamespace(path=path, type=getattr(cli.modal.volume.FileEntryType, kind))


def test_pull_from_volume(capsys, tmp_path):
    w.volume.iterdir.return_value = [
        entry("runs/r1/trials", "DIRECTORY"),
        entry("runs/r1/run.json"),
        entry("runs/r1/trials/t1/agent.log"),
    ]
    w.volume.read_file.side_effect = lambda key: iter([key.encode(), b"!"])
    assert cli.main(["pull", "r1", str(tmp_path)]) == 0
    assert json.loads(capsys.readouterr().out) == {"run_id": "r1", "path": str(tmp_path / "r1"), "files": 2}
    w.volume.iterdir.assert_called_once_with("runs/r1/", recursive=True)
    assert (tmp_path / "r1/trials/t1/agent.log").read_bytes() == b"runs/r1/trials/t1/agent.log!"
    w.s3.assert_not_called()

    for bad in ("runs/r1/../../x", "runs/r2/run.json"):
        w.volume.iterdir.return_value = [entry(bad)]
        assert cli.main(["pull", "r1", str(tmp_path)]) == 1
        assert json.loads(capsys.readouterr().out) == {"error": "ValueError"}

    w.volume.iterdir.side_effect = cli.modal.exception.NotFoundError("no directory")
    assert cli.main(["pull", "r1", str(tmp_path)]) == 0
    assert json.loads(capsys.readouterr().out)["files"] == 0


def test_health(capsys):
    hydrate = w.modal.Function.from_name.return_value.hydrate
    assert cli.main(["health"]) == 0
    assert json.loads(capsys.readouterr().out) == {"deployed": True, "app": w.APP}
    w.modal.Function.from_name.assert_called_once_with(w.APP, "status")
    for error, reason in [
        (cli.modal.exception.NotFoundError("canary"), f"not deployed; run: {cli.DEPLOY}"),
        (cli.modal.exception.AuthError("canary"), "AuthError"),
    ]:
        hydrate.side_effect = error
        assert cli.main(["health"]) == 0
        assert json.loads(capsys.readouterr().out) == {"deployed": False, "app": w.APP, "reason": reason}


def test_deploy_without_the_tigris_secret(monkeypatch, capsys):
    monkeypatch.setattr(w.app, "deploy", Mock(side_effect=cli.modal.exception.NotFoundError("canary")))
    assert cli.main(["deploy"]) == 1
    assert json.loads(capsys.readouterr().out) == {"error": "NotFoundError"}
    monkeypatch.setattr(cli, "STORAGE", "tigris")
    assert cli.main(["deploy"]) == 1
    assert "TB_MODAL_STORAGE=volume" in json.loads(capsys.readouterr().out)["error"]


@pytest.mark.skipif(not shutil.which("bwrap"), reason="requires Linux user namespaces")
def test_real_phase_protocol(tmp_path, spec):
    # Single-uid user namespace: map the sandbox's trial account to the namespace uid.
    passwd = tmp_path / "passwd"
    passwd.write_text("trial:x:0:0::/home/trial:/bin/bash\n")
    group = tmp_path / "group"
    group.write_text("trial:x:0:\n")

    def execute(payload):
        cmd = [
            "bwrap",
            "--unshare-all",
            "--uid",
            "0",
            "--gid",
            "0",
            "--clearenv",
            "--setenv",
            "PATH",
            "/usr/bin",
            "--ro-bind",
            "/usr",
            "/usr",
        ]
        for host_path in ("/bin", "/lib", "/lib64"):
            if os.path.islink(host_path):
                cmd.extend(["--symlink", os.readlink(host_path), host_path])
            elif os.path.isdir(host_path):
                cmd.extend(["--ro-bind", host_path, host_path])
        cmd.extend([
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--dir",
            "/root",
            "--dir",
            "/home/trial",
            "--ro-bind",
            str(passwd),
            "/etc/passwd",
            "--ro-bind",
            str(group),
            "/etc/group",
        ])
        if "argv" in payload:
            cmd.extend(["--setenv", "OPENAI_API_KEY", "test-canary"])
        # Unprivileged user namespaces prohibit setgroups(2).
        source = w.PHASE.replace("extra_groups=[],", "")
        return subprocess.run(
            cmd + ["python3", "-I", "-c", source], input=json.dumps(payload), text=True, capture_output=True
        )

    trial = spec["trials"][0]
    trial.pop("tests")
    trial["argv"] = [
        "bash",
        "-ec",
        """test "$(stat -c %a ~/.codex/token)" = 600
test -f ~/.codex/config.toml
cat ~/.codex/token
echo after > x
printf '\\0data' > binary""",
    ]
    proc = execute(trial)
    assert proc.returncode == 0, proc.stderr
    assert "test-canary" not in proc.stdout and "[REDACTED]" in proc.stdout
    msgs = list(map(json.loads, proc.stdout.splitlines()))
    assert msgs[-1]["exit"] == 0
    verify = execute(
        {
            "workspace": trial["workspace"],
            "patch": "".join(m.get("chunk", "") for m in msgs),
            "tests": {
                "test.sh": """set -e
test -z "$OPENAI_API_KEY"
test ! -e ~/.codex/token
grep after x
test "$(wc -c < binary)" = 5
echo '{"reward":1}' > /logs/verifier/reward.json"""
            },
        }
    )
    assert verify.returncode == 0, verify.stderr
    assert json.loads(verify.stdout.splitlines()[-1])["reward"] == {"reward": 1}
    trial["argv"] = ["bash", "-c", "cp ~/.codex/token stolen"]
    rejected = execute(trial)
    assert rejected.returncode != 0 and not rejected.stdout
