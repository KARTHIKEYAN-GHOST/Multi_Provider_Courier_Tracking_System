"""Repairs of the demo-site adapter: the redesigned timeline page the site serves now."""

from __future__ import annotations

from datetime import UTC, datetime
from pathlib import Path

import httpx
import pytest

from adapters.demosite import DemoSiteAdapter
from adapters.demosite.parser import parse_tracking_page
from courier_adapter_sdk import JobContext, ParseError, SchemaDrift, TrackingResult, TrackRequest
from courier_adapter_sdk.contracts import new_id
from courier_adapter_sdk.logging import get_logger

FIXTURES = Path(__file__).parent / "fixtures" / "demosite"


def fixture(name: str) -> str:
    return (FIXTURES / name).read_text()


EXPECTED: dict[str, list[datetime]] = {
    "unreadable_669096b4f800.html": [
        datetime(2026, 8, 29, 6, 10, tzinfo=UTC),
        datetime(2026, 8, 29, 17, 10, tzinfo=UTC),
        datetime(2026, 8, 30, 4, 10, tzinfo=UTC),
    ],
    "unreadable_1ce7f2d8ef4b.html": [
        datetime(2026, 8, 12, 11, 3, tzinfo=UTC),
        datetime(2026, 8, 12, 22, 3, tzinfo=UTC),
        datetime(2026, 8, 13, 9, 3, tzinfo=UTC),
    ],
    "unreadable_2fd99aa86758.html": [
        datetime(2026, 5, 11, 4, 10, tzinfo=UTC),
        datetime(2026, 5, 11, 15, 10, tzinfo=UTC),
        datetime(2026, 5, 12, 2, 10, tzinfo=UTC),
    ],
}


@pytest.mark.parametrize("name", sorted(EXPECTED))
def test_the_recorded_timeline_pages_are_parsed(name: str) -> None:
    events = parse_tracking_page(fixture(name))
    assert [e.raw_status for e in events] == ["Booked", "Picked up", "In transit"]
    assert [e.occurred_at for e in events] == EXPECTED[name]
    assert all(e.raw_description is None for e in events)
    places = [(e.location.city, e.location.country) if e.location else None for e in events]
    assert places == [("Chennai", "IN"), ("Chennai", "IN"), ("Bengaluru", "IN")]
    assert events[0].location is not None
    assert events[0].location.raw == "Chennai, IN"


async def track_with(html: str) -> tuple[TrackingResult, list[httpx.Request]]:
    seen: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return httpx.Response(200, text=html, headers={"content-type": "text/html; charset=utf-8"})

    adapter = DemoSiteAdapter(base_url="http://127.0.0.1:8090", transport=httpx.MockTransport(handler))
    ctx = JobContext(new_id(), 1, new_id(), 0, new_id(), get_logger())
    try:
        result = await adapter.track(TrackRequest("demosite", "TRACKING0001"), ctx)
    finally:
        await ctx._close(1.0)
    return result, seen


@pytest.mark.parametrize("name", sorted(EXPECTED))
async def test_the_adapter_reads_the_recorded_timeline_pages(name: str) -> None:
    html = fixture(name)
    result, seen = await track_with(html)
    assert [e.raw_status for e in result.events] == ["Booked", "Picked up", "In transit"]
    assert [e.occurred_at for e in result.events] == EXPECTED[name]
    assert result.raw_response.body == html
    assert len(seen) == 1
    assert seen[0].url.path == "/track"
    assert seen[0].url.params["number"] == "TRACKING0001"


def timeline(items: str) -> str:
    return f'<html><body><div class="tracking-v2"><ul class="timeline">{items}</ul></div></body></html>'


def test_a_timeline_without_entries_is_schema_drift() -> None:
    with pytest.raises(SchemaDrift):
        parse_tracking_page(timeline(""))


def test_a_timeline_entry_without_a_status_is_schema_drift() -> None:
    with pytest.raises(SchemaDrift):
        parse_tracking_page(timeline('<li class="tl-item"><time>2026-08-29T11:40:00+05:30</time></li>'))


def test_a_timeline_date_that_cannot_be_read_is_a_parse_error_that_does_not_quote_the_page() -> None:
    with pytest.raises(ParseError) as raised:
        parse_tracking_page(timeline('<li class="tl-item"><time>last week</time><b>Booked</b></li>'))
    assert "week" not in str(raised.value)


def test_a_timeline_date_without_a_time_zone_is_not_guessed() -> None:
    with pytest.raises(ParseError):
        parse_tracking_page(
            timeline('<li class="tl-item"><time>2026-08-29T11:40:00</time><b>Booked</b></li>')
        )
