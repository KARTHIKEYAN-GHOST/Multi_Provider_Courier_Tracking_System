"""Scraping adapter for the Demo Nova courier website.

PROVISIONAL: the reading of the answer is unconfirmed. It was written from the page the site
showed while the adapter was written: ``GET /track?number=<number>`` answers with an HTML page
that has the scans in a history table (see ``parser.py``). It contacts only the configured
Demo Nova site.
"""

from __future__ import annotations

import os
from typing import Any, ClassVar

import httpx

from courier_adapter_sdk import (
    Adapter,
    JobContext,
    RawResponse,
    SavedSessionLost,
    TrackingResult,
    TrackRequest,
)
from courier_adapter_sdk.http import check_status

from .parser import parse_tracking_page

DEFAULT_BASE_URL = "http://127.0.0.1:18090"


class DemoNovaAdapter(Adapter):
    key: ClassVar[str] = "demonova"
    version: ClassVar[str] = "0.1.0"

    def __init__(
        self, base_url: str | None = None, transport: httpx.AsyncBaseTransport | None = None
    ) -> None:
        self.base_url = (base_url or os.environ.get("DEMONOVA_BASE_URL") or DEFAULT_BASE_URL).rstrip("/")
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

    async def resume(
        self, request: TrackRequest, ctx: JobContext, session: dict[str, Any], response: str | dict[str, str]
    ) -> TrackingResult:
        # This adapter never asks a person anything, so there is nothing to continue.
        raise SavedSessionLost("this adapter has no verification step to continue")
