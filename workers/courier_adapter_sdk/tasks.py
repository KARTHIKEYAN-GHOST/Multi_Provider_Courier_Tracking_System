"""Any task, not only a courier's lookup (DAF Phase 13).

A ``TaskAdapter`` does one task of ``tasks/<id>/``: it is given the request type and the inputs
the user typed (checked by the Engine against the task's schema) and returns a JSON object of
the shape the task's ``service.json`` promises. Everything else is as for a courier's adapter:
the same queue, time budget, browser, login store, questions to a person and cleanup.

    class SupplierReport(TaskAdapter):
        key = "supplier_report"
        version = "1.0.0"

        async def run(self, request: TaskRequest, ctx: JobContext) -> dict[str, Any]:
            ...
            return {"total": total}

What cannot be done is said, not hidden: raise ``NotPossible("The shop is closed on Sundays.")``
and the person who asked reads that sentence. ``NothingFound`` says the site has nothing for
these inputs. Every other error class is the courier adapters' (``errors``).

Files (DAF Phase 15): ``await ctx.read_file(request.inputs["orders"])`` reads one the person gave,
``ctx.give_file("report_csv", "report.csv", data)`` gives one back with the result.
"""

from __future__ import annotations

import json
from abc import abstractmethod
from collections.abc import Awaitable
from dataclasses import dataclass, field
from typing import Any

from .base import Adapter, Answer, TrackingResult, TrackRequest
from .context import JobContext
from .contracts import RawResponse
from .errors import SchemaDrift
from .interventions import NeedsHuman

#: The deepest a result may nest: deeper ones cannot be read by the Engine.
MAX_RESULT_DEPTH = 40


@dataclass(frozen=True)
class TaskRequest:
    """What to do."""

    #: Which of the things the task does (a request type of its ``task.json``).
    name: str
    #: What the user gave, as the task's schema describes it.
    inputs: dict[str, Any] = field(default_factory=dict)
    #: It does something that cannot be taken back: the worker never begins it twice.
    once: bool = True

    @classmethod
    def of(cls, request: TrackRequest) -> TaskRequest:
        task = request.params.get("task")
        if not isinstance(task, dict) or not isinstance(task.get("request"), str):
            raise SchemaDrift("the job names no task request")
        inputs = task.get("inputs")
        return cls(task["request"], dict(inputs) if isinstance(inputs, dict) else {}, is_once(request.params))


def is_once(params: dict[str, Any]) -> bool:
    """Whether a job is a run that cannot be taken back (one that does not say is one)."""
    task = params.get("task")
    return isinstance(task, dict) and task.get("once") is not False


def _too_deep(value: Any, left: int = MAX_RESULT_DEPTH) -> bool:
    inner = value.values() if isinstance(value, dict) else value if isinstance(value, list) else ()
    return left <= 0 or any(_too_deep(item, left - 1) for item in inner)


def checked(result: Any) -> dict[str, Any]:
    """The result as plain JSON, or ``SchemaDrift``: an object, with nothing JSON cannot say
    (NaN, a date object, a broken character). The message never quotes it."""
    if not isinstance(result, dict):
        raise SchemaDrift(f"the adapter returned {type(result).__name__}, not a JSON object")
    try:
        if _too_deep(result):
            raise SchemaDrift("the adapter's result nests too deep")
        text = json.dumps(result, allow_nan=False, ensure_ascii=False)
        text.encode()
    except (TypeError, ValueError, RecursionError) as error:
        raise SchemaDrift(f"the adapter's result is not plain JSON ({type(error).__name__})") from None
    plain: dict[str, Any] = json.loads(text)
    return plain


class TaskAdapter(Adapter):
    """One general task. ``key`` is the task's id with ``_`` for ``-``."""

    @abstractmethod
    async def run(self, request: TaskRequest, ctx: JobContext) -> dict[str, Any]:
        """Do it and return the result. Raise ``NotPossible`` with the reason when it cannot be
        done, ``NothingFound`` when there is nothing for these inputs, an ``AdapterError`` for
        a failure, and ``otp_required(...)``, ``captcha_required(...)`` or ``login_required(...)``
        to ask the person; then implement ``run_resumed``."""

    async def run_resumed(
        self, request: TaskRequest, ctx: JobContext, session: dict[str, Any], response: Answer
    ) -> dict[str, Any]:
        """Go on after the person answered (see ``Adapter.resume``)."""
        raise NotImplementedError(
            f"adapter {self.key!r} raised a challenge but does not implement run_resumed()"
        )

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        return await _finish(self.run(TaskRequest.of(request), ctx), ctx)

    async def resume(
        self, request: TrackRequest, ctx: JobContext, session: dict[str, Any], response: Answer
    ) -> TrackingResult:
        return await _finish(self.run_resumed(TaskRequest.of(request), ctx, session, response), ctx)


async def _finish(work: Awaitable[Any], ctx: JobContext) -> TrackingResult:
    """The run's result, once the files that go with it are with the Engine (DAF Phase 15)."""
    try:
        result = _as_result(await work)
    except NeedsHuman:
        if ctx._given:
            # They would be lost: the run goes on in another execution.
            raise SchemaDrift("a file was given before the last question to the person") from None
        raise
    await ctx._hand_over()
    return result


def _as_result(result: Any) -> TrackingResult:
    # A run has no courier page and no events: only its result is kept.
    raw = RawResponse(content_type="application/json", body={"task": "the result is kept with the run"})
    return TrackingResult(raw, [], result=checked(result))
