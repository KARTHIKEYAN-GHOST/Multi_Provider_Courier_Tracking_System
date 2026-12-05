"""Turns a demo-courier tracking page into events. No network access here.

Parsing is separate from fetching so it can be tested (and, later, repaired) against saved
pages. The page is untrusted input: it is parsed as data only; nothing in it is executed,
followed or interpreted as an instruction.

Two layouts are understood: the original history table, and the newer timeline
(``div.tracking-v2 ul.timeline li.tl-item`` with ``<time>`` in ISO 8601 with an offset,
``<b>`` for the status and ``<i>`` for the place).
"""

from __future__ import annotations

import re
from dataclasses import dataclass
from datetime import UTC, datetime, timedelta, timezone

from bs4 import BeautifulSoup, Tag

from courier_adapter_sdk import Location, ParseError, SchemaDrift, ShipmentNotFound, TrackingEvent

from ..tables import check_number, in_time_order

_IST = timezone(timedelta(hours=5, minutes=30))
_DATE_FORMAT = "%d %b %Y, %H:%M IST"
_MAX_ROWS = 500
_ISO_WITH_OFFSET = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}(:\d{2})?([+-]\d{2}:\d{2}|Z)$")


def _text(row: Tag, css_class: str) -> str:
    cell = row.find("td", class_=css_class)
    if not isinstance(cell, Tag):
        raise SchemaDrift(f"a history row has no '{css_class}' cell")
    return cell.get_text(" ", strip=True)


def _child_text(item: Tag, name: str) -> str:
    child = item.find(name)
    if not isinstance(child, Tag):
        raise SchemaDrift(f"a timeline item has no '{name}' element")
    return child.get_text(" ", strip=True)


def _location(place: str) -> Location | None:
    if not place:
        return None
    # "City, Country"; a place without a comma is a city (bug fixes 9: "Mumbai" was a country).
    head, comma, tail = place.rpartition(",")
    city, country = (head.strip(), tail.strip()) if comma else (place.strip(), "")
    # The contract allows 200 characters a field: a longer one failed the whole lookup (bug fixes 6b).
    return Location(city=city[:200] or None, country=country[:200] or None, raw=place[:500])


_TOKEN = re.compile(r"^[0-9a-f]{32}$")


@dataclass(frozen=True)
class Verification:
    """The site's verification step, reduced to what the adapter needs to continue."""

    kind: str  # "otp" or "captcha"
    token: str
    #: The site said the previous answer was wrong.
    retry: bool


def is_expired_verification(html: str) -> bool:
    """The site's page for a verification step it no longer knows."""
    return BeautifulSoup(html, "html.parser").find(class_="verify-expired") is not None


def find_verification(html: str) -> Verification | None:
    """The verification step, if the page is one instead of a tracking page.

    Only two values are taken from the page, and both are checked against a fixed shape; no
    text and no link from the page is used.
    """
    section = BeautifulSoup(html, "html.parser").find("section", id="verify")
    if not isinstance(section, Tag):
        return None
    kind, token = section.get("data-kind"), section.get("data-token")
    if kind not in ("otp", "captcha") or not isinstance(token, str) or not _TOKEN.match(token):
        raise SchemaDrift("the verification page does not have the expected structure")
    return Verification(str(kind), token, section.find(class_="verify-error") is not None)


def _parse_iso(when: str) -> datetime:
    if not _ISO_WITH_OFFSET.match(when):
        raise ParseError("a timeline item has a date in an unknown format")
    try:
        parsed = datetime.fromisoformat(when.replace("Z", "+00:00"))
    except ValueError:
        raise ParseError("a timeline item has a date in an unknown format") from None
    if parsed.tzinfo is None:
        raise ParseError("a timeline item has a date without a time zone")
    return parsed.astimezone(UTC)


def _parse_timeline(timeline: Tag) -> list[TrackingEvent]:
    items = [item for item in timeline.find_all("li", class_="tl-item") if isinstance(item, Tag)]
    if not items:
        raise SchemaDrift("the timeline has no items")
    events: list[TrackingEvent] = []
    for item in items[:_MAX_ROWS]:
        when, status = _child_text(item, "time"), _child_text(item, "b")
        if not status:
            raise ParseError("a timeline item has an empty status")
        place_tag = item.find("i")
        place = place_tag.get_text(" ", strip=True) if isinstance(place_tag, Tag) else ""
        events.append(
            TrackingEvent(
                raw_status=status[:200],
                raw_description=None,
                occurred_at=_parse_iso(when),
                location=_location(place),
            )
        )
    return in_time_order(events)


def _parse_table(table: Tag) -> list[TrackingEvent]:
    body = table.find("tbody")
    rows = body.find_all("tr") if isinstance(body, Tag) else []
    if not rows:
        raise SchemaDrift("the history table has no rows")

    events: list[TrackingEvent] = []
    for row in rows[:_MAX_ROWS]:
        when, status = _text(row, "when"), _text(row, "status")
        if not status:
            raise ParseError("a history row has an empty status")
        try:
            occurred_at = datetime.strptime(when, _DATE_FORMAT).replace(tzinfo=_IST).astimezone(UTC)
        except ValueError:
            # The page's own text is not copied into the message that leaves the worker.
            raise ParseError("a history row has a date in an unknown format") from None
        events.append(
            TrackingEvent(
                raw_status=status[:200],
                raw_description=_text(row, "note")[:2000] or None,
                occurred_at=occurred_at,
                location=_location(_text(row, "place")),
            )
        )
    return in_time_order(events)


def parse_tracking_page(html: str, number: str | None = None) -> list[TrackingEvent]:
    """Events in the order they happened.

    Raises ``ShipmentNotFound`` for the site's "no shipment found" page, ``SchemaDrift`` when
    the page no longer has the structure this parser was written for, and ``ParseError``
    when the structure is right but a value cannot be understood, or the page names another
    shipment than ``number``.
    """
    page = BeautifulSoup(html, "html.parser")
    # Only a "not found" in the result area counts: one anywhere else (a template, a help
    # box) on a page this parser no longer reads would hide the change from repair for ever
    # (bug fixes 2, item 11). A bare page without a result area is all message.
    area = page.find(id="shipment") or page.find("main") or page
    if isinstance(area, Tag) and area.find(class_="not-found") is not None:
        raise ShipmentNotFound
    # A page about another shipment is not this one's history (bug fixes 9).
    shipment = page.find("section", id="shipment")
    if isinstance(shipment, Tag):
        check_number(shipment.get("data-number"), number)
    table = page.find("table", id="history")
    if isinstance(table, Tag):
        return _parse_table(table)
    timeline = page.find("ul", class_="timeline")
    if isinstance(timeline, Tag):
        return _parse_timeline(timeline)
    raise SchemaDrift("the page has no history table")
