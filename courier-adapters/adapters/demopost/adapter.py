"""Scraping adapter for Demo Post: reads the public tracking page with httpx.

PROVISIONAL: the reading of the answer is unconfirmed. It was written from one result page
(a shipment in transit) and the site's "no shipment found" page only.

Demo Post documents a JSON tracking API, but it needs an API key and no credential is stored
for this courier, so the adapter requests the same page the website's tracking form loads
(``GET /track?number=...``). It contacts only the configured Demo Post address.
"""

from __future__ import annotations

import os
from typing import ClassVar

import httpx

from courier_adapter_sdk import (
    Adapter,
    JobContext,
    RawResponse,
    TrackingResult,
    TrackRequest,
)
from courier_adapter_sdk.http import check_status

from .parser import parse_tracking_page

DEFAULT_BASE_URL = "http://demo-site:8090"


class DemoPostAdapter(Adapter):
    key: ClassVar[str] = "demopost"
    version: ClassVar[str] = "0.1.0"

    def __init__(
        self, base_url: str | None = None, transport: httpx.AsyncBaseTransport | None = None
    ) -> None:
        self.base_url = (base_url or os.environ.get("DEMOPOST_BASE_URL") or DEFAULT_BASE_URL).rstrip("/")
        self._transport = transport

    async def fetch(self, tracking_number: str, ctx: JobContext) -> httpx.Response:
        client = ctx.http(transport=self._transport)
        response = await client.get(f"{self.base_url}/track", params={"number": tracking_number})
        check_status(response)
        return response

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        response = await self.fetch(request.tracking_number, ctx)
        ctx.keep_evidence(response)
        html = response.text
        events = parse_tracking_page(html, request.tracking_number)
        # The page is kept exactly as received, for debugging a parser that stops working.
        return TrackingResult(RawResponse(content_type="text/html", body=html), events)
