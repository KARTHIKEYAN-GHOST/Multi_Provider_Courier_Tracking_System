"""Demo Shield scraping adapter: parsing the saved page, and fetching it through a mock."""

from __future__ import annotations

from datetime import UTC, datetime
from pathlib import Path

import httpx
import pytest

from adapters.demoshield import DemoShieldAdapter
from adapters.demoshield.parser import parse_tracking_page
from courier_adapter_sdk import ParseError, SchemaDrift, ShipmentNotFound

from .adapter_support import run_track

FIXTURES = Path(__file__).parent / "fixtures" / "demoshield"
NOT_FOUND = (
    "<html><body><main><p class='not-found'>No shipment found for this number.</p></main></body></html>"
)


def page(name: str) -> str:
    return (FIXTURES / name).read_text()


def serving(body: str) -> httpx.MockTransport:
    def handler(request: httpx.Request) -> httpx.Response:
        assert request.url.path == "/track"
        return httpx.Response(200, text=body, headers={"content-type": "text/html"})

    return httpx.MockTransport(handler)


# ----------------------------------------------------------------------------- parser (saved page)


def test_the_saved_page_is_parsed_into_its_five_events() -> None:
    events = parse_tracking_page(page("result_page.html"), "TRACKING0001")
    assert [e.raw_status for e in events] == [
        "booked",
        "picked-up",
        "in-transit",
        "out-for-delivery",
        "delivered",
    ]
    first = events[0]
    assert first.occurred_at == datetime(2026, 4, 12, 4, 11, tzinfo=UTC), "09:41 IST is 04:11 UTC"
    assert events[-1].occurred_at == datetime(2026, 4, 14, 0, 11, tzinfo=UTC)
    assert first.raw_description == "Shipment booked at origin"
    assert first.location is not None
    assert (first.location.city, first.location.country) == ("Chennai", "IN")
    assert [e.occurred_at for e in events] == sorted(e.occurred_at for e in events)


def test_the_sites_not_found_page_is_recognized() -> None:
    with pytest.raises(ShipmentNotFound):
        parse_tracking_page(NOT_FOUND, "TRACKING0002")


def test_a_page_about_another_shipment_is_refused() -> None:
    with pytest.raises(ParseError):
        parse_tracking_page(page("result_page.html"), "OTHER0001")


@pytest.mark.parametrize(
    "html",
    [
        "",
        "<html><body>maintenance</body></html>",
        '<table id="history"><tbody></tbody></table>',
        '<table id="history"><tbody><tr><td class="when">01 Jan 2026, 10:00 IST</td></tr></tbody></table>',
    ],
    ids=["empty", "other-page", "no-rows", "missing-cells"],
)
def test_pages_without_the_expected_structure_are_schema_drift(html: str) -> None:
    with pytest.raises(SchemaDrift):
        parse_tracking_page(html)


def test_an_unreadable_date_is_a_parse_error() -> None:
    html = page("result_page.html").replace("12 Apr 2026, 09:41 IST", "last week")
    with pytest.raises(ParseError) as raised:
        parse_tracking_page(html, "TRACKING0001")
    assert "week" not in str(raised.value)


# ----------------------------------------------------------------------------- adapter (mock HTTP)


async def test_the_adapter_returns_the_events_and_keeps_the_page() -> None:
    body = page("result_page.html")
    adapter = DemoShieldAdapter(base_url="http://127.0.0.1:18090", transport=serving(body))
    result = await run_track(adapter, "TRACKING0001")
    assert [e.raw_status for e in result.events][-1] == "delivered"
    assert len(result.events) == 5
    assert result.raw_response.body == body


async def test_the_adapter_reports_an_unknown_number() -> None:
    adapter = DemoShieldAdapter(base_url="http://127.0.0.1:18090", transport=serving(NOT_FOUND))
    with pytest.raises(ShipmentNotFound):
        await run_track(adapter, "TRACKING0002")
