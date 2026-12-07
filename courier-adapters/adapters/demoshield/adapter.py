"""Scraping adapter for Demo Shield Logistics (the courier website on this machine).

How it tracks: one GET of ``/track?number=<number>`` on the courier's website, then the
history table of that page is read (see ``parser``).

Credential: the task says a login (fields ``email`` and ``password``) is stored for this
courier and should be used on every lookup. When the site was examined, no sign-in existed:
``/login`` and the per-account sign-in path given in the courier's description both answered
404, and ``/track`` answered with the tracking page without any login. So this adapter does
not sign in and does not read the credential; there is no sign-in form whose refusal it
could report as AuthInvalid. If the site later starts asking for a sign-in, its answer will
not have the history table and is reported as SchemaDrift, so the adapter gets repaired.

PROVISIONAL: no answer of a signed-in session was ever seen. The reading of the answer is
built from the public tracking page only and is unconfirmed for a signed-in account.

The adapter never guesses or solves a one-time code or CAPTCHA; none was seen on this site.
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

    async def resume(
        self, request: TrackRequest, ctx: JobContext, session: dict[str, Any], response: str | dict[str, str]
    ) -> TrackingResult:
        # This adapter never asks a person anything, so there is nothing to continue.
        raise SavedSessionLost("this adapter has no verification step to continue")
