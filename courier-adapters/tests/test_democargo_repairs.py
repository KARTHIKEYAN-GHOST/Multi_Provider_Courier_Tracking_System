"""Demo Cargo repairs: the newer timeline layout of the result page."""

from __future__ import annotations

from datetime import UTC, datetime
from pathlib import Path

import httpx
import pytest

from adapters.democargo import DemoCargoAdapter
from adapters.democargo.parser import parse_tracking_page
from courier_adapter_sdk import ParseError, SchemaDrift

from .adapter_support import run_track

FIXTURES = Path(__file__).parent / "fixtures" / "democargo"


def fixture(name: str) -> str:
    return (FIXTURES / name).read_text(encoding="utf-8")


@pytest.mark.parametrize(
    ("name", "first_at", "last_at"),
    [
        (
            "unreadable_1ab6a0f1a5ee.html",
            datetime(2026, 8, 26, 8, 7, tzinfo=UTC),
            datetime(2026, 8, 27, 6, 7, tzinfo=UTC),
        ),
        (
            "unreadable_e9676114abab.html",
            datetime(2026, 6, 19, 6, 49, tzinfo=UTC),
            datetime(2026, 6, 20, 4, 49, tzinfo=UTC),
        ),
        (
            "unreadable_c8014beaeaf6.html",
            datetime(2026, 6, 11, 5, 31, tzinfo=UTC),
            datetime(2026, 6, 12, 3, 31, tzinfo=UTC),
        ),
    ],
)
def test_the_timeline_layout_is_read(name: str, first_at: datetime, last_at: datetime) -> None:
    events = parse_tracking_page(fixture(name), "TRACKING0001")
    assert [e.raw_status for e in events] == ["booked", "picked-up", "in-transit"]
    assert events[0].occurred_at == first_at
    assert events[-1].occurred_at == last_at
    assert events[0].location is not None
    assert (events[0].location.city, events[0].location.country, events[0].location.raw) == (
        "Chennai",
        "IN",
        "Chennai, IN",
    )
    assert events[-1].location is not None
    assert events[-1].location.city == "Bengaluru"


def test_a_timeline_item_without_a_time_is_schema_drift() -> None:
    html = fixture("unreadable_1ab6a0f1a5ee.html").replace("<time>2026-08-26T13:37:00+05:30</time>", "", 1)
    with pytest.raises(SchemaDrift):
        parse_tracking_page(html)


def test_an_empty_timeline_is_schema_drift() -> None:
    html = '<main><div class="tracking-v2"><ul class="timeline"></ul></div></main>'
    with pytest.raises(SchemaDrift):
        parse_tracking_page(html)


def test_an_unreadable_timeline_date_is_a_parse_error() -> None:
    html = fixture("unreadable_1ab6a0f1a5ee.html").replace("2026-08-26T13:37:00+05:30", "last week")
    with pytest.raises(ParseError):
        parse_tracking_page(html)


async def test_the_adapter_reads_a_timeline_page() -> None:
    body = fixture("unreadable_e9676114abab.html")

    def handler(request: httpx.Request) -> httpx.Response:
        assert request.url.path == "/track"
        return httpx.Response(200, text=body, headers={"content-type": "text/html"})

    adapter = DemoCargoAdapter(transport=httpx.MockTransport(handler))
    result = await run_track(adapter, "TRACKING0001")
    assert [e.raw_status for e in result.events] == ["booked", "picked-up", "in-transit"]
    assert result.raw_response.body == body
