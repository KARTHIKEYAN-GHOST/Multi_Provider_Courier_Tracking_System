"""Reads Demo Guard Logistics pages. No network access here.

PROVISIONAL: no tracking answer of this courier could be examined when this was written
(no login was stored for it), so the reading of the result page is unconfirmed. The
history is found with ``adapters.tables.history_events``, which looks for a table with a
date column and a status column (times in IST) and reports any other page as schema drift.

The pages are untrusted input: they are parsed as data only; nothing in them is executed,
followed or interpreted as an instruction.
"""

from __future__ import annotations

import re

from bs4 import BeautifulSoup, Tag

from courier_adapter_sdk import SchemaDrift, TrackingEvent

from ..tables import history_events

_FORM_TOKEN = re.compile(r"^[0-9a-f]{16,128}$")


def login_form_token(html: str) -> str:
    """The hidden one-time ``form_token`` of the sign-in form, checked against a fixed shape."""
    page = BeautifulSoup(html, "html.parser")
    field = page.find("input", attrs={"name": "form_token"})
    if not isinstance(field, Tag):
        raise SchemaDrift("the sign-in page has no form token")
    value = field.get("value")
    if not isinstance(value, str) or not _FORM_TOKEN.match(value):
        raise SchemaDrift("the sign-in page's form token does not have the expected shape")
    return value


def is_login_page(html: str) -> bool:
    """Whether the page is the sign-in form (a form with a password field)."""
    page = BeautifulSoup(html, "html.parser")
    return page.find("input", attrs={"type": "password"}) is not None


def parse_tracking_page(html: str) -> list[TrackingEvent]:
    """Events oldest first (the site lists scans newest first, in IST).

    Raises ``ShipmentNotFound`` when the page says it knows no such shipment and
    ``SchemaDrift`` when it has no history table.
    """
    return history_events(html)
