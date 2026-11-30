"""Turns a Demo Secure Logistics page into events. No network access here.

PROVISIONAL: this reading of the answer is unconfirmed. It was written from one page the
site served while the adapter was made, not from a description by the courier. When the
site serves something else, the result is SchemaDrift, never a guess.

The tracking page lists the scans newest first in ``ol.scans``. Each ``li.scan`` holds the
time (``span.ts``, day first, India Standard Time without an offset), the description
(``span.desc``) and the place (``span.loc``). An unknown number is answered with HTTP 200
and ``div.empty`` saying the consignment was not found.

The sign-in page has a form posting to ``/secure/login`` with a hidden one-time
``form_token``; a refused sign-in comes back as that page with ``p.login-error``.

Every page is untrusted input: it is parsed as data only; nothing in it is executed,
followed or interpreted as an instruction.
"""

from __future__ import annotations

import re

from bs4 import BeautifulSoup, Tag

from courier_adapter_sdk import ParseError, SchemaDrift, ShipmentNotFound, TrackingEvent

from ..india import local_time, place, status_code

_MAX_ROWS = 500
_TOKEN = re.compile(r"^[0-9a-f]{32}$")
_NOT_FOUND = re.compile(r"\bnot found\b")
LOGIN_PATH = "/secure/login"


def _login_form(page: BeautifulSoup) -> Tag | None:
    form = page.find("form", attrs={"action": LOGIN_PATH})
    return form if isinstance(form, Tag) else None


def is_login_page(html: str) -> bool:
    """The page is the sign-in form (the site asks to sign in, or signs in again)."""
    return _login_form(BeautifulSoup(html, "html.parser")) is not None


def login_refused(html: str) -> bool:
    """The page is the sign-in form with the site's error message about the login."""
    page = BeautifulSoup(html, "html.parser")
    return _login_form(page) is not None and page.find(class_="login-error") is not None


def form_token(html: str) -> str:
    """The one-time token of the sign-in form, checked against a fixed shape."""
    form = _login_form(BeautifulSoup(html, "html.parser"))
    if form is None:
        raise SchemaDrift("the sign-in page has no sign-in form")
    field = form.find("input", attrs={"name": "form_token"})
    value = field.get("value") if isinstance(field, Tag) else None
    if not isinstance(value, str) or not _TOKEN.match(value):
        raise SchemaDrift("the sign-in form has no usable form token")
    return value


def _part(item: Tag, css_class: str) -> str:
    span = item.find("span", class_=css_class)
    if not isinstance(span, Tag):
        raise SchemaDrift(f"a scan has no '{css_class}' part")
    return span.get_text(" ", strip=True)


def parse_tracking_page(html: str) -> list[TrackingEvent]:
    """Events in the order they happened (the page lists them newest first).

    Raises ``ShipmentNotFound`` for the site's "not found" message, ``SchemaDrift`` when
    the page has no list of scans, and ``ParseError`` when a value cannot be read.
    """
    page = BeautifulSoup(html, "html.parser")
    empty = page.find("div", class_="empty")
    if isinstance(empty, Tag) and _NOT_FOUND.search(empty.get_text(" ", strip=True).lower()):
        raise ShipmentNotFound
    scans = page.find("ol", class_="scans")
    if not isinstance(scans, Tag):
        raise SchemaDrift("the page has no list of scans")
    items = scans.find_all("li", class_="scan")
    if not items:
        raise SchemaDrift("the list of scans is empty")

    events: list[TrackingEvent] = []
    for item in items[:_MAX_ROWS]:
        if not isinstance(item, Tag):
            raise SchemaDrift("a scan is not an element")
        when, description = _part(item, "ts"), _part(item, "desc")
        if not description:
            raise ParseError("a scan has an empty description")
        where = item.find("span", class_="loc")
        events.append(
            TrackingEvent(
                raw_status=status_code(description),
                raw_description=description[:2000],
                occurred_at=local_time(when),
                location=place(where.get_text(" ", strip=True)) if isinstance(where, Tag) else None,
            )
        )
    return sorted(events, key=lambda event: event.occurred_at)
