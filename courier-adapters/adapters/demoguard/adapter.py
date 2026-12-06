"""Scraping adapter for Demo Guard Logistics (the courier's website, behind a sign-in).

Credential: the email and password of an account on the courier's website, stored with the
fields ``email`` and ``password``. The adapter signs in with them on every lookup: it reads
the sign-in form's hidden one-time ``form_token``, posts ``email``, ``password``,
``form_token`` and ``next``, keeps the session cookie the site answers with, and then asks
``/secure/track?number=<number>`` for the shipment.

PROVISIONAL: no tracking answer of this courier could be examined when this adapter was
written (no login was stored for it), so the reading of the answer is unconfirmed. The
history is read with ``adapters.tables.history_events`` (a table with a date and a status
column, times in IST); any other page is reported as schema drift for a repair.

A one-time code or CAPTCHA is never guessed or solved by this adapter. None was seen on
this site; the adapter asks no question of a person, so ``resume`` has nothing to continue.
"""

from __future__ import annotations

import os
from typing import Any, ClassVar

import httpx

from courier_adapter_sdk import (
    Adapter,
    AuthExpired,
    AuthInvalid,
    JobContext,
    RawResponse,
    SavedSessionLost,
    TrackingResult,
    TrackRequest,
)
from courier_adapter_sdk.http import check_status

from .parser import is_login_page, login_form_token, parse_tracking_page

DEFAULT_BASE_URL = "http://127.0.0.1:18090"
_LOGIN_PATH = "/secure/login"


def _redirects_to_login(response: httpx.Response) -> bool:
    """Whether the answer is a redirect to the sign-in form."""
    if not 300 <= response.status_code < 400:
        return False
    location = response.headers.get("location", "")
    return httpx.URL(location).path == _LOGIN_PATH


class DemoGuardAdapter(Adapter):
    key: ClassVar[str] = "demoguard"
    version: ClassVar[str] = "0.1.0"

    def __init__(
        self, base_url: str | None = None, transport: httpx.AsyncBaseTransport | None = None
    ) -> None:
        self.base_url = (base_url or os.environ.get("DEMOGUARD_BASE_URL") or DEFAULT_BASE_URL).rstrip("/")
        self._transport = transport

    async def _sign_in(self, client: httpx.AsyncClient, track_path: str, ctx: JobContext) -> None:
        secret = await ctx.credentials()
        email, password = secret["email"], secret["password"]
        form = await client.get(
            f"{self.base_url}{_LOGIN_PATH}", params={"next": track_path}, follow_redirects=True
        )
        check_status(form)
        token = login_form_token(form.text)
        signed_in = await client.post(
            f"{self.base_url}{_LOGIN_PATH}",
            data={"email": email, "password": password, "form_token": token, "next": track_path},
            follow_redirects=False,
        )
        if signed_in.status_code in (401, 403):
            raise AuthInvalid("the courier refused the stored login")
        if _redirects_to_login(signed_in):
            raise AuthInvalid("the courier refused the stored login")
        if 300 <= signed_in.status_code < 400:
            return  # signed in: the site sends the browser on to the tracking page
        check_status(signed_in)
        if is_login_page(signed_in.text):
            # The sign-in form came back: the stored login was not accepted.
            raise AuthInvalid("the courier refused the stored login")

    async def fetch(self, tracking_number: str, ctx: JobContext) -> httpx.Response:
        client = ctx.http(transport=self._transport)
        track_path = "/secure/track?" + str(httpx.QueryParams({"number": tracking_number}))
        await self._sign_in(client, track_path, ctx)
        response = await client.get(
            f"{self.base_url}/secure/track", params={"number": tracking_number}, follow_redirects=False
        )
        if _redirects_to_login(response):
            raise AuthExpired("the signed-in session ended before the tracking page")
        check_status(response)
        if is_login_page(response.text):
            raise AuthExpired("the signed-in session ended before the tracking page")
        return response

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        response = await self.fetch(request.tracking_number, ctx)
        ctx.keep_evidence(response)
        html = response.text
        events = parse_tracking_page(html)
        return TrackingResult(RawResponse(content_type="text/html", body=html), events)

    async def resume(
        self, request: TrackRequest, ctx: JobContext, session: dict[str, Any], response: str | dict[str, str]
    ) -> TrackingResult:
        # This adapter never asks a person anything, so there is no step to continue.
        raise SavedSessionLost("this adapter has no verification step to continue")
