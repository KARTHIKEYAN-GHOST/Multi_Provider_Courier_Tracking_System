"""Scraping adapter for the Demo Parcel courier website.

PROVISIONAL: the reading of the answer is unconfirmed. It was written from pages seen on
the site (the older history table and the newer timeline layout), not from a documented
format or an example answer supplied with the task.

It fetches one page, ``GET /track?number=<number>``, and parses the tracking history in it.
It contacts only the configured Demo Parcel site. Scraping a courier's website needs that
courier's permission, recorded in the Engine before any job is dispatched.

A courier that cannot be reached (connection refused, no answer in time) is the courier
being down, reported as the SDK's network failure (``NetworkConnectError``,
``NetworkTimeout``), not a crash of the adapter.
"""

from __future__ import annotations

import os
from typing import ClassVar

import httpx

from courier_adapter_sdk import (
    Adapter,
    JobContext,
    NetworkConnectError,
    NetworkTimeout,
    RawResponse,
    TrackingResult,
    TrackRequest,
)
from courier_adapter_sdk.http import check_status

from .parser import parse_tracking_page

DEFAULT_BASE_URL = "http://127.0.0.1:18290"


class DemoParcelAdapter(Adapter):
    key: ClassVar[str] = "demoparcel"
    version: ClassVar[str] = "0.1.1"

    def __init__(
        self, base_url: str | None = None, transport: httpx.AsyncBaseTransport | None = None
    ) -> None:
        self.base_url = (base_url or os.environ.get("DEMOPARCEL_BASE_URL") or DEFAULT_BASE_URL).rstrip("/")
        self._transport = transport

    async def fetch(self, tracking_number: str, ctx: JobContext) -> httpx.Response:
        client = ctx.http(transport=self._transport)
        try:
            response = await client.get(f"{self.base_url}/track", params={"number": tracking_number})
        except httpx.TimeoutException as error:
            raise NetworkTimeout("the courier did not answer in time") from error
        except httpx.ConnectError as error:
            raise NetworkConnectError("the courier could not be reached") from error
        check_status(response)
        return response

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        response = await self.fetch(request.tracking_number, ctx)
        ctx.keep_evidence(response)
        html = response.text
        events = parse_tracking_page(html, request.tracking_number)
        # The page is kept exactly as received, for debugging a parser that stops working.
        return TrackingResult(RawResponse(content_type="text/html", body=html), events)
