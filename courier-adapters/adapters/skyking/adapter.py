"""Tracking adapter for SkyKing (skyking.co), reading the JSON its own tracking page loads.

The courier's website tracks a consignment in two requests, and so does this adapter:

1. ``GET https://live.skyking.co/api/Track/GetAPIKeyValue`` returns a short-lived key (a JSON
   string) that the page fetches for every visitor;
2. ``GET https://live.skyking.co/api/Track/ConsignmentMTrack_WebSite_AuthNew`` with the
   consignment number, the page's fixed ``key``/``Email`` values and the key in the
   ``KeyValue`` header returns a JSON list of scan rows.

An unknown number is answered with an empty list (HTTP 200), which becomes ShipmentNotFound.

PROVISIONAL: no real tracking answer was available when this was written; the reading of the
answer is unconfirmed until a real shipment has been seen. No login is needed.
"""

from __future__ import annotations

import json
import os
from typing import Any, ClassVar, Literal

import httpx

from courier_adapter_sdk import (
    Adapter,
    JobContext,
    RawResponse,
    SchemaDrift,
    TrackingResult,
    TrackRequest,
)
from courier_adapter_sdk.http import check_status

from .parser import parse_tracking_answer

DEFAULT_BASE_URL = "https://live.skyking.co"
KEY_PATH = "/api/Track/GetAPIKeyValue"
TRACK_PATH = "/api/Track/ConsignmentMTrack_WebSite_AuthNew"
#: Values the courier's own tracking page sends for every visitor (not a login).
PAGE_KEY = "skm"
PAGE_EMAIL = "skm@flyking.co.in"


def _read_json(response: httpx.Response, what: str) -> Any:
    try:
        return json.loads(response.text)
    except ValueError as exc:
        raise SchemaDrift(f"the {what} answer is not JSON") from exc


class SkyKingAdapter(Adapter):
    key: ClassVar[str] = "skyking"
    version: ClassVar[str] = "0.1.0"
    number_examples: ClassVar[tuple[str, ...]] = ("512903784", "730158264")
    date_order: ClassVar[Literal["DMY", "MDY", "YMD"]] = "DMY"
    timezone: ClassVar[str] = "Asia/Kolkata"

    def __init__(
        self, base_url: str | None = None, transport: httpx.AsyncBaseTransport | None = None
    ) -> None:
        self.base_url = (base_url or os.environ.get("SKYKING_BASE_URL") or DEFAULT_BASE_URL).rstrip("/")
        self._transport = transport

    async def _page_key(self, client: httpx.AsyncClient) -> str:
        response = await client.get(f"{self.base_url}{KEY_PATH}")
        check_status(response)
        value = _read_json(response, "key")
        if not isinstance(value, str) or not value:
            raise SchemaDrift("the key answer is not a text")
        return value

    async def fetch(self, tracking_number: str, ctx: JobContext) -> httpx.Response:
        client = ctx.http(transport=self._transport)
        page_key = await self._page_key(client)
        response = await client.get(
            f"{self.base_url}{TRACK_PATH}",
            params={"cnote": tracking_number.strip(), "key": PAGE_KEY, "Email": PAGE_EMAIL},
            headers={"KeyValue": page_key, "Accept": "application/json"},
        )
        check_status(response)
        return response

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        response = await self.fetch(request.tracking_number, ctx)
        ctx.keep_evidence(response)
        data = _read_json(response, "tracking")
        events = parse_tracking_answer(data, self)
        raw = RawResponse(content_type="application/json", body=response.text)
        return TrackingResult(raw, events)
