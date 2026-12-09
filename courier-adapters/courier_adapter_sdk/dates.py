"""Reading the dates couriers print (Phase 9, A3 + A4).

Couriers write dates every way there is ("25-11-2026 14:30", "25th Nov", "Nov 25, 2026",
"1430 hrs", "2 hours ago", an epoch number), often without a year, and some show no date at
all, only where the parcel is. ``read_when`` reads them all into a UTC time and says how
precise it is:

- ``exact``: a date and a time;
- ``date``: a day only (its local midnight; the Engine ranks it at the end of that day); a
  relative time ("2 hours ago") too, as sites round it differently on each lookup;
- ``none``: no usable date (none at all, before 2000, or more than two days ahead: a misread
  date is worse than none). The time is then "now", when it was read.

``event`` builds a ``TrackingEvent`` with the adapter's own ``date_order`` and ``timezone``;
``undated_event`` one for a page that shows only a current status. Every pattern is anchored
or bounded and the text is at most 100 characters, so a hostile page cannot slow it down.
"""

from __future__ import annotations

import re
from dataclasses import dataclass
from datetime import UTC, date, datetime, time, timedelta, timezone, tzinfo
from typing import Any, Literal, cast

from .contracts import TrackingEvent
from .errors import ParseError

Order = Literal["DMY", "MDY", "YMD"]
Precision = Literal["exact", "date", "none"]

#: The longest date text read; anything longer is refused at once.
MAX_CHARS = 100

#: Zones used when the system has no time zone database (a slim container).
_FIXED_ZONES = {
    "Asia/Kolkata": timedelta(hours=5, minutes=30),
    "UTC": timedelta(0),
    "Europe/London": timedelta(0),
    "Europe/Berlin": timedelta(hours=1),
    "America/New_York": timedelta(hours=-5),
    "Asia/Dubai": timedelta(hours=4),
    "Asia/Singapore": timedelta(hours=8),
}
#: Zone words a courier writes after a time; they win over the adapter's zone.
_ZONE_WORDS = {
    "z": timedelta(0),
    "gmt": timedelta(0),
    "utc": timedelta(0),
    "ist": timedelta(hours=5, minutes=30),
    "cet": timedelta(hours=1),
}
_MONTHS = {
    "jan": 1, "january": 1, "feb": 2, "february": 2, "mar": 3, "march": 3, "apr": 4, "april": 4,
    "may": 5, "jun": 6, "june": 6, "jul": 7, "july": 7, "aug": 8, "august": 8, "sep": 9,
    "sept": 9, "september": 9, "oct": 10, "october": 10, "nov": 11, "november": 11, "dec": 12,
    "december": 12,
}  # fmt: skip

_ZONE_AT_END = re.compile(r"\s{0,3}(?:(?<![a-z])(z|gmt|utc|ist|cet)|(?<=\d)\s?([+-])(\d{2}):?(\d{2}))$")
_ISO = re.compile(r"\d{4}-\d{2}-\d{2}(?:[t ]\d{2}:\d{2}(?::\d{2}(?:\.\d{1,9})?)?)?")
_EPOCH = re.compile(r"\d{10}|\d{13}")
_AGO = re.compile(r"(\d{1,3})\s{0,3}(min|mins|minute|minutes|hr|hrs|hour|hours|day|days)\s{1,3}ago")
_RELATIVE_DAY = re.compile(r"(today|yesterday)\b")
_NUMERIC_DATE = re.compile(r"(?<!\d)(\d{1,4})[-/.](\d{1,2})[-/.](\d{2,4})(?!\d)")
_NUMERIC_NO_YEAR = re.compile(r"(?<![\d.:])(\d{1,2})[-/](\d{1,2})(?![\d/:-])")
_DAY_MONTH = re.compile(
    r"(?<!\d)(\d{1,2})(?:st|nd|rd|th)?[\s-]{1,3}([a-z]{3,9})\.?(?:,?[\s-]{1,3}(\d{4}(?!\d|\s?hrs?\b)|\d{2}(?![\d:])))?"
)
_MONTH_DAY = re.compile(r"\b([a-z]{3,9})\.?\s{1,3}(\d{1,2})(?:st|nd|rd|th)?(?!\d)(?:,?\s{1,3}(\d{4}))?")
_CLOCK = re.compile(r"(?<!\d)(\d{1,2})[:.](\d{2})(?:[:.](\d{2}))?(?!\d)\s{0,3}(am|pm|a\.m\.|p\.m\.)?")
_HOUR_ONLY = re.compile(r"(?<!\d)(\d{1,2})\s{0,3}(am|pm)\b")
_MILITARY = re.compile(r"(?<!\d)(\d{2})(\d{2})\s{0,3}hrs?\b")


@dataclass(frozen=True)
class When:
    """A courier's date read: when (UTC) and how precise."""

    at: datetime
    precision: Precision


def zone(name: str) -> tzinfo:
    """The time zone ``name`` (an IANA name), from the system's database, else from a short
    fixed table (without daylight saving) for the zones couriers here use."""
    try:
        from zoneinfo import ZoneInfo

        return ZoneInfo(name)
    except Exception:
        offset = _FIXED_ZONES.get(name)
        if offset is None:
            raise ValueError(f"unknown time zone {name!r}") from None
        return timezone(offset)


def read_when(
    text: str,
    *,
    order: Order = "DMY",
    tz: str = "Asia/Kolkata",
    now: datetime | None = None,
) -> When:
    """Reads a courier's date and time. ``order`` says how the courier writes numeric dates
    (03/12 is 3 December day-first, 12 March month-first); ``tz`` is the zone of a time that
    names none. Raises ``ParseError`` for text that holds no date it knows (the text is not
    quoted: it is the courier's)."""
    now = (now or datetime.now(UTC)).astimezone(UTC)
    if not isinstance(text, str) or len(text) > MAX_CHARS:
        raise ParseError("an event has a date that is too long to be one")
    cleaned = re.sub(r"\s+", " ", text.strip().lower()).replace(",", ", ").replace(" ,", ",")
    cleaned = re.sub(r"\s+", " ", cleaned).strip()
    if not cleaned:
        raise ParseError("an event has no date")
    local = zone(tz)
    when = _read(cleaned, order, local, now)
    if when.precision != "none" and not (
        datetime(2000, 1, 1, tzinfo=UTC) <= when.at <= now + timedelta(days=2)
    ):
        # Before 2000 or ahead of today: a misread, kept as undated rather than wrong.
        return When(now, "none")
    return when


def _read(text: str, order: Order, local: tzinfo, now: datetime) -> When:
    if _EPOCH.fullmatch(text):
        seconds = int(text) / (1000 if len(text) == 13 else 1)
        return When(datetime.fromtimestamp(seconds, UTC), "exact")
    ago = _AGO.fullmatch(text)
    if ago:
        amount, unit = int(ago.group(1)), ago.group(2)
        step = (
            timedelta(minutes=amount)
            if unit.startswith("min")
            else timedelta(hours=amount)
            if unit.startswith("h")
            else timedelta(days=amount)
        )
        # A day only (review of Phase 9): sites round "2 hours ago", so each lookup would read
        # another minute for the same event, store it again and withdraw the earlier copy.
        that_day = (now - step).astimezone(local).date()
        return When(datetime.combine(that_day, time(0, 0), local).astimezone(UTC), "date")
    # An explicit zone after the time wins over the adapter's.
    zone_match = _ZONE_AT_END.search(text)
    # A numeric offset only after a time ("14:30+05:30"): "25-11-2026" ends in "-2026".
    if (
        zone_match
        and zone_match.group(2)
        and not re.search(r"\d[:.]\d{2}(?:[:.]\d{2}(?:\.\d{1,9})?)?\s?$", text[: zone_match.start()])
    ):
        zone_match = None
    if zone_match:
        if zone_match.group(1):
            local = timezone(_ZONE_WORDS[zone_match.group(1)])
        else:
            sign = -1 if zone_match.group(2) == "-" else 1
            local = timezone(
                sign * timedelta(hours=int(zone_match.group(3)), minutes=int(zone_match.group(4)))
            )
        text = text[: zone_match.start()].strip()
    iso = _ISO.fullmatch(text)
    if iso:
        parsed = datetime.fromisoformat(text.replace(" ", "T") if "t" not in text else text.upper())
        precision: Precision = "exact" if len(text) > 10 else "date"
        return When(parsed.replace(tzinfo=local).astimezone(UTC), precision)
    day, rest = _find_date(text, order, now, local)
    clock, leftover = _find_time(rest)
    if re.search(r"\d", leftover):
        raise ParseError("an event has a date in an unknown format")
    if day is None:
        raise ParseError("an event has a date in an unknown format")
    if clock is None:
        return When(datetime.combine(day, time(0, 0), local).astimezone(UTC), "date")
    return When(datetime.combine(day, clock, local).astimezone(UTC), "exact")


def _year(text: str | None) -> int | None:
    if text is None:
        return None
    value = int(text)
    return value + 2000 if len(text) == 2 else value


def _nearest_year(month: int, day: int, now: datetime, local: tzinfo) -> date:
    """The day without a year: the year that puts it at or before two days from now, nearest
    to now (30 Dec read on 2 January is last year)."""
    limit = (now + timedelta(days=2)).astimezone(local).date()
    for year in (limit.year, limit.year - 1):
        try:
            candidate = date(year, month, day)
        except ValueError:
            continue
        if candidate <= limit:
            return candidate
    raise ParseError("an event has a date that does not exist")


def _make(year: int | None, month: int, day: int, now: datetime, local: tzinfo) -> date:
    try:
        if year is None:
            return _nearest_year(month, day, now, local)
        return date(year, month, day)
    except ValueError:
        raise ParseError("an event has a date that does not exist") from None


def _find_date(text: str, order: Order, now: datetime, local: tzinfo) -> tuple[date | None, str]:
    """The date in ``text`` and the text without it."""
    relative = _RELATIVE_DAY.search(text)
    if relative:
        today = now.astimezone(local).date()
        named = today - timedelta(days=1) if relative.group(1) == "yesterday" else today
        return named, text[: relative.start()] + " " + text[relative.end() :]
    numeric = _NUMERIC_DATE.search(text)
    if numeric:
        a, b, c = numeric.group(1), numeric.group(2), numeric.group(3)
        if len(a) == 4 or order == "YMD":
            year, month, day = int(a), int(b), int(c)
        elif order == "MDY":
            month, day, year = int(a), int(b), _year(c) or 0
        else:
            day, month, year = int(a), int(b), _year(c) or 0
        return _make(year, month, day, now, local), _without(text, numeric)
    for pattern, day_group, month_group, year_group in ((_DAY_MONTH, 1, 2, 3), (_MONTH_DAY, 2, 1, 3)):
        for found in pattern.finditer(text):
            month_number = _MONTHS.get(found.group(month_group))
            if month_number is None:
                continue
            day_number = int(found.group(day_group))
            return (
                _make(_year(found.group(year_group)), month_number, day_number, now, local),
                _without(text, found),
            )
    no_year = _NUMERIC_NO_YEAR.search(text)
    if no_year:
        first, second = int(no_year.group(1)), int(no_year.group(2))
        month, day = (first, second) if order == "MDY" else (second, first)
        return _make(None, month, day, now, local), _without(text, no_year)
    return None, text


def _without(text: str, found: re.Match[str]) -> str:
    return text[: found.start()] + " " + text[found.end() :]


def _find_time(text: str) -> tuple[time | None, str]:
    """The time of day in ``text`` and the text without it."""
    clock = _CLOCK.search(text)
    if clock:
        hour, minute = int(clock.group(1)), int(clock.group(2))
        second = int(clock.group(3) or 0)
        hour = _twelve(hour, clock.group(4))
        return _time(hour, minute, second), _without(text, clock)
    military = _MILITARY.search(text)
    if military:
        return _time(int(military.group(1)), int(military.group(2)), 0), _without(text, military)
    hour_only = _HOUR_ONLY.search(text)
    if hour_only:
        return _time(_twelve(int(hour_only.group(1)), hour_only.group(2)), 0, 0), _without(text, hour_only)
    return None, text


def _twelve(hour: int, marker: str | None) -> int:
    if marker is None:
        return hour
    if not 1 <= hour <= 12:
        raise ParseError("an event has a time that does not exist")
    afternoon = marker.startswith("p")
    return (hour % 12) + (12 if afternoon else 0)


def _time(hour: int, minute: int, second: int) -> time:
    try:
        return time(hour, minute, second)
    except ValueError:
        raise ParseError("an event has a time that does not exist") from None


def _settings(adapter: Any) -> tuple[Order, str]:
    order = getattr(adapter, "date_order", "DMY")
    tz = getattr(adapter, "timezone", "Asia/Kolkata")
    if order not in ("DMY", "MDY", "YMD") or not isinstance(tz, str):
        raise ValueError("an adapter's date_order is DMY, MDY or YMD, and its timezone a zone name")
    return cast("Order", order), tz


def event(
    raw_status: str,
    when_text: str,
    *,
    adapter: Any,
    now: datetime | None = None,
    **fields: Any,
) -> TrackingEvent:
    """A ``TrackingEvent`` dated by reading ``when_text`` the way ``adapter``'s courier writes
    dates (its ``date_order`` and ``timezone``). Other fields (``raw_description``,
    ``location``) are passed on."""
    order, tz = _settings(adapter)
    when = read_when(when_text, order=order, tz=tz, now=now)
    return TrackingEvent(raw_status=raw_status, occurred_at=when.at, time_precision=when.precision, **fields)


def undated_event(raw_status: str, *, now: datetime | None = None, **fields: Any) -> TrackingEvent:
    """A ``TrackingEvent`` for a status the courier shows without any date (A4): it is dated
    when it was read, and the Engine stores one such wording once."""
    at = (now or datetime.now(UTC)).astimezone(UTC)
    return TrackingEvent(raw_status=raw_status, occurred_at=at, time_precision="none", **fields)
