"""Demo Shield Logistics: parsing the saved tracking page, and one lookup through a mock site."""

from __future__ import annotations

from datetime import UTC, datetime
from pathlib import Path

import httpx
import pytest

from adapters.demoshield import DemoShieldAdapter
from adapters.demoshield.parser import parse_tracking_page
from courier_adapter_sdk import (
    Blocked,
    ParseError,
    ProviderServerError,
    RateLimited,
    SchemaDrift,
    ShipmentNotFound,
)

from .adapter_support import run_track

FIXTURES = Path(__file__).parent / "fixtures" / "demoshield"


def fixture(name: str) -> str:
    return (FIXTURES / name).read_text()


# ----------------------------------------------------------------------------- parser (saved page)


def test_the_saved_page_is_parsed_into_its_five_events_oldest_first() -> None:
    events = parse_tracking_page(fixture("result_page.html"), "TRACKING0001")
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
    assert first.location is not None
    assert (first.location.city, first.location.country, first.location.raw) == (
        "Chennai",
        "IN",
        "Chennai, IN",
    )
    assert [e.occurred_at for e in events] == sorted(e.occurred_at for e in events)


def test_a_page_about_another_shipment_is_a_parse_error() -> None:
    with pytest.raises(ParseError):
        parse_tracking_page(fixture("result_page.html"), "OTHER0002")


def test_an_unreadable_date_is_a_parse_error_that_does_not_quote_the_page() -> None:
    html = fixture("result_page.html").replace("12 Apr 2026, 09:41 IST", "last week")
    with pytest.raises(ParseError) as raised:
        parse_tracking_page(html, "TRACKING0001")
    assert "week" not in str(raised.value)


def test_the_not_found_answer_is_shipment_not_found() -> None:
    html = (
        '<html><body><main><section id="shipment">'
        '<p class="not-found">No shipment found</p></section></main></body></html>'
    )
    with pytest.raises(ShipmentNotFound):
        parse_tracking_page(html, "TRACKING0001")


@pytest.mark.parametrize(
    "html",
    [
        "",
        "<html><body><main><p>Welcome</p></main></body></html>",
        '<section id="shipment"><table id="history"><tbody></tbody></table></section>',
        '<section id="shipment"><table id="history"><tbody><tr><td class="when">12 Apr 2026, 09:41 IST'
        "</td></tr></tbody></table></section>",
    ],
    ids=["empty", "other-page", "no-rows", "missing-cells"],
)
def test_pages_without_the_expected_structure_are_schema_drift(html: str) -> None:
    with pytest.raises(SchemaDrift):
        parse_tracking_page(html, "TRACKING0001")


@pytest.mark.parametrize(
    ("text", "error"),
    [
        ("Too many requests. Please slow down.", RateLimited),
        ("Access denied", Blocked),
        ("Down for maintenance, try again later", ProviderServerError),
    ],
)
def test_pages_not_about_the_shipment_get_their_own_exception(text: str, error: type[Exception]) -> None:
    with pytest.raises(error):
        parse_tracking_page(f"<html><body><main><p>{text}</p></main></body></html>", "TRACKING0001")


# ----------------------------------------------------------------------------- adapter (mock site)


async def test_the_adapter_fetches_the_tracking_page_and_keeps_it_as_received() -> None:
    body = fixture("result_page.html")
    seen: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return httpx.Response(200, text=body, headers={"content-type": "text/html"})

    adapter = DemoShieldAdapter(base_url="http://127.0.0.1:18090", transport=httpx.MockTransport(handler))
    result = await run_track(adapter, "TRACKING0001")
    assert [e.raw_status for e in result.events][-1] == "delivered"
    assert len(result.events) == 5
    assert result.raw_response.body == body
    assert len(seen) == 1
    assert seen[0].url.path == "/track"
    assert seen[0].url.params["number"] == "TRACKING0001"
