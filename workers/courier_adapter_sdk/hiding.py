"""Takes the job's login out of what a job reports (bug fixes 6b).

A courier's page often shows who is signed in ("Signed in as ..."). Kept as the answer or as
evidence of a failure, the login's e-mail went to the Engine's database and, as a failure
sample, towards the AI repair service; in a challenge's prompt, to a user who may not own the
login. The worker replaces every value of the login the job used with ``[login]`` in all it
reports from the courier's pages.

Which values: those of six characters or more (a shorter one is in ordinary text by chance: a
four-digit PIN in every date of the year), as whole words, in any case, each character as
written in HTML (as itself, a numeric or a named entity), URLs, forms or JSON; and the part of
an e-mail address before the "@" ("Signed in as john.doe"). A password-type value made only
of letters is left alone, and so is the part of an address before the "@" made only of
letters ("shipping"): replacing an ordinary word wherever the page uses it would garble the
result and, by the gaps it leaves, tell every reader what the password is; a password is in
the page only if the courier shows it back.
"""

from __future__ import annotations

import html
import html.entities
import json
import re
import urllib.parse
from collections.abc import Mapping
from typing import Any

from pydantic import TypeAdapter

from .contracts import Location, RawResponse, ShipmentDetails, TrackingEvent

MIN_HIDDEN_LOGIN = 6
#: What the job reports in place of the page when the login is not known.
WITHHELD = "[withheld: the login could not be fetched to hide it]"
HIDDEN = "[login]"

#: Names of fields that hold a password or a key rather than a name.
#: ("pin" as a word of its own: "shipping_account" holds a name.)
_SECRET_FIELD = re.compile(r"pass|(?<![a-z])pin(?![a-z])|secret|key|token|otp", re.IGNORECASE)
#: Cloudflare's e-mail protection writes an address as hex, XORed with its first byte.
#: (In JSON text the quote is escaped: ``data-cfemail=\"...``.)
_CLOUDFLARE = re.compile(r"(data-cfemail=\\?[\"']?|email-protection#)([0-9a-fA-F]{4,1024})")


#: The named HTML entities of each character ("@": "&commat;").
def _named_entities() -> dict[str, list[str]]:
    named: dict[str, list[str]] = {}
    for name, character in html.entities.html5.items():
        if len(character) == 1:  # also those written without ";" ("&amp"), as browsers read them
            named.setdefault(character, []).append("&" + name)
    return named


_NAMED = _named_entities()
_AS_JSON: TypeAdapter[Any] = TypeAdapter(Any)


def _login_character_pattern(character: str) -> str:
    """A pattern for every way a page may write ``character``: as a numeric entity (with or
    without leading zeros or the ";") or a named one, in a URL (%40), in JSON text (\\u0040,
    \\"), a space in a form (+), a "/" in JSON as "\\/", or as itself.

    Atomic: a page that almost writes a value must not make the search try every way of
    reading each character (the pattern ignores case, so "&AMP;" and "&amp;" read the same
    text), which grew twice as long with each "&" the value holds. So the longer spellings come
    first, and the character itself last ("&" would take the start of "&amp;")."""
    code = ord(character)
    units = character.encode("utf-16-be", errors="surrogatepass")
    names = sorted(_NAMED.get(character, ()), key=len, reverse=True)
    forms = [
        f"&#0*{code}(?![0-9]);?",
        f"&#x0*{code:x}(?![0-9a-f]);?",
        *(re.escape(name) for name in names),
        "".join(f"%{byte:02x}" for byte in character.encode(errors="surrogatepass")),
        "".join(f"\\\\u{units[i] << 8 | units[i + 1]:04x}" for i in range(0, len(units), 2)),
        re.escape(json.dumps(character)[1:-1]),
        *([r"\+"] if character == " " else []),
        *([r"\\/"] if character == "/" else []),
        re.escape(character),
    ]
    return "(?>" + "|".join(dict.fromkeys(forms)) + ")"


def _login_value_pattern(value: str) -> str:
    """``value`` as a whole word (one ending in a letter or digit is not hidden inside a longer
    word or number: "Indian", "20261234"), each character written in any way. A phone number
    (eight digits or more) may follow its country's code or a trunk "0" ("+919876543210")."""
    phone = value.isdigit() and len(value) >= 8
    between = "[ -]?" if phone else ""  # "98765 43210", "98765-43210"
    return (
        ("(?<![A-Za-z])" if phone else "(?<![0-9A-Za-z])" if value[0].isalnum() else "")
        + between.join(_login_character_pattern(character) for character in value)
        + ("(?![0-9A-Za-z])" if value[-1].isalnum() else "")
    )


def _written_forms(value: str) -> set[str]:
    """How a page may write ``value`` whole (for a value cut short, see ``_hide_tail``)."""
    partly = value.replace("&", "&amp;").replace("<", "&lt;")  # pages often leave ">" alone
    return {
        value,
        html.escape(value),
        html.escape(value, quote=False),
        partly,
        partly.replace('"', "&quot;").replace("'", "&#39;"),
        "".join(c if c.isalnum() else f"&#{ord(c)};" for c in value),
        "".join(c if c.isalnum() else f"&#x{ord(c):x};" for c in value),
        value.replace("@", "&#64;"),  # often only the "@", against address harvesters
        value.replace("@", "&#x40;"),
        urllib.parse.quote(value, safe=""),
        urllib.parse.quote_plus(value),
        json.dumps(value)[1:-1],
    }


def _ordinary_word_or_number(text: str) -> bool:
    """Made only of letters ("Delivered") or only of digits ("110001", a postal code): a
    password or a cut piece like that is also an ordinary word or number on a page."""
    return text.isalpha() or text.isdigit()


def _fit_after_hiding(new: str | None, old: str | None, limit: int) -> str | None:
    """``new``, cut to the contract's ``limit`` if ``[login]`` made it longer than ``old`` was."""
    if new is None or old is None:
        return new
    return new[: max(len(old), limit)]


class LoginHider:
    """The values of the login a job used, and what they are replaced in."""

    def __init__(self) -> None:
        self._login_values: list[str] = []
        self._login_forms: list[str] = []  # lower case, longest first
        self._login_regex: re.Pattern[str] | None = None

    def add(self, secret: Mapping[str, str]) -> None:
        for name, stored in secret.items():
            value = stored.strip()
            if len(value) < MIN_HIDDEN_LOGIN or (
                _SECRET_FIELD.search(name) and _ordinary_word_or_number(value)
            ):
                continue
            self._login_values.append(value)
            mailbox = value.split("@")[0]
            if "@" in value and len(mailbox) >= MIN_HIDDEN_LOGIN and not mailbox.isalpha():
                self._login_values.append(mailbox)
        if not self._login_values:
            return
        forms = {form for value in self._login_values for form in _written_forms(value)}
        self._login_forms = sorted({form.lower() for form in forms}, key=len, reverse=True)
        self._login_regex = re.compile(
            "|".join(
                _login_value_pattern(value)
                for value in sorted(set(self._login_values), key=len, reverse=True)
            ),
            re.IGNORECASE,
        )

    def text(self, text: str, cut: bool = False) -> str:
        """``text`` with the login replaced. ``cut``: the text may have been cut short (evidence,
        text at its limit), possibly inside a value, whose beginning is replaced too. Only then:
        a last word that only begins like the login is not hidden in text that was not cut."""
        if self._login_regex is None:
            return text
        text = _CLOUDFLARE.sub(self._hide_cloudflare, text)
        if cut:  # first: the mailbox of a cut address would leave the rest ("[login]@exa")
            text = self._hide_tail(text)
        return self._login_regex.sub(HIDDEN, text)

    def _hide_cloudflare(self, found: re.Match[str]) -> str:
        digits = found.group(2)
        data = bytes.fromhex(digits[: len(digits) // 2 * 2])  # an odd end: cut inside a byte
        written = bytes(byte ^ data[0] for byte in data[1:]).decode("utf-8", "replace").lower()
        for value in self._login_values:
            value = value.lower()
            if (
                value in written
                or any(  # or its start, at the end of cut text
                    written.endswith(value[:length]) and not _ordinary_word_or_number(value[:length])
                    for length in range(MIN_HIDDEN_LOGIN, len(value))
                )
            ):
                return found.group(1) + HIDDEN
        return found.group(0)

    def _hide_tail(self, text: str) -> str:
        lowered = text.lower()
        for form in self._login_forms:
            for length in range(len(form) - 1, MIN_HIDDEN_LOGIN - 1, -1):
                start = len(text) - length
                if _ordinary_word_or_number(form[:length]):  # "Delivery" of "delivery.ops@...": a word
                    break
                if lowered.endswith(form[:length]) and (
                    start == 0 or not form[0].isalnum() or not text[start - 1].isalnum()
                ):
                    return text[:start] + HIDDEN
        return text

    def body(self, body: Any, top: bool = True) -> Any:
        """A raw answer's body: text (``top``: possibly cut) or a JSON document."""
        if top:
            # As it will be sent: bytes as text, tuples and sets as lists, models as documents.
            # One that cannot be sent is kept: sending it fails as before, with nothing sent.
            try:
                body = _AS_JSON.dump_python(body, mode="json")
            except Exception:
                return body
        if isinstance(body, str):
            return self.text(body, cut=top)
        if isinstance(body, dict):
            replaced: dict[Any, Any] = {}
            for key, value in body.items():
                new_key = self.body(key, top=False)
                if new_key in replaced:  # two keys made one by the replacement keep both values
                    number = 2
                    while f"{new_key} ({number})" in replaced:
                        number += 1
                    new_key = f"{new_key} ({number})"
                replaced[new_key] = self.body(value, top=False)
            return replaced
        if isinstance(body, list):
            return [self.body(item, top=False) for item in body]
        return body

    def raw(self, raw: RawResponse, cut: bool = True) -> RawResponse:
        """``cut``: a text body may have been cut short (an adapter's page: it may cut it
        anywhere, and a whole HTML page ends in a tag)."""
        if self._login_regex is None:
            return raw
        if isinstance(raw.body, str) and not cut:
            return raw.model_copy(update={"body": self.text(raw.body)})
        return raw.model_copy(update={"body": self.body(raw.body)})

    def events(self, events: list[TrackingEvent]) -> list[TrackingEvent]:
        if self._login_regex is None:
            return events
        return [self._hide_event(event) for event in events]

    def _hidden(self, text: str | None, limit: int) -> str | None:
        # An adapter cuts its text to the contract's limit, maybe inside a value.
        if text is None:
            return None
        return _fit_after_hiding(self.text(text, cut=len(text) >= limit), text, limit)

    def _hide_location(self, where: Location) -> Location:
        hidden = self._hidden
        return where.model_copy(
            update={
                "city": hidden(where.city, 200),
                "state": hidden(where.state, 200),
                "country": hidden(where.country, 200),
                "postal_code": hidden(where.postal_code, 50),
                "raw": hidden(where.raw, 500),
            }
        )

    def _hide_event(self, event: TrackingEvent) -> TrackingEvent:
        update: dict[str, Any] = {
            "raw_status": self._hidden(event.raw_status, 200),
            "raw_description": self._hidden(event.raw_description, 2000),
        }
        if event.location is not None:
            update["location"] = self._hide_location(event.location)
        return event.model_copy(update=update)

    def shipment(self, details: ShipmentDetails | None) -> ShipmentDetails | None:
        """The shipment's details with the login replaced in their places' text."""
        if details is None or self._login_regex is None:
            return details
        return details.model_copy(
            update={
                "origin": details.origin and self._hide_location(details.origin),
                "destination": details.destination and self._hide_location(details.destination),
            }
        )
