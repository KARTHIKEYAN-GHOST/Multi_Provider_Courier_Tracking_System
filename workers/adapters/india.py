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
    "%d-%m-%y %H:%M:%S",
    "%d-%m-%y %H:%M",
    "%d-%m-%y %I:%M:%S %p",
    "%d-%m-%y %I:%M %p",
    "%d-%m-%y",
    "%d %b %Y %H:%M:%S",
    "%d %b %Y %H:%M",
    "%d %b %Y %I:%M:%S %p",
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
    # "IST", "hrs", "Hrs", "HRS" (bug fixes 9: the last was not read).
    text = re.sub(r"(?i)\s*\b(ist|hrs)\b\.?$", "", text)
    parsed: datetime | None = None
    try:
        parsed = datetime.fromisoformat(text.replace("Z", "+00:00"))
    except ValueError:
        # 25/11/2026, 25.11.2026 and 25-Nov-2026 are all written with dashes or spaces here.
        plain = re.sub(r"(?<=\d)[/.](?=\d)", "-", text)
        plain = re.sub(r"(?<=\d)-(?=[A-Za-z])|(?<=[A-Za-z])-(?=\d)", " ", plain)
        plain = re.sub(r"(?i)(?<=\d)(am|pm)$", r" \1", plain)
        # "Sept" is how September is often shortened; strptime knows only "Sep" (bug fixes 9).
        plain = re.sub(r"(?i)\bsept\b", "Sep", plain)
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
_SENDER = r"(shipper|sender|consignor|seller|vendor)"
#: A return that has ended: back with the sender. RETURNED is final and stops all lookups,
#: so it is read only when the whole status is one of these forms, apart from a few neutral
#: words before it and dates, times and closing words after it (bug fixes 2, item 5; bug
#: fixes 3). Anything else that mentions a return ("Return to origin initiated", "Will be
#: returned to shipper", "Returned to origin - OFD", "Return not delivered to shipper") is
#: passed on as written, for a person to map. "Returned to origin" alone is not final either:
#: it is often written while the parcel is still on its way back to the origin hub.
_ENDED_RETURN = re.compile(
    rf"returned (back )?to (the )?{_SENDER}"
    r"|(rto|rts|return) (delivered|completed)"
    rf"|(rto|rts|return|returned) (back )?to (the )?(origin|{_SENDER[1:-1]}) (delivered|completed)"
    rf"|(rto|rts|return) (delivered|received) (back )?(to|by) (the )?{_SENDER}"
    r"|delivered (back )?to (the )?(shipper|sender|consignor)"
)
_BEFORE_ENDED = re.compile(
    r"((shipment|consignment|parcel|package|order|item|the|has|have|been|is|was|successfully"
    r"|delivery failed|delivery unsuccessful|undelivered|not delivered) )*"
)
_AFTER_ENDED = re.compile(
    r"( (successfully|on|dated|date|at|\d[\d:]*|am|pm|ist|hrs|jan|feb|mar|apr|may|jun|jul|aug"
    r"|sep|sept|oct|nov|dec|january|february|march|april|june|july|august|september|october"
    r"|november|december))*"
)
#: One ended form, then only what may follow it (tried together, so that every form is tried).
_ENDED_WHOLE = re.compile(f"(?:{_ENDED_RETURN.pattern})(?:{_AFTER_ENDED.pattern})")
#: "Delivered to" someone or somewhere that is not the recipient: the sender's side, a place
#: on the way, another carrier. Never DELIVERED; RETURNED only as an ended form above.
_DELIVERED_ELSEWHERE = re.compile(
    rf"\bdelivered\W+(back\W+)?to\W+(the\W+)?(origin|{_SENDER[1:-1]}|courier|partner|3pl|carrier|agent"
    r"|franchise|associate)\b"
    r"|\bdelivered\W+(back\W+)?(to|at)\W+(\w+\W+){0,3}?(hub|dc|facility|warehouse|gateway|terminal|depot)\b"
    r"|\bdelivered\W+(back\W+)?to\W+(the\W+)?senders\b"
    # A handover on the way, to a place or another carrier.
    r"|\bdelivered\W+to\W+(the\W+)?(\w+\W+){0,2}?(centre|center|branch|post\W+office|india\W+post|carriers?"
    r"|co\W*loaders?|transporters?|vendors?|franchisees?|agents?|partners?)\b"
)
#: A delivery to the wrong place or person: not done, and for a person to look at.
_MISDELIVERED = re.compile(
    r"\bmis\W?deliver|\bwrong(ly)?\W+deliver|\bdeliver\w*\W+to\W+(an?\W+|the\W+)?(wrong|incorrect)\b"
)
#: Wording that makes a delivery not (yet, or not wholly) done: "will be delivered tomorrow",
#: "partially delivered", "1 of 2 pieces delivered". DELIVERED is final, so it is passed on.
_NOT_DONE = re.compile(
    r"\b(will|shall|would|being|likely|scheduled|planned|about to|partially|partly|partial|part)\b"
    # "1 of 2", "(1/2)", "2/3 pieces"; not a date such as 25/11/2026.
    r"|\b\d+ ?(of|out of) ?\d+\b|\( ?\d+ ?/ ?\d+ ?\)"
    r"|\b\d+ ?/ ?\d+ ?(pieces?|pcs|packages?|items?|boxes|box|parcels?|shipments?|mps)\b"
)
#: Any other mention of a return: passed on as written, for a person to map.
_RETURN_MENTIONED = re.compile(r"\brt[os]\b|\breturn")
_VOCABULARY: tuple[tuple[str, re.Pattern[str]], ...] = (
    # (A return, ended or not, is decided in status_code before these.)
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
_READS_NEGATION = {"undelivered"}


def _return_ended(words: str) -> bool:
    """Whether the whole status says a return ended (see _ENDED_RETURN). When in doubt it has
    not: the text is then passed on for a person to map, which is never final."""
    plain = re.sub(r"[^a-z0-9:]+", " ", words).strip()
    start = _BEFORE_ENDED.match(plain)
    core = plain[start.end() if start else 0 :]
    return _ENDED_WHOLE.fullmatch(core) is not None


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
    words = re.sub(r"\br\W?t\W?([os])\b\.?", r"rt\1", words)  # "R.T.O." is RTO
    negated = _NEGATION.search(words) is not None
    if _RETURN_MENTIONED.search(words) or _DELIVERED_ELSEWHERE.search(words):
        # Decided here and only here: "delivered back to the shipper hub" names no return
        # but must not reach "delivered" or "returned" below either.
        return "returned" if _return_ended(words) else text[:200]
    for code, pattern in _VOCABULARY:
        if pattern.search(words):
            trusted = code in _READS_NEGATION or pattern is _YET
            if negated and not trusted:
                return text[:200]
            if code == "delivered" and (_NOT_DONE.search(words) or _MISDELIVERED.search(words)):
                return text[:200]
            return code
    return text[:200]


def place(value: Any) -> Location | None:
    """A location of which only the provider's own wording is known."""
    if not isinstance(value, str) or not value.strip():
        return None
    text = re.sub(r"\s+", " ", value).strip()
    # The country is said once, in its own field: "Coimbatore, IN" is the city Coimbatore
    # (bug fixes 9). The provider's own wording stays in raw.
    city = re.sub(r"(?i),\s*(in|india)$", "", text).strip() or text
    return Location(city=city[:200], country="IN", raw=text[:500])
