"""Demo Swift scraping adapter: parsing the saved page, and fetching through a mock transport."""

from __future__ import annotations

from datetime import UTC, datetime
from pathlib import Path

import httpx
import pytest

from adapters.demoswift import DemoSwiftAdapter
from adapters.demoswift.parser import parse_tracking_page
from courier_adapter_sdk import ParseError, SchemaDrift, ShipmentNotFound

from .adapter_support import run_track

FIXTURES = Path(__file__).parent / "fixtures" / "demoswift"

NOT_FOUND = (
    '<!doctype html><html><body><main><section id="shipment">'
    '<p class="not-found">No shipment found for <span class="number">DEMO-NOPE-1</span>.</p>'
    "</section></main></body></html>"
)


def fixture(name: str) -> str:
    return (FIXTURES / name).read_text()


# ----------------------------------------------------------------------------- parser (saved page)


def test_the_delivered_page_is_parsed_into_its_five_events() -> None:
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
    assert last.location is not None
    assert last.location.city == "Coimbatore"
    assert [e.occurred_at for e in events] == sorted(e.occurred_at for e in events)


def test_a_page_about_another_shipment_is_refused() -> None:
    with pytest.raises(ParseError):
        parse_tracking_page(fixture("result_page.html"), "OTHER-NUMBER-9")


def test_the_sites_not_found_page_is_recognized_although_it_is_http_200() -> None:
    with pytest.raises(ShipmentNotFound):
        parse_tracking_page(NOT_FOUND, "DEMO-NOPE-1")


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
    html = fixture("result_page.html").replace("12 Apr 2026, 09:41 IST", "last week")
    with pytest.raises(ParseError):
        parse_tracking_page(html, "TRACKING0001")


# ----------------------------------------------------------------------------- adapter (mock HTTP)


async def test_the_adapter_fetches_the_page_and_keeps_it_as_received() -> None:
    body = fixture("result_page.html")

    def handler(request: httpx.Request) -> httpx.Response:
        assert request.url.path == "/track"
        assert request.url.params["number"] == "TRACKING0001"
        return httpx.Response(200, text=body, headers={"content-type": "text/html"})

    adapter = DemoSwiftAdapter(base_url="http://127.0.0.1:18090", transport=httpx.MockTransport(handler))
    result = await run_track(adapter, "TRACKING0001")
    assert [e.raw_status for e in result.events][-1] == "delivered"
    assert len(result.events) == 5
    assert result.raw_response.body == body


async def test_the_adapter_reports_an_unknown_number() -> None:
    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(200, text=NOT_FOUND, headers={"content-type": "text/html"})

    adapter = DemoSwiftAdapter(base_url="http://127.0.0.1:18090", transport=httpx.MockTransport(handler))
    with pytest.raises(ShipmentNotFound):
        await run_track(adapter, "DEMO-NOPE-1")
