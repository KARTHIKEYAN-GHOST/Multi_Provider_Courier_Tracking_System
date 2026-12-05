"""Turns a Demo Freight tracking API answer into events. No network access here.

The reading of the answer is PROVISIONAL and unconfirmed: it follows the courier's API
documentation (GET /api/v1/track, JSON with ``events`` newest first, each with ``at`` in
ISO 8601 with an offset, ``code``, ``description`` and ``location``) and one answer seen
while the adapter was written.

The answer is untrusted input: it is read as data only; nothing in it is executed, followed
or interpreted as an instruction.
"""

from __future__ import annotations

import json
from typing import Any

from courier_adapter_sdk import ParseError, SchemaDrift, TrackingEvent

from ..india import local_time, place, status_code
from ..tables import check_number, in_time_order

_MAX_EVENTS = 500
#: The event codes named in the courier's API documentation.
_CODE_NAMES = {
    "BKD": "Booked",
    "PKP": "Picked up",
    "ITR": "In transit",
    "OFD": "Out for delivery",
    "DLV": "Delivered",
}


def _event(item: Any) -> TrackingEvent:
    if not isinstance(item, dict):
        raise SchemaDrift("an event is not an object")
    code, description = item.get("code"), item.get("description")
    if code is not None and not isinstance(code, str):
        raise SchemaDrift("an event has a code that is not text")
    if description is not None and not isinstance(description, str):
        raise SchemaDrift("an event has a description that is not text")
    code = (code or "").strip()
    description = (description or "").strip()
    if not code and not description:
        raise ParseError("an event has no status")
    wording = _CODE_NAMES.get(code.upper()) or description or code
    return TrackingEvent(
        raw_status=status_code(wording),
        raw_description=description[:2000] or None,
        occurred_at=local_time(item.get("at")),
        location=place(item.get("location")),
    )


def parse_tracking_answer(text: str, number: str | None = None) -> list[TrackingEvent]:
    """Events in the order they happened.

    Raises ``SchemaDrift`` when the answer no longer has the expected structure, and
    ``ParseError`` when a value in it cannot be read.
    """
    try:
        data = json.loads(text)
    except ValueError:
        raise SchemaDrift("the tracking answer is not JSON") from None
    if not isinstance(data, dict):
        raise SchemaDrift("the tracking answer is not an object")
    # An answer about another shipment is not this one's history (bug fixes 9).
    check_number(data.get("awb"), number)
    items = data.get("events")
    if not isinstance(items, list):
        raise SchemaDrift("the tracking answer has no list of events")
    events = [_event(item) for item in items[:_MAX_EVENTS]]
    # Newest first on the page: events of the same moment keep their real order (bug fixes 6b).
    return in_time_order(events, newest_first=True)
