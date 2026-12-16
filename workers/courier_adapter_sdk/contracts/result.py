"""``job.result`` (worker → Engine): the outcome of one physical execution."""

from __future__ import annotations

import json
from enum import StrEnum
from typing import Annotated, Any, Literal, Self

from pydantic import (
    ConfigDict,
    Field,
    SerializerFunctionWrapHandler,
    StringConstraints,
    model_serializer,
    model_validator,
)

from .envelope import Contract, Envelope, UtcTimestamp
from .job import ExecutionIdentity

JOB_RESULT = "job.result"


class Outcome(StrEnum):
    SUCCESS = "SUCCESS"
    NOT_FOUND = "NOT_FOUND"
    FAILURE = "FAILURE"


class ErrorClass(StrEnum):
    """Error classes a worker may report.

    ``DELIVERY_LIMIT_EXCEEDED``, ``QUEUE_WAIT_EXCEEDED``, ``WORKER_LOST``,
    ``INTERVENTION_EXPIRED``, ``CHALLENGE_LIMIT_EXCEEDED``, ``AMBIGUOUS_LOOKUP`` and ``DISABLED`` are
    deliberately absent: only the Engine assigns them.
    """

    NETWORK_TIMEOUT = "NETWORK_TIMEOUT"
    NETWORK_CONNECT = "NETWORK_CONNECT"
    HTTP_5XX = "HTTP_5XX"
    RATE_LIMITED = "RATE_LIMITED"
    BLOCKED = "BLOCKED"
    AUTH_INVALID = "AUTH_INVALID"
    AUTH_EXPIRED = "AUTH_EXPIRED"
    PARSE_ERROR = "PARSE_ERROR"
    SCHEMA_DRIFT = "SCHEMA_DRIFT"
    ADAPTER_TIMEOUT = "ADAPTER_TIMEOUT"
    INTERNAL = "INTERNAL"
    UNKNOWN = "UNKNOWN"
    #: The session saved for a challenge is gone; the lookup has to start again.
    SESSION_LOST = "SESSION_LOST"
    #: What was asked cannot be done; the message says why, for the person who asked.
    NOT_POSSIBLE = "NOT_POSSIBLE"


class Location(Contract):
    city: Annotated[str, StringConstraints(max_length=200)] | None = None
    state: Annotated[str, StringConstraints(max_length=200)] | None = None
    country: Annotated[str, StringConstraints(max_length=200)] | None = None
    postal_code: Annotated[str, StringConstraints(max_length=50)] | None = None
    raw: Annotated[str, StringConstraints(max_length=500)] | None = None


class TrackingEvent(Contract):
    """One provider event. ``raw_status`` is the provider's own wording; the Engine normalizes it."""

    raw_status: Annotated[str, StringConstraints(min_length=1, max_length=200)]
    raw_description: Annotated[str, StringConstraints(max_length=2000)] | None = None
    occurred_at: UtcTimestamp
    location: Location | None = None
    #: How precise ``occurred_at`` is (Phase 9, A3 + A4): ``date`` when the courier shows a day
    #: only (``occurred_at`` is that day's local midnight), ``none`` when it shows no date at all
    #: (the time it was read). Build events with ``courier_adapter_sdk.dates``.
    time_precision: Literal["exact", "date", "none"] = "exact"

    @model_serializer(mode="wrap")
    def _exact_is_left_out(self, handler: SerializerFunctionWrapHandler) -> dict[str, Any]:
        # An exact time is what every event had before: it is left out, so an event of an
        # adapter that does not use dates is sent exactly as before (and older Engines read it).
        data: dict[str, Any] = handler(self)
        if data.get("time_precision") == "exact":
            del data["time_precision"]
        return data

    @model_validator(mode="after")
    def _date_is_a_whole_minute(self) -> Self:
        # A date is its local midnight: a time with seconds read as a date is a mistake.
        if self.time_precision == "date" and (self.occurred_at.second or self.occurred_at.microsecond):
            raise ValueError("a date-only event's occurred_at must be a whole minute")
        return self


class Weight(Contract):
    """The parcel's weight as the courier states it."""

    value: Annotated[float, Field(gt=0, le=1_000_000)]
    unit: Literal["kg", "g", "lb", "oz"]


class ShipmentDetails(Contract):
    """What the courier says about the parcel itself (Review_1 part 3c), on a SUCCESS only.
    Every field is optional: one left out keeps what the Engine knew. Nothing about the
    recipient is ever reported. A date without a time is given as 00:00 UTC of that date."""

    eta: UtcTimestamp | None = None
    origin: Location | None = None
    destination: Location | None = None
    weight: Weight | None = None
    #: The courier shows more (the full history) after the customer's own details: the mobile
    #: number or e-mail given at booking (then a code it sends there), or their sign-in at the
    #: courier (2026-12-10). The person is offered it after the basic result.
    more_details: Literal["mobile", "email", "login"] | None = None


class RawResponse(Contract):
    """The provider response exactly as received, kept by the Engine for debugging."""

    content_type: Annotated[str, StringConstraints(min_length=1, max_length=200)]
    body: Any


class ErrorInfo(Contract):
    # The JSON field is "class", which is a Python keyword.
    error_class: ErrorClass = Field(alias="class")
    message: Annotated[str, StringConstraints(max_length=2000)]
    retryable: bool
    retry_after_ms: Annotated[int, Field(ge=0)] | None = None

    model_config = ConfigDict(extra="ignore", frozen=True, populate_by_name=True)


class NetworkLine(Contract):
    """One sanitised request of a failed lookup (DAF Phase 3, evidence.py). Nothing beyond
    its three fields: a line with headers or a body is refused, as by the schema."""

    model_config = ConfigDict(extra="forbid", frozen=True)

    method: Literal["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS", "OTHER"]
    url: Annotated[str, Field(min_length=1, max_length=400, pattern=r"^https?://[^?#]*$")]
    status: Annotated[int, Field(ge=100, le=599)] | None = None


_FP = r"^h:([0-9a-f]{8}|REDACTED)$"
_FIELD_NAME = r"^[A-Za-z0-9_.\[\]:-]{1,64}$"


class JournalField(Contract):
    """A field of a request or an answer: its name, where it was, its per-run fingerprint and
    (requests) its shape. Never its value."""

    model_config = ConfigDict(extra="forbid", frozen=True)

    name: Annotated[str, Field(pattern=_FIELD_NAME)]
    in_: Annotated[Literal["query", "body", "json", "hidden"], Field(alias="in")]
    fp: Annotated[str, Field(pattern=_FP)]
    shape: Annotated[str, Field(pattern=r"^s:[a-z]{1,8}:[0-9]{1,4}$")] | None = None


class JournalLine(Contract):
    """One line of the network journal v2 (DAF Phase 7, M14; journal_v2.py)."""

    model_config = ConfigDict(extra="forbid", frozen=True, populate_by_name=True)

    v: Literal[2]
    seq: Annotated[int, Field(ge=1)]
    phase: Literal["request", "response"]
    req_id: Annotated[int, Field(ge=1)]
    stage: Annotated[str, Field(pattern=r"^[a-z][a-z0-9_]{0,39}$")] | None = None
    step: Annotated[str, Field(pattern=r"^[a-z][a-z0-9_]{0,39}$")] | None = None
    method: Annotated[str, Field(pattern=r"^[A-Z]{1,10}$")] | None = None
    origin: Annotated[str, Field(pattern=r"^[a-z0-9.-]{1,253}$")] | None = None
    path_template: Annotated[str, Field(pattern=r"^/[A-Za-z0-9_.{}/-]{0,199}$")] | None = None
    initiator: Literal["http", "xhr", "fetch", "document", "form", "nav", "script", "other"] | None = None
    third_party: bool | None = None
    content_type: Annotated[str, Field(pattern=r"^[a-z0-9.+/-]{1,80}$")] | None = None
    fields: list[JournalField] = Field(default_factory=list, max_length=60)
    shape_digest: Annotated[str, Field(pattern=r"^fn:[0-9a-f]{8}$")] | None = None
    status: Annotated[int, Field(ge=100, le=599)] | None = None
    download: bool | None = None
    #: DAF Phase 11 (13 §5): how long the answer took and how big the request and answer were.
    dur_ms: Annotated[int, Field(ge=0, le=3_600_000)] | None = None
    req_bytes: Annotated[int, Field(ge=0)] | None = None
    resp_bytes: Annotated[int, Field(ge=0)] | None = None


class TransportAttempt(Contract):
    """What one transport step did (DAF Phase 7, M15; transport.py). Values-free."""

    model_config = ConfigDict(extra="forbid", frozen=True)

    stage: Annotated[str, Field(pattern=r"^[a-z][a-z0-9_]{0,39}$")]
    step: Annotated[str, Field(pattern=r"^[a-z][a-z0-9_]{0,39}$")]
    transport: Literal["browser", "hybrid:tap", "hybrid:inpage", "direct"]
    mode: Literal["browser", "keepalive_browser", "shadow", "primary", "tap_compare", "fallback"]
    endpoint_id: Annotated[str, Field(pattern=r"^ep_[0-9a-f]{8}$")] | None = None
    budget_id: Annotated[str, Field(pattern=r"^[0-9a-f-]{36}$")] | None = None
    precheck_ok: bool = True
    sent: bool = False
    dur_ms: Annotated[int, Field(ge=0, le=3_600_000)] = 0
    browser_ms: Annotated[int, Field(ge=0, le=3_600_000)] | None = None
    equivalence: Literal["byte", "events", "text", "tap", "json", "csv"] | None = None
    equal: bool | None = None
    session_after: Literal["alive", "expired", "unknown"] = "unknown"
    outcome: Literal["ok", "equal", "mismatch", "failed", "skipped"] = "skipped"
    fallback_reason: Literal["precheck", "invalid", "timeout"] | None = None
    stop: Literal["login_page", "error_page", "unexpected_status", "session_check_failed",
                  "new_anti_automation", "security_notice"] | None = None  # fmt: skip
    variant: Annotated[str, Field(pattern=r"^[a-z_]{1,20}$")] | None = None


class Metrics(Contract):
    duration_ms: Annotated[int, Field(ge=0)] | None = None
    #: DAF Phase 7 (M14): the values-free journal v2, and the run's parameters fingerprinted by
    #: the same per-run key; (M15) what each transport step did.
    journal: list[JournalLine] | None = Field(default=None, max_length=100)
    run_params: (
        dict[Annotated[str, Field(pattern=_FIELD_NAME)], Annotated[str, Field(pattern=_FP)]] | None
    ) = Field(default=None, max_length=20)
    transport: list[TransportAttempt] | None = Field(default=None, max_length=5)
    #: How the lookup's cleanup ended (DAF Phase 3, M6).
    cleanup: Literal["logout_verified", "external_expiry", "resource_closed", "unknown"] | None = None
    #: Where a failed lookup went, sanitised (DAF Phase 3, M7); failures only.
    network: list[NetworkLine] | None = Field(default=None, max_length=50)


class JobResult(ExecutionIdentity):
    finished_at: UtcTimestamp
    outcome: Outcome
    raw_response: RawResponse | None = None
    events: list[TrackingEvent] | None = Field(default=None, max_length=1000)
    shipment: ShipmentDetails | None = None
    #: What a general task gave back (DAF Phase 13): the Engine checks it against the task's
    #: own schema.
    result: dict[str, Any] | None = None
    error: ErrorInfo | None = None
    metrics: Metrics | None = None

    @model_validator(mode="after")
    def _outcome_rules(self) -> Self:
        if self.outcome is Outcome.SUCCESS and (self.raw_response is None or self.events is None):
            raise ValueError("SUCCESS requires raw_response and events")
        if self.outcome is not Outcome.FAILURE and self.error is not None:
            raise ValueError("only FAILURE may carry an error")
        if self.outcome is Outcome.FAILURE and self.error is None:
            raise ValueError("FAILURE requires an error")
        if self.outcome is not Outcome.SUCCESS and self.shipment is not None:
            raise ValueError("only SUCCESS describes the shipment")
        if self.outcome is not Outcome.SUCCESS and self.result is not None:
            raise ValueError("only SUCCESS carries a result")
        return self


class JobResultEnvelope(Envelope[JobResult]):
    type: Literal["job.result"]

    def to_bytes(self) -> bytes:
        # Absent optional sections are omitted (the schema forbids e.g. "error": null on SUCCESS);
        # causation_id is the one field that is sent as an explicit null.
        data = self.model_dump(mode="json", by_alias=True, exclude_none=True)
        data.setdefault("causation_id", None)
        # A raw answer's body is required, and may be null (an answer of JSON null): it was
        # left out with the absent sections, and the Engine refused the result (bug fixes 9).
        # Nulls inside a body are kept by the dump as they are.
        if self.payload.raw_response is not None:
            data["payload"]["raw_response"].setdefault("body", None)
        # "Nothing more behind the customer's details" is said, not left out: left out keeps
        # what the Engine knew, so a courier that stopped asking stayed "more" (review,
        # 2026-12-10).
        if self.payload.shipment is not None:
            data["payload"]["shipment"].setdefault("more_details", None)
        return json.dumps(data, separators=(",", ":")).encode()
