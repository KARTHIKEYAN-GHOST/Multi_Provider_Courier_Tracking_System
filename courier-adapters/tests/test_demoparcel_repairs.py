"""Demo Parcel repairs: the newer timeline layout of the tracking page."""

from __future__ import annotations

from datetime import UTC, datetime
from pathlib import Path

import httpx
import pytest

from adapters.demoparcel import DemoParcelAdapter
from adapters.demoparcel.parser import parse_tracking_page
from courier_adapter_sdk import ParseError, SchemaDrift, ShipmentNotFound

from .adapter_support import run_track

FIXTURES = Path(__file__).parent / "fixtures" / "demoparcel"


def fixture(name: str) -> str:
    return (FIXTURES / name).read_text()


@pytest.mark.parametrize(
    ("name", "expected"),
    [
        (
            "unreadable_1c0650b3b1b2.html",
            [
                datetime(2026, 8, 26, 8, 7, tzinfo=UTC),
                datetime(2026, 8, 26, 19, 7, tzinfo=UTC),
                datetime(2026, 8, 27, 6, 7, tzinfo=UTC),
            ],
        ),
        (
            "unreadable_36d3e3675983.html",
            [
                datetime(2026, 6, 19, 6, 49, tzinfo=UTC),
                datetime(2026, 6, 19, 17, 49, tzinfo=UTC),
                datetime(2026, 6, 20, 4, 49, tzinfo=UTC),
            ],
        ),
        (
            "unreadable_90ca97d4a9e5.html",
            [
                datetime(2026, 6, 11, 5, 31, tzinfo=UTC),
                datetime(2026, 6, 11, 16, 31, tzinfo=UTC),
                datetime(2026, 6, 12, 3, 31, tzinfo=UTC),
            ],
        ),
    ],
)
def test_the_timeline_page_is_parsed(name: str, expected: list[datetime]) -> None:
    events = parse_tracking_page(fixture(name))
    assert [e.raw_status for e in events] == ["booked", "picked-up", "in-transit"]
    assert [e.occurred_at for e in events] == expected
    assert events[0].location is not None
    assert events[0].location.raw == "Chennai, IN"
    assert events[0].location.country == "IN"
    assert events[-1].location is not None
    assert events[-1].location.raw == "Bengaluru, IN"
    assert all(e.raw_description is None for e in events)


def test_a_timeline_without_items_is_schema_drift() -> None:
    with pytest.raises(SchemaDrift):
        parse_tracking_page('<div class="tracking-v2"><ul class="timeline"></ul></div>')


def test_an_unreadable_timeline_date_is_a_parse_error() -> None:
    html = fixture("unreadable_1c0650b3b1b2.html").replace("2026-08-26T13:37:00+05:30", "last week", 1)
    with pytest.raises(ParseError) as raised:
        parse_tracking_page(html)
    assert "week" not in str(raised.value)


def test_the_not_found_page_still_wins() -> None:
    html = '<p class="not-found">No shipment found.</p><ul class="timeline"></ul>'
    with pytest.raises(ShipmentNotFound):
        parse_tracking_page(html)


async def test_the_adapter_reads_the_timeline_page() -> None:
    body = fixture("unreadable_1c0650b3b1b2.html")

    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(200, text=body, headers={"content-type": "text/html"})

    adapter = DemoParcelAdapter(base_url="http://127.0.0.1:18290", transport=httpx.MockTransport(handler))
    result = await run_track(adapter, "TRACKING0001")
    assert [e.raw_status for e in result.events] == ["booked", "picked-up", "in-transit"]
    assert result.raw_response.body == body
