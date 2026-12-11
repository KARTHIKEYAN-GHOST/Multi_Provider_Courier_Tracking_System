"""Bug fixes 8a: a crash of the adapter's own code while reading an answer sends that answer,
so that it can open a repair; failures that are not the adapter's carry nothing."""

from __future__ import annotations

import json
import socket
import ssl
from typing import Any, ClassVar

import httpx
import pytest
import redis.exceptions

from courier_adapter_sdk import Adapter, JobContext, TrackingResult, TrackRequest
from courier_adapter_sdk.credentials import Secret
from courier_adapter_sdk.fence import AddressRefused
from courier_adapter_sdk.worker import Worker, crashed_on_answer

from .conftest import FakeDelivery, FakePublisher, job_message, make_settings

EMAIL = "ops@acme.example.com"
PAGE = "<html><body><table class='history-v2'><tr><td>Delivered</td></tr></table></body></html>"


class Crashing(Adapter):
    key: ClassVar[str] = "dummy"
    version: ClassVar[str] = "1.0.0"
    raises: BaseException = KeyError("history")
    reads_first = True

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        if self.reads_first:

            def courier(request: httpx.Request) -> httpx.Response:
                return httpx.Response(200, text=PAGE, headers={"content-type": "text/html"})

            async with httpx.AsyncClient(transport=httpx.MockTransport(courier)) as client:
                ctx.keep_evidence(await client.get("https://courier.example/"))
        raise self.raises


async def run(adapter: Crashing) -> dict[str, Any]:
    publisher = FakePublisher()
    worker = Worker(adapter, make_settings(), publisher)
    await worker.submit(FakeDelivery(job_message()))
    await worker.drain(10)
    (result,) = publisher.results
    payload: dict[str, Any] = result["payload"]
    return payload


async def test_a_crash_while_reading_the_answer_sends_the_answer() -> None:
    payload = await run(Crashing())
    assert payload["error"]["class"] == "INTERNAL"
    assert payload["raw_response"] == {"content_type": "text/html", "body": PAGE}
    assert "history" not in payload["error"]["message"], "the exception's text stays in the log"


@pytest.mark.parametrize(
    "error",
    [
        redis.exceptions.ConnectionError("session store down"),
        AddressRefused("https://elsewhere.example/"),
        httpx.ConnectError("refused"),
        TimeoutError(),
    ],
    ids=["session store", "fence", "network", "time budget"],
)
async def test_failures_that_are_not_the_adapters_reading_send_no_answer(error: BaseException) -> None:
    adapter = Crashing()
    adapter.raises = error
    assert (await run(adapter)).get("raw_response") is None


async def test_a_crash_before_any_answer_was_read_sends_nothing() -> None:
    adapter = Crashing()
    adapter.reads_first = False
    payload = await run(adapter)
    assert payload["error"]["class"] == "INTERNAL"
    assert payload.get("raw_response") is None


def test_only_the_adapters_own_crashes_count() -> None:
    assert crashed_on_answer(KeyError("x"))
    assert crashed_on_answer(AttributeError("x"))
    assert crashed_on_answer(ValueError("x"))
    request = httpx.Request("GET", "https://courier.example/")
    for error in (
        redis.exceptions.RedisError("x"),
        AddressRefused("https://x.example/"),
        # The courier's: a second request answered with 503, too many redirects.
        httpx.HTTPStatusError("503", request=request, response=httpx.Response(503, request=request)),
        httpx.TooManyRedirects("x", request=request),
        # The machine's.
        ConnectionResetError(),
        ssl.SSLError(),
        socket.gaierror(),
        MemoryError(),
        RecursionError(),
    ):
        assert not crashed_on_answer(error), type(error).__name__


async def test_the_answer_sent_with_a_crash_has_the_login_hidden() -> None:
    class SignedIn(Crashing):
        async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
            await ctx.credentials()
            page = f"<p>Signed in as {EMAIL}</p>"

            def courier(request: httpx.Request) -> httpx.Response:
                return httpx.Response(200, text=page, headers={"content-type": "text/html"})

            async with httpx.AsyncClient(transport=httpx.MockTransport(courier)) as client:
                ctx.keep_evidence(await client.get("https://courier.example/"))
            raise KeyError("history")

    class Engine:
        async def resolve(self, credential_ref: str, job_id: str, attempt: int) -> Secret:
            return Secret({"email": EMAIL, "password": "pa-ss-word-42"})

        async def intervention_response(self, *args: Any, **kwargs: Any) -> str:
            raise AssertionError("not used")

    publisher = FakePublisher()
    worker = Worker(SignedIn(), make_settings(), publisher, resolver=Engine())
    message = job_message()
    message["payload"]["credential_ref"] = "0193f000-0000-7000-8000-000000000001"
    await worker.submit(FakeDelivery(message))
    await worker.drain(10)
    (result,) = publisher.results
    sent = json.dumps(result["payload"]["raw_response"])
    assert result["payload"]["error"]["class"] == "INTERNAL"
    assert EMAIL not in sent
    assert "[login]" in sent
