"""Demo Express adapter: the tracking page of the project's demo courier site (port 18090).

The site publishes no API. ``GET /track?number=...`` answers with an HTML page that lists the
shipment's scans in a table.

This is automated use of a website (tracking method ``scrape``): it needs the courier's
permission, recorded in the Engine with ``admin set-scraping-authorized`` before any job is
dispatched.

PROVISIONAL and unconfirmed. The reading of the answer has not been confirmed. A result page
is read with the general history-table reader in ``adapters/tables.py``. One result page and
one "not found" page were saved as fixtures. The verification page was not examined.

Some numbers (those starting with DEMO-OTP or DEMO-CAPTCHA) sit behind a verification step:
a code texted to the consignee, or a CAPTCHA. The adapter never guesses or solves either. It
stops, hands the question to a person through the Engine, and continues with their answer
in ``resume``.
"""

from __future__ import annotations

import os
import re
from typing import Any, ClassVar

import httpx

from courier_adapter_sdk import (
    Adapter,
    JobContext,
    NeedsHuman,
    RawResponse,
    SavedSessionLost,
    SchemaDrift,
    ShipmentNotFound,
    TrackingResult,
    TrackRequest,
    captcha_required,
    otp_required,
)
from courier_adapter_sdk.contracts import IMAGE_TYPES, MAX_IMAGE_BYTES
from courier_adapter_sdk.http import check_status

from ..tables import history_events
from .parser import Verification, find_verification

DEFAULT_BASE_URL = "http://127.0.0.1:18090"
_NUMBER = re.compile(r"^[A-Za-z0-9/-]{3,30}$")
#: The site's verification step stays open for about this long (as on the demo site).
VERIFICATION_LIFETIME_S = 600


class DemoExpressAdapter(Adapter):
    key: ClassVar[str] = "demoexpress"
    version: ClassVar[str] = "0.1.0"

    def __init__(
        self, base_url: str | None = None, transport: httpx.AsyncBaseTransport | None = None
    ) -> None:
        self.base_url = (base_url or os.environ.get("DEMOEXPRESS_BASE_URL") or DEFAULT_BASE_URL).rstrip("/")
        self._transport = transport

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        if not _NUMBER.match(request.tracking_number):
            raise ShipmentNotFound  # not a consignment number; the site is not asked
        client = ctx.http(transport=self._transport)
        response = await client.get(f"{self.base_url}/track", params={"number": request.tracking_number})
        if response.status_code == 404:
            raise ShipmentNotFound
        check_status(response)
        ctx.keep_evidence(response)
        return await self._answer(response.text, ctx)

    async def resume(
        self, request: TrackRequest, ctx: JobContext, session: dict[str, Any], response: str
    ) -> TrackingResult:
        token = session.get("token")
        if not isinstance(token, str):
            raise SavedSessionLost("the saved session has no verification token")
        client = ctx.http(transport=self._transport)
        page = await client.post(f"{self.base_url}/verify", data={"token": token, "answer": response})
        if page.status_code == 400:
            # The site no longer knows the verification step (it expired there).
            raise SavedSessionLost("the site's verification step has expired")
        check_status(page)
        ctx.keep_evidence(page)
        return await self._answer(page.text, ctx)

    async def _answer(self, html: str, ctx: JobContext) -> TrackingResult:
        """A tracking page becomes a result; a verification page becomes a question."""
        verification = find_verification(html)
        if verification is not None:
            raise await self._challenge(verification, ctx)
        events = history_events(html)
        # The page is kept exactly as received, for debugging a parser that stops working.
        return TrackingResult(RawResponse(content_type="text/html", body=html), events)

    async def _challenge(self, verification: Verification, ctx: JobContext) -> NeedsHuman:
        # The prompts are this adapter's own words; nothing the page says is passed on.
        again = "The previous answer was not accepted. " if verification.retry else ""
        session = {"token": verification.token}
        if verification.kind == "otp":
            return otp_required(
                again + "Demo Express sent a 6-digit code to the phone registered for this "
                "shipment. Enter that code.",
                session,
                digits=6,
                expires_in_s=VERIFICATION_LIFETIME_S,
            )
        # The picture's address is built from the checked token, not taken from the page.
        client = ctx.http(transport=self._transport)
        picture = await client.get(f"{self.base_url}/captcha/{verification.token}.png")
        check_status(picture)
        content_type = picture.headers.get("content-type", "").split(";")[0].strip().lower()
        if content_type not in IMAGE_TYPES or not 0 < len(picture.content) <= MAX_IMAGE_BYTES:
            raise SchemaDrift("the verification picture is not a usable image")
        return captcha_required(
            again + "Type the 5 digits shown in the picture.",
            session,
            image=picture.content,
            content_type=content_type,
            min_length=5,
            max_length=5,
            charset="digits",
            expires_in_s=VERIFICATION_LIFETIME_S,
        )
