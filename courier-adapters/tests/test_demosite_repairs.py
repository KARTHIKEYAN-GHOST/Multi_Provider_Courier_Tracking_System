"""Repairs: the demo site's redesigned timeline page is read again."""

from __future__ import annotations

from datetime import UTC, datetime
from pathlib import Path

import pytest

from adapters.demosite.parser import parse_tracking_page
from courier_adapter_sdk import ParseError, SchemaDrift, ShipmentNotFound

FIXTURES = Path(__file__).parent / "fixtures" / "demosite"


def recorded(name: str) -> str:
    return (FIXTURES / name).read_text()


@pytest.mark.parametrize(
    ("name", "first_at", "last_at"),
    [
        (
            "unreadable_4fe03e48efc3.html",
            datetime(2026, 8, 26, 8, 7, tzinfo=UTC),
            datetime(2026, 8, 27, 6, 7, tzinfo=UTC),
        ),
        (
            "unreadable_b50d19d15f05.html",
            datetime(2026, 6, 19, 6, 49, tzinfo=UTC),
            datetime(2026, 6, 20, 4, 49, tzinfo=UTC),
        ),
        (
            "unreadable_495d756125b6.html",
            datetime(2026, 6, 11, 5, 31, tzinfo=UTC),
            datetime(2026, 6, 12, 3, 31, tzinfo=UTC),
        ),
    ],
)
def test_a_recorded_timeline_page_is_parsed_into_its_events(
    name: str, first_at: datetime, last_at: datetime
) -> None:
    events = parse_tracking_page(recorded(name))
    assert [e.raw_status for e in events] == ["Booked", "Picked up", "In transit"]
    assert events[0].occurred_at == first_at
    assert events[-1].occurred_at == last_at
    assert [e.occurred_at for e in events] == sorted(e.occurred_at for e in events)
    assert all(e.raw_description is None for e in events)
    first, last = events[0].location, events[-1].location
    assert first is not None
    assert (first.city, first.country, first.raw) == ("Chennai", "IN", "Chennai, IN")
    assert last is not None
    assert (last.city, last.country) == ("Bengaluru", "IN")


def _timeline(items: str) -> str:
    return f'<html><body><div class="tracking-v2"><ul class="timeline">{items}</ul></div></body></html>'


def test_a_timeline_date_in_an_unknown_format_is_a_parse_error_that_does_not_quote_the_page() -> None:
    html = _timeline('<li class="tl-item"><time>next week</time><b>Booked</b><i>Chennai, IN</i></li>')
    with pytest.raises(ParseError) as raised:
        parse_tracking_page(html)
    assert "week" not in str(raised.value)


def test_a_timeline_date_without_a_time_zone_is_not_guessed() -> None:
    html = _timeline(
        '<li class="tl-item"><time>2026-06-11T11:01:00</time><b>Booked</b><i>Chennai, IN</i></li>'
    )
    with pytest.raises(ParseError):
        parse_tracking_page(html)


@pytest.mark.parametrize(
    "items",
    [
        "",
        '<li class="tl-item"><b>Booked</b><i>Chennai, IN</i></li>',
        '<li class="tl-item"><time>2026-06-11T11:01:00+05:30</time><i>Chennai, IN</i></li>',
    ],
    ids=["no-entries", "no-time", "no-status"],
)
def test_a_timeline_without_the_expected_structure_is_schema_drift(items: str) -> None:
    with pytest.raises(SchemaDrift):
        parse_tracking_page(_timeline(items))


def test_the_not_found_page_is_still_recognized() -> None:
    with pytest.raises(ShipmentNotFound):
        parse_tracking_page(recorded("notfound.html"))
