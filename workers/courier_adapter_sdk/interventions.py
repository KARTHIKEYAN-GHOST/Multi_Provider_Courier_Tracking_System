"""How an adapter says "a person is needed": a one-time code, a CAPTCHA answer, or named values
such as a login (Review_1 part 2).

An adapter raises ``NeedsHuman`` from ``track`` (or from ``resume``, when the answer was not
accepted and the provider asks again). It hands over the *session* — the plain data it needs
to continue: cookies, a transaction ID. The SDK stores it, tells the Engine, and the worker
moves on to other jobs. When the user has answered, ``Adapter.resume`` is called with the
session and the answer, possibly in another worker process.

A one-time code or a CAPTCHA is answered with one text (``resume`` gets a ``str``). A login,
a relogin or a session is answered with the values its ``fields`` name (``resume`` gets a
``dict[str, str]`` with those keys; an optional value left empty is not in it).
"""

from __future__ import annotations

import base64
import re
from collections.abc import Iterable
from dataclasses import dataclass
from typing import Any, Literal

from .contracts import IMAGE_TYPES, MAX_FIELDS, MAX_IMAGE_BYTES, ChallengeImage, ResponseFormat

_FIELD_NAME = re.compile(r"[a-z][a-z0-9_]{0,31}")


#: A label: no control characters (C0, DEL, C1) and no text-direction marks, as the Engine
#: requires.
_PLAIN_LABEL = re.compile(r"[^\x00-\x1f\x7f-\x9f\u200e\u200f\u061c\u202a-\u202e\u2066-\u2069]+")


@dataclass(frozen=True)
class Field:
    """One value a login, relogin or session challenge asks the person for.

    ``name`` is the key in the answer; ``label`` is shown next to the input. A ``secret``
    value (the default) is typed into a password input and never shown back."""

    name: str
    label: str
    secret: bool = True
    optional: bool = False
    max_length: int = 256

    def __post_init__(self) -> None:
        # Checked here, where the adapter's author sees the mistake, not when the message is
        # refused (the same rules as the contract).
        if not isinstance(self.name, str) or not _FIELD_NAME.fullmatch(self.name):
            raise ValueError("a field name is 1-32 lower-case letters, digits and underscores, from a letter")
        if not isinstance(self.label, str) or not 1 <= len(self.label) <= 80:
            raise ValueError(f"the label of field {self.name!r} must be 1 to 80 characters")
        if not _PLAIN_LABEL.fullmatch(self.label):
            # The Engine refuses these, after the job message was already acknowledged.
            raise ValueError(f"the label of field {self.name!r} has control or direction characters")
        if not isinstance(self.secret, bool) or not isinstance(self.optional, bool):
            raise ValueError(f"secret and optional of field {self.name!r} are True or False")
        if type(self.max_length) is not int or not 1 <= self.max_length <= 4096:
            raise ValueError(f"max_length of field {self.name!r} must be 1 to 4096")


def checked_fields(fields: Iterable[Field]) -> tuple[Field, ...]:
    """``fields`` as a tuple, if it is 1 to 8 ``Field`` with distinct names."""
    found = tuple(fields)
    if not 1 <= len(found) <= MAX_FIELDS or not all(isinstance(field, Field) for field in found):
        raise ValueError(f"a challenge asks for 1 to {MAX_FIELDS} Field values")
    if len({field.name for field in found}) != len(found):
        raise ValueError("the field names of a challenge must be unique")
    return found


@dataclass(frozen=True)
class Challenge:
    kind: Literal["otp", "captcha", "login", "relogin", "session"]
    prompt: str
    session: dict[str, Any]
    response_format: ResponseFormat | None = None
    image: ChallengeImage | None = None
    expires_in_s: int | None = None
    #: For login, relogin and session: the values asked for.
    fields: tuple[Field, ...] | None = None


class NeedsHuman(Exception):
    """Raised by an adapter to pause the lookup until a person has answered."""

    def __init__(self, challenge: Challenge) -> None:
        super().__init__(f"{challenge.kind} required")
        self.challenge = challenge


def _format(digits: int | None, min_length: int, max_length: int, charset: str) -> ResponseFormat:
    if digits is not None:
        return ResponseFormat(min_length=digits, max_length=digits, charset="digits")
    return ResponseFormat.model_validate(
        {"min_length": min_length, "max_length": max_length, "charset": charset}
    )


def otp_required(
    prompt: str,
    session: dict[str, Any],
    *,
    digits: int | None = None,
    min_length: int = 1,
    max_length: int = 64,
    charset: Literal["digits", "alphanumeric", "any"] = "any",
    expires_in_s: int | None = None,
) -> NeedsHuman:
    """The provider sent the user a one-time code. ``prompt`` is the adapter's own wording —
    never text copied from the provider's page."""
    return NeedsHuman(
        Challenge(
            "otp", prompt, session, _format(digits, min_length, max_length, charset), None, expires_in_s
        )
    )


def captcha_required(
    prompt: str,
    session: dict[str, Any],
    *,
    image: bytes,
    content_type: str,
    min_length: int = 1,
    max_length: int = 64,
    charset: Literal["digits", "alphanumeric", "any"] = "any",
    expires_in_s: int | None = None,
) -> NeedsHuman:
    """The provider shows a CAPTCHA. The picture is passed to the user exactly as received;
    it is never solved automatically."""
    if content_type not in IMAGE_TYPES:
        raise ValueError("the CAPTCHA picture is not a PNG, JPEG, GIF or WebP image")
    if not 0 < len(image) <= MAX_IMAGE_BYTES:
        raise ValueError(f"the CAPTCHA picture must be 1 to {MAX_IMAGE_BYTES} bytes")
    picture = ChallengeImage.model_validate(
        {"content_type": content_type, "data": base64.b64encode(image).decode()}
    )
    return NeedsHuman(
        Challenge(
            "captcha", prompt, session, _format(None, min_length, max_length, charset), picture, expires_in_s
        )
    )


def _asking_for_fields(
    kind: Literal["login", "relogin", "session"],
    prompt: str,
    fields: Iterable[Field],
    session: dict[str, Any],
    expires_in_s: int | None,
) -> NeedsHuman:
    return NeedsHuman(Challenge(kind, prompt, session, None, None, expires_in_s, checked_fields(fields)))


def login_required(
    prompt: str, fields: Iterable[Field], session: dict[str, Any], expires_in_s: int | None = None
) -> NeedsHuman:
    """The courier wants a sign-in that no stored login can give. A person types the values
    ``fields`` names; ``resume`` gets them as a ``dict``. The values a person typed are never
    kept for later lookups (``ctx.saved_login`` ignores them): they could be anybody's."""
    return _asking_for_fields("login", prompt, fields, session, expires_in_s)


def relogin_required(
    prompt: str, fields: Iterable[Field], session: dict[str, Any], expires_in_s: int | None = None
) -> NeedsHuman:
    """The courier ended a signed-in session and wants the person to sign in again. The worker
    raises this itself for an adapter that sets ``relogin_fields`` (see ``Adapter``)."""
    return _asking_for_fields("relogin", prompt, fields, session, expires_in_s)


#: Names of values that are never shown as typed, whatever ``hidden`` says (review, 2026-12-10).
_SECRET_NAME = re.compile(r"(?:^|_)(?:pass(?:word|code)?|pin|secret|token)(?:$|_)", re.IGNORECASE)


def _hidden(name: str, hidden: set[str]) -> bool:
    return name in hidden or _SECRET_NAME.search(name) is not None


def details_required(
    prompt: str,
    fields: Iterable[Field],
    session: dict[str, Any],
    expires_in_s: int | None = None,
    *,
    hidden: Iterable[str] = ("password",),
) -> NeedsHuman:
    """The courier shows more (the detailed history, the delivery details) only after the
    customer's own details: the mobile number or e-mail given at booking, then a code the
    courier sends there, or their sign-in at the courier (2026-12-10). Raise it only when
    ``request.wants_details`` (the person asked for the more, after the basic result). Ask for
    the number alone: submit it to the courier in ``resume``, and only then raise
    ``otp_required`` for the code it sent (the code does not exist before). Every value may be
    left empty: ``resume`` then gets an empty ``dict``, and the adapter returns the basic
    result. Make the fields with ``Field(name, label)``: each is shown as typed, except those
    named in ``hidden`` and any named like a password ("login_password", "pin", "token"); ``secret``
    and ``optional`` are set here."""
    hide = set(hidden)
    shown = tuple(
        Field(f.name, f.label, secret=_hidden(f.name, hide), optional=True, max_length=f.max_length)
        for f in checked_fields(fields)
    )
    return _asking_for_fields("session", prompt, shown, session, expires_in_s)


def session_required(
    prompt: str, fields: Iterable[Field], session: dict[str, Any], expires_in_s: int | None = None
) -> NeedsHuman:
    """The courier needs values from a session only a person can open (a cookie or a token
    copied from their browser, for example)."""
    return _asking_for_fields("session", prompt, fields, session, expires_in_s)
