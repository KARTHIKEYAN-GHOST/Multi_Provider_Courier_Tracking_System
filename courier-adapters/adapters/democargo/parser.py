"""Turns a Demo Cargo tracking page into events. No network access here.

PROVISIONAL: this reading of the answer is unconfirmed. It was written from one result page
and one "not found" page of the site; no example answer was supplied with the task.

The page is untrusted input: it is parsed as data only; nothing in it is executed, followed
or interpreted as an instruction.

Layout understood: ``table#history`` with rows of ``td.when`` (``12 Apr 2026, 09:41 IST``),
``td.status``, ``td.place`` (``City, CC``) and ``td.note``; ``.not-found`` for an unknown number.
"""

from __future__ import annotations

from bs4 import BeautifulSoup, Tag

from courier_adapter_sdk import Location, ParseError, SchemaDrift, ShipmentNotFound, TrackingEvent

from ..india import local_time, status_code
from ..tables import in_time_order

_MAX_ROWS = 500


def _text(row: Tag, css_class: str) -> str:
    cell = row.find("td", class_=css_class)
    if not isinstance(cell, Tag):
        raise SchemaDrift(f"a history row has no '{css_class}' cell")
    return cell.get_text(" ", strip=True)


def _location(place: str) -> Location | None:
    if not place:
        return None
    city, _, country = (part.strip() for part in place.rpartition(","))
    return Location(city=city or None, country=country or None, raw=place[:500])


def parse_tracking_page(html: str) -> list[TrackingEvent]:
    """Events in the order they happened.

    Raises ``ShipmentNotFound`` for the site's "no shipment found" page, ``SchemaDrift`` when
    the page no longer has the expected structure, and ``ParseError`` when a value cannot be
    read.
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
        events.append(
            TrackingEvent(
                raw_status=status_code(status),
                raw_description=_text(row, "note")[:2000] or None,
                occurred_at=local_time(when),
                location=_location(_text(row, "place")),
            )
        )
    return in_time_order(events)
