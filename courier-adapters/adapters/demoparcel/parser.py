"""Turns a Demo Parcel tracking page into events. No network access here.

PROVISIONAL: this reading of the answer is unconfirmed. It was written from pages seen on
the site, not from a documented format.

Parsing is separate from fetching so it can be tested (and, later, repaired) against saved
pages. The page is untrusted input: it is parsed as data only; nothing in it is executed,
followed or interpreted as an instruction.

Two layouts are understood:

* the older history table (``table#history``) whose body rows have the cells ``td.when``
  (``12 Apr 2026, 09:41 IST``), ``td.status``, ``td.place`` and ``td.note``;
* the newer timeline (``ul.timeline``) whose items ``li.tl-item`` hold a ``time``
  (ISO 8601 with offset), a ``b`` (status) and an ``i`` (place).

An unknown number is a page with an element of class ``not-found``.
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


def _child_text(item: Tag, name: str) -> str:
    element = item.find(name)
    if not isinstance(element, Tag):
        raise SchemaDrift(f"a timeline item has no '{name}' element")
    return element.get_text(" ", strip=True)


def _table_events(table: Tag) -> list[TrackingEvent]:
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
    return events


def _timeline_events(timeline: Tag) -> list[TrackingEvent]:
    items = [item for item in timeline.find_all("li", class_="tl-item") if isinstance(item, Tag)]
    if not items:
        raise SchemaDrift("the timeline has no items")
    events: list[TrackingEvent] = []
    for item in items[:_MAX_ROWS]:
        time_tag = item.find("time")
        if not isinstance(time_tag, Tag):
            raise SchemaDrift("a timeline item has no 'time' element")
        stamp = time_tag.get("datetime")
        when = stamp if isinstance(stamp, str) and stamp.strip() else time_tag.get_text(" ", strip=True)
        status = _child_text(item, "b")
        if not status:
            raise ParseError("a timeline item has an empty status")
        if not when:
            raise SchemaDrift("a timeline item has no date")
        location_tag = item.find("i")
        location_text = location_tag.get_text(" ", strip=True) if isinstance(location_tag, Tag) else ""
        events.append(
            TrackingEvent(
                raw_status=status_code(status),
                raw_description=None,
                occurred_at=local_time(when),
                location=place(location_text),
            )
        )
    return events


def parse_tracking_page(html: str, number: str | None = None) -> list[TrackingEvent]:
    """Events in the order they happened.

    Raises ``ShipmentNotFound`` for the site's "no shipment found" page, ``SchemaDrift`` when
    the page no longer has a structure this parser was written for, and ``ParseError``
    when the structure is right but a value cannot be understood.
    """
    page = BeautifulSoup(html, "html.parser")
    # Only a "not found" in the result area counts: one anywhere else (a template, a help box)
    # would hide a changed page from repair (bug fixes 9, as demosite). A bare page without a
    # result area is all message.
    area = page.find(id="shipment") or page.find("main") or page
    if isinstance(area, Tag) and area.find(class_="not-found") is not None:
        raise ShipmentNotFound
    # A page about another shipment is not this one's history (bug fixes 9).
    shipment = page.find("section", id="shipment")
    if isinstance(shipment, Tag):
        check_number(shipment.get("data-number"), number)
    table = page.find("table", id="history")
    if isinstance(table, Tag):
        events = _table_events(table)
    else:
        timeline = page.find("ul", class_="timeline")
        if not isinstance(timeline, Tag):
            raise SchemaDrift("the page has no history table or timeline")
        events = _timeline_events(timeline)
    return in_time_order(events)
