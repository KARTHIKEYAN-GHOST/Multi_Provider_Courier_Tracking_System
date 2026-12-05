"""Scraping adapter for the Demo Secure Logistics website (a demo courier on this machine).

It contacts only the configured site (``DEMOSECURE_BASE_URL``, by default
http://127.0.0.1:18090). Scraping a real courier's website needs that courier's permission,
recorded in the Engine (``admin set-scraping-authorized``) before any job is dispatched.

Credential: the email and password of a business account on the website, stored with the
fields ``email`` and ``password``. The adapter signs in with them on every lookup: it reads
the sign-in form's hidden one-time ``form_token``, posts it with the email and password, and
fetches the tracking page with the session cookie the site answers with. A refused sign-in
(the form comes back with its error, or the site answers 401/403) is ``AuthInvalid``; a
session lost right after signing in is ``AuthExpired``.

PROVISIONAL: the reading of the answer is unconfirmed. It was written from one tracking page,
one "not found" page and one refused sign-in, each seen once, and no example answer was
supplied with the task.

No one-time code and no CAPTCHA was seen on this site. Should one appear, the adapter never
guesses or solves it; the page would not be recognized and is reported as schema drift, so
that the adapter is repaired to hand the question to a person as the demosite adapter does.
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


class DemoSecureAdapter(Adapter):
    key: ClassVar[str] = "demosecure"
    version: ClassVar[str] = "0.1.1"

    def __init__(
        self, base_url: str | None = None, transport: httpx.AsyncBaseTransport | None = None
    ) -> None:
        self.base_url = (base_url or os.environ.get("DEMOSECURE_BASE_URL") or DEFAULT_BASE_URL).rstrip("/")
        self._transport = transport

    async def _sign_in(self, client: httpx.AsyncClient, ctx: JobContext) -> None:
        secret = await ctx.credentials()
        form = await client.get(f"{self.base_url}/secure/login")
        check_status(form)
        token = login_form_token(form.text)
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
            raise AuthInvalid("the site refused the stored login")
        if answer.is_redirect:
            return  # signed in; the session cookie is kept by the client
        check_status(answer)
        if is_login_page(answer.text):
            raise AuthInvalid("the site refused the stored login")

    async def fetch(self, tracking_number: str, ctx: JobContext) -> httpx.Response:
        client = ctx.http(transport=self._transport)
        await self._sign_in(client, ctx)
        response = await client.get(f"{self.base_url}/secure/track", params={"number": tracking_number})
        if response.is_redirect and "/secure/login" in response.headers.get("location", ""):
            # Signed in a moment ago: the session was lost, the login was not refused (bug
            # fixes 9, as demovault and demolocker). AuthInvalid would mark the login refused.
            raise AuthExpired("the site did not keep the sign-in")
        check_status(response)
        return response

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        response = await self.fetch(request.tracking_number, ctx)
        ctx.keep_evidence(response)
        html = response.text
        if is_login_page(html):
            # The sign-in form instead of the tracking page, right after signing in: the
            # session was lost, as for the redirect above (bug fixes 9).
            raise AuthExpired("the site asked to sign in again")
        events = parse_tracking_page(html, request.tracking_number)
        # The page is kept exactly as received, for debugging a parser that stops working.
        return TrackingResult(RawResponse(content_type="text/html", body=html), events)

    async def resume(
        self, request: TrackRequest, ctx: JobContext, session: dict[str, Any], response: str | dict[str, str]
    ) -> TrackingResult:
        # This adapter never asks a person a question, so there is nothing to continue.
        raise SavedSessionLost("this adapter has no verification step to continue")
