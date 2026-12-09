"""Message envelope and the field types shared by every message.

These models mirror the JSON Schemas in ``courier-contracts/schemas/v1``. The schemas are the
source of truth; ``tests/test_contracts.py`` runs the shared fixtures through these models
and validates everything the SDK produces against the schemas.
"""

from __future__ import annotations

import os
import re
import time
import unicodedata
import uuid
from datetime import UTC, datetime
from typing import Annotated, Any

from pydantic import (
    AfterValidator,
    BaseModel,
    BeforeValidator,
    ConfigDict,
    Field,
    PlainSerializer,
    StringConstraints,
)

SCHEMA_VERSION = "1.0"

_TIMESTAMP = re.compile(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(\.[0-9]{1,9})?Z$")


def _parse_timestamp(value: Any) -> Any:
    """Accept only the contract's form: UTC with a ``Z`` suffix (never ``+00:00``)."""
    if isinstance(value, datetime):
        if value.tzinfo is None:
            raise ValueError("timestamp must be timezone-aware")
        return value.astimezone(UTC)
    if not isinstance(value, str) or not _TIMESTAMP.match(value):
        raise ValueError("timestamp must be UTC in the form YYYY-MM-DDTHH:MM:SS[.fff]Z")
    # Python accepts at most microseconds; extra digits are truncated, not rounded.
    head, _, fraction = value[:-1].partition(".")
    return datetime.fromisoformat(f"{head}.{fraction[:6] or '0'}+00:00")


def _format_timestamp(value: datetime) -> str:
    return value.astimezone(UTC).strftime("%Y-%m-%dT%H:%M:%S.%fZ")


UtcTimestamp = Annotated[
    datetime,
    BeforeValidator(_parse_timestamp),
    PlainSerializer(_format_timestamp, return_type=str),
]
# Lowercase only, as the schema requires. Kept as text so it round-trips unchanged.
UuidStr = Annotated[
    str, StringConstraints(pattern=r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$")
]
Key = Annotated[str, StringConstraints(pattern=r"^[a-z][a-z0-9_]{0,49}$")]
Version = Annotated[str, StringConstraints(pattern=r"^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.-]+)?$")]
# Characters that cannot be part of a printed number and can hide or reorder text: control,
# format (invisible, text direction), line and paragraph separators, private use, surrogates.
# The same stable categories as the Engine's `tracking_number::forbidden`; unassigned code
# points are allowed on purpose, since Python's and Rust's Unicode tables differ in age.
_FORBIDDEN_CATEGORIES = frozenset({"Cc", "Cf", "Zl", "Zp", "Co", "Cs"})


def _forbidden(char: str) -> bool:
    code = ord(char)
    return (
        unicodedata.category(char) in _FORBIDDEN_CATEGORIES
        or 0xFDD0 <= code <= 0xFDEF
        or code & 0xFFFE == 0xFFFE
        # The whole invisible-operator block, its unassigned U+2065 too, as the Engine and the
        # database refuse it.
        or 0x2060 <= code <= 0x206F
    )


def _tracking_number(value: str) -> str:
    """The Engine's `is_tracking_number`: any printable text of 1 to 100 characters, no space
    at either end, never two in a row, no space but U+0020, nothing forbidden. Hand-written,
    not a ``pattern=``: pydantic's regex dialect differs from Python's and Rust's."""
    if not 1 <= len(value) <= 100:
        raise ValueError("tracking number must be 1 to 100 characters")
    if value[0] == " " or value[-1] == " " or "  " in value:
        raise ValueError("tracking number has a space at an end or two in a row")
    for char in value:
        if _forbidden(char) or (char != " " and unicodedata.category(char) == "Zs"):
            raise ValueError("tracking number holds a control, invisible or direction character")
    return value


TrackingNumber = Annotated[str, AfterValidator(_tracking_number)]
Attempt = Annotated[int, Field(ge=1, strict=True)]


def new_id() -> str:
    """A time-ordered UUID (version 7, RFC 9562), lowercase.

    Built by hand because ``uuid.uuid7`` only exists from Python 3.14: 48 bits of Unix time in
    milliseconds followed by random bits from the operating system.
    """
    value = (time.time_ns() // 1_000_000) << 80 | int.from_bytes(os.urandom(10))
    value = (value & ~(0xF << 76)) | (0x7 << 76)  # version 7
    value = (value & ~(0x3 << 62)) | (0x2 << 62)  # RFC variant
    return str(uuid.UUID(int=value))


def utc_now() -> datetime:
    return datetime.now(UTC)


class Contract(BaseModel):
    """Base for all contract models: unknown fields are ignored (minor-version tolerance)."""

    model_config = ConfigDict(extra="ignore", frozen=True)


class Envelope[P: BaseModel](Contract):
    """Wrapper around every message."""

    message_id: UuidStr
    type: str
    # Only major version 1 is understood; an unknown major version is rejected.
    schema_version: Annotated[str, StringConstraints(pattern=r"^1\.(0|[1-9][0-9]*)$")]
    occurred_at: UtcTimestamp
    correlation_id: UuidStr
    causation_id: UuidStr | None = None
    producer: Annotated[str, StringConstraints(min_length=1, max_length=100)]
    payload: P

    def to_bytes(self) -> bytes:
        return self.model_dump_json(exclude_none=False).encode()
