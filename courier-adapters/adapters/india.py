"""Helpers for adapters of Indian couriers: local time and status wording. The AI repair
service hands them to every adapter it writes (status_code() is what its rules ask for).

Indian courier sites and APIs give times as local time (IST) without saying so, and most
describe a status in free text. Both are untrusted input and are treated as data only.
"""

from __future__ import annotations

import re
from datetime import UTC, datetime, timedelta, timezone
from typing import Any

from courier_adapter_sdk import Location, ParseError, SchemaDrift

IST = timezone(timedelta(hours=5, minutes=30))

# Day first, as written in India. A value such as 03-04-2026 is therefore 3 April.
_FORMATS = (
    "%d-%m-%Y %H:%M:%S",
    "%d-%m-%Y %H:%M",
    "%d-%m-%Y %I:%M:%S %p",
    "%d-%m-%Y %I:%M %p",
    "%d-%m-%Y",
    "%d-%m-%y %H:%M",
    "%d-%m-%y",
    "%d %b %Y %H:%M:%S",
    "%d %b %Y %H:%M",
    "%d %b %Y %I:%M %p",
    "%d %b %Y",
    "%d %B %Y %H:%M",
    "%d %B %Y",
)


def local_time(value: Any) -> datetime:
    """A provider's date and time, understood as IST unless it names an offset, in UTC."""
    if not isinstance(value, str) or not value.strip():
        raise SchemaDrift("an event has no date")
    text = re.sub(r"\s+", " ", value.replace(",", " ")).strip()
    text = re.sub(r"\s*\b(IST|hrs|Hrs)\b\.?$", "", text)
    parsed: datetime | None = None
    try:
        parsed = datetime.fromisoformat(text.replace("Z", "+00:00"))
    except ValueError:
        # 25/11/2026, 25.11.2026 and 25-Nov-2026 are all written with dashes or spaces here.
        plain = re.sub(r"(?<=\d)[/.](?=\d)", "-", text)
        plain = re.sub(r"(?<=\d)-(?=[A-Za-z])|(?<=[A-Za-z])-(?=\d)", " ", plain)
        plain = re.sub(r"(?i)(?<=\d)(am|pm)$", r" \1", plain)
        for layout in _FORMATS:
            try:
                parsed = datetime.strptime(plain, layout)
                break
            except ValueError:
                continue
    if parsed is None:
        # The value is not quoted: it comes from the provider and goes into a message.
        raise ParseError("an event has a date in an unknown format")
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=IST)
    return parsed.astimezone(UTC)


# Words that turn a status around ("could not be delivered", "unable to deliver").
_NEGATION = re.compile(
    r"\b(not|never|cannot|can ?t|couldn ?t|could not|wasn ?t|isn ?t|unable|failed|failure|unsuccessful)\b"
)

#: "Not yet delivered", "yet to be delivered": on its way, though the wording has a negation.
_YET = re.compile(r"\b(not yet|yet to be|to be) delivered\b")

# Checked in this order: "un-delivered" and "out for delivery" both contain "deliver", and a
# shipment that is "yet to be delivered" is on its way, not undelivered.
#: A return that has ended: back with the sender. RETURNED is final and stops all lookups,
#: so only this wording counts (bug fixes 2, item 5); "return initiated", "RTO in transit" or
#: "returned to hub" are not the end.
_RETURNED = re.compile(
    r"\breturn(ed)?\W+(back\W+)?to\W+(the\W+)?(shipper|origin|sender|consignor|seller|vendor)\b"
    r"|\b(rto|return)\W+(delivered|completed|received by (shipper|sender|consignor|seller))\b"
    r"|\bdelivered\W+(back\W+)?to\W+(the\W+)?(shipper|origin|sender|consignor|seller|vendor)\b"
)
#: Any other mention of a return: passed on as written, for a person to map.
_RETURN_MENTIONED = re.compile(r"\brto\b|\breturn")
#: A negation shortly before the return, in the same clause ("not returned to shipper",
#: "could not be returned"; not "delivery failed, returned to origin").
_RETURN_NEGATED = re.compile(
    r"\b(not|never|cannot|can ?t|couldn ?t|could not|wasn ?t|isn ?t|unable|failed)\b"
    r"( +\w+){0,2}? +(return|rto)"
)

_VOCABULARY: tuple[tuple[str, re.Pattern[str]], ...] = (
    ("returned", _RETURNED),
    ("in-transit", _YET),
    (
        "undelivered",
        re.compile(
            r"\bun ?deliver(ed|able)\b|\bnon ?deliver(y|ed)\b|\brefused\b"
            r"|\bdeliver\w* (attempt\w*|failed|failure|unsuccessful|exception)\b"
            r"|\b(attempted|failed|unsuccessful) deliver"
            # A negation up to four words before "deliver": "could not be delivered",
            # "not delivered", "unable to deliver", "failed to deliver".
            r"|\b(not|never|cannot|can ?t|couldn ?t|wasn ?t|isn ?t|unable|failed)\b(\W+\w+){0,3}?\W+deliver"
        ),
    ),
    ("out-for-delivery", re.compile(r"out for delivery|\bofd\b")),
    ("delivered", re.compile(r"\bdelivered\b")),
    ("picked-up", re.compile(r"\bpicked\b|pick ?up done|\bcollected\b")),
    ("booked", re.compile(r"\bbooked\b|\bbooking\b|\bmanifest|\bgenerated\b")),
    (
        "in-transit",
        re.compile(
            r"transit|\bdispatched\b|\bforwarded\b|\barrived\b|\breached\b|\breceived at\b"
            r"|\bdeparted\b|\bloaded\b|\bunloaded\b|\bin ?scan\b|\bout ?scan\b"
        ),
    ),
)
#: Codes whose own patterns already read negations; any other code is not trusted when the
#: wording contains one ("Shipment not picked up" is not "picked-up").
_READS_NEGATION = {"undelivered", "returned"}


def status_code(text: str) -> str:
    """A fixed code for a status described in free text, or the text itself.

    The Engine maps raw statuses one by one, which free text ("Arrived at Salem hub") would
    make impossible. So wording that is recognized is reduced to one of seven codes. Wording
    that is not recognized is passed on unchanged: it then shows up in the Engine's list of
    unmapped statuses, where a person decides what it means. So is wording with a negation
    that no pattern reads ("delivery not possible today"): a wrong "delivered" is final and
    stops all further lookups, a status left for a person is not.
    """
    words = re.sub(r"[-_]+", " ", text.lower()).replace("'", "").replace("\u2019", "")
    negated = _NEGATION.search(words) is not None
    if _RETURN_MENTIONED.search(words) and (
        _RETURNED.search(words) is None or _RETURN_NEGATED.search(words) is not None
    ):
        return text[:200]
    for code, pattern in _VOCABULARY:
        if pattern.search(words):
            trusted = code in _READS_NEGATION or pattern is _YET
            if negated and not trusted:
                return text[:200]
            return code
    return text[:200]


def place(value: Any) -> Location | None:
    """A location of which only the provider's own wording is known."""
    if not isinstance(value, str) or not value.strip():
        return None
    text = re.sub(r"\s+", " ", value).strip()
    return Location(city=text[:200], country="IN", raw=text[:500])
