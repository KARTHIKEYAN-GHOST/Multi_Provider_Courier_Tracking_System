"""Tracking adapter for Demo Freight, through the courier's tracking API.

It asks ``GET /api/v1/track?awb=<number>`` with the header ``X-Api-Key`` and reads the JSON
answer. The reading of the answer is PROVISIONAL and unconfirmed: it follows the courier's API
documentation and the one answer seen while the adapter was written.

Credential: the stored login must have the field ``api_key`` (the API key Demo Freight's
account manager sends). It is read on every lookup with ``await ctx.credentials()``.

Answers that are not about the shipment get their own exception: a refused key (401/403) is
``AuthInvalid``, an unknown number (404 ``{"error": "not_found"}``) is ``ShipmentNotFound``,
and other failures are classified by the SDK's ``check_status``.
"""

from __future__ import annotations

import json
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

from .parser import parse_tracking_answer

DEFAULT_BASE_URL = "http://demo-site:8090"


def _error_code(response: httpx.Response) -> str | None:
    try:
        data = json.loads(response.text)
    except ValueError:
        return None
    if isinstance(data, dict):
        error = data.get("error")
        if isinstance(error, str):
            return error
    return None


class DemoFreightAdapter(Adapter):
    key: ClassVar[str] = "demofreight"
    version: ClassVar[str] = "0.1.1"

    def __init__(
        self, base_url: str | None = None, transport: httpx.AsyncBaseTransport | None = None
    ) -> None:
        self.base_url = (base_url or os.environ.get("DEMOFREIGHT_BASE_URL") or DEFAULT_BASE_URL).rstrip("/")
        self._transport = transport

    async def fetch(self, tracking_number: str, ctx: JobContext) -> httpx.Response:
        secret = await ctx.credentials()
        client = ctx.http(transport=self._transport)
        response = await client.get(
            f"{self.base_url}/api/v1/track",
            params={"awb": tracking_number},
            headers={"X-Api-Key": secret["api_key"], "Accept": "application/json"},
        )
        if response.status_code in (401, 403):
            raise AuthInvalid("Demo Freight refused the stored API key")
        return response

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        response = await self.fetch(request.tracking_number, ctx)
        # Kept first: a "not found" travels with the answer that said so, so that a misread
        # one can be repaired against it (bug fixes 9, as demotrans).
        ctx.keep_evidence(response)
        if response.status_code == 404 and _error_code(response) == "not_found":
            raise ShipmentNotFound
        check_status(response)
        body = response.text
        events = parse_tracking_answer(body, request.tracking_number)
        # The answer is kept exactly as received, for debugging a parser that stops working.
        return TrackingResult(RawResponse(content_type="application/json", body=body), events)
