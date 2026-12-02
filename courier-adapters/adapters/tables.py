"""Finds the shipment history table on a courier's tracking page. No network access here.

For adapters of sites whose result page could not be examined when they were written; the
AI repair service hands it to every adapter it writes. Instead of a fixed layout it looks
for what such pages have in common: an HTML table whose header names a date column and a
status column.
A page without one is reported as schema drift, never guessed at.

The page is untrusted input: it is parsed as data only; nothing in it is executed, followed
or interpreted as an instruction.
"""

from __future__ import annotations

import re
from dataclasses import dataclass, field

from bs4 import BeautifulSoup, Tag

from courier_adapter_sdk import ParseError, SchemaDrift, ShipmentNotFound, TrackingEvent

from .india import local_time, place, status_code

_MAX_ROWS = 500
_DATE = re.compile(r"\bdate\b|\bdated\b|\bwhen\b")
_TIME = re.compile(r"^time$")
_STATUS = re.compile(r"status|activity|particulars|description|remarks|event")
_PLACE = re.compile(r"location|place|branch|station|city|office|\bhub\b")
_NOT_FOUND = re.compile(
    r"no (record|data|detail|result|shipment|consignment|tracking)s?( information)?"
    r" (is |are |was |were )?(found|available)"
    r"|invalid (lr|l\.r\.|consignment|docket|tracking|cnote)"
    r"|(lr|consignment|docket) (number |no\.? )?(not found|does not exist|is invalid)"
)


def _cells(row: Tag) -> list[str]:
    return [cell.get_text(" ", strip=True) for cell in row.find_all(["th", "td"], recursive=False)]


def _rows(table: Tag) -> list[Tag]:
    # Rows of this table only, not of a table nested inside one of its cells.
    return [row for row in table.find_all("tr") if row.find_parent("table") is table]


def _column(header: list[str], pattern: re.Pattern[str]) -> int | None:
    return next((i for i, name in enumerate(header) if pattern.search(name.lower())), None)


def in_time_order(events: list[TrackingEvent]) -> list[TrackingEvent]:
    """Events in page order, put oldest first. Pages that list the newest scan first are
    reversed before sorting, so events of the same moment (a page that shows only the date)
    keep their real order instead of the page's (bug fixes 2, item 5)."""
    if len(events) > 1 and events[0].occurred_at > events[-1].occurred_at:
        events = events[::-1]
    return sorted(events, key=lambda event: event.occurred_at)


#: The codes status_code() reduces recognized wording to.
_CODES = {"booked", "picked-up", "in-transit", "out-for-delivery", "delivered", "undelivered", "returned"}
#: A column of money: a table of charges, never the history ("Booking charges" reads like a scan).
#: Whole words only: "Branch In-charge" or "Feedback" is no money column.
_MONEY = re.compile(r"(?<![-\w])(amount|charges?|price|rates?|fees?|gst|tax(es)?|total|cost|inr|rs)\b|₹")

#: A date column that forecasts: a summary of what is expected, never the history.
_FORECAST = re.compile(r"expected|estimated|\bedd\b|\beta\b|\bdue\b|promised|delivery by")


@dataclass
class _Table:
    #: Rows with a date and a status, readable or not.
    rows: int = 0
    events: list[TrackingEvent] = field(default_factory=list)
    #: Rows whose status reads like a scan ("In transit", "Delivered"), readable or not.
    scans: int = 0
    #: The first row whose date could not be read, if any.
    error: Exception | None = None

    @property
    def is_candidate(self) -> bool:
        # A table none of whose dates can be read is about the shipment only if most of its
        # rows read like scans: not a list of holidays, nor notices that mention a "transit hub".
        return self.rows > 0 and (bool(self.events) or self.scans * 2 > self.rows)


def _table_events(table: Tag) -> _Table:
    found = _Table()
    rows = _rows(table)
    if len(rows) < 2:
        return found
    header = _cells(rows[0])
    date, status = _column(header, _DATE), _column(header, _STATUS)
    if date is None or status is None or date == status:
        return found
    if any(_MONEY.search(name.lower()) for name in header):
        return found
    if _FORECAST.search(header[date].lower()):
        return found  # a date still to come ("Expected delivery date") is no scan
    time, where = _column(header, _TIME), _column(header, _PLACE)
    for row in rows[1 : _MAX_ROWS + 1]:
        cells = _cells(row)
        if len(cells) != len(header) or not cells[date] or not cells[status]:
            continue  # a spacer or a row spanning the table
        found.rows += 1
        code = status_code(cells[status])
        found.scans += code in _CODES
        moment = cells[date] if time is None else f"{cells[date]} {cells[time]}"
        try:
            occurred_at = local_time(moment)
        except (ParseError, SchemaDrift, ValueError) as error:
            found.error = found.error or error
            continue
        found.events.append(
            TrackingEvent(
                raw_status=code,
                raw_description=cells[status][:2000],
                occurred_at=occurred_at,
                location=place(cells[where]) if where is not None else None,
            )
        )
    return found


def history_events(html: str) -> list[TrackingEvent]:
    """Events of the page's history table, oldest first.

    Of several tables with a date and a status column (a booking summary above the scans, for
    example), the one with the most rows is the history (bug fixes 2, item 5). A table of
    charges (a money column) or of forecasts ("Expected date") is never the history, nor is one
    none of whose dates can be read
    and none of whose rows reads like a scan (a list of holidays) (bug fixes 3).

    If a row of the history cannot be read (a new date format), or of a table as large as
    it, that error is raised with the page, so the adapter gets repaired: returning the rest,
    or the summary, would lose scans without anyone noticing (bug fixes 3).

    Raises ``ShipmentNotFound`` when the page says it knows no such shipment, and
    ``SchemaDrift`` when it has neither a history table nor such a message.
    """
    soup = BeautifulSoup(html, "html.parser")
    candidates = [t for t in (_table_events(table) for table in soup.find_all("table")) if t.is_candidate]
    if candidates:
        most = max(t.rows for t in candidates)
        largest = [t for t in candidates if t.rows == most]
        unreadable = next((t.error for t in largest if t.error is not None), None)
        if unreadable is not None:
            raise unreadable
        return in_time_order(max(largest, key=lambda t: (t.scans, len(t.events))).events)
    if _NOT_FOUND.search(re.sub(r"\s+", " ", soup.get_text(" ")).lower()):
        raise ShipmentNotFound
    raise SchemaDrift("the page has no shipment history table this adapter recognizes")
