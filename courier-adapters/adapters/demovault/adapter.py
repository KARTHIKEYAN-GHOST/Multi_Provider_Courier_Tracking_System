"""Scraping adapter for Demo Vault Logistics (the courier's signed-in website).

Every lookup signs in with the stored login, then reads the consignment page. The
credential must have the fields ``email`` and ``password`` of a business account on the
website. The sign-in form also carries a hidden one-time ``form_token``, read from the
sign-in page just before signing in.

PROVISIONAL: the reading of the answer is unconfirmed. It was written from one result page
and one "not found" page seen while the adapter was written.

It contacts only the configured site. A refused login is reported as ``AuthInvalid``.
"""

from __future__ import annotations

import os
from typing import ClassVar

import httpx

from courier_adapter_sdk import (
    Adapter,
    AuthExpired,
    AuthInvalid,
    JobContext,
    RawResponse,
    TrackingResult,
    TrackRequest,
)
from courier_adapter_sdk.http import check_status

from .parser import check_login_answer, form_token, is_login_page, parse_tracking_page

DEFAULT_BASE_URL = "http://127.0.0.1:18290"


class DemoVaultAdapter(Adapter):
    key: ClassVar[str] = "demovault"
    version: ClassVar[str] = "0.1.1"

    def __init__(
        self, base_url: str | None = None, transport: httpx.AsyncBaseTransport | None = None
    ) -> None:
        self.base_url = (base_url or os.environ.get("DEMOVAULT_BASE_URL") or DEFAULT_BASE_URL).rstrip("/")
        self._transport = transport

    async def _sign_in(self, client: httpx.AsyncClient, tracking_number: str, ctx: JobContext) -> None:
        secret = await ctx.credentials()
        next_path = f"/secure/track?number={tracking_number}"
        login_page = await client.get(f"{self.base_url}/secure/login", params={"next": next_path})
        check_status(login_page)
        token = form_token(login_page.text)
        answer = await client.post(
            f"{self.base_url}/secure/login",
            data={
                "form_token": token,
                "next": next_path,
                "email": secret["email"],
                "password": secret["password"],
            },
        )
        if answer.status_code in (401, 403):
            raise AuthInvalid("Demo Vault Logistics refused the stored login")
        if answer.status_code in (301, 302, 303, 307, 308):
            return
        check_status(answer)
        check_login_answer(answer.text)
        if is_login_page(answer.text):
            # The form came back without a recognizable error: still not signed in.
            raise AuthInvalid("Demo Vault Logistics did not accept the stored login")

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        client = ctx.http(transport=self._transport)
        await self._sign_in(client, request.tracking_number, ctx)
        response = await client.get(
            f"{self.base_url}/secure/track", params={"number": request.tracking_number}
        )
        if response.status_code in (301, 302, 303, 307, 308):
            raise AuthExpired("the signed-in session ended")
        check_status(response)
        ctx.keep_evidence(response)
        html = response.text
        if is_login_page(html):
            raise AuthExpired("the signed-in session ended")
        events = parse_tracking_page(html, request.tracking_number)
        return TrackingResult(RawResponse(content_type="text/html", body=html), events)
