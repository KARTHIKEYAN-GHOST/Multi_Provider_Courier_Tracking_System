"""Scraping adapter for the Demo Locker Logistics website (business accounts only).

Credential: the email and password of an account on the website, stored with the fields
``email`` and ``password``. The adapter signs in with them on every lookup: it reads the
sign-in form's hidden one-time ``form_token``, posts it with the email and password, and
then opens the tracking page with the session cookie the site answers with.

PROVISIONAL: the reading of the tracking page is unconfirmed. No example answer came with
the task; the parser was written from one page seen while building the adapter.

A sign-in form that comes back with its error message (or a sign-in answered 401/403) is a
refused login (``AuthInvalid``). The site asked for no one-time code or CAPTCHA while the
adapter was written; such a step is never guessed or solved by code.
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

from .parser import is_login_page, login_form_token, login_refused, parse_tracking_page

DEFAULT_BASE_URL = "http://demo-site:8090"


class DemoLockerAdapter(Adapter):
    key: ClassVar[str] = "demolocker"
    version: ClassVar[str] = "0.1.0"

    def __init__(
        self, base_url: str | None = None, transport: httpx.AsyncBaseTransport | None = None
    ) -> None:
        self.base_url = (base_url or os.environ.get("DEMOLOCKER_BASE_URL") or DEFAULT_BASE_URL).rstrip("/")
        self._transport = transport

    async def _sign_in(self, client: httpx.AsyncClient, ctx: JobContext) -> None:
        form = await client.get(f"{self.base_url}/secure/login")
        check_status(form)
        token = login_form_token(form.text)
        secret = await ctx.credentials()
        answer = await client.post(
            f"{self.base_url}/secure/login",
            data={
                "form_token": token,
                "next": "/secure/track",
                "email": secret["email"],
                "password": secret["password"],
            },
        )
        if answer.status_code in (401, 403):
            raise AuthInvalid("the courier refused the stored login")
        if 300 <= answer.status_code < 400:
            return  # signed in: the site sends the browser on with a session cookie
        check_status(answer)
        if login_refused(answer.text):
            raise AuthInvalid("the courier refused the stored login")

    async def fetch(self, tracking_number: str, ctx: JobContext) -> httpx.Response:
        client = ctx.http(transport=self._transport)
        await self._sign_in(client, ctx)
        response = await client.get(f"{self.base_url}/secure/track", params={"number": tracking_number})
        if 300 <= response.status_code < 400:
            raise AuthExpired("the signed-in session ended before the tracking page was read")
        check_status(response)
        return response

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        response = await self.fetch(request.tracking_number, ctx)
        ctx.keep_evidence(response)
        html = response.text
        if is_login_page(html):
            raise AuthExpired("the site asked to sign in again")
        events = parse_tracking_page(html, request.tracking_number)
        return TrackingResult(RawResponse(content_type="text/html", body=html), events)
