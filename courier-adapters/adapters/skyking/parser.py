"""Turns a SkyKing tracking answer (JSON) into events. No network access here.

PROVISIONAL: no real tracking answer was available when this was written. The field names
(``DateTime``, ``Location``, ``Status``) come from the courier's own tracking-page script; the
reading of the answer is unconfirmed until a real shipment has been seen.

The answer is untrusted input: it is read as data only; nothing in it is executed or followed.
"""

from __future__ import annotations

from typing import Any

from courier_adapter_sdk import Adapter, Location, SchemaDrift, ShipmentNotFound
from courier_adapter_sdk.contracts import TrackingEvent
from courier_adapter_sdk.dates import event, undated_event

from ..india import status_code


def _text(row: dict[str, Any], field: str) -> str:
    value = row.get(field)
    if value is None:
        return ""
    if not isinstance(value, (str, int, float)):
        raise SchemaDrift(f"the field {field!r} is not a text")
    return str(value).strip()


def parse_tracking_answer(data: Any, adapter: Adapter) -> list[TrackingEvent]:
    """A list of scan rows becomes events; an empty list means the number is unknown."""
    if not isinstance(data, list):
        raise SchemaDrift("the tracking answer is not a list")
    if not data:
        raise ShipmentNotFound("SkyKing has no record of this consignment")
    events: list[TrackingEvent] = []
    for row in data:
        if not isinstance(row, dict):
            raise SchemaDrift("a tracking row is not an object")
        if "Status" not in row:
            raise SchemaDrift("a tracking row has no Status field")
        status = _text(row, "Status")
        if not status:
            continue
        when = _text(row, "DateTime")
        place = _text(row, "Location")
        location = Location(city=place[:200], raw=place[:500]) if place else None
        code = status_code(status)
        if when:
            events.append(event(code, when, adapter=adapter, raw_description=status, location=location))
        else:
            events.append(undated_event(code))
    if not events:
        raise ShipmentNotFound("SkyKing has no record of this consignment")
    return events
