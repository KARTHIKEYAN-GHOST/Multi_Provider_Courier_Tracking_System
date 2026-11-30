"""Repairs: the demo site's timeline layout (``ul.timeline``) is read like the history table."""

from __future__ import annotations

from datetime import UTC, datetime
from pathlib import Path

import httpx
import pytest

from adapters.demosite import DemoSiteAdapter
from adapters.demosite.parser import parse_tracking_page
from courier_adapter_sdk import JobContext, ParseError, SchemaDrift, TrackRequest
from courier_adapter_sdk.contracts import new_id
from courier_adapter_sdk.logging import get_logger

FIXTURES = Path(__file__).parent / "fixtures" / "demosite"
STATUSES = ["Booked", "Picked up", "In transit"]


def fixture(name: str) -> str:
    return (FIXTURES / name).read_text()


@pytest.mark.parametrize(
    ("name", "expected_times"),
    [
        (
            "unreadable_e7574922359d.html",
            [
                datetime(2026, 7, 9, 9, 59, tzinfo=UTC),
                datetime(2026, 7, 9, 20, 59, tzinfo=UTC),
                datetime(2026, 7, 10, 7, 59, tzinfo=UTC),
            ],
        ),
        (
            "unreadable_301a1a5d229a.html",
            [
                datetime(2026, 1, 28, 5, 27, tzinfo=UTC),
                datetime(2026, 1, 28, 16, 27, tzinfo=UTC),
                datetime(2026, 1, 29, 3, 27, tzinfo=UTC),
            ],
        ),
        (
            "unreadable_73cf201a82ea.html",
            [
                datetime(2026, 6, 27, 5, 37, tzinfo=UTC),
                datetime(2026, 6, 27, 16, 37, tzinfo=UTC),
                datetime(2026, 6, 28, 3, 37, tzinfo=UTC),
            ],
        ),
    ],
)
def test_a_timeline_page_is_parsed_into_its_events(name: str, expected_times: list[datetime]) -> None:
    events = parse_tracking_page(fixture(name))
    assert [e.raw_status for e in events] == STATUSES
    assert [e.occurred_at for e in events] == expected_times
    places = [(e.location.city, e.location.country) if e.location else None for e in events]
    assert places == [("Chennai", "IN"), ("Chennai", "IN"), ("Bengaluru", "IN")]
    assert all(e.raw_description is None for e in events)


def test_a_timeline_entry_without_a_time_zone_is_a_parse_error() -> None:
    html = fixture("unreadable_e7574922359d.html").replace("2026-07-09T15:29:00+05:30", "2026-07-09T15:29:00")
    with pytest.raises(ParseError):
        parse_tracking_page(html)


def test_a_timeline_without_entries_is_schema_drift() -> None:
    with pytest.raises(SchemaDrift):
        parse_tracking_page('<html><body><ul class="timeline"></ul></body></html>')


def test_a_timeline_entry_without_a_status_is_schema_drift() -> None:
    html = '<ul class="timeline"><li class="tl-item"><time>2026-07-09T15:29:00+05:30</time></li></ul>'
    with pytest.raises(SchemaDrift):
        parse_tracking_page(html)


async def test_the_adapter_reads_a_timeline_page_from_the_site() -> None:
    body = fixture("unreadable_301a1a5d229a.html")
    seen: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return httpx.Response(200, text=body, headers={"content-type": "text/html; charset=utf-8"})

    adapter = DemoSiteAdapter(base_url="http://127.0.0.1:8090", transport=httpx.MockTransport(handler))
    ctx = JobContext(new_id(), 1, new_id(), 0, new_id(), get_logger())
    try:
        result = await adapter.track(TrackRequest("demosite", "TRACKING0001"), ctx)
    finally:
        await ctx._close(1.0)
    assert [e.raw_status for e in result.events] == STATUSES
    assert result.raw_response.body == body
    assert seen[0].url.path == "/track"
    assert seen[0].url.params["number"] == "TRACKING0001"
