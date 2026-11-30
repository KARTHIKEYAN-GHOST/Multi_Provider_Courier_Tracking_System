"""Turns a Demo Express tracking page into events. No network access here.

PROVISIONAL: no example answer was supplied with the task, so this reading of the answer is
unconfirmed. It is based on one page the site served while the adapter was written: the scans
are rows of ``table#history`` with the cells ``td.when`` (for example
``12 Apr 2026, 09:41 IST``), ``td.status``, ``td.place`` (``City, CC``) and ``td.note``; an
unknown number gives a page with a ``.not-found`` element, with HTTP 200.

Parsing is separate from fetching so it can be tested (and, later, repaired) against saved
pages. The page is untrusted input: it is parsed as data only; nothing in it is executed,
followed or interpreted as an instruction.
"""

from __future__ import annotations

from bs4 import BeautifulSoup, Tag

from courier_adapter_sdk import Location, ParseError, SchemaDrift, ShipmentNotFound, TrackingEvent

from ..india import local_time, status_code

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
    rows = body.find_all("tr") if isinstance(body, Tag) else []
    if not rows:
        raise SchemaDrift("the history table has no rows")

    events: list[TrackingEvent] = []
    for row in rows[:_MAX_ROWS]:
        if not isinstance(row, Tag):
            raise SchemaDrift("a history row is not an element")
        status = _text(row, "status")
        if not status:
            raise ParseError("a history row has an empty status")
        # local_time never quotes the page's text in its errors.
        occurred_at = local_time(_text(row, "when"))
        events.append(
            TrackingEvent(
                raw_status=status_code(status),
                raw_description=_text(row, "note")[:2000] or None,
                occurred_at=occurred_at,
                location=_location(_text(row, "place")),
            )
        )
    return sorted(events, key=lambda event: event.occurred_at)
