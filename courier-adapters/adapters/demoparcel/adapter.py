"""Scraping adapter for the Demo Parcel courier website.

PROVISIONAL: the reading of the answer is unconfirmed. It was written from one delivered
page and one "not found" page seen on the site, not from a documented format or an example
answer supplied with the task.

It fetches one page, ``GET /track?number=<number>``, and parses the history table in it.
It contacts only the configured Demo Parcel site. Scraping a courier's website needs that
courier's permission, recorded in the Engine before any job is dispatched.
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

DEFAULT_BASE_URL = "http://127.0.0.1:18290"


class DemoParcelAdapter(Adapter):
    key: ClassVar[str] = "demoparcel"
    version: ClassVar[str] = "0.1.0"

    def __init__(
        self, base_url: str | None = None, transport: httpx.AsyncBaseTransport | None = None
    ) -> None:
        self.base_url = (base_url or os.environ.get("DEMOPARCEL_BASE_URL") or DEFAULT_BASE_URL).rstrip("/")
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
        events = parse_tracking_page(html)
        # The page is kept exactly as received, for debugging a parser that stops working.
        return TrackingResult(RawResponse(content_type="text/html", body=html), events)
