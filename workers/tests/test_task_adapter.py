"""Any task, not only a courier's lookup (DAF Phase 13): what a task adapter is given and gives
back, and that a run which cannot be taken back is never begun twice."""

from __future__ import annotations

import asyncio
from typing import Any, ClassVar

import httpx
import pytest

from adapters.demo_desk import DemoDeskAdapter
from courier_adapter_sdk import AuthExpired, Field, JobContext, NothingFound, Secret, TaskAdapter, TaskRequest
from courier_adapter_sdk.contracts import new_id
from courier_adapter_sdk.credentials import (
    CredentialDenied,
    CredentialServiceUnavailable,
    HttpCredentialResolver,
)
from courier_adapter_sdk.sessions import MemorySessionStore
from courier_adapter_sdk.worker import Worker

from .conftest import FakeDelivery, FakePublisher, job_message, make_settings, schema_errors


def run_message(name: str, inputs: dict[str, Any], *, once: bool | None = False, **kw: Any) -> dict[str, Any]:
    message = job_message("RUN-1", adapter_key="demo_desk", **kw)
    task: dict[str, Any] = {"request": name, "inputs": inputs}
    if once is not None:
        task["once"] = once
    message["payload"]["params"] = {"task": task}
    message["payload"]["provider_code"] = "demo_desk"
    return message


class Person:
    """The Engine's side of an answered question."""

    def __init__(self, answer: str = "") -> None:
        self.answer = answer
        self.begun: set[str] = set()

    async def begin_run(self, job_id: str, attempt: int, execution_id: str) -> bool:
        if job_id in self.begun:
            return False
        self.begun.add(job_id)
        return True

    async def resolve(self, credential_ref: str, job_id: str, attempt: int) -> Secret:
        raise AssertionError("not used")

    async def intervention_response(self, *args: Any, **kw: Any) -> str:
        return self.answer


async def work(
    message: dict[str, Any],
    *,
    adapter: Any = None,
    store: Any = None,
    delivery_count: int = 0,
    person: Any = None,
) -> tuple[FakePublisher, FakeDelivery]:
    publisher = FakePublisher()
    sessions = MemorySessionStore() if store is None else store
    worker = Worker(
        adapter or DemoDeskAdapter(),
        make_settings(),
        publisher,
        sessions=sessions,
        resolver=person or Person(),
    )
    delivery = FakeDelivery(message, delivery_count=delivery_count)
    await worker.submit(delivery)
    await worker.drain(5)
    for sent in publisher.sent:
        assert schema_errors(sent) == []
    return publisher, delivery


def returning(value: Any) -> TaskAdapter:
    class Returns(TaskAdapter):
        key: ClassVar[str] = "demo_desk"
        version: ClassVar[str] = "1.0.0"
        runs = 0

        async def run(self, request: TaskRequest, ctx: JobContext) -> Any:
            type(self).runs += 1
            if isinstance(value, Exception):
                raise value
            return value

    return Returns()


async def test_a_task_gives_back_its_own_result() -> None:
    publisher, delivery = await work(run_message("summary", {"text": "one three five"}))
    (result,) = publisher.results
    assert result["payload"]["outcome"] == "SUCCESS"
    assert result["payload"]["result"] == {"words": 3, "characters": 14, "longest_word": "three"}
    assert result["payload"]["events"] == []
    assert delivery.acked
    # The inputs are fingerprinted, never written into the telemetry.
    assert set(result["payload"]["metrics"]["run_params"]) == {"tracking_number", "text"}
    assert "three five" not in str(result["payload"]["metrics"])


async def test_what_is_not_possible_says_why() -> None:
    publisher, _ = await work(run_message("order", {"item": "pen", "quantity": 101}, once=True))
    error = publisher.results[0]["payload"]["error"]
    assert error == {
        "class": "NOT_POSSIBLE",
        "message": "The desk sells at most 100 of one item.",
        "retryable": False,
    }


async def test_nothing_found_is_an_answer() -> None:
    publisher, _ = await work(run_message("summary", {}), adapter=returning(NothingFound()))
    assert publisher.results[0]["payload"]["outcome"] == "NOT_FOUND"


def nested(depth: int) -> dict[str, Any]:
    value: dict[str, Any] = {}
    for _ in range(depth):
        value = {"a": value}
    return value


@pytest.mark.parametrize(
    "wrong",
    [None, [1], "SECRET", {"a": float("nan")}, {"a": object()}, {"a": "\ud83d"}, nested(60), nested(5000)],
    ids=["none", "list", "text", "nan", "object", "surrogate", "deep", "very-deep"],
)
async def test_a_result_that_is_no_plain_json_object_is_the_adapters_failure(wrong: Any) -> None:
    publisher, delivery = await work(run_message("summary", {}), adapter=returning(wrong))
    error = publisher.results[0]["payload"]["error"]
    assert (error["class"], error["retryable"]) == ("SCHEMA_DRIFT", False)
    assert "SECRET" not in error["message"]
    assert delivery.acked


async def test_a_result_too_large_to_send_is_a_failure_without_it() -> None:
    publisher, delivery = await work(run_message("summary", {}), adapter=returning({"a": "x" * 5_000_000}))
    payload = publisher.results[0]["payload"]
    assert payload["error"]["class"] == "INTERNAL"
    assert "result" not in payload
    assert delivery.acked


async def test_a_run_is_asked_a_question_and_goes_on_with_the_answer() -> None:
    store = MemorySessionStore()
    first = run_message("order", {"item": "pen", "quantity": 2}, once=True)
    publisher, _ = await work(first, store=store)
    (asked,) = publisher.of("job.intervention_required")
    resume = {**first, "type": "job.resume", "message_id": new_id()}
    resume["payload"] = {
        **first["payload"],
        "attempt": 2,
        "intervention_id": new_id(),
        "session_ref": asked["payload"]["session_ref"],
    }
    publisher, _ = await work(resume, store=store, person=Person("123456"))
    result = publisher.results[0]["payload"]["result"]
    assert (result["item"], result["quantity"]) == ("pen", 2)
    assert result["confirmation"].startswith("DD-")
    # A copy of the answer's message places no second order.
    publisher, delivery = await work(resume, store=store, person=Person("123456"))
    assert publisher.results == []
    assert delivery.acked


@pytest.mark.parametrize("once", [True, None], ids=["once", "unsaid"])
async def test_a_second_copy_of_the_message_begins_nothing(once: bool | None) -> None:
    engine, adapter = Person(), returning({"a": 1})
    message = run_message("order", {}, once=once)
    publisher, _ = await work(message, adapter=adapter, person=engine)
    assert publisher.results[0]["payload"]["outcome"] == "SUCCESS"
    publisher, delivery = await work(message, adapter=adapter, person=engine)
    assert publisher.sent == []
    assert delivery.acked
    assert adapter.runs == 1  # type: ignore[attr-defined]


async def test_two_copies_at_the_same_moment_begin_it_once() -> None:
    engine, adapter = Person(), returning({"a": 1})
    message = run_message("order", {}, once=True)
    await asyncio.gather(*(work(message, adapter=adapter, person=engine) for _ in range(5)))
    assert adapter.runs == 1  # type: ignore[attr-defined]


async def test_a_run_whose_worker_stopped_is_reported_and_not_repeated() -> None:
    engine, adapter = Person(), returning({"a": 1})
    message = run_message("order", {}, once=True)
    assert await engine.begin_run(message["payload"]["job_id"], 1, new_id())
    publisher, delivery = await work(message, adapter=adapter, person=engine, delivery_count=1)
    error = publisher.results[0]["payload"]["error"]
    assert (error["class"], error["retryable"]) == ("UNKNOWN", False)
    assert "not repeated" in error["message"]
    assert delivery.acked
    assert adapter.runs == 0  # type: ignore[attr-defined]


async def test_a_run_never_begun_is_begun_on_redelivery_and_one_that_may_repeat_repeats() -> None:
    adapter = returning({"a": 1})
    await work(run_message("order", {}, once=True), adapter=adapter, delivery_count=1)
    assert adapter.runs == 1  # type: ignore[attr-defined]
    message, engine = run_message("summary", {}, once=False), Person()
    await work(message, adapter=adapter, person=engine)
    await work(message, adapter=adapter, person=engine, delivery_count=1)
    assert adapter.runs == 3  # type: ignore[attr-defined]


async def test_a_second_attempt_never_begins_it_again_and_says_so() -> None:
    engine, adapter = Person(), returning({"a": 1})
    first = run_message("order", {}, once=True)
    await work(first, adapter=adapter, person=engine)
    second = run_message("order", {}, once=True, attempt=2, job_id=first["payload"]["job_id"])
    publisher, _ = await work(second, adapter=adapter, person=engine)
    assert publisher.results[0]["payload"]["error"]["class"] == "UNKNOWN"
    assert adapter.runs == 1  # type: ignore[attr-defined]


@pytest.mark.parametrize("delivery_count", [0, 1])
async def test_nothing_that_cannot_be_taken_back_begins_after_its_deadline(delivery_count: int) -> None:
    adapter = returning({"a": 1})
    late = run_message("order", {}, once=True, expires_in_s=-1)
    publisher, delivery = await work(late, adapter=adapter, delivery_count=delivery_count)
    assert (publisher.sent, delivery.acked) == ([], True)
    assert adapter.runs == 0  # type: ignore[attr-defined]


@pytest.mark.parametrize(
    "refusal",
    [CredentialServiceUnavailable("down"), CredentialDenied("not your job")],
    ids=["down", "denied"],
)
async def test_without_the_engines_word_nothing_that_cannot_be_taken_back_is_begun(
    refusal: Exception,
) -> None:
    class Refuses(Person):
        async def begin_run(self, job_id: str, attempt: int, execution_id: str) -> bool:
            raise refusal

    adapter = returning({"a": 1})
    message = run_message("order", {}, once=True)
    publisher, delivery = await work(message, adapter=adapter, person=Refuses())
    assert publisher.results[0]["payload"]["error"]["class"] == "INTERNAL"
    assert delivery.acked
    assert adapter.runs == 0  # type: ignore[attr-defined]


@pytest.mark.parametrize(
    ("status", "body", "expected"),
    [
        (200, {"begin": True}, True),
        (200, {"begin": False}, False),
        (200, {"begin": "true"}, CredentialServiceUnavailable),
        (200, [], CredentialServiceUnavailable),
        (204, None, CredentialDenied),
        (401, {}, CredentialDenied),
        (403, {}, CredentialDenied),
        (404, {}, CredentialDenied),
        (503, {}, CredentialServiceUnavailable),
    ],
)
async def test_only_a_clear_yes_lets_a_run_begin(status: int, body: Any, expected: Any) -> None:
    transport = httpx.MockTransport(lambda _: httpx.Response(status, json=body))
    engine = HttpCredentialResolver("http://engine", "token", transport=transport)
    if isinstance(expected, bool):
        assert await engine.begin_run(new_id(), 1, new_id()) is expected
    else:
        with pytest.raises(expected):
            await engine.begin_run(new_id(), 1, new_id())
    await engine.aclose()


async def test_an_ended_sign_in_never_repeats_what_cannot_be_taken_back() -> None:
    for once, runs in ((True, 1), (False, 2)):

        class SignedOut(TaskAdapter):
            key: ClassVar[str] = "demo_desk"
            version: ClassVar[str] = "1.0.0"
            relogin_fields = (Field("username", "User name"),)
            runs = 0

            async def run(self, request: TaskRequest, ctx: JobContext) -> dict[str, Any]:
                type(self).runs += 1
                ctx.saved_login.used = True
                raise AuthExpired("the session ended")

        adapter = SignedOut()
        publisher, _ = await work(run_message("order", {}, once=once), adapter=adapter)
        assert adapter.runs == runs
        assert len(publisher.of("job.intervention_required")) == (0 if once else 1)


class ActsFor(TaskAdapter):
    """Goes past its last step, then says what it did."""

    key: ClassVar[str] = "demo_desk"
    version: ClassVar[str] = "1.0.0"

    def __init__(self) -> None:
        self.done = 0

    async def run(self, request: TaskRequest, ctx: JobContext) -> Any:
        ctx.point_of_no_return()
        self.done += 1
        return {"done": True}


async def test_a_run_begun_once_passes_its_point_of_no_return() -> None:
    adapter = ActsFor()
    publisher, _ = await work(run_message("order", {}, once=True), adapter=adapter)
    assert publisher.results[0]["payload"]["outcome"] == "SUCCESS"
    assert adapter.done == 1


async def test_a_run_that_may_be_repeated_never_passes_it() -> None:
    """The task says the request can be repeated, the adapter says it cannot be undone: the
    adapter would do it again on a redelivery, so it is stopped before."""
    adapter = ActsFor()
    publisher, _ = await work(run_message("summary", {}, once=False), adapter=adapter)
    error = publisher.results[0]["payload"]["error"]
    assert (error["class"], error["retryable"]) == ("SCHEMA_DRIFT", False)
    assert adapter.done == 0
