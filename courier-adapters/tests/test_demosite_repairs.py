"""Repairs: the demo site's newer timeline layout is read into events."""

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


def fixture(name: str) -> str:
    return (FIXTURES / name).read_text()


@pytest.mark.parametrize(
    ("name", "first_at", "last_at"),
    [
        (
            "unreadable_5454c9d30f1b.html",
            datetime(2026, 8, 26, 8, 7, tzinfo=UTC),
            datetime(2026, 8, 27, 6, 7, tzinfo=UTC),
        ),
        (
            "unreadable_5ac082096f9f.html",
            datetime(2026, 6, 19, 6, 49, tzinfo=UTC),
            datetime(2026, 6, 20, 4, 49, tzinfo=UTC),
        ),
        (
            "unreadable_0275d76b87d2.html",
            datetime(2026, 6, 11, 5, 31, tzinfo=UTC),
            datetime(2026, 6, 12, 3, 31, tzinfo=UTC),
        ),
    ],
)
def test_the_timeline_layout_is_parsed_into_its_events(
    name: str, first_at: datetime, last_at: datetime
) -> None:
    events = parse_tracking_page(fixture(name))
    assert [e.raw_status for e in events] == ["Booked", "Picked up", "In transit"]
    assert events[0].occurred_at == first_at
    assert events[-1].occurred_at == last_at
    assert [e.occurred_at for e in events] == sorted(e.occurred_at for e in events)
    first, last = events[0], events[-1]
    assert first.location is not None
    assert (first.location.city, first.location.country, first.location.raw) == (
        "Chennai",
        "IN",
        "Chennai, IN",
    )
    assert last.location is not None
    assert (last.location.city, last.location.country) == ("Bengaluru", "IN")
    assert all(e.raw_description is None for e in events)


def test_a_timeline_without_items_is_schema_drift() -> None:
    html = '<div class="tracking-v2"><ul class="timeline"></ul></div>'
    with pytest.raises(SchemaDrift):
        parse_tracking_page(html)


def test_a_timeline_item_with_an_unreadable_date_is_a_parse_error() -> None:
    html = (
        '<ul class="timeline"><li class="tl-item"><time>last week</time>'
        "<b>Booked</b><i>Chennai, IN</i></li></ul>"
    )
    with pytest.raises(ParseError) as raised:
        parse_tracking_page(html)
    assert "week" not in str(raised.value)


async def test_the_adapter_returns_the_timeline_events_and_keeps_the_page() -> None:
    body = fixture("unreadable_5454c9d30f1b.html")

    def handler(request: httpx.Request) -> httpx.Response:
        assert request.url.path == "/track"
        return httpx.Response(200, text=body, headers={"content-type": "text/html"})

    adapter = DemoSiteAdapter(base_url="http://127.0.0.1:8090", transport=httpx.MockTransport(handler))
    ctx = JobContext(new_id(), 1, new_id(), 0, new_id(), get_logger())
    try:
        result = await adapter.track(TrackRequest("demosite", "TRACKING0001"), ctx)
    finally:
        await ctx._close(1.0)
    assert [e.raw_status for e in result.events] == ["Booked", "Picked up", "In transit"]
    assert result.raw_response.body == body
