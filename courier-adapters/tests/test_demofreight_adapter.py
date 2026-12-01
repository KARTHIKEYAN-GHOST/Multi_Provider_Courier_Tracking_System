"""Tracking-API adapter for Demo Freight: reading a saved answer, and the API's error answers."""

from __future__ import annotations

from datetime import UTC, datetime
from pathlib import Path

import httpx
import pytest

from adapters.demofreight import DemoFreightAdapter
from adapters.demofreight.parser import parse_tracking_answer
from courier_adapter_sdk import AuthInvalid, ParseError, SchemaDrift, ShipmentNotFound

from .adapter_support import run_track

FIXTURES = Path(__file__).parent / "fixtures" / "demofreight"
SECRET = {"api_key": "made-up-test-key"}


def fixture(name: str) -> str:
    return (FIXTURES / name).read_text()


def adapter_answering(status: int, body: str, seen: list[httpx.Request] | None = None) -> DemoFreightAdapter:
    def handler(request: httpx.Request) -> httpx.Response:
        if seen is not None:
            seen.append(request)
        return httpx.Response(status, text=body, headers={"content-type": "application/json"})

    return DemoFreightAdapter(base_url="http://127.0.0.1:18390", transport=httpx.MockTransport(handler))


# ----------------------------------------------------------------------------- parser (saved answer)


def test_a_delivered_answer_is_read_into_its_five_events_oldest_first() -> None:
    events = parse_tracking_answer(fixture("result_ok.json"))
    assert [e.raw_status for e in events] == [
        "booked",
        "picked-up",
        "in-transit",
        "out-for-delivery",
        "delivered",
    ]
    first = events[0]
    assert first.occurred_at == datetime(2026, 4, 12, 4, 11, tzinfo=UTC), "09:41 IST is 04:11 UTC"
    assert first.raw_description == "Shipment booked at origin"
    assert first.location is not None
    assert first.location.raw == "Chennai, IN"
    assert events[-1].occurred_at == datetime(2026, 4, 14, 0, 11, tzinfo=UTC)
    assert [e.occurred_at for e in events] == sorted(e.occurred_at for e in events)


@pytest.mark.parametrize(
    "text",
    ["", "<html>maintenance</html>", "[]", '{"awb": "X"}', '{"events": [1]}'],
    ids=["empty", "html", "list", "no-events", "event-not-object"],
)
def test_answers_without_the_expected_structure_are_schema_drift(text: str) -> None:
    with pytest.raises(SchemaDrift):
        parse_tracking_answer(text)


def test_an_unreadable_date_is_a_parse_error() -> None:
    text = '{"events": [{"at": "last week", "code": "BKD", "description": "Booked"}]}'
    with pytest.raises(ParseError):
        parse_tracking_answer(text)


# ----------------------------------------------------------------------------- adapter (mocked HTTP)


async def test_the_adapter_sends_the_key_and_keeps_the_answer() -> None:
    body = fixture("result_ok.json")
    seen: list[httpx.Request] = []
    result = await run_track(adapter_answering(200, body, seen), "TRACKING0001", SECRET)
    assert [e.raw_status for e in result.events][-1] == "delivered"
    assert result.raw_response.body == body
    assert len(seen) == 1
    assert seen[0].url.path == "/api/v1/track"
    assert seen[0].url.params["awb"] == "TRACKING0001"
    assert seen[0].headers["X-Api-Key"] == "made-up-test-key"


async def test_an_unknown_number_is_shipment_not_found() -> None:
    adapter = adapter_answering(404, '{"error": "not_found"}')
    with pytest.raises(ShipmentNotFound):
        await run_track(adapter, "TRACKING0002", SECRET)


async def test_a_refused_key_is_auth_invalid() -> None:
    adapter = adapter_answering(401, '{"error": "invalid_key"}')
    with pytest.raises(AuthInvalid):
        await run_track(adapter, "TRACKING0001", SECRET)
