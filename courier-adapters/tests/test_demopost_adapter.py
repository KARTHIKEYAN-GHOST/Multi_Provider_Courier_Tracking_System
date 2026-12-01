"""Demo Post adapter: parsing the saved tracking pages, and fetching them through a mock transport.

The reading of the answer is PROVISIONAL: it rests on one saved result page and the site's
"no shipment found" page.
"""

from __future__ import annotations

from datetime import UTC, datetime
from pathlib import Path

import httpx
import pytest

from adapters.demopost import DemoPostAdapter
from adapters.demopost.parser import parse_tracking_page
from courier_adapter_sdk import SchemaDrift, ShipmentNotFound

from .adapter_support import run_track

FIXTURES = Path(__file__).parent / "fixtures" / "demopost"


def fixture(name: str) -> str:
    return (FIXTURES / name).read_text()


def test_the_saved_result_page_is_parsed_into_its_three_events() -> None:
    events = parse_tracking_page(fixture("result_page.html"))
    assert [e.raw_status for e in events] == ["booked", "picked-up", "in-transit"]
    assert [e.raw_description for e in events] == [
        "Shipment booked at origin",
        "Collected by courier",
        "Arrived at sorting hub",
    ]
    assert events[0].occurred_at == datetime(2026, 5, 17, 10, 6, tzinfo=UTC), "15:36 IST is 10:06 UTC"
    assert events[1].occurred_at == datetime(2026, 5, 17, 21, 6, tzinfo=UTC)
    assert events[-1].occurred_at == datetime(2026, 5, 18, 8, 6, tzinfo=UTC)
    first = events[0]
    assert first.location is not None
    assert (first.location.city, first.location.country, first.location.raw) == (
        "Chennai",
        "IN",
        "Chennai, IN",
    )
    last = events[-1]
    assert last.location is not None
    assert (last.location.city, last.location.country) == ("Bengaluru", "IN")


def test_the_sites_not_found_page_is_recognized_although_it_is_http_200() -> None:
    with pytest.raises(ShipmentNotFound):
        parse_tracking_page(fixture("not_found_page.html"))


@pytest.mark.parametrize(
    "html",
    [
        "",
        "<html><body>something else</body></html>",
        '<table id="history"><tbody></tbody></table>',
        '<table id="history"><tbody><tr><td class="when">17 May 2026, 15:36 IST</td></tr></tbody></table>',
    ],
    ids=["empty", "other-page", "no-rows", "missing-cells"],
)
def test_pages_without_the_expected_structure_are_schema_drift(html: str) -> None:
    with pytest.raises(SchemaDrift):
        parse_tracking_page(html)


async def test_the_adapter_requests_the_tracking_page_and_keeps_it() -> None:
    body = fixture("result_page.html")
    seen: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return httpx.Response(200, text=body, headers={"content-type": "text/html"})

    adapter = DemoPostAdapter(base_url="http://127.0.0.1:18390", transport=httpx.MockTransport(handler))
    result = await run_track(adapter, "TRACKING0001")
    assert [e.raw_status for e in result.events] == ["booked", "picked-up", "in-transit"]
    assert result.raw_response.body == body
    assert len(seen) == 1
    assert seen[0].url.path == "/track"
    assert seen[0].url.params["number"] == "TRACKING0001"


async def test_the_adapter_reports_an_unknown_number_as_not_found() -> None:
    body = fixture("not_found_page.html")

    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(200, text=body, headers={"content-type": "text/html"})

    adapter = DemoPostAdapter(base_url="http://127.0.0.1:18390", transport=httpx.MockTransport(handler))
    with pytest.raises(ShipmentNotFound):
        await run_track(adapter, "TRACKING0001")
