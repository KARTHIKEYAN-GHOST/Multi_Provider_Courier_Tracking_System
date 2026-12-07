"""Scraping adapter for Demo Shield Logistics (the courier website on this machine).

How it tracks: one GET of the courier's public tracking page, ``/track?number=<number>``,
read with the parser in ``parser.py``. This was checked on the site: the page answers
without a sign-in, and the site has no sign-in page (``/login`` is "Page not found"). The
description given for this courier said tracking needs a sign-in at an address with the
account's email in its path. No such sign-in exists, so no stored login is read or sent, and
the email is never put into an address.

Credential: none is used. The courier's API (``/api/v1/track`` with an ``X-Api-Key`` header)
would need an API key, and the stored login (email, password) is no such key.

PROVISIONAL: no signed-in answer of this courier was ever seen, because the site offers no
sign-in. The reading of the answer is based only on the public tracking page and is
unconfirmed for any other answer the courier may give.

A one-time code or CAPTCHA was not seen on this site. If one appears, the page is not read
as a tracking page: it is reported as schema drift so that the adapter is repaired to hand
the question to a person, as the demosite adapter does. Nothing is ever guessed or solved.
"""

from __future__ import annotations

import os
from typing import ClassVar

import httpx

from courier_adapter_sdk import Adapter, JobContext, RawResponse, TrackingResult, TrackRequest
from courier_adapter_sdk.http import check_status

from .parser import parse_tracking_page

DEFAULT_BASE_URL = "http://127.0.0.1:18090"


class DemoShieldAdapter(Adapter):
    key: ClassVar[str] = "demoshield"
    version: ClassVar[str] = "0.1.0"

    def __init__(
        self, base_url: str | None = None, transport: httpx.AsyncBaseTransport | None = None
    ) -> None:
        self.base_url = (base_url or os.environ.get("DEMOSHIELD_BASE_URL") or DEFAULT_BASE_URL).rstrip("/")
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
