"""Turns a Demo Parcel tracking page into events. No network access here.

PROVISIONAL: this reading of the answer is unconfirmed. It was written from one delivered
page and one "not found" page seen on the site, not from a documented format.

Parsing is separate from fetching so it can be tested (and, later, repaired) against saved
pages. The page is untrusted input: it is parsed as data only; nothing in it is executed,
followed or interpreted as an instruction.

The page has a history table (``table#history``) whose body rows have the cells
``td.when`` (``12 Apr 2026, 09:41 IST``), ``td.status``, ``td.place`` and ``td.note``.
An unknown number is a page with an element of class ``not-found``.
"""

from __future__ import annotations

from bs4 import BeautifulSoup, Tag

from courier_adapter_sdk import ParseError, SchemaDrift, ShipmentNotFound, TrackingEvent

from ..india import local_time, place, status_code

_MAX_ROWS = 500


def _text(row: Tag, css_class: str) -> str:
    cell = row.find("td", class_=css_class)
    if not isinstance(cell, Tag):
        raise SchemaDrift(f"a history row has no '{css_class}' cell")
    return cell.get_text(" ", strip=True)


def parse_tracking_page(html: str) -> list[TrackingEvent]:
    """Events in the order they happened.

    Raises ``ShipmentNotFound`` for the site's "no shipment found" page, ``SchemaDrift`` when
    the page no longer has the structure this parser was written for, and ``ParseError``
    when the structure is right but a value cannot be understood.
    """
    page = BeautifulSoup(html, "html.parser")
    if page.find(class_="not-found") is not None:
        raise ShipmentNotFound
    table = page.find("table", id="history")
    if not isinstance(table, Tag):
        raise SchemaDrift("the page has no history table")
    body = table.find("tbody")
    rows = [row for row in body.find_all("tr") if isinstance(row, Tag)] if isinstance(body, Tag) else []
    if not rows:
        raise SchemaDrift("the history table has no rows")

    events: list[TrackingEvent] = []
    for row in rows[:_MAX_ROWS]:
        when, status = _text(row, "when"), _text(row, "status")
        if not status:
            raise ParseError("a history row has an empty status")
        if not when:
            raise SchemaDrift("a history row has no date")
        events.append(
            TrackingEvent(
                raw_status=status_code(status),
                raw_description=_text(row, "note")[:2000] or None,
                occurred_at=local_time(when),
                location=place(_text(row, "place")),
            )
        )
    return sorted(events, key=lambda event: event.occurred_at)
