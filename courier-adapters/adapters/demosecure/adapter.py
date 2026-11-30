"""Demo Secure Logistics adapter: the tracking page of the business courier website.

The site publishes no API. Tracking needs a signed-in business account:
``GET /secure/track?number=...`` sends a visitor who is not signed in to ``/secure/login``.
The sign-in form posts ``email``, ``password`` and a one-time ``form_token`` (a hidden field
of the form) to ``/secure/login`` and answers with a session cookie. This adapter signs in
on every lookup and then asks for the tracking page.

Credential: the email and password of an account on the website. The stored secret must
have the fields ``email`` and ``password``. A refused sign-in (the form comes back with its
error message, or the site answers 401/403) is reported as ``AuthInvalid``.

This is automated use of a website (tracking method ``scrape``): it needs the courier's
permission, recorded in the Engine with ``admin set-scraping-authorized`` before any job is
dispatched.

PROVISIONAL and unconfirmed. The reading of the answer follows one recorded result page
(the scans of a delivered consignment, newest first, times in India Standard Time), the
site's "not found" page and its refused sign-in page. No one-time code or CAPTCHA was seen
on this site; a page with such a step is not a tracking page and is reported as schema
drift. Such a step is never guessed or solved by code.
"""

from __future__ import annotations

import os
import re
from typing import ClassVar

import httpx

from courier_adapter_sdk import (
    Adapter,
    AuthInvalid,
    JobContext,
    RawResponse,
    SchemaDrift,
    ShipmentNotFound,
    TrackingResult,
    TrackRequest,
)
from courier_adapter_sdk.http import check_status

from .parser import is_login_page, login_refused, login_token, parse_tracking_page

DEFAULT_BASE_URL = "http://127.0.0.1:18090"
_NUMBER = re.compile(r"^[A-Za-z0-9-]{3,40}$")


class DemoSecureAdapter(Adapter):
    key: ClassVar[str] = "demosecure"
    version: ClassVar[str] = "0.1.0"

    def __init__(
        self, base_url: str | None = None, transport: httpx.AsyncBaseTransport | None = None
    ) -> None:
        self.base_url = (base_url or os.environ.get("DEMOSECURE_BASE_URL") or DEFAULT_BASE_URL).rstrip("/")
        self._transport = transport

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        if not _NUMBER.match(request.tracking_number):
            raise ShipmentNotFound  # not a consignment number; the site is not asked
        secret = await ctx.credentials()
        client = ctx.http(transport=self._transport)

        form = await client.get(f"{self.base_url}/secure/login")
        check_status(form)
        token = login_token(form.text)
        signed_in = await client.post(
            f"{self.base_url}/secure/login",
            data={
                "form_token": token,
                "email": secret["email"],
                "password": secret["password"],
            },
            follow_redirects=False,
        )
        if signed_in.status_code in (401, 403):
            raise AuthInvalid("the site refused the stored login")
        if not signed_in.is_redirect:
            check_status(signed_in)
            if login_refused(signed_in.text):
                raise AuthInvalid("the site refused the stored login")

        response = await client.get(
            f"{self.base_url}/secure/track",
            params={"number": request.tracking_number},
            follow_redirects=False,
        )
        if response.status_code in (401, 403):
            raise AuthInvalid("the site did not accept the session of the stored login")
        if response.is_redirect:
            if "/secure/login" in response.headers.get("location", ""):
                raise AuthInvalid("the site did not accept the session of the stored login")
            raise SchemaDrift("the tracking page redirects somewhere unexpected")
        if response.status_code == 404:
            raise ShipmentNotFound
        check_status(response)
        ctx.keep_evidence(response)
        html = response.text
        if is_login_page(html):
            raise AuthInvalid("the site did not accept the session of the stored login")
        events = parse_tracking_page(html)
        # The page is kept exactly as received, for debugging a parser that stops working.
        return TrackingResult(RawResponse(content_type="text/html", body=html), events)
