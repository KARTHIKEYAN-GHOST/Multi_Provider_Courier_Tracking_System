"""Phase 6: a block or a server error right after the courier's address moved travels to the
Engine with a note of the move, its message marked ``moved: ``, so that it counts toward a
repair. Any other block carries nothing, as before."""

from __future__ import annotations

from typing import Any, ClassVar

import httpx
import pytest

from courier_adapter_sdk import (
    Adapter,
    Blocked,
    JobContext,
    ProviderServerError,
    TrackingResult,
    TrackRequest,
)
from courier_adapter_sdk.http import check_status
from courier_adapter_sdk.worker import Worker

from .conftest import FakeDelivery, FakePublisher, job_message, make_settings, schema_errors


class Moving(Adapter):
    """Asks the courier once; ``check_status`` decides what the answer means."""

    key: ClassVar[str] = "dummy"
    version: ClassVar[str] = "0.1.0"

    def __init__(self, answer: httpx.Response, failure: Exception | None = None) -> None:
        self.answer, self.failure = answer, failure

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        client = ctx.http(transport=httpx.MockTransport(lambda r: self.answer))
        response = await client.get("https://courier.example/track?awb=SECRET-NUMBER-1")
        if self.failure is not None:
            raise self.failure
        check_status(response)
        raise AssertionError("check_status raises for every answer used here")


async def result_of(adapter: Adapter) -> dict[str, Any]:
    publisher = FakePublisher()
    worker = Worker(adapter, make_settings(), publisher)
    await worker.submit(FakeDelivery(job_message("X")))
    await publisher.wait_for_results(1)
    result: dict[str, Any] = publisher.results[0]
    assert schema_errors(result) == []
    payload: dict[str, Any] = result["payload"]
    return payload


@pytest.mark.parametrize(
    ("answer", "failure"),
    [
        (httpx.Response(302, headers={"location": "https://new.courier.example/tracking?k=1"}), None),
        (httpx.Response(301, headers={"location": "/v2/track"}), None),
        (httpx.Response(404, text="gone"), Blocked("the courier refused")),
        (httpx.Response(410, text="gone"), ProviderServerError("HTTP 410")),
    ],
)
async def test_blocked_after_a_moved_address_carries_evidence_prefixed_moved(
    answer: httpx.Response, failure: Exception | None
) -> None:
    payload = await result_of(Moving(answer, failure))
    assert payload["outcome"] == "FAILURE"
    assert payload["error"]["message"].startswith("moved: ")
    raw = payload["raw_response"]
    assert raw is not None
    assert "courier.example" in str(raw["body"])
    # Only scheme, host and path: a query can hold the number or a key.
    assert "SECRET-NUMBER-1" not in str(raw["body"])
    assert "k=1" not in str(raw["body"])


@pytest.mark.parametrize(
    ("answer", "failure"),
    [
        (httpx.Response(403, text="no"), None),
        (httpx.Response(503, text="down"), None),
        # A redirect to the very same address (a cookie bounce) is no move.
        (httpx.Response(302, headers={"location": "/track?awb=2"}), None),
        (httpx.Response(200, text="fine"), Blocked("a CAPTCHA wall")),
    ],
)
async def test_blocked_without_a_moved_address_carries_nothing(
    answer: httpx.Response, failure: Exception | None
) -> None:
    payload = await result_of(Moving(answer, failure))
    assert payload["outcome"] == "FAILURE"
    assert not payload["error"]["message"].startswith("moved: ")
    assert payload.get("raw_response") is None
