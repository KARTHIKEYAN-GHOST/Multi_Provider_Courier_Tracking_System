"""An answer the adapter could not read travels to the Engine with the failure."""

from __future__ import annotations

import json
from typing import Any, ClassVar

import httpx
import pytest

from courier_adapter_sdk import (
    Adapter,
    JobContext,
    ParseError,
    ProviderServerError,
    RawResponse,
    SchemaDrift,
    ShipmentNotFound,
    TrackingResult,
    TrackRequest,
)
from courier_adapter_sdk.context import MAX_EVIDENCE_BYTES
from courier_adapter_sdk.worker import Worker

from .adapter_support import job_ctx
from .conftest import FakeDelivery, FakePublisher, job_message, make_settings, schema_errors

PAGE = "<html><body><div class='new-layout'>Shipment 42 is on its way</div></body></html>"


class Site(Adapter):
    """Fetches a page, keeps it as evidence, then fails or succeeds as told."""

    key: ClassVar[str] = "dummy"
    version: ClassVar[str] = "0.1.0"

    def __init__(self, failure: Exception | None, keep: bool = True) -> None:
        self.failure, self.keep = failure, keep

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        client = ctx.http(transport=httpx.MockTransport(lambda r: httpx.Response(200, html=PAGE)))
        response = await client.get("http://courier.example/track")
        if self.keep:
            ctx.keep_evidence(response)
        if self.failure is not None:
            raise self.failure
        return TrackingResult(RawResponse(content_type="text/html", body=response.text), [])


async def result_of(adapter: Adapter) -> dict[str, Any]:
    publisher = FakePublisher()
    worker = Worker(adapter, make_settings(), publisher)
    await worker.submit(FakeDelivery(job_message("X")))
    await publisher.wait_for_results(1)
    result: dict[str, Any] = publisher.results[0]
    assert schema_errors(result) == []
    payload: dict[str, Any] = result["payload"]
    return payload


# A crash of the adapter's own code while reading the answer sends it too (bug fixes 8a).
@pytest.mark.parametrize(
    "failure", [SchemaDrift("no history table"), ParseError("unknown date"), RuntimeError("bug")]
)
async def test_an_unreadable_answer_is_sent_with_the_failure(failure: Exception) -> None:
    payload = await result_of(Site(failure))
    assert payload["outcome"] == "FAILURE"
    assert payload["raw_response"] == {"content_type": "text/html", "body": PAGE}
    assert "events" not in payload or payload["events"] in (None, [])


@pytest.mark.parametrize("failure", [ProviderServerError("HTTP 500")])
async def test_other_failures_carry_no_evidence(failure: Exception) -> None:
    payload = await result_of(Site(failure))
    assert payload["outcome"] == "FAILURE"
    assert payload.get("raw_response") is None


async def test_not_found_carries_the_page_that_said_so() -> None:
    # An adapter that misreads a changed page as "not found" can only be repaired against
    # that page (bug fixes 2, item 11).
    payload = await result_of(Site(ShipmentNotFound()))
    assert payload["outcome"] == "NOT_FOUND"
    assert payload["raw_response"] == {"content_type": "text/html", "body": PAGE}


async def test_evidence_is_cut_by_its_encoded_size() -> None:
    ctx = job_ctx()
    # Each control character is six bytes once JSON encoded.
    ctx.keep_evidence(httpx.Response(200, text="\x01" * 50_000))
    assert ctx.evidence is not None
    encoded = len(json.dumps(ctx.evidence.body, ensure_ascii=False).encode())
    assert MAX_EVIDENCE_BYTES - 6 < encoded <= MAX_EVIDENCE_BYTES


async def test_an_adapter_that_kept_nothing_fails_as_before() -> None:
    payload = await result_of(Site(SchemaDrift("x"), keep=False))
    assert (payload["outcome"], payload.get("raw_response")) == ("FAILURE", None)


async def test_a_success_reports_its_own_raw_response_not_the_evidence() -> None:
    payload = await result_of(Site(None))
    assert (payload["outcome"], payload["raw_response"]["body"]) == ("SUCCESS", PAGE)


def test_json_is_kept_as_json_and_a_huge_answer_is_cut() -> None:
    ctx = job_ctx()
    ctx.keep_evidence(httpx.Response(200, json={"shipments": "none"}))
    assert ctx.evidence == RawResponse(content_type="application/json", body={"shipments": "none"})
    ctx.keep_evidence(httpx.Response(200, text="x" * (MAX_EVIDENCE_BYTES + 50)))
    assert ctx.evidence is not None
    # Cut by the encoded size: the two quotes of the JSON string count.
    assert (ctx.evidence.content_type, len(ctx.evidence.body)) == ("text/plain", MAX_EVIDENCE_BYTES - 2)
    ctx.keep_evidence(httpx.Response(200, headers={"content-type": "application/json"}, text="{not json"))
    assert ctx.evidence.body == "{not json"
    assert len(json.dumps(ctx.evidence.body)) < 100


def test_a_json_answer_with_a_lone_surrogate_is_kept_and_can_be_sent() -> None:
    # Valid JSON, but not UTF-8 text once decoded: it must not fail the job (bug fixes 3).
    ctx = job_ctx()
    ctx.keep_evidence(
        httpx.Response(200, headers={"content-type": "application/json"}, text='{"status": "ok \\ud83d"}')
    )
    assert ctx.evidence is not None
    assert ctx.evidence.body == {"status": "ok ?"}
    json.dumps(ctx.evidence.body, ensure_ascii=False).encode()


def test_a_json_answer_nested_too_deep_is_kept_as_text() -> None:
    ctx = job_ctx()
    ctx.keep_evidence(httpx.Response(200, headers={"content-type": "application/json"}, text="[" * 100_000))
    assert ctx.evidence is not None
    assert ctx.evidence.body == "[" * len(ctx.evidence.body)


def test_a_json_answer_nested_deeper_than_can_be_sent_is_kept_as_text() -> None:
    # 300 levels load, but a result carrying them could not be sent (bug fixes 3).
    text = "[" * 300 + "]" * 300
    ctx = job_ctx()
    ctx.keep_evidence(httpx.Response(200, headers={"content-type": "application/json"}, text=text))
    assert ctx.evidence is not None
    assert ctx.evidence.body == text
    ctx.evidence.model_dump(mode="json")
    ctx.keep_evidence(httpx.Response(200, json={"a": [{"b": [1, 2]}]}))
    assert ctx.evidence.body == {"a": [{"b": [1, 2]}]}


class BigPage(Adapter):
    """Keeps a page that fits the evidence limit, but not the result's message size when its
    characters are escaped, then cannot read it."""

    key: ClassVar[str] = "dummy"
    version: ClassVar[str] = "0.1.0"

    def __init__(self, page: str) -> None:
        self.page = page

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        page = self.page
        client = ctx.http(transport=httpx.MockTransport(lambda r: httpx.Response(200, html=page)))
        ctx.keep_evidence(await client.get("http://courier.example/track"))
        raise ParseError("no table on the page")


async def test_a_failures_page_too_large_for_the_message_is_cut_not_dropped(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    # Review_1 part 3a: dropped, the failure was never counted and the adapter never repaired.
    import courier_adapter_sdk.worker as worker_module

    monkeypatch.setattr(worker_module, "MAX_MESSAGE_BYTES", 30_000)
    page = "<p>" + "जहाज़ " * 12_000 + "</p>"  # escaped as \\uXXXX it is several times larger
    payload = await result_of(BigPage(page))
    assert (payload["outcome"], payload["error"]["class"]) == ("FAILURE", "PARSE_ERROR")
    body = payload["raw_response"]["body"]
    assert isinstance(body, str)
    assert len(body) > 1000
    assert page.startswith(body), "the start of the page, cut"
