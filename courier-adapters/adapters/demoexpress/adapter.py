"""Scraping adapter for the Demo Express courier website.

It fetches one page, ``GET /track?number=<number>``, and reads the scans from its history
table, or from the timeline the site shows since its redesign. It contacts only the
configured site.

PROVISIONAL: how the answer is read is based on the pages seen so far (the first result
page and the redesigned timeline pages recorded during repair). Anything unexpected is
reported as schema drift and never guessed at.
"""

from __future__ import annotations

import os
from typing import ClassVar

import httpx

from courier_adapter_sdk import Adapter, JobContext, RawResponse, TrackingResult, TrackRequest
from courier_adapter_sdk.http import check_status

from .parser import parse_tracking_page

DEFAULT_BASE_URL = "http://127.0.0.1:18090"


class DemoExpressAdapter(Adapter):
    key: ClassVar[str] = "demoexpress"
    version: ClassVar[str] = "0.1.1"

    def __init__(
        self, base_url: str | None = None, transport: httpx.AsyncBaseTransport | None = None
    ) -> None:
        self.base_url = (base_url or os.environ.get("DEMOEXPRESS_BASE_URL") or DEFAULT_BASE_URL).rstrip("/")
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
