"""Demo Trans API adapter: reading a saved answer, and calls against a mocked API."""

from __future__ import annotations

from datetime import UTC, datetime
from pathlib import Path

import httpx
import pytest

from adapters.demotrans import DemoTransAdapter
from adapters.demotrans.parser import parse_tracking_answer
from courier_adapter_sdk import AuthInvalid, ParseError, SchemaDrift, ShipmentNotFound

from .adapter_support import run_track

FIXTURES = Path(__file__).parent / "fixtures" / "demotrans"
SECRET = {"api_key": "made-up-test-key"}


def answer(name: str) -> str:
    return (FIXTURES / name).read_text()


# ----------------------------------------------------------------------------- parser (saved answer)


def test_a_delivered_answer_is_read_into_its_five_events_oldest_first() -> None:
    events = parse_tracking_answer(answer("result_page.json"))
    assert [e.raw_status for e in events] == [
        "booked",
        "picked-up",
        "in-transit",
        "out-for-delivery",
        "delivered",
    ]
    first, last = events[0], events[-1]
    assert first.occurred_at == datetime(2026, 4, 12, 4, 11, tzinfo=UTC), "09:41 IST is 04:11 UTC"
    assert last.occurred_at == datetime(2026, 4, 14, 0, 11, tzinfo=UTC), "05:41 IST is 00:11 UTC"
    assert first.raw_description == "Shipment booked at origin"
    assert last.raw_description == "Delivered to consignee"
    assert first.location is not None
    assert first.location.raw == "Chennai, IN"
    assert first.location.country == "IN"
    assert [e.occurred_at for e in events] == sorted(e.occurred_at for e in events)


def test_the_apis_not_found_answer_is_shipment_not_found() -> None:
    with pytest.raises(ShipmentNotFound):
        parse_tracking_answer('{"error": "not_found"}')


@pytest.mark.parametrize(
    "body",
    ["", "<html>maintenance</html>", "[]", '{"awb": "X"}', '{"events": [1]}', '{"events": [{"at": "x"}]}'],
    ids=["empty", "html", "list", "no-events", "event-not-object", "event-without-code"],
)
def test_answers_without_the_expected_structure_are_schema_drift(body: str) -> None:
    with pytest.raises(SchemaDrift):
        parse_tracking_answer(body)


def test_an_unreadable_date_is_a_parse_error_that_does_not_quote_the_answer() -> None:
    body = '{"events": [{"at": "last week", "code": "BKD", "description": "", "location": ""}]}'
    with pytest.raises(ParseError) as raised:
        parse_tracking_answer(body)
    assert "week" not in str(raised.value)


# ----------------------------------------------------------------------------- adapter (mocked API)


def adapter_for(status: int, body: str, seen: list[httpx.Request]) -> DemoTransAdapter:
    def handler(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return httpx.Response(status, text=body, headers={"content-type": "application/json"})

    return DemoTransAdapter(base_url="http://172.18.0.2:8090", transport=httpx.MockTransport(handler))


async def test_the_adapter_sends_the_key_and_returns_the_events_and_keeps_the_answer() -> None:
    body = answer("result_page.json")
    seen: list[httpx.Request] = []
    result = await run_track(adapter_for(200, body, seen), "TRACKING0001", SECRET)
    assert [e.raw_status for e in result.events][-1] == "delivered"
    assert len(result.events) == 5
    assert result.raw_response.body == body
    request = seen[0]
    assert request.url.path == "/api/v1/track"
    assert request.url.params["awb"] == "TRACKING0001"
    assert request.headers["X-Api-Key"] == "made-up-test-key"


async def test_an_unknown_number_is_shipment_not_found() -> None:
    seen: list[httpx.Request] = []
    with pytest.raises(ShipmentNotFound):
        await run_track(adapter_for(404, '{"error": "not_found"}', seen), "TRACKING0002", SECRET)


async def test_a_refused_key_is_auth_invalid_never_schema_drift() -> None:
    seen: list[httpx.Request] = []
    with pytest.raises(AuthInvalid):
        await run_track(adapter_for(401, '{"error": "invalid_key"}', seen), "TRACKING0001", SECRET)
