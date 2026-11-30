"""Reads the pages of the Demo Secure Logistics website. No network access here.

PROVISIONAL and unconfirmed: the reading follows one recorded result page (the scans of a
delivered consignment) and the site's "not found" and refused sign-in pages.

The pages are untrusted input: they are parsed as data only; nothing in them is executed,
followed or interpreted as an instruction.
"""

from __future__ import annotations

import re

from bs4 import BeautifulSoup, Tag

from courier_adapter_sdk import SchemaDrift, ShipmentNotFound, TrackingEvent

from ..india import local_time, place, status_code

_MAX_SCANS = 500
_TOKEN = re.compile(r"^[A-Za-z0-9_-]{8,200}$")
_NOT_FOUND = re.compile(r"consignment not found")


def login_token(html: str) -> str:
    """The one-time ``form_token`` of the sign-in form."""
    soup = BeautifulSoup(html, "html.parser")
    field = soup.find("input", attrs={"name": "form_token"})
    value = field.get("value") if isinstance(field, Tag) else None
    if not isinstance(value, str) or not _TOKEN.match(value):
        raise SchemaDrift("the sign-in form has no usable form_token")
    return value


def is_login_page(html: str) -> bool:
    """Whether the page is the sign-in form."""
    soup = BeautifulSoup(html, "html.parser")
    return soup.find("input", attrs={"name": "password"}) is not None


def login_refused(html: str) -> bool:
    """Whether the page is the sign-in form with the site's error message."""
    soup = BeautifulSoup(html, "html.parser")
    return soup.select_one(".login-error") is not None and is_login_page(html)


def parse_tracking_page(html: str) -> list[TrackingEvent]:
    """Events of the tracking page, oldest first (the page lists them newest first).

    Raises ``ShipmentNotFound`` when the page says the consignment is unknown, and
    ``SchemaDrift`` when it has neither scans nor that message.
    """
    soup = BeautifulSoup(html, "html.parser")
    events: list[TrackingEvent] = []
    for scan in soup.select("li.scan")[:_MAX_SCANS]:
        when = scan.select_one("span.ts")
        what = scan.select_one("span.desc")
        where = scan.select_one("span.loc")
        if when is None or what is None:
            raise SchemaDrift("a scan has no time or no description")
        description = what.get_text(" ", strip=True)
        if not description:
            raise SchemaDrift("a scan has an empty description")
        events.append(
            TrackingEvent(
                raw_status=status_code(description),
                raw_description=description[:2000],
                occurred_at=local_time(when.get_text(" ", strip=True)),
                location=place(where.get_text(" ", strip=True)) if where is not None else None,
            )
        )
    if events:
        return sorted(events, key=lambda event: event.occurred_at)
    if _NOT_FOUND.search(re.sub(r"\s+", " ", soup.get_text(" ")).lower()):
        raise ShipmentNotFound
    raise SchemaDrift("the page has no scans this adapter recognizes")
