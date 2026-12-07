"""Turns a Demo Shield tracking page into events. No network access here.

The page is untrusted input: it is parsed as data only; nothing in it is executed, followed
or interpreted as an instruction.

Layout (seen on the site): ``section#shipment[data-number]`` holding ``table#history`` whose
rows have the cells ``td.when`` ("12 Apr 2026, 09:41 IST"), ``td.status``, ``td.place`` and
``td.note``, newest first or oldest first. An unknown number is ``p.not-found`` in the
result area.
"""

from __future__ import annotations

from bs4 import BeautifulSoup, Tag

from courier_adapter_sdk import ParseError, SchemaDrift, ShipmentNotFound, TrackingEvent

from ..india import local_time, place, status_code
from ..tables import check_number, in_time_order

_MAX_ROWS = 500


def _text(row: Tag, css_class: str) -> str:
    cell = row.find("td", class_=css_class)
    if not isinstance(cell, Tag):
        raise SchemaDrift(f"a history row has no '{css_class}' cell")
    return cell.get_text(" ", strip=True)


def parse_tracking_page(html: str, number: str | None = None) -> list[TrackingEvent]:
    """Events in the order they happened.

    Raises ``ShipmentNotFound`` for the site's "no shipment found" answer, ``SchemaDrift``
    when the page no longer has the expected structure, and ``ParseError`` when a value
    cannot be read or the page names another shipment than ``number``.
    """
    page = BeautifulSoup(html, "html.parser")
    area = page.find(id="shipment") or page.find("main") or page
    if isinstance(area, Tag) and area.find(class_="not-found") is not None:
        raise ShipmentNotFound
    shipment = page.find("section", id="shipment")
    if isinstance(shipment, Tag):
        check_number(shipment.get("data-number"), number)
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
                location=place(_text(row, "place")),
            )
        )
    return in_time_order(events)
