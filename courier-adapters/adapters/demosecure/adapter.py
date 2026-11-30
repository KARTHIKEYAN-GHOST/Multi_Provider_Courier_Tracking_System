"""Scraping adapter for the Demo Secure Logistics website (business accounts only).

The tracking page is behind a sign-in. On every lookup the adapter signs in afresh with the
stored login, then fetches the consignment's tracking page with the session cookie the site
gives. It contacts only the configured site.

Credential: the email and password of a business account on the website, stored as the
fields ``email`` and ``password``.

PROVISIONAL: the reading of the tracking answer is unconfirmed. It was written from pages the
site served while the adapter was made, not from a description of the site by the courier.

A refused login (the sign-in form comes back with its error message, or the sign-in answers
401/403) is AuthInvalid: the adapter is fine, the stored login is not. The site showed no
one-time code and no CAPTCHA while the adapter was written, so this version has no
verification step and no ``resume``. Should the site start asking for one, the page is not a
tracking page and the lookup ends in SchemaDrift, so that the adapter is extended to hand the
question to a person (as the demo-site adapter does). Such a question is never answered by code.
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
    SchemaDrift,
    TrackingResult,
    TrackRequest,
)
from courier_adapter_sdk.http import check_status

from .parser import LOGIN_PATH, form_token, is_login_page, login_refused, parse_tracking_page

DEFAULT_BASE_URL = "http://127.0.0.1:18190"
TRACK_PATH = "/secure/track"


class DemoSecureAdapter(Adapter):
    key: ClassVar[str] = "demosecure"
    version: ClassVar[str] = "0.1.0"

    def __init__(
        self, base_url: str | None = None, transport: httpx.AsyncBaseTransport | None = None
    ) -> None:
        self.base_url = (base_url or os.environ.get("DEMOSECURE_BASE_URL") or DEFAULT_BASE_URL).rstrip("/")
        self._transport = transport

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        secret = await ctx.credentials()
        client = ctx.http(transport=self._transport)
        number = request.tracking_number
        # The page to come back to after signing in, as the site's own form says it.
        next_path = str(httpx.URL(TRACK_PATH, params={"number": number}))

        signin_page = await client.get(f"{self.base_url}{LOGIN_PATH}", params={"next": next_path})
        check_status(signin_page)
        token = form_token(signin_page.text)

        signed_in = await client.post(
            f"{self.base_url}{LOGIN_PATH}",
            data={
                "form_token": token,
                "next": next_path,
                "email": secret["email"],
                "password": secret["password"],
            },
        )
        if signed_in.status_code in (401, 403):
            raise AuthInvalid("the site refused the stored login")
        if 300 <= signed_in.status_code < 400:
            # Signed in; the redirect's address is not followed, the adapter builds its own.
            response = await self._fetch_track(client, number)
        elif signed_in.history:
            # The client followed the site's redirect: this is already the tracking answer.
            check_status(signed_in)
            response = signed_in
        else:
            # No redirect: the sign-in form came back.
            check_status(signed_in)
            if login_refused(signed_in.text):
                raise AuthInvalid("the site refused the stored login")
            raise SchemaDrift("the sign-in did not lead on to the tracking page")

        ctx.keep_evidence(response)
        html = response.text
        if is_login_page(html):
            raise SchemaDrift("the site asked to sign in again right after signing in")
        events = parse_tracking_page(html)
        # The page is kept exactly as received, for debugging a parser that stops working.
        return TrackingResult(RawResponse(content_type="text/html", body=html), events)

    async def _fetch_track(self, client: httpx.AsyncClient, number: str) -> httpx.Response:
        response = await client.get(f"{self.base_url}{TRACK_PATH}", params={"number": number})
        if 300 <= response.status_code < 400:
            raise SchemaDrift("the tracking page redirected elsewhere after signing in")
        check_status(response)
        return response
