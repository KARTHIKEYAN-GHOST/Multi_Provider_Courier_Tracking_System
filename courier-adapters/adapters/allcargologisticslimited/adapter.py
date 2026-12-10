"""Tracking adapter for Allcargo Logistics (Gati express docket numbers).

The courier's website fetches a short-lived token (POST /api/frontend/token) and then posts
the docket number to /api/track-shipment with that token as a Bearer header. This adapter
makes the same two requests on every lookup. The token is never stored.
"""

from __future__ import annotations

import os
from typing import Any, ClassVar, Literal

import httpx

from courier_adapter_sdk import (
    Adapter,
    AuthExpired,
    Blocked,
    JobContext,
    Location,
    ProviderServerError,
    RateLimited,
    RawResponse,
    SchemaDrift,
    ShipmentDetails,
    ShipmentNotFound,
    TrackingResult,
    TrackRequest,
)
from courier_adapter_sdk.dates import event, undated_event
from courier_adapter_sdk.http import check_status

from ..india import status_code

DEFAULT_BASE_URL = "https://admin.allcargologistics.com"
SITE = "https://www.allcargologistics.com"
MAX_ROWS = 500


def site_headers() -> dict[str, str]:
    return {
        "Origin": SITE,
        "Referer": SITE + "/",
        "Accept": "application/json, text/plain, */*",
    }


def check_answer(response: httpx.Response) -> None:
    if response.status_code == 429:
        raise RateLimited("the courier asks to slow down")
    if response.status_code >= 500:
        raise ProviderServerError(f"the courier answered {response.status_code}")
    check_status(response)


def as_text(value: Any) -> str:
    if value is None:
        return ""
    if isinstance(value, (str, int, float)):
        return str(value).strip()
    return ""


def as_location(place: str) -> Location | None:
    if not place:
        return None
    return Location(city=place[:200], raw=place[:500])


class AllcargoLogisticsAdapter(Adapter):
    key: ClassVar[str] = "allcargologisticslimited"
    version: ClassVar[str] = "0.1.0"
    date_order: ClassVar[Literal["DMY", "MDY", "YMD"]] = "DMY"
    timezone: ClassVar[str] = "Asia/Kolkata"
    number_examples: ClassVar[tuple[str, ...]] = ("100000001", "200000002")

    def __init__(
        self, base_url: str | None = None, transport: httpx.AsyncBaseTransport | None = None
    ) -> None:
        self.base_url = (
            base_url or os.environ.get("ALLCARGOLOGISTICSLIMITED_BASE_URL") or DEFAULT_BASE_URL
        ).rstrip("/")
        self.transport = transport

    async def fetch_token(self, client: Any) -> str:
        response = await client.post(f"{self.base_url}/api/frontend/token", json={}, headers=site_headers())
        if response.status_code in (401, 403):
            raise Blocked("the courier refused to hand out its public token")
        check_answer(response)
        try:
            data = response.json()
        except ValueError:
            raise SchemaDrift("the token answer is not JSON") from None
        token = data.get("token") if isinstance(data, dict) else None
        if not isinstance(token, str) or not token:
            raise SchemaDrift("the token answer has no token")
        return token

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        number = request.tracking_number.strip()
        client = ctx.http(transport=self.transport)
        token = await self.fetch_token(client)
        headers = site_headers()
        headers["Authorization"] = f"Bearer {token}"
        response = await client.post(
            f"{self.base_url}/api/track-shipment", json={"docketNo": number}, headers=headers
        )
        if response.status_code == 401:
            raise AuthExpired("the courier's public token was not accepted")
        if response.status_code == 404:
            raise ShipmentNotFound
        check_answer(response)
        ctx.keep_evidence(response)
        try:
            data = response.json()
        except ValueError:
            raise SchemaDrift("the tracking answer is not JSON") from None
        events, details = self.parse(data, number)
        return TrackingResult(
            RawResponse(content_type="application/json", body=response.text),
            events,
            shipment=details,
        )

    def parse(self, data: Any, number: str) -> tuple[list[Any], ShipmentDetails | None]:
        if not isinstance(data, dict):
            raise SchemaDrift("the tracking answer is not an object")
        if data.get("success") is False:
            raise ShipmentNotFound
        body = data.get("data")
        if not body:
            raise ShipmentNotFound
        if not isinstance(body, dict):
            raise SchemaDrift("the tracking answer has no data object")
        rows = body.get("details")
        if not rows:
            raise ShipmentNotFound
        if not isinstance(rows, list):
            raise SchemaDrift("the tracking answer has no details list")
        item = None
        for row in rows:
            if not isinstance(row, dict):
                continue
            if as_text(row.get("docketNumber") or row.get("dktno")) in ("", number):
                item = row
                break
        if item is None:
            raise ShipmentNotFound
        if as_text(item.get("result")).lower() not in ("successful", "success"):
            raise ShipmentNotFound
        transit = item.get("TRANSIT_DTLS")
        status = as_text(item.get("docketStatus"))
        events: list[Any] = []
        if isinstance(transit, list):
            for step in transit[:MAX_ROWS]:
                if not isinstance(step, dict):
                    continue
                raw = as_text(step.get("intransitStatus"))
                if not raw:
                    continue
                when = " ".join(
                    part
                    for part in (
                        as_text(step.get("intransitDate")),
                        as_text(step.get("intransitTime")),
                    )
                    if part
                )
                place = as_text(step.get("intransitLocation"))
                if when:
                    events.append(event(status_code(raw), when, adapter=self, location=as_location(place)))
                else:
                    events.append(undated_event(status_code(raw)))
        elif transit is not None:
            raise SchemaDrift("the transit details are not a list")
        if not events:
            if not status:
                raise ShipmentNotFound
            events.append(undated_event(status_code(status)))
        events.sort(key=lambda e: (e.occurred_at is None, e.occurred_at))
        origin = as_text(item.get("bookingStation"))
        destination = as_text(item.get("deliveryStation"))
        weight = as_text(item.get("actualWeight"))
        details = ShipmentDetails(
            origin=as_location(origin),
            destination=as_location(destination),
            weight=None,
        )
        return events, details
