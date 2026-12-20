from __future__ import annotations

import json
from decimal import Decimal
from pathlib import Path
from types import SimpleNamespace

import pytest
from typer.testing import CliRunner

from tetrabench.canonical_json import loads_canonical_json
from tetrabench.cli import app
from tetrabench.compare import compare_summaries, compared_run, load_result_file
from tetrabench.remote import RemoteResult
from tetrabench.rewards import (
    SectionRewardSummary,
    TaskRewardSummary,
    TrialReward,
    _mean,
    _ratio,
)

FIXTURES = Path(__file__).parent / "fixtures" / "compare"
runner = CliRunner()


def _binary(results: dict[str, list[int]]) -> SectionRewardSummary:
    trials = sorted(
        (
            TrialReward(
                task_id=task_id,
                trial_name=f"{task_id}__{index}",
                policy="binary",
                value=str(value),
            )
            for task_id, values in results.items()
            for index, value in enumerate(values)
        ),
        key=lambda item: (item.task_id, item.trial_name),
    )
    tasks = tuple(
        TaskRewardSummary(
            task_id=task_id,
            policy="binary",
            sample_count=len(values),
            pass_count=sum(values),
            aggregate=_ratio(sum(values), len(values)),
        )
        for task_id, values in sorted(results.items())
    )
    passed = sum(sum(values) for values in results.values())
    samples = sum(len(values) for values in results.values())
    return SectionRewardSummary(
        policy="binary",
        aggregate_kind="binary_pass_rate",
        task_count=len(tasks),
        sample_count=samples,
        pass_count=passed,
        aggregate=_ratio(passed, samples),
        trials=tuple(trials),
        tasks=tasks,
    )


def _numeric(results: dict[str, str | None]) -> SectionRewardSummary:
    trials = tuple(
        TrialReward(
            task_id=task_id,
            trial_name=f"{task_id}__0",
            policy="numeric",
            value=value,
        )
        for task_id, value in sorted(results.items())
        if value is not None
    )
    tasks = tuple(
        TaskRewardSummary(
            task_id=task_id, policy="numeric", sample_count=1, aggregate=value
        )
        for task_id, value in sorted(results.items())
    )
    values = [Decimal(value) for value in results.values() if value is not None]
    return SectionRewardSummary(
        policy="numeric",
        aggregate_kind="numeric_mean",
        task_count=len(tasks),
        sample_count=len(tasks),
        aggregate=_mean(values),
        trials=trials,
        tasks=tasks,
    )


def _compare(before: SectionRewardSummary, after: SectionRewardSummary, **kwargs):
    return compare_summaries(
        compared_run("before", "succeeded", before, "file"),
        before,
        compared_run("after", "succeeded", after, "file"),
        after,
        **kwargs,
    )


def _remote(run_id: str, summary: SectionRewardSummary | None) -> RemoteResult:
    if summary is None:
        return RemoteResult(run_id=run_id, state="nonterminal")
    return RemoteResult(
        run_id=run_id,
        state="terminal",
        outcome="succeeded",
        reward=summary.aggregate,
        summary_status="available",
        summary=summary,
        terminal_sha256="a" * 64,
    )


def _remote_service(monkeypatch, reports: dict[str, RemoteResult]) -> None:
    service = SimpleNamespace(result=lambda run_id: reports[run_id])
    monkeypatch.setattr("tetrabench.cli._remote_result_service", lambda _p: service)


def test_recorded_harbor_results_compare_with_exact_paired_interval() -> None:
    """Fixtures are `result --json` output from two real local Oracle runs."""
    result = runner.invoke(
        app,
        [
            "compare",
            str(FIXTURES / "baseline.json"),
            str(FIXTURES / "candidate.json"),
            "--json",
        ],
    )

    assert result.exit_code == 0, result.output
    assert isinstance(
        loads_canonical_json(result.stdout.removesuffix("\n").encode()), dict
    )
    report = json.loads(result.stdout)
    assert report["policy"] == "binary"
    assert report["baseline"]["pass_count"] == 3
    assert report["candidate"]["pass_count"] == 5
    assert report["shared_task_count"] == 3
    assert (report["baseline_mean"], report["candidate_mean"]) == (
        "0.333333",
        "0.555556",
    )
    assert report["mean_delta"] == "0.222222"
    assert report["interval"] == {
        "confidence": "0.95",
        "lower": "0",
        "method": "paired_bootstrap_percentile",
        "resamples": 10000,
        "seed": 0,
        "upper": "0.666667",
    }
    assert report["verdict"] == "inconclusive"
    assert [(task["task_id"], task["change"]) for task in report["tasks"]] == [
        ("coin-flip", "improved"),
        ("hello-tetrabench", "unchanged"),
        ("off-by-one", "unchanged"),
    ]
    assert report["tasks"][0]["baseline_samples"] == 3


def test_recorded_harbor_results_human_output() -> None:
    result = runner.invoke(
        app,
        ["compare", str(FIXTURES / "candidate.json"), str(FIXTURES / "baseline.json")],
        env={"COLUMNS": "120"},
    )

    assert result.exit_code == 0, result.output
    assert "Baseline: candidate (succeeded; pass rate 0.555556 (5/9))" in result.stdout
    assert "Delta: -0.222222 (95% CI -0.666667 to 0;" in result.stdout
    assert "Verdict: inconclusive (0 improved, 1 regressed, 2 unchanged)" in (
        result.stdout
    )
    assert "coin-flip" in result.stdout


def test_consistent_regression_is_detected_and_can_fail_the_command(
    monkeypatch,
) -> None:
    tasks = [f"task-{index:02d}" for index in range(20)]
    before = _binary({task: [1, 1] for task in tasks})
    after = _binary(
        {task: [1, 0] if index < 12 else [1, 1] for index, task in enumerate(tasks)}
    )
    _remote_service(
        monkeypatch, {"old": _remote("old", before), "new": _remote("new", after)}
    )

    gated = runner.invoke(
        app, ["compare", "old", "new", "--profile", "p", "--fail-on-regression"]
    )
    plain = runner.invoke(app, ["compare", "old", "new", "--profile", "p", "--json"])

    assert gated.exit_code == 1, gated.output
    assert "Verdict: regressed (0 improved, 12 regressed, 8 unchanged)" in (
        gated.stdout
    )
    assert plain.exit_code == 0
    report = json.loads(plain.stdout)
    assert report["verdict"] == "regressed"
    assert report["mean_delta"] == "-0.3"
    assert Decimal(report["interval"]["upper"]) < 0
    assert report["baseline"]["source"] == "remote"
    assert report["tasks"][0]["change"] == "regressed"
    assert report["tasks"][-1]["change"] == "unchanged"


def test_clear_improvement_and_task_ordering() -> None:
    before = _binary({f"t{index}": [0] for index in range(10)} | {"keep": [1]})
    after = _binary({f"t{index}": [1] for index in range(10)} | {"keep": [1]})

    report = _compare(before, after)

    assert report.verdict == "improved"
    assert Decimal(report.interval.lower) > 0
    assert report.tasks[-1].task_id == "keep"
    assert [task.task_id for task in report.tasks[:3]] == ["t0", "t1", "t2"]


def test_bootstrap_is_deterministic_for_a_seed() -> None:
    before = _binary({f"t{index}": [index % 2, 1, 0] for index in range(15)})
    after = _binary({f"t{index}": [int(index % 3 == 0), 1, 1] for index in range(15)})

    first = _compare(before, after, seed=7, resamples=2000)
    second = _compare(before, after, seed=7, resamples=2000)
    narrower = _compare(
        before, after, seed=7, resamples=2000, confidence=Decimal("0.5")
    )

    assert first == second
    assert Decimal(narrower.interval.lower) >= Decimal(first.interval.lower)
    assert Decimal(narrower.interval.upper) <= Decimal(first.interval.upper)
    assert Decimal(first.interval.lower) <= Decimal(first.mean_delta)
    assert Decimal(first.mean_delta) <= Decimal(first.interval.upper)


def test_partial_overlap_and_unavailable_numeric_rewards_are_reported() -> None:
    before = _numeric({"a": "0.5", "b": "0.25", "gone": "1", "c": None})
    after = _numeric({"a": "0.75", "b": "0.25", "new": "0", "c": "1"})

    report = _compare(before, after)

    assert report.policy == "numeric"
    assert report.shared_task_count == 2
    assert report.baseline_only == ("gone",)
    assert report.candidate_only == ("new",)
    assert report.unavailable == ("c",)
    assert report.mean_delta == "0.125"
    assert [task.task_id for task in report.tasks] == ["a", "b"]


@pytest.mark.parametrize(
    ("before", "after", "message"),
    [
        (_binary({"a": [1]}), _numeric({"a": "1"}), "different reward policies"),
        (_binary({"a": [1]}), _binary({"b": [1]}), "share no task"),
    ],
)
def test_incomparable_runs_are_rejected(before, after, message) -> None:
    with pytest.raises(ValueError, match=message):
        _compare(before, after)


@pytest.mark.parametrize(
    ("options", "message"),
    [
        ({"resamples": 0}, "resamples"),
        ({"seed": -1}, "seed"),
        ({"confidence": Decimal("1")}, "confidence"),
    ],
)
def test_invalid_bootstrap_settings_are_rejected(options, message) -> None:
    summary = _binary({"a": [1]})
    with pytest.raises(ValueError, match=message):
        _compare(summary, summary, **options)


def test_nonterminal_and_unknown_runs_fail_with_exit_two(monkeypatch) -> None:
    _remote_service(
        monkeypatch,
        {"done": _remote("done", _binary({"a": [1]})), "live": _remote("live", None)},
    )

    pending = runner.invoke(
        app, ["compare", "done", "live", "--profile", "p", "--json"]
    )
    unknown = runner.invoke(app, ["compare", "done", "live"])

    assert pending.exit_code == 2
    error = json.loads(pending.stderr)
    assert "no validated terminal reward summary" in error["error"]
    assert unknown.exit_code == 2
    assert "pass --profile" in unknown.stderr


def test_recorded_reference_routes_through_its_engine(monkeypatch) -> None:
    summary = _binary({"a": [1, 0]})
    reference = SimpleNamespace(engine="docker")
    store = SimpleNamespace(read=lambda run_id: reference if run_id == "x" else None)
    engine = SimpleNamespace(
        result=lambda _ref: SimpleNamespace(
            state="terminal", outcome="failed", summary=summary
        )
    )
    monkeypatch.setattr("tetrabench.cli.RunReferenceStore", lambda: store)
    monkeypatch.setattr("tetrabench.cli.get_engine", lambda _kind: engine)

    result = runner.invoke(app, ["compare", "x", "x", "--json"])

    assert result.exit_code == 0, result.output
    report = json.loads(result.stdout)
    assert report["baseline"]["source"] == "recorded"
    assert report["baseline"]["outcome"] == "failed"
    assert report["verdict"] == "inconclusive"


def test_result_files_are_validated(tmp_path: Path) -> None:
    broken = tmp_path / "broken.json"
    broken.write_text("not json")
    pending = tmp_path / "pending.json"
    pending.write_text(json.dumps({"run_id": "r", "state": "running"}))
    forged = tmp_path / "forged.json"
    document = json.loads((FIXTURES / "baseline.json").read_text())
    document["summary"]["pass_count"] = 9
    forged.write_text(json.dumps(document))

    with pytest.raises(ValueError, match="not JSON"):
        load_result_file(broken)
    with pytest.raises(ValueError, match="no reward summary"):
        load_result_file(pending)
    with pytest.raises(ValueError, match="invalid reward summary"):
        load_result_file(forged)
    result = runner.invoke(app, ["compare", str(broken), str(pending), "--json"])
    assert result.exit_code == 2
    assert "not JSON" in json.loads(result.stderr)["error"]
