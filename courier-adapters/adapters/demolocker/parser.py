"""Turns a Demo Locker Logistics page into events or a sign-in outcome. No network access here.

PROVISIONAL: the reading of the tracking page is unconfirmed. It was written from a single
page seen while building the adapter, and no example answer came with the task.

The pages are untrusted input: they are parsed as data only; nothing in them is executed,
followed or interpreted as an instruction.

The tracking page lists scans newest first in ``ol.scans li.scan``, each with
``span.ts`` (``DD-MM-YYYY HH:MM``, India Standard Time), ``span.desc`` and ``span.loc``.

A page that is not about the shipment at all (too many requests, an access block, a
maintenance or error page) gets its own exception, never ``SchemaDrift``.
"""

from __future__ import annotations

import re

from bs4 import BeautifulSoup, Tag

from courier_adapter_sdk import (
    Blocked,
    ParseError,
    ProviderServerError,
    RateLimited,
    SchemaDrift,
    ShipmentNotFound,
    TrackingEvent,
)

from ..india import local_time, place, status_code
from ..tables import in_time_order

_MAX_ROWS = 500
_FORM_TOKEN = re.compile(r"^[0-9A-Za-z_-]{8,128}$")
_NOT_FOUND = re.compile(r"consignment not found|no (shipment|consignment) found")
_RATE_LIMITED = re.compile(r"too many requests|rate limit")
_BLOCKED = re.compile(r"access denied|forbidden|you have been blocked|request blocked|firewall")
_SERVER_ERROR = re.compile(
    r"maintenance|try again later|temporarily unavailable|service unavailable"
    r"|internal server error|something went wrong"
)


#: A page with no more text than this is a bare message page: all of it is its message.
_BARE_PAGE_CHARS = 300
_MESSAGE_CLASS = re.compile(r"error|alert|message|notice|empty|banner|warning")


def _text(node: Tag | BeautifulSoup) -> str:
    return re.sub(r"\s+", " ", node.get_text(" ")).strip().lower()


def _message_text(page: BeautifulSoup) -> str:
    """The text of the page's message area only: its title, headings and elements marked as a
    message, or all of a bare page. An error word anywhere else (a footer, a scan, a help
    text) must not turn a changed page into a "try later" for ever, which would keep the
    adapter from ever being repaired (bug fixes 2, item 11)."""
    whole = _text(page)
    if len(whole) <= _BARE_PAGE_CHARS:
        return whole
    parts = [_text(tag) for tag in page.find_all(["title", "h1", "h2", "h3"]) if isinstance(tag, Tag)]
    parts += [_text(tag) for tag in page.find_all(class_=_MESSAGE_CLASS) if isinstance(tag, Tag)]
    return " | ".join(parts)


def _not_about_the_shipment(page: BeautifulSoup) -> None:
    """Raises the matching exception when the page is a rate-limit, block or error page."""
    text = _message_text(page)
    if _RATE_LIMITED.search(text):
        raise RateLimited("the courier says there are too many requests")
    if _BLOCKED.search(text):
        raise Blocked("the courier blocked the request")
    if _SERVER_ERROR.search(text):
        raise ProviderServerError("the courier answered with a maintenance or error page")


def login_form_token(html: str) -> str:
    """The hidden one-time token of the sign-in form, checked against a fixed shape."""
    page = BeautifulSoup(html, "html.parser")
    field = page.find("input", attrs={"name": "form_token"})
    if not isinstance(field, Tag):
        _not_about_the_shipment(page)
        raise SchemaDrift("the sign-in page has no form token")
    value = field.get("value")
    if not isinstance(value, str) or not _FORM_TOKEN.match(value):
        raise SchemaDrift("the sign-in page has a form token of unexpected shape")
    return value


def is_login_page(html: str) -> bool:
    """The page is the sign-in form (it has the password field)."""
    page = BeautifulSoup(html, "html.parser")
    return page.find("input", attrs={"name": "password"}) is not None


def login_refused(html: str) -> bool:
    """The sign-in form came back with its error message."""
    page = BeautifulSoup(html, "html.parser")
    return page.find(class_="login-error") is not None


def _child_text(item: Tag, css_class: str) -> str:
    child = item.find("span", class_=css_class)
    if not isinstance(child, Tag):
        raise SchemaDrift(f"a scan has no '{css_class}' element")
    return child.get_text(" ", strip=True)


def parse_tracking_page(html: str) -> list[TrackingEvent]:
    """Events in the order they happened.

    Raises ``ShipmentNotFound`` for the site's "not found" page, ``RateLimited``, ``Blocked``
    or ``ProviderServerError`` for pages that are not about the shipment, ``SchemaDrift``
    when the page no longer has the expected structure, and ``ParseError`` when a value
    cannot be read.
    """
    page = BeautifulSoup(html, "html.parser")
    scans = page.find("ol", class_="scans")
    if not isinstance(scans, Tag):
        empty = page.find(class_="empty")
        text = re.sub(r"\s+", " ", empty.get_text(" ") if isinstance(empty, Tag) else "").lower()
        if _NOT_FOUND.search(text):
            raise ShipmentNotFound
        _not_about_the_shipment(page)
        raise SchemaDrift("the page has no list of scans")
    items = [item for item in scans.find_all("li", class_="scan") if isinstance(item, Tag)]
    if not items:
        raise SchemaDrift("the list of scans is empty")
    events: list[TrackingEvent] = []
    for item in items[:_MAX_ROWS]:
        when, desc = _child_text(item, "ts"), _child_text(item, "desc")
        if not desc:
            raise ParseError("a scan has an empty description")
        loc_tag = item.find("span", class_="loc")
        loc = loc_tag.get_text(" ", strip=True) if isinstance(loc_tag, Tag) else ""
        events.append(
            TrackingEvent(
                raw_status=status_code(desc),
                raw_description=desc[:2000],
                occurred_at=local_time(when),
                location=place(loc),
            )
        )
    # Newest first on the page: same-minute scans keep their real order (bug fixes 2, item 5).
    return in_time_order(events)
