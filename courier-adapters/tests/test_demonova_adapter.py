"""Demo Nova scraping adapter: parsing saved pages, and fetching through a mocked transport."""

from __future__ import annotations

from datetime import UTC, datetime
from pathlib import Path

import httpx
import pytest

from adapters.demonova import DemoNovaAdapter
from adapters.demonova.parser import parse_tracking_page
from courier_adapter_sdk import ParseError, SchemaDrift, ShipmentNotFound

from .adapter_support import run_track

FIXTURES = Path(__file__).parent / "fixtures" / "demonova"
NUMBER = "TRACKING0001"


def fixture(name: str) -> str:
    return (FIXTURES / name).read_text()


def adapter_serving(body: str) -> DemoNovaAdapter:
    def handler(request: httpx.Request) -> httpx.Response:
        assert request.url.path == "/track"
        assert request.url.params["number"] == NUMBER
        return httpx.Response(200, text=body, headers={"content-type": "text/html"})

    return DemoNovaAdapter(base_url="http://127.0.0.1:18090", transport=httpx.MockTransport(handler))


# ----------------------------------------------------------------------------- parser (saved pages)


def test_a_delivered_page_is_parsed_into_its_five_events() -> None:
    events = parse_tracking_page(fixture("result_page.html"), NUMBER)
    assert [e.raw_status for e in events] == [
        "booked",
        "picked-up",
        "in-transit",
        "out-for-delivery",
        "delivered",
    ]
    first = events[0]
    assert first.occurred_at == datetime(2026, 4, 12, 4, 11, tzinfo=UTC), "09:41 IST is 04:11 UTC"
    assert first.raw_description == "Shipment booked at origin"
    assert first.location is not None
    assert (first.location.city, first.location.country, first.location.raw) == (
        "Chennai",
        "IN",
        "Chennai, IN",
    )
    assert events[-1].occurred_at == datetime(2026, 4, 14, 0, 11, tzinfo=UTC)
    assert [e.occurred_at for e in events] == sorted(e.occurred_at for e in events)


def test_the_sites_not_found_page_is_recognized_although_it_is_http_200() -> None:
    with pytest.raises(ShipmentNotFound):
        parse_tracking_page(fixture("not_found.html"), NUMBER)


def test_a_page_about_another_shipment_is_not_this_ones_history() -> None:
    with pytest.raises(ParseError):
        parse_tracking_page(fixture("result_page.html"), "OTHER0002")


@pytest.mark.parametrize(
    "html",
    [
        "",
        '<table id="history"><tbody></tbody></table>',
        '<table id="history"><tbody><tr><td class="when">01 Jan 2026, 10:00 IST</td></tr></tbody></table>',
    ],
    ids=["empty", "no-rows", "missing-cells"],
)
def test_pages_without_the_expected_structure_are_schema_drift(html: str) -> None:
    with pytest.raises(SchemaDrift):
        parse_tracking_page(html)


# ----------------------------------------------------------------------------- adapter (mocked HTTP)


async def test_the_adapter_returns_the_events_and_keeps_the_page() -> None:
    body = fixture("result_page.html")
    result = await run_track(adapter_serving(body), NUMBER)
    assert [e.raw_status for e in result.events][-1] == "delivered"
    assert len(result.events) == 5
    assert result.raw_response.body == body


async def test_the_adapter_reports_an_unknown_number() -> None:
    with pytest.raises(ShipmentNotFound):
        await run_track(adapter_serving(fixture("not_found.html")), NUMBER)
