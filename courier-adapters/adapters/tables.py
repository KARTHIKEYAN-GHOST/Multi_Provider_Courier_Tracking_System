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
from bs4.element import CData, NavigableString

from courier_adapter_sdk import ParseError, SchemaDrift, ShipmentNotFound, TrackingEvent, WrongShipment

from .india import local_time, place, status_code

_MAX_ROWS = 500
#: Tables looked at, and how deep in other tables one may be. A page built to be slow to read
#: (thousands of tables inside each other) took minutes, and held up every other lookup of the
#: worker (bug fixes 6b). Real pages, laid out with tables, nest a handful.
_MAX_TABLES = 1000
_MAX_DEPTH = 12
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
    return [_cell_text(cell) for cell in row.find_all(["th", "td"], recursive=False)]


def _cell_text(cell: Tag) -> str:
    """The cell's text, as ``get_text(" ", strip=True)``, without the rows of its own table
    under it. A row's end tag may be left out, and the parser then puts the next row inside
    this cell: with every cell's text holding all the rows after it, a page of such rows took
    time that grew with its square (bug fixes 6b). A table inside the cell keeps its text."""
    parts: list[str] = []
    stack: list[tuple[object, bool]] = [(cell, False)]
    while stack:
        node, in_table = stack.pop()
        if isinstance(node, Tag):
            if node.name == "tr" and not in_table:
                continue
            inside = in_table or node.name == "table"
            stack.extend((child, inside) for child in reversed(node.contents))
        elif type(node) in (NavigableString, CData):
            text = str(node).strip()
            if text:
                parts.append(text)
    return " ".join(parts)


def _tables(soup: BeautifulSoup) -> list[list[Tag]]:
    """The rows of each table, in page order: a row belongs to the table nearest above it, not
    to one around that (a table nested in a cell has its own rows). One walk over the page:
    asking every table for its rows, and every row for its table, took time that grew with the
    square of the page (bug fixes 6b)."""
    tables: list[list[Tag]] = []
    # Each element is handled when it is taken off the stack, which is page order.
    stack: list[tuple[Tag, list[Tag] | None, int]] = [(soup, None, 0)]
    while stack:
        node, rows, depth = stack.pop()
        if node.name == "table":
            if depth >= _MAX_DEPTH or len(tables) >= _MAX_TABLES:
                continue
            rows, depth = [], depth + 1
            tables.append(rows)
        elif node.name == "tr" and rows is not None:
            rows.append(node)
        stack.extend((child, rows, depth) for child in reversed(node.contents) if isinstance(child, Tag))
    return tables


def _column(header: list[str], pattern: re.Pattern[str], besides: int | None = None) -> int | None:
    """The first column whose name matches, other than ``besides`` (bug fixes 9: "Activity
    Date" names both a date and a status, and was taken for both, so the table was skipped)."""
    return next((i for i, name in enumerate(header) if i != besides and pattern.search(name.lower())), None)


def in_time_order(events: list[TrackingEvent], newest_first: bool | None = None) -> list[TrackingEvent]:
    """Events in page order, put oldest first. Pages that list the newest scan first are
    reversed before sorting, so events of the same moment (a page that shows only the date)
    keep their real order instead of the page's (bug fixes 2, item 5). Unless the adapter
    says which order its page has, it is told from the first and last events: if they share
    a moment (a page of two events of one minute), the page order is kept (bug fixes 6b)."""
    if newest_first is None:
        newest_first = len(events) > 1 and events[0].occurred_at > events[-1].occurred_at
    if newest_first:
        events = events[::-1]
    return sorted(events, key=lambda event: event.occurred_at)


def _plain_number(number: str) -> str:
    return re.sub(r"\s+", "", number).casefold()


def check_number(found: object, requested: str | None) -> None:
    """Raises ``WrongShipment`` (a ``ParseError`` sent without the page) when the page or
    answer names a shipment other than the one asked for: its events must not be stored for
    this one (bug fixes 9). Case and spaces do not count. Nothing is checked when the page
    names none, or no number is given."""
    if requested is None or isinstance(found, bool) or not isinstance(found, (str, int)):
        return
    named = str(found)
    if named.strip() and _plain_number(named) != _plain_number(requested):
        # Neither number is quoted: the page's goes nowhere, and the message leaves the worker.
        raise WrongShipment("the answer is about another tracking number than the one asked for")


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


def _table_events(rows: list[Tag]) -> _Table:
    found = _Table()
    if len(rows) < 2:
        return found
    header = _cells(rows[0])
    date = _column(header, _DATE)
    status = _column(header, _STATUS, besides=date)
    if date is None or status is None:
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
    candidates = [t for t in (_table_events(rows) for rows in _tables(soup)) if t.is_candidate]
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
