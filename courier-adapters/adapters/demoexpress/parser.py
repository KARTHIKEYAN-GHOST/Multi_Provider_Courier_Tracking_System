"""Turns a Demo Express tracking page into events. No network access here.

Two layouts are read:

* the history table (``table#history`` with ``td.when``, ``td.status``, ``td.place`` and
  ``td.note`` cells), as on the page seen when the adapter was written;
* the timeline the site shows since its redesign (``ul.timeline`` of ``li.tl-item``, each with
  a ``<time>`` in ISO form, the status in ``<b>`` and the place in ``<i>``).

A page with neither is reported as schema drift, never guessed at.

The page is untrusted input: it is parsed as data only; nothing in it is executed, followed
or interpreted as an instruction.
"""

from __future__ import annotations

from bs4 import BeautifulSoup, Tag

from courier_adapter_sdk import Location, ParseError, SchemaDrift, ShipmentNotFound, TrackingEvent

from ..india import local_time, status_code
from ..tables import check_number, in_time_order

_MAX_ROWS = 500


def _text(row: Tag, css_class: str) -> str:
    cell = row.find("td", class_=css_class)
    if not isinstance(cell, Tag):
        raise SchemaDrift(f"a history row has no '{css_class}' cell")
    return cell.get_text(" ", strip=True)


def _child_text(item: Tag, name: str, required: bool = True) -> str:
    element = item.find(name)
    if not isinstance(element, Tag):
        if required:
            raise SchemaDrift(f"a timeline item has no '{name}' element")
        return ""
    return element.get_text(" ", strip=True)


def _location(place: str) -> Location | None:
    if not place:
        return None
    # "City, Country"; a place without a comma is a city (bug fixes 9: "Mumbai" was a country).
    head, comma, tail = place.rpartition(",")
    city, country = (head.strip(), tail.strip()) if comma else (place.strip(), "")
    # The contract allows 200 characters a field: a longer one failed the whole lookup.
    return Location(city=city[:200] or None, country=country[:200] or None, raw=place[:500])


def _table_events(table: Tag) -> list[TrackingEvent]:
    body = table.find("tbody")
    rows = body.find_all("tr") if isinstance(body, Tag) else []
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
    return events


def _timeline_events(timeline: Tag) -> list[TrackingEvent]:
    items = [li for li in timeline.find_all("li", class_="tl-item") if isinstance(li, Tag)]
    if not items:
        raise SchemaDrift("the timeline has no items")
    events: list[TrackingEvent] = []
    for item in items[:_MAX_ROWS]:
        when, status = _child_text(item, "time"), _child_text(item, "b")
        if not status:
            raise ParseError("a timeline item has an empty status")
        events.append(
            TrackingEvent(
                raw_status=status_code(status),
                raw_description=None,
                occurred_at=local_time(when),
                location=_location(_child_text(item, "i", required=False)),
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
        return in_time_order(_table_events(table))
    timeline = page.find("ul", class_="timeline")
    if isinstance(timeline, Tag):
        return in_time_order(_timeline_events(timeline))
    raise SchemaDrift("the page has no history table")
