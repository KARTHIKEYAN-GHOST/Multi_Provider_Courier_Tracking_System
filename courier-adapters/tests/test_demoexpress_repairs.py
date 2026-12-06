"""Demo Express repairs: the redesigned result page (a timeline instead of the history table)."""

from __future__ import annotations

from datetime import UTC, datetime
from pathlib import Path

import httpx
import pytest

from adapters.demoexpress import DemoExpressAdapter
from adapters.demoexpress.parser import parse_tracking_page
from courier_adapter_sdk import ParseError, SchemaDrift

from .adapter_support import run_track

FIXTURES = Path(__file__).parent / "fixtures" / "demoexpress"
NUMBER = "TRACKING0001"


def page(name: str) -> str:
    return (FIXTURES / name).read_text(encoding="utf-8")


@pytest.mark.parametrize(
    ("name", "first", "last"),
    [
        (
            "unreadable_9fd9e2dea866.html",
            datetime(2026, 8, 26, 8, 7, tzinfo=UTC),
            datetime(2026, 8, 27, 6, 7, tzinfo=UTC),
        ),
        (
            "unreadable_3a80b828ca68.html",
            datetime(2026, 6, 19, 6, 49, tzinfo=UTC),
            datetime(2026, 6, 20, 4, 49, tzinfo=UTC),
        ),
        (
            "unreadable_b0cc3f0e37ef.html",
            datetime(2026, 6, 11, 5, 31, tzinfo=UTC),
            datetime(2026, 6, 12, 3, 31, tzinfo=UTC),
        ),
    ],
)
def test_the_redesigned_timeline_page_is_read(name: str, first: datetime, last: datetime) -> None:
    events = parse_tracking_page(page(name), NUMBER)
    assert [e.raw_status for e in events] == ["booked", "picked-up", "in-transit"]
    assert events[0].occurred_at == first
    assert events[-1].occurred_at == last
    assert events[0].location is not None
    assert (events[0].location.city, events[0].location.country, events[0].location.raw) == (
        "Chennai",
        "IN",
        "Chennai, IN",
    )
    assert events[-1].location is not None
    assert events[-1].location.city == "Bengaluru"


async def test_the_adapter_reads_a_timeline_page_it_fetched() -> None:
    html = page("unreadable_9fd9e2dea866.html")
    transport = httpx.MockTransport(
        lambda r: httpx.Response(200, text=html, headers={"content-type": "text/html; charset=utf-8"})
    )
    adapter = DemoExpressAdapter(base_url="http://127.0.0.1:18090", transport=transport)
    result = await run_track(adapter, NUMBER)
    assert [e.raw_status for e in result.events] == ["booked", "picked-up", "in-transit"]
    assert result.raw_response.body == html


def test_an_unreadable_timeline_date_is_a_parse_error() -> None:
    broken = page("unreadable_9fd9e2dea866.html").replace("2026-08-26T13:37:00+05:30", "next week")
    with pytest.raises(ParseError):
        parse_tracking_page(broken)


def test_an_empty_timeline_is_schema_drift() -> None:
    with pytest.raises(SchemaDrift):
        parse_tracking_page('<main><ul class="timeline"></ul></main>')
