"""Turns Demo Secure Logistics pages into events. No network access here.

PROVISIONAL: this reading of the answer is unconfirmed. It was written from one tracking
page, one "not found" page and one refused sign-in, all seen once.

The pages are untrusted input: they are parsed as data only; nothing in them is executed,
followed or interpreted as an instruction.
"""

from __future__ import annotations

import re

from bs4 import BeautifulSoup, Tag

from courier_adapter_sdk import AuthInvalid, ParseError, SchemaDrift, ShipmentNotFound, TrackingEvent

from ..india import local_time, place, status_code
from ..tables import check_number, in_time_order

_MAX_ROWS = 500
_FORM_TOKEN = re.compile(r"^[A-Za-z0-9_-]{8,200}$")


def _soup(html: str) -> BeautifulSoup:
    return BeautifulSoup(html, "html.parser")


def _is_login_page(page: BeautifulSoup) -> bool:
    if page.find(class_="login-error") is not None:
        return True
    return page.find("input", attrs={"name": "form_token"}) is not None


def is_login_page(html: str) -> bool:
    """The page is the sign-in form (with or without the site's error message)."""
    return _is_login_page(_soup(html))


def login_form_token(html: str) -> str:
    """The hidden one-time token of the sign-in form, checked against a fixed shape."""
    field = _soup(html).find("input", attrs={"name": "form_token"})
    if not isinstance(field, Tag):
        raise SchemaDrift("the sign-in page has no form token")
    token = field.get("value")
    if not isinstance(token, str) or not _FORM_TOKEN.match(token):
        raise SchemaDrift("the sign-in form token does not have the expected shape")
    return token


def _span(row: Tag, css_class: str) -> str:
    cell = row.find("span", class_=css_class)
    if not isinstance(cell, Tag):
        raise SchemaDrift(f"a scan has no '{css_class}' field")
    return cell.get_text(" ", strip=True)


def parse_tracking_page(html: str, number: str | None = None) -> list[TrackingEvent]:
    """Events in the order they happened (the page lists them newest first).

    Raises ``AuthInvalid`` when the site shows its sign-in form instead, ``ShipmentNotFound``
    for its "consignment not found" page, ``SchemaDrift`` when the page no longer has the
    structure this parser was written for, and ``ParseError`` when a value cannot be read.
    """
    page = _soup(html)
    if _is_login_page(page):
        raise AuthInvalid("the site did not accept the sign-in")
    empty = page.find("div", class_="empty")
    if isinstance(empty, Tag) and "not found" in empty.get_text(" ", strip=True).lower():
        raise ShipmentNotFound
    consignment = page.find("div", class_="consignment")
    if not isinstance(consignment, Tag):
        raise SchemaDrift("the page has no consignment section")
    # A page about another consignment is not this one's history (bug fixes 9).
    check_number(consignment.get("data-ref"), number)
    scans = consignment.find("ol", class_="scans")
    rows = scans.find_all("li", class_="scan") if isinstance(scans, Tag) else []
    if not rows:
        raise SchemaDrift("the consignment has no scans")

    events: list[TrackingEvent] = []
    for row in rows[:_MAX_ROWS]:
        description = _span(row, "desc")
        if not description:
            raise ParseError("a scan has an empty status")
        loc = row.find("span", class_="loc")
        events.append(
            TrackingEvent(
                raw_status=status_code(description),
                raw_description=description[:2000],
                occurred_at=local_time(_span(row, "ts")),
                location=place(loc.get_text(" ", strip=True)) if isinstance(loc, Tag) else None,
            )
        )
    # Newest first on the page: events of the same moment keep their real order (bug fixes 6b).
    return in_time_order(events, newest_first=True)
