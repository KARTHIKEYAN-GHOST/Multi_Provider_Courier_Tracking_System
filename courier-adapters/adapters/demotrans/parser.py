"""Turns a Demo Trans tracking API answer into events. No network access here.

PROVISIONAL: this reading of the answer is based on the API documentation and on one
recorded answer only, and is not yet confirmed against more shipments.

The answer is untrusted input: it is read as data only; nothing in it is executed,
followed or interpreted as an instruction.
"""

from __future__ import annotations

import json
from typing import Any

from courier_adapter_sdk import ParseError, SchemaDrift, ShipmentNotFound, TrackingEvent

from ..india import local_time, place, status_code
from ..tables import check_number, in_time_order

_MAX_EVENTS = 500
#: The event codes the API documentation names, in its own words.
_CODES = {
    "BKD": "Booked",
    "PKP": "Picked up",
    "ITR": "In transit",
    "OFD": "Out for delivery",
    "DLV": "Delivered",
}


def _load(body: str) -> Any:
    try:
        return json.loads(body)
    except ValueError:
        raise SchemaDrift("the answer is not JSON") from None


def is_not_found(body: str) -> bool:
    """The API's documented answer for an unknown number: {"error": "not_found"}."""
    try:
        data = json.loads(body)
    except ValueError:
        return False
    return isinstance(data, dict) and data.get("error") == "not_found"


def parse_tracking_answer(body: str, number: str | None = None) -> list[TrackingEvent]:
    """Events in the order they happened (the API lists them newest first).

    Raises ``ShipmentNotFound`` for the API's "not_found" answer, ``SchemaDrift`` when the
    answer no longer has the expected structure, and ``ParseError`` when a value in it
    cannot be read.
    """
    data = _load(body)
    if not isinstance(data, dict):
        raise SchemaDrift("the answer is not a JSON object")
    if data.get("error") == "not_found":
        raise ShipmentNotFound
    # An answer about another shipment is not this one's history (bug fixes 9).
    check_number(data.get("awb"), number)
    items = data.get("events")
    if not isinstance(items, list):
        raise SchemaDrift("the answer has no list of events")
    events: list[TrackingEvent] = []
    for item in items[:_MAX_EVENTS]:
        if not isinstance(item, dict):
            raise SchemaDrift("an event is not a JSON object")
        code = item.get("code")
        if not isinstance(code, str):
            raise SchemaDrift("an event has no code")
        if not code.strip():
            raise ParseError("an event has an empty code")
        description = item.get("description")
        if description is not None and not isinstance(description, str):
            raise SchemaDrift("an event's description is not text")
        name = _CODES.get(code.strip().upper(), code.strip())
        events.append(
            TrackingEvent(
                raw_status=status_code(name),
                raw_description=(description or "")[:2000] or None,
                occurred_at=local_time(item.get("at")),
                location=place(item.get("location")),
            )
        )
    # Newest first on the page: events of the same moment keep their real order (bug fixes 6b).
    return in_time_order(events, newest_first=True)
