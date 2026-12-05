"""API adapter for the courier Demo Trans.

Demo Trans has a tracking API (documented at ``/api/docs``):
``GET /api/v1/track?awb=<number>`` with the header ``X-Api-Key``. The answer is JSON with
the events newest first, times in ISO 8601 with an offset. An unknown number is answered
with 404 ``{"error": "not_found"}``; a missing or wrong key with 401
``{"error": "invalid_key"}``.

Credential: the stored login must have the field ``api_key`` (the API key Demo Trans sent
for our account). It is read on every lookup and sent in the ``X-Api-Key`` header.

PROVISIONAL: the reading of the answer is unconfirmed; it follows the API documentation
and a single recorded answer.

The API asks no one-time code and shows no CAPTCHA. Should it ever do so, the adapter
must hand the question to a person (``otp_required`` / ``captcha_required``) as the
demosite adapter does, never answer it itself.
"""

from __future__ import annotations

import os
from typing import ClassVar

import httpx

from courier_adapter_sdk import (
    Adapter,
    AuthInvalid,
    JobContext,
    RawResponse,
    ShipmentNotFound,
    TrackingResult,
    TrackRequest,
)
from courier_adapter_sdk.http import check_status

from .parser import is_not_found, parse_tracking_answer

DEFAULT_BASE_URL = "http://demo-site:8090"


class DemoTransAdapter(Adapter):
    key: ClassVar[str] = "demotrans"
    version: ClassVar[str] = "0.1.1"

    def __init__(
        self, base_url: str | None = None, transport: httpx.AsyncBaseTransport | None = None
    ) -> None:
        self.base_url = (base_url or os.environ.get("DEMOTRANS_BASE_URL") or DEFAULT_BASE_URL).rstrip("/")
        self._transport = transport

    async def fetch(self, tracking_number: str, ctx: JobContext) -> httpx.Response:
        secret = await ctx.credentials()
        api_key = secret["api_key"]
        client = ctx.http(transport=self._transport)
        response = await client.get(
            f"{self.base_url}/api/v1/track",
            params={"awb": tracking_number},
            headers={"X-Api-Key": api_key, "Accept": "application/json"},
        )
        if response.status_code in (401, 403):
            raise AuthInvalid("Demo Trans refused the stored API key")
        return response

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        response = await self.fetch(request.tracking_number, ctx)
        ctx.keep_evidence(response)
        if response.status_code == 404 and is_not_found(response.text):
            raise ShipmentNotFound
        check_status(response)
        body = response.text
        events = parse_tracking_answer(body, request.tracking_number)
        # The answer is kept exactly as received, for debugging a parser that stops working.
        return TrackingResult(RawResponse(content_type="application/json", body=body), events)
