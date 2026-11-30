"""Demo Parcel scraping adapter: parsing a saved page, and fetching through a mock transport.

The reading of the answer is PROVISIONAL: the fixture is the one page saved from the site.
"""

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

NOT_FOUND = """<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>Not found - Demo Courier</title></head>
<body><main><section id="shipment">
  <p class="not-found">No shipment found for <span class="number">TRACKING0002</span>.</p>
</section></main></body></html>
"""


def fixture(name: str) -> str:
    return (FIXTURES / name).read_text()


def test_the_delivered_page_is_parsed_into_its_five_events() -> None:
    events = parse_tracking_page(fixture("result_page.html"))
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
    assert last.raw_description == "Delivered to consignee"
    assert first.location is not None
    assert first.location.raw == "Chennai, IN"
    assert first.location.country == "IN"
    assert [e.occurred_at for e in events] == sorted(e.occurred_at for e in events)


def test_the_sites_not_found_page_is_recognized_although_it_is_http_200() -> None:
    with pytest.raises(ShipmentNotFound):
        parse_tracking_page(NOT_FOUND)


@pytest.mark.parametrize(
    "html",
    [
        "",
        "<html><body>maintenance</body></html>",
        '<table id="history"><tbody></tbody></table>',
        '<table id="history"><tbody><tr><td class="when">12 Apr 2026, 09:41 IST</td></tr></tbody></table>',
    ],
    ids=["empty", "other-page", "no-rows", "missing-cells"],
)
def test_pages_without_the_expected_structure_are_schema_drift(html: str) -> None:
    with pytest.raises(SchemaDrift):
        parse_tracking_page(html)


def test_an_unreadable_date_is_a_parse_error_that_does_not_quote_the_page() -> None:
    html = fixture("result_page.html").replace("12 Apr 2026, 09:41 IST", "last week", 1)
    with pytest.raises(ParseError) as raised:
        parse_tracking_page(html)
    assert "week" not in str(raised.value)


async def test_the_adapter_fetches_the_page_and_keeps_it_as_received() -> None:
    body = fixture("result_page.html")
    seen: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return httpx.Response(200, text=body, headers={"content-type": "text/html"})

    adapter = DemoParcelAdapter(base_url="http://127.0.0.1:18290", transport=httpx.MockTransport(handler))
    result = await run_track(adapter, "TRACKING0001")
    assert [e.raw_status for e in result.events][-1] == "delivered"
    assert len(result.events) == 5
    assert result.raw_response.body == body
    assert len(seen) == 1
    assert seen[0].method == "GET"
    assert seen[0].url.path == "/track"
    assert seen[0].url.params["number"] == "TRACKING0001"


async def test_the_adapter_reports_an_unknown_number() -> None:
    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(200, text=NOT_FOUND, headers={"content-type": "text/html"})

    adapter = DemoParcelAdapter(base_url="http://127.0.0.1:18290", transport=httpx.MockTransport(handler))
    with pytest.raises(ShipmentNotFound):
        await run_track(adapter, "TRACKING0002")
