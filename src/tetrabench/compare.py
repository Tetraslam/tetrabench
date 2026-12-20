"""Paired per-task comparison of two validated run reward summaries.

The comparison reads only canonical summaries that ``result`` already validates.
It records no run state. Uncertainty comes from a seeded paired bootstrap over
shared tasks, so identical inputs and settings always produce identical output.
"""

from __future__ import annotations

import json
import random
from decimal import ROUND_HALF_EVEN, Decimal
from pathlib import Path
from typing import Literal

from pydantic import Field, ValidationError

from tetrabench.models import FrozenRecord, NonEmptyString, RewardPolicy, TaskId
from tetrabench.rewards import DecimalString, SectionRewardSummary, canonical_decimal

MAX_RESULT_FILE_BYTES = 64 * 1024 * 1024
DEFAULT_RESAMPLES = 10_000
MAX_RESAMPLES = 100_000
_PLACES = Decimal("0.000001")

TaskChange = Literal["improved", "regressed", "unchanged"]


class ComparedRun(FrozenRecord):
    run_id: NonEmptyString
    outcome: Literal["succeeded", "failed", "cancelled"] | None
    source: Literal["recorded", "remote", "file"]
    aggregate: DecimalString | None
    pass_count: int | None = Field(default=None, ge=0)
    sample_count: int = Field(ge=1)
    task_count: int = Field(ge=1)


class TaskComparison(FrozenRecord):
    task_id: TaskId
    baseline: DecimalString
    candidate: DecimalString
    baseline_samples: int = Field(ge=1)
    candidate_samples: int = Field(ge=1)
    delta: DecimalString
    change: TaskChange


class DeltaInterval(FrozenRecord):
    method: Literal["paired_bootstrap_percentile"] = "paired_bootstrap_percentile"
    confidence: DecimalString
    resamples: int = Field(ge=1)
    seed: int = Field(ge=0)
    lower: DecimalString
    upper: DecimalString


class RunComparison(FrozenRecord):
    schema_version: Literal[1] = 1
    policy: RewardPolicy
    baseline: ComparedRun
    candidate: ComparedRun
    shared_task_count: int = Field(ge=1)
    baseline_mean: DecimalString
    candidate_mean: DecimalString
    mean_delta: DecimalString
    interval: DeltaInterval
    verdict: Literal["improved", "regressed", "inconclusive"]
    improved_count: int = Field(ge=0)
    regressed_count: int = Field(ge=0)
    unchanged_count: int = Field(ge=0)
    tasks: tuple[TaskComparison, ...]
    baseline_only: tuple[TaskId, ...] = ()
    candidate_only: tuple[TaskId, ...] = ()
    unavailable: tuple[TaskId, ...] = ()


def _rounded(value: Decimal) -> str:
    return canonical_decimal(value.quantize(_PLACES, rounding=ROUND_HALF_EVEN))


def rounded_decimal(value: str) -> str:
    """Render a canonical decimal string at the comparison's six places."""
    return _rounded(Decimal(value))


def _change(delta: Decimal) -> TaskChange:
    if delta > 0:
        return "improved"
    return "regressed" if delta < 0 else "unchanged"


def compared_run(
    run_id: str,
    outcome: str | None,
    summary: SectionRewardSummary,
    source: Literal["recorded", "remote", "file"],
) -> ComparedRun:
    return ComparedRun.model_validate(
        {
            "run_id": run_id,
            "outcome": outcome,
            "source": source,
            "aggregate": summary.aggregate,
            "pass_count": summary.pass_count,
            "sample_count": summary.sample_count,
            "task_count": summary.task_count,
        }
    )


def load_result_file(path: Path) -> tuple[str, str | None, SectionRewardSummary]:
    """Read a saved ``tetrabench result --json`` document."""
    with path.open("rb") as handle:
        data = handle.read(MAX_RESULT_FILE_BYTES + 1)
    if len(data) > MAX_RESULT_FILE_BYTES:
        raise ValueError(f"result file exceeds {MAX_RESULT_FILE_BYTES} bytes: {path}")
    try:
        document = json.loads(data)
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise ValueError(f"result file is not JSON: {path}") from error
    if not isinstance(document, dict):
        raise ValueError(f"result file is not a result object: {path}")
    run_id = document.get("run_id")
    outcome = document.get("outcome")
    raw_summary = document.get("summary")
    if not isinstance(run_id, str) or not run_id:
        raise ValueError(f"result file has no run_id: {path}")
    if outcome is not None and outcome not in {"succeeded", "failed", "cancelled"}:
        raise ValueError(f"result file has an invalid outcome: {path}")
    if raw_summary is None:
        raise ValueError(
            f"result file for run {run_id} has no reward summary; "
            "only terminal results can be compared"
        )
    try:
        # JSON-mode validation accepts arrays for tuple fields under strict mode.
        summary = SectionRewardSummary.model_validate_json(json.dumps(raw_summary))
    except ValidationError as error:
        raise ValueError(
            f"result file for run {run_id} has an invalid reward summary"
        ) from error
    return run_id, outcome, summary


def _bootstrap(
    deltas: list[float], *, resamples: int, seed: int, confidence: Decimal
) -> tuple[Decimal, Decimal]:
    count = len(deltas)
    # Reproducible statistics, not security: the seed is part of the report.
    generator = random.Random(seed)  # nosec B311
    means = sorted(
        sum(generator.choices(deltas, k=count)) / count for _ in range(resamples)
    )
    tail = (1 - float(confidence)) / 2
    lower_index = min(resamples - 1, max(0, int(tail * resamples)))
    upper_index = min(resamples - 1, max(0, int((1 - tail) * resamples) - 1))
    return Decimal(repr(means[lower_index])), Decimal(repr(means[upper_index]))


def compare_summaries(
    baseline: ComparedRun,
    baseline_summary: SectionRewardSummary,
    candidate: ComparedRun,
    candidate_summary: SectionRewardSummary,
    *,
    resamples: int = DEFAULT_RESAMPLES,
    seed: int = 0,
    confidence: Decimal = Decimal("0.95"),
) -> RunComparison:
    if baseline_summary.policy != candidate_summary.policy:
        raise ValueError(
            "runs use different reward policies "
            f"({baseline_summary.policy} and {candidate_summary.policy})"
        )
    if not 1 <= resamples <= MAX_RESAMPLES:
        raise ValueError(f"resamples must be between 1 and {MAX_RESAMPLES}")
    if seed < 0:
        raise ValueError("seed must be non-negative")
    if not Decimal("0") < confidence < Decimal("1"):
        raise ValueError("confidence must be strictly between 0 and 1")

    before = {task.task_id: task for task in baseline_summary.tasks}
    after = {task.task_id: task for task in candidate_summary.tasks}
    shared = sorted(before.keys() & after.keys())
    unavailable = tuple(
        task_id
        for task_id in shared
        if before[task_id].aggregate is None or after[task_id].aggregate is None
    )
    paired = [task_id for task_id in shared if task_id not in unavailable]
    if not paired:
        raise ValueError("runs share no task with an available reward")

    tasks: list[TaskComparison] = []
    exact: list[Decimal] = []
    for task_id in paired:
        old = Decimal(str(before[task_id].aggregate))
        new = Decimal(str(after[task_id].aggregate))
        delta = new - old
        exact.append(delta)
        tasks.append(
            TaskComparison(
                task_id=task_id,
                baseline=_rounded(old),
                candidate=_rounded(new),
                baseline_samples=before[task_id].sample_count,
                candidate_samples=after[task_id].sample_count,
                delta=_rounded(delta),
                change=_change(delta),
            )
        )
    count = Decimal(len(paired))
    baseline_mean = sum((Decimal(str(before[t].aggregate)) for t in paired), Decimal())
    candidate_mean = sum((Decimal(str(after[t].aggregate)) for t in paired), Decimal())
    lower, upper = _bootstrap(
        [float(value) for value in exact],
        resamples=resamples,
        seed=seed,
        confidence=confidence,
    )
    lower_text, upper_text = _rounded(lower), _rounded(upper)
    verdict: Literal["improved", "regressed", "inconclusive"] = "inconclusive"
    if Decimal(lower_text) > 0:
        verdict = "improved"
    elif Decimal(upper_text) < 0:
        verdict = "regressed"
    # Largest regressions first, then largest improvements, then unchanged tasks.
    order = {"regressed": 0, "improved": 1, "unchanged": 2}
    tasks.sort(
        key=lambda item: (
            order[item.change],
            -abs(Decimal(item.delta)),
            item.task_id,
        )
    )
    return RunComparison(
        policy=baseline_summary.policy,
        baseline=baseline,
        candidate=candidate,
        shared_task_count=len(paired),
        baseline_mean=_rounded(baseline_mean / count),
        candidate_mean=_rounded(candidate_mean / count),
        mean_delta=_rounded(sum(exact, Decimal()) / count),
        interval=DeltaInterval(
            confidence=canonical_decimal(confidence),
            resamples=resamples,
            seed=seed,
            lower=lower_text,
            upper=upper_text,
        ),
        verdict=verdict,
        improved_count=sum(item.change == "improved" for item in tasks),
        regressed_count=sum(item.change == "regressed" for item in tasks),
        unchanged_count=sum(item.change == "unchanged" for item in tasks),
        tasks=tuple(tasks),
        baseline_only=tuple(sorted(before.keys() - after.keys())),
        candidate_only=tuple(sorted(after.keys() - before.keys())),
        unavailable=unavailable,
    )
