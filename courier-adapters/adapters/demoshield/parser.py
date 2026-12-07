"""Turns a Demo Shield Logistics tracking page into events. No network access here.

The page is untrusted input: it is parsed as data only; nothing in it is executed, followed
or interpreted as an instruction.

Layout (seen on the courier's public tracking page): ``section#shipment[data-number]`` with
``table#history``, one row per scan, cells ``td.when`` ("12 Apr 2026, 09:41 IST"),
``td.status``, ``td.place`` ("City, CC") and ``td.note``. Scans are listed newest or oldest
first; they are returned oldest first.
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
from ..tables import check_number, in_time_order

_MAX_ROWS = 500
_DATE = re.compile(r"^\d{1,2} [A-Za-z]{3,9} \d{4},? \d{1,2}:\d{2}( IST)?$")
_RATE_LIMITED = re.compile(r"too many requests")
_BLOCKED = re.compile(r"access denied|you have been blocked|request blocked")
_UNAVAILABLE = re.compile(r"maintenance|try again later|temporarily unavailable")


def _cell(row: Tag, css_class: str) -> str:
    cell = row.find("td", class_=css_class)
    if not isinstance(cell, Tag):
        raise SchemaDrift(f"a history row has no '{css_class}' cell")
    return cell.get_text(" ", strip=True)


def _not_about_the_shipment(page: BeautifulSoup) -> None:
    """Pages that are no tracking answer at all get their own exception, never drift."""
    text = re.sub(r"\s+", " ", page.get_text(" ")).lower()
    if _RATE_LIMITED.search(text):
        raise RateLimited("the courier says there were too many requests")
    if _BLOCKED.search(text):
        raise Blocked("the courier blocked the request")
    if _UNAVAILABLE.search(text):
        raise ProviderServerError("the courier's site is unavailable")


def parse_tracking_page(html: str, number: str | None = None) -> list[TrackingEvent]:
    """Events in the order they happened.

    Raises ``ShipmentNotFound`` for the site's "no shipment found" answer, ``SchemaDrift``
    when the page no longer has the structure this parser was written for, and
    ``ParseError`` when a value cannot be read or the page names another shipment.
    """
    page = BeautifulSoup(html, "html.parser")
    area = page.find(id="shipment") or page.find("main") or page
    if isinstance(area, Tag) and area.find(class_="not-found") is not None:
        raise ShipmentNotFound
    shipment = page.find("section", id="shipment")
    table = page.find("table", id="history")
    if not isinstance(shipment, Tag) or not isinstance(table, Tag):
        _not_about_the_shipment(page)
        raise SchemaDrift("the page has no shipment history table")
    check_number(shipment.get("data-number"), number)
    body = table.find("tbody")
    rows = [row for row in body.find_all("tr") if isinstance(row, Tag)] if isinstance(body, Tag) else []
    if not rows:
        raise SchemaDrift("the history table has no rows")
    events: list[TrackingEvent] = []
    for row in rows[:_MAX_ROWS]:
        when, status = _cell(row, "when"), _cell(row, "status")
        if not status:
            raise ParseError("a history row has an empty status")
        if not _DATE.match(when):
            # The page's own text is not copied into the message that leaves the worker.
            raise ParseError("a history row has a date in an unknown format")
        events.append(
            TrackingEvent(
                raw_status=status_code(status),
                raw_description=_cell(row, "note")[:2000] or None,
                occurred_at=local_time(when),
                location=place(_cell(row, "place")),
            )
        )
    return in_time_order(events)
