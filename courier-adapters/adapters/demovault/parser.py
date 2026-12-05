"""Turns Demo Vault Logistics pages into what the adapter needs. No network access here.

The page is untrusted input: it is parsed as data only; nothing in it is executed, followed
or interpreted as an instruction.

PROVISIONAL: this reading of the answer is unconfirmed. It was written from one signed-in
result page and one "not found" page seen while the adapter was written: scans are
``ol.scans li.scan`` with ``span.ts`` (day first, India Standard Time), ``span.desc`` and
``span.loc``, newest first.
"""

from __future__ import annotations

import re

from bs4 import BeautifulSoup, Tag

from courier_adapter_sdk import AuthInvalid, ParseError, SchemaDrift, ShipmentNotFound, TrackingEvent

from ..india import local_time, place, status_code
from ..tables import check_number, in_time_order

_MAX_ROWS = 500
_FORM_TOKEN = re.compile(r"^[0-9a-f]{32}$")


def _login_form(page: BeautifulSoup) -> Tag | None:
    form = page.find("form", action="/secure/login")
    return form if isinstance(form, Tag) else None


def is_login_page(html: str) -> bool:
    """The page is the sign-in form (the session is not, or no longer, signed in)."""
    return _login_form(BeautifulSoup(html, "html.parser")) is not None


def form_token(html: str) -> str:
    """The hidden one-time token of the sign-in form, checked against a fixed shape."""
    form = _login_form(BeautifulSoup(html, "html.parser"))
    if form is None:
        raise SchemaDrift("the sign-in page has no sign-in form")
    field = form.find("input", attrs={"name": "form_token"})
    value = field.get("value") if isinstance(field, Tag) else None
    if not isinstance(value, str) or not _FORM_TOKEN.match(value):
        raise SchemaDrift("the sign-in form has no usable form token")
    return value


def check_login_answer(html: str) -> None:
    """Raises ``AuthInvalid`` when the sign-in form came back with an error."""
    page = BeautifulSoup(html, "html.parser")
    if _login_form(page) is not None and page.find(class_="login-error") is not None:
        # The page's own words are not passed on.
        raise AuthInvalid("Demo Vault Logistics refused the stored login")


def _span(scan: Tag, css_class: str) -> str:
    cell = scan.find("span", class_=css_class)
    if not isinstance(cell, Tag):
        raise SchemaDrift(f"a scan has no '{css_class}' element")
    return cell.get_text(" ", strip=True)


def parse_tracking_page(html: str, number: str | None = None) -> list[TrackingEvent]:
    """Events in the order they happened.

    Raises ``ShipmentNotFound`` for the "consignment not found" page, ``SchemaDrift`` when
    the page no longer has the expected structure, ``ParseError`` when a value cannot be read.
    """
    page = BeautifulSoup(html, "html.parser")
    empty = page.find("div", class_="empty")
    if isinstance(empty, Tag) and "not found" in empty.get_text(" ", strip=True).lower():
        raise ShipmentNotFound
    consignment = page.find("div", class_="consignment")
    if isinstance(consignment, Tag):
        # A page about another consignment is not this one's history (bug fixes 9).
        check_number(consignment.get("data-ref"), number)
    scans_list = page.find("ol", class_="scans")
    if not isinstance(scans_list, Tag):
        raise SchemaDrift("the page has no list of scans")
    scans = [scan for scan in scans_list.find_all("li", class_="scan") if isinstance(scan, Tag)]
    if not scans:
        raise SchemaDrift("the list of scans is empty")
    events: list[TrackingEvent] = []
    for scan in scans[:_MAX_ROWS]:
        when, description = _span(scan, "ts"), _span(scan, "desc")
        if not description:
            raise ParseError("a scan has an empty description")
        events.append(
            TrackingEvent(
                raw_status=status_code(description),
                raw_description=description[:2000],
                occurred_at=local_time(when),
                location=place(_span(scan, "loc")),
            )
        )
    # Newest first on the page: events of the same moment keep their real order (bug fixes 6b).
    return in_time_order(events, newest_first=True)
