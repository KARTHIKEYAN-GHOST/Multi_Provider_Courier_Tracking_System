"""``job.intervention_required`` (worker → Engine) and ``job.resume`` (Engine → worker)."""

from __future__ import annotations

import json
from typing import Annotated, Literal

from pydantic import ConfigDict, Field, StringConstraints, model_validator

from .envelope import Contract, Envelope, UtcTimestamp, UuidStr
from .job import ExecutionIdentity, JobTrack

JOB_INTERVENTION_REQUIRED = "job.intervention_required"
JOB_RESUME = "job.resume"

#: Largest CAPTCHA picture a worker may send (the message limit is 256 KiB, base64 included).
MAX_IMAGE_BYTES = 100_000
IMAGE_TYPES = ("image/png", "image/jpeg", "image/gif", "image/webp")
#: Challenges answered with one text value, and those answered with named values (``fields``).
TEXT_KINDS = ("otp", "captcha")
FIELD_KINDS = ("login", "relogin", "session")
MAX_FIELDS = 8


class ResponseFormat(Contract):
    """What a valid answer looks like, so the Engine can refuse an obviously wrong one."""

    min_length: Annotated[int, Field(ge=1, le=64, strict=True)]
    max_length: Annotated[int, Field(ge=1, le=64, strict=True)]
    charset: Literal["digits", "alphanumeric", "any"]

    @model_validator(mode="after")
    def _ordered(self) -> ResponseFormat:
        if self.min_length > self.max_length:
            raise ValueError("min_length is greater than max_length")
        return self


class ChallengeImage(Contract):
    content_type: Literal["image/png", "image/jpeg", "image/gif", "image/webp"]
    #: Base64, standard alphabet.
    data: Annotated[
        str, StringConstraints(min_length=4, max_length=140_000, pattern=r"^[A-Za-z0-9+/]+={0,2}$")
    ]


class ChallengeField(Contract):
    """One value a login, relogin or session challenge asks for. The answer is an object whose
    keys are these names. Unknown keys are refused, as the schema does (the person's form is
    built from these, so nothing unexpected may slip in)."""

    model_config = ConfigDict(extra="forbid", frozen=True)

    name: Annotated[str, StringConstraints(pattern=r"^[a-z][a-z0-9_]{0,31}$")]
    label: Annotated[
        str,
        StringConstraints(
            min_length=1,
            max_length=80,
            # As the Engine: no control characters and no text-direction marks.
            pattern=r"^[^\x00-\x1f\x7f-\x9f\u200e\u200f\u061c\u202a-\u202e\u2066-\u2069]+$",
        ),
    ]
    secret: Annotated[bool, Field(strict=True)] = True
    optional: Annotated[bool, Field(strict=True)] = False
    max_length: Annotated[int, Field(ge=1, le=4096, strict=True)] = 256


class InterventionRequired(ExecutionIdentity):
    """An execution stopped because the provider wants something only a person can supply."""

    finished_at: UtcTimestamp
    kind: Literal["otp", "captcha", "login", "relogin", "session"]
    #: Shown to the user. Written by the adapter, not copied from the provider's page.
    prompt: Annotated[str, StringConstraints(min_length=1, max_length=500)]
    #: Where the worker saved its session. Opaque; echoed back in ``job.resume``.
    session_ref: UuidStr
    expires_in_s: Annotated[int, Field(ge=30, le=3600, strict=True)] | None = None
    response_format: ResponseFormat | None = None
    image: ChallengeImage | None = None
    #: For login, relogin and session (and only for those): the values the person is asked for.
    fields: Annotated[list[ChallengeField], Field(min_length=1, max_length=MAX_FIELDS)] | None = None

    @model_validator(mode="after")
    def _fields_match_the_kind(self) -> InterventionRequired:
        if self.kind in FIELD_KINDS:
            if self.fields is None:
                raise ValueError(f"a {self.kind} challenge must say which values it asks for (fields)")
            if self.response_format is not None or self.image is not None:
                raise ValueError(f"a {self.kind} challenge has fields, not a response_format or image")
            names = [field.name for field in self.fields]
            if len(names) != len(set(names)):
                raise ValueError("the field names of a challenge must be unique")
        elif self.fields is not None:
            raise ValueError(f"an {self.kind} answer is one text value, not fields")
        return self


class InterventionRequiredEnvelope(Envelope[InterventionRequired]):
    type: Literal["job.intervention_required"]

    def to_bytes(self) -> bytes:
        # The optional parts of a challenge are left out when unused; the schema has no nulls.
        message = self.model_dump(mode="json")
        message["payload"] = {k: v for k, v in message["payload"].items() if v is not None}
        return json.dumps(message, separators=(",", ":")).encode()


class JobResume(JobTrack):
    """Continue a lookup with a human answer. The answer is fetched from the Engine with
    ``intervention_id``; it is never part of a message."""

    intervention_id: UuidStr
    session_ref: UuidStr


class JobResumeEnvelope(Envelope[JobResume]):
    type: Literal["job.resume"]
