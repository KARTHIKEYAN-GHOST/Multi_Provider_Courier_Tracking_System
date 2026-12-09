"""Tests of the SkyKing adapter, against invented answers (no network).

PROVISIONAL: no real tracking answer was seen; the rows below are invented in the shape the
courier's tracking-page script reads.
"""

from __future__ import annotations

import json

import httpx
import pytest

from adapters.skyking import SkyKingAdapter
from courier_adapter_sdk import SchemaDrift, ShipmentNotFound

from .adapter_support import run_track

BASE = "https://skyking.test"
INVENTED_KEY = "invented-page-key"

ROWS = [
    {
        "DateTime": "04/02/2026 09:20",
        "Location": "EXAMPLE HUB",
        "Status": "Booked",
        "Statusflag": "B",
    },
    {
        "DateTime": "06/02/2026 17:45",
        "Location": "SAMPLE CITY",
        "Status": "Delivered",
        "Statusflag": "D",
    },
]


def make_adapter(track_body: object, seen: list[httpx.Request] | None = None) -> SkyKingAdapter:
    def handler(request: httpx.Request) -> httpx.Response:
        if seen is not None:
            seen.append(request)
        if request.url.path == "/api/Track/GetAPIKeyValue":
            return httpx.Response(200, text=json.dumps(INVENTED_KEY))
        if request.url.path == "/api/Track/ConsignmentMTrack_WebSite_AuthNew":
            return httpx.Response(200, text=json.dumps(track_body))
        return httpx.Response(404)

    return SkyKingAdapter(base_url=BASE, transport=httpx.MockTransport(handler))


async def test_rows_become_events() -> None:
    result = await run_track(make_adapter(ROWS), "TRACKING0001")
    assert len(result.events) == 2


async def test_sends_page_key_and_number() -> None:
    seen: list[httpx.Request] = []
    await run_track(make_adapter(ROWS, seen), "TRACKING0001")
    track = [r for r in seen if r.url.path.endswith("_AuthNew")]
    assert len(track) == 1
    assert track[0].headers["KeyValue"] == INVENTED_KEY
    assert track[0].url.params["cnote"] == "TRACKING0001"


async def test_empty_list_is_not_found() -> None:
    with pytest.raises(ShipmentNotFound):
        await run_track(make_adapter([]), "TRACKING0002")


async def test_not_a_list_is_schema_drift() -> None:
    with pytest.raises(SchemaDrift):
        await run_track(make_adapter({"unexpected": True}), "TRACKING0001")
