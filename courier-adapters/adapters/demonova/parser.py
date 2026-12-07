"""Turns a Demo Nova tracking page into events. No network access here.

PROVISIONAL: this reading of the answer is unconfirmed. It was written from one page the site
showed while the adapter was written (a history table ``table#history`` inside
``section#shipment``, with ``td.when``, ``td.status``, ``td.place`` and ``td.note`` cells, and a
``p.not-found`` in the result area for an unknown number), not from any documentation.

The page is untrusted input: it is parsed as data only; nothing in it is executed, followed
or interpreted as an instruction.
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


def _optional_text(row: Tag, css_class: str) -> str:
    cell = row.find("td", class_=css_class)
    return cell.get_text(" ", strip=True) if isinstance(cell, Tag) else ""


def _parse_table(table: Tag) -> list[TrackingEvent]:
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
                raw_description=_optional_text(row, "note")[:2000] or None,
                occurred_at=local_time(when),
                location=place(_optional_text(row, "place")),
            )
        )
    return in_time_order(events)


def parse_tracking_page(html: str, number: str | None = None) -> list[TrackingEvent]:
    """Events in the order they happened.

    Raises ``ShipmentNotFound`` for the site's "no shipment found" page, ``SchemaDrift`` when
    the page no longer has the structure this parser was written for, and ``ParseError``
    when a value cannot be understood, or the page names another shipment than ``number``.
    """
    page = BeautifulSoup(html, "html.parser")
    # Only a "not found" in the result area counts.
    area = page.find(id="shipment") or page.find("main")
    if isinstance(area, Tag) and area.find(class_="not-found") is not None:
        raise ShipmentNotFound
    shipment = page.find("section", id="shipment")
    if isinstance(shipment, Tag):
        check_number(shipment.get("data-number"), number)
    table = page.find("table", id="history")
    if isinstance(table, Tag):
        return _parse_table(table)
    raise SchemaDrift("the page has no history table")
