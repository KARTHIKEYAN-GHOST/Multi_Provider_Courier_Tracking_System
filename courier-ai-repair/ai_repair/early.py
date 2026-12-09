"""The scans of a requester's number read from an answer the agent received while it explored
a new courier's site: an early first result (2026-12-09).

The owner waited about eleven minutes for SkyKing's first result, although the agent held the
courier's answer for the number at minute three. Such an answer is read here by fixed rules, no
model: a JSON answer that names the number and holds one list whose every item has a time and a
status-like text. Anything else (HTML, two lists that disagree, an item without a time, a list
whose items carry other parcels' numbers) gives nothing: the user then waits for the trial's
result as before. A date of digits is read day first (``12/08/2026`` is 12 August), as the
adapters' ``india.py`` reads the couriers served; a list with a date that can only be month
first (``08/13/2026``) gives nothing, since its other dates are then unclear too. The answer
is a stranger's: its size is bounded, every walk over it is bounded, and only plain text goes
out, in the shape the SDK's events have (``raw_status``, ``raw_description``, ``occurred_at``,
``location``, ``time_precision``), within the same limits as the trial's first result.
"""

from __future__ import annotations

import json
import re
import unicodedata
from datetime import UTC, datetime, timedelta, timezone
from typing import Any

#: The most of an answer read, the most events sent, and the most bytes they may take (the
#: trial's first result has the same bound: ``trial_harness.MAX_RESULT_BYTES``).
MAX_ANSWER_CHARS = 600_000
MAX_EVENTS = 200
MAX_RESULT_BYTES = 256 * 1024
#: The most JSON values looked at: a hostile answer cannot make the walk long.
MAX_NODES = 50_000
MAX_DEPTH = 12
#: A time without its zone is the courier's local time; the couriers served are Indian (as the
#: adapters' ``india.py`` assumes).
LOCAL = timezone(timedelta(hours=5, minutes=30))

_TIME_KEYS = ("datetime", "timestamp", "date", "time", "scandt", "scan_dt", "dt")
_STATUS_KEYS = ("status", "activity", "event", "action", "scan", "checkpoint")
_TEXT_KEYS = ("description", "remark", "detail", "message", "comment", "narration", "reason")
_PLACE_KEYS = ("location", "city", "place", "branch", "hub", "office", "station", "centre", "center")
#: Keys that hold a parcel's own number (an AWB, a docket): an item with another value under one
#: is another parcel's, never a scan of the requester's.
_PARCEL_KEYS = ("awb", "waybill", "consignment", "docket", "cnote", "cn_no", "cnno", "track", "lr_no", "lrno")
_PARCEL_EXACT = ("number", "no", "cn", "lr")
_NOT_PARCEL = ("phone", "mobile", "contact", "pin", "zip", "otp", "url", "link")
_NUMBER_LIKE = re.compile(r"(?=[^\d]*\d)[A-Za-z0-9-]{4,40}")
_NOT_PLACE = ("origin", "destination", "consignee", "consignor", "shipper", "receiver", "sender")
_MONTHS = {m: i for i, m in enumerate(
    ("jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"), 1)}  # fmt: skip

_ISO = re.compile(
    r"(\d{4})-(\d{2})-(\d{2})(?:[T ](\d{1,2}):(\d{2})(?::(\d{2})(?:\.\d{1,9})?)?\s?(Z|[+-]\d{2}:?\d{2})?)?"
)
_DAY_FIRST = re.compile(r"(\d{1,2})[-/.](\d{1,2})[-/.](\d{4})")
_YEAR_FIRST = re.compile(r"(\d{4})/(\d{1,2})/(\d{1,2})")
_NAMED = re.compile(r"(\d{1,2})[\s-]([A-Za-z]{3})[A-Za-z]*,?[\s-](\d{4})")
_NAMED_US = re.compile(r"([A-Za-z]{3})[A-Za-z]*\s(\d{1,2}),?\s(\d{4})")
_CLOCK = re.compile(r"(\d{1,2}):(\d{2})(?::(\d{2}))?\s?([AaPp][Mm])?")


def _shown(text: str, limit: int) -> str:
    """Plain text: no control character or direction mark (the Engine refuses them), spaces
    folded, at most ``limit`` characters."""
    kept = "".join(" " if unicodedata.category(c) in ("Cc", "Cf", "Zl", "Zp") else c for c in text)
    return " ".join(kept.split())[:limit]


def _clock(text: str) -> tuple[int, int, int] | None:
    match = _CLOCK.search(text)
    if match is None:
        return None
    hour, minute, second = int(match.group(1)), int(match.group(2)), int(match.group(3) or 0)
    half = (match.group(4) or "").lower()
    if half:
        if not 1 <= hour <= 12:
            return None
        hour = hour % 12 + (12 if half == "pm" else 0)
    if hour > 23 or minute > 59 or second > 59:
        return None
    return hour, minute, second


def _day(text: str) -> tuple[int, int, int, str] | None:
    """(year, month, day, the rest of the text) of the first date in ``text``."""
    for pattern, order in ((_YEAR_FIRST, "ymd"), (_DAY_FIRST, "dmy")):
        match = pattern.search(text)
        if match:
            a, b, c = (int(g) for g in match.groups())
            year, month, day = (a, b, c) if order == "ymd" else (c, b, a)
            return year, month, day, text[match.end() :]
    for pattern, named_first in ((_NAMED, False), (_NAMED_US, True)):
        match = pattern.search(text)
        if match:
            if named_first:
                month_name, day_text, year_text = match.groups()
            else:
                day_text, month_name, year_text = match.groups()
            named = _MONTHS.get(month_name.lower())
            if named is None:
                return None
            return int(year_text), named, int(day_text), text[match.end() :]
    return None


def parse_time(value: Any, extra_clock: str = "") -> tuple[datetime, str] | None:
    """(the instant, "exact" or "date") a courier's time value stands for; None when it cannot be
    read for sure. ``extra_clock``: a separate time field beside a date-only one."""
    if isinstance(value, bool):
        return None
    if isinstance(value, (int, float)):
        seconds = float(value) / (1000 if value > 1e11 else 1)
        try:
            return datetime.fromtimestamp(seconds, UTC), "exact"
        except (OverflowError, OSError, ValueError):
            return None
    if not isinstance(value, str) or not 6 <= len(value) <= 60:
        return None
    text = value.strip()
    iso = _ISO.fullmatch(text)
    try:
        if iso:
            year, month, day = int(iso.group(1)), int(iso.group(2)), int(iso.group(3))
            if iso.group(4) is None:
                clock = _clock(extra_clock) if extra_clock else None
                if clock is None:
                    return datetime(year, month, day, tzinfo=LOCAL), "date"
                return datetime(year, month, day, *clock, tzinfo=LOCAL), "exact"
            zone = iso.group(7)
            tz: timezone = LOCAL
            if zone == "Z":
                tz = UTC
            elif zone:
                sign = -1 if zone[0] == "-" else 1
                digits = zone[1:].replace(":", "")
                tz = timezone(sign * timedelta(hours=int(digits[:2]), minutes=int(digits[2:])))
            return datetime(
                year, month, day, int(iso.group(4)), int(iso.group(5)), int(iso.group(6) or 0), tzinfo=tz
            ), "exact"
        found = _day(text)
        if found is None:
            return None
        year, month, day, rest = found
        clock = _clock(rest) or (_clock(extra_clock) if extra_clock else None)
        if clock is None:
            return datetime(year, month, day, tzinfo=LOCAL), "date"
        return datetime(year, month, day, *clock, tzinfo=LOCAL), "exact"
    except ValueError:
        return None


def _key_has(key: str, words: tuple[str, ...]) -> bool:
    folded = key.casefold().replace("-", "_")
    return any(word in folded for word in words)


def _event(item: dict[str, Any]) -> dict[str, Any] | None:
    """One event of a list item, or None when it has no time or no status-like text."""
    texts = {
        str(k): v for k, v in list(item.items())[:60] if isinstance(v, str) and 0 < len(v.strip()) <= 2000
    }
    times = [k for k in item if isinstance(k, str) and _key_has(k, _TIME_KEYS)]
    clocks = [k for k in times if _key_has(k, ("time",)) and not _key_has(k, ("date", "stamp"))]
    found: tuple[datetime, str] | None = None
    for key in sorted(times, key=lambda k: k in clocks):
        extra = next((str(item[c]) for c in clocks if c != key and isinstance(item[c], str)), "")
        found = parse_time(item[key], extra)
        if found is not None:
            break
    if found is None:
        return None
    at, precision = found
    now = datetime.now(UTC)
    if not (datetime(2000, 1, 1, tzinfo=UTC) <= at <= now + timedelta(days=2)):
        return None

    def word_text(keys: tuple[str, ...]) -> str | None:
        for key, value in texts.items():
            if key in times or not _key_has(key, keys) or _key_has(key, ("code", "id", "date", "time")):
                continue
            shown = _shown(value, 2000)
            if re.search(r"[A-Za-z]", shown) and parse_time(shown) is None:
                return shown
        return None

    status, text = word_text(_STATUS_KEYS), word_text(_TEXT_KEYS)
    if status is None and text is None:
        return None
    event: dict[str, Any] = {"raw_status": (status or text or "")[:200]}
    if status is not None and text is not None and text != status:
        event["raw_description"] = text
    for key, value in texts.items():
        if _key_has(key, _PLACE_KEYS) and not _key_has(key, _NOT_PLACE) and key not in times:
            place = _shown(value, 200)
            if place:
                event["location"] = {"raw": place}
                break
    # With its offset: a date is its local midnight, a whole minute as the contract wants.
    event["occurred_at"] = at.isoformat(timespec="seconds").replace("+00:00", "Z")
    event["time_precision"] = precision
    return event


def _walk(data: Any) -> tuple[list[list[dict[str, Any]]], bool]:
    """Every list of objects in ``data`` (bounded), and whether the walk stopped early."""
    lists: list[list[dict[str, Any]]] = []
    stack: list[tuple[Any, int]] = [(data, 0)]
    seen = 0
    while stack:
        value, depth = stack.pop()
        seen += 1
        if seen > MAX_NODES or depth > MAX_DEPTH:
            return lists, True
        if isinstance(value, dict):
            stack.extend((v, depth + 1) for v in list(value.values())[:500])
        elif isinstance(value, list):
            if value and all(isinstance(item, dict) for item in value[:1000]):
                lists.append(value[:1000])
            stack.extend((v, depth + 1) for v in value[:1000])
    return lists, False


def _folded(value: Any) -> str | None:
    """A text or whole number, spaces and case aside; None for anything else."""
    if isinstance(value, bool) or not isinstance(value, (str, int)):
        return None
    return re.sub(r"\s", "", str(value)).casefold()


def _other_parcels(items: list[dict[str, Any]], number: str) -> bool:
    """Whether ``items`` look like a list of parcels rather than one parcel's scans: an item
    carries another parcel's number (under a key such as ``awb``), or only some carry the
    requester's (2026-12-09: a list of two parcels was read as one's scans)."""
    wanted = _folded(number)
    carrying = 0
    for item in items:
        values = list(item.items())[:60]
        if any(_folded(value) == wanted for _, value in values):
            carrying += 1
        for key, value in values:
            folded_key = str(key).casefold().replace("-", "_")
            if _key_has(folded_key, _NOT_PARCEL):
                continue
            if not (_key_has(folded_key, _PARCEL_KEYS) or folded_key in _PARCEL_EXACT):
                continue
            shown = _folded(value)
            if shown is not None and _NUMBER_LIKE.fullmatch(shown) and shown != wanted:
                return True
    return 0 < carrying < len(items)


def _names(data: Any, number: str) -> bool:
    """Whether some value of ``data`` is the number (spaces and case aside)."""
    wanted = re.sub(r"\s", "", number).casefold()
    stack, seen = [data], 0
    while stack and seen < MAX_NODES:
        value = stack.pop()
        seen += 1
        if isinstance(value, dict):
            stack.extend(list(value.values())[:500])
        elif isinstance(value, list):
            stack.extend(value[:1000])
        elif (
            isinstance(value, (str, int))
            and not isinstance(value, bool)
            and re.sub(r"\s", "", str(value)).casefold() == wanted
        ):
            return True
    return False


def events_from_answer(text: str, content_type: str, number: str) -> list[dict[str, Any]] | None:
    """The events an answer holds for ``number``, oldest first; None when they cannot be read
    for sure (not JSON, the number not in it, no list of events, two that disagree, or a list
    of several parcels)."""
    if len(text) > MAX_ANSWER_CHARS or len(number.strip()) < 4:
        return None
    body = text.strip()
    if "json" not in content_type.casefold() and not body.startswith(("{", "[")):
        return None
    try:
        data = json.loads(body)
    except (ValueError, RecursionError):
        return None
    if not _names(data, number):
        return None
    lists, cut = _walk(data)
    if cut:
        return None
    readable: list[list[dict[str, Any]]] = []
    for items in lists:
        if _other_parcels(items, number):
            continue
        events = [_event(item) for item in items]
        if events and all(event is not None for event in events):
            readable.append([e for e in events if e is not None])
    if not readable:
        return None
    best = max(readable, key=len)
    if any(
        len(other) == len(best) and other != best for other in readable
    ):  # two lists alike in length that disagree: which is the shipment's is not sure
        return None
    best = sorted(best, key=lambda e: datetime.fromisoformat(str(e["occurred_at"]).replace("Z", "+00:00")))
    if len(best) > MAX_EVENTS:
        best = best[-MAX_EVENTS:]
    if len(json.dumps(best)) > MAX_RESULT_BYTES:
        return None
    return best
