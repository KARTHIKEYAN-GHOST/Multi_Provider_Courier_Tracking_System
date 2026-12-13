"""Value fingerprints (DAF v3 13 §5 rule 2 and 3).

``valueFp = HMAC-SHA256(runKey, value)[0:8]``, written ``h:<8 hex>``. The run key is made in
memory when a run starts, is never written anywhere and is wiped when the run ends, so the same
value has the same fingerprint inside one run (what parameter-provenance mining compares) and
an unlinkable one in every other run. A deny-listed field (credentials, one-time codes, CAPTCHA
answers, account-number shapes, names) is never fingerprinted: it is ``h:REDACTED``.
"""

from __future__ import annotations

import hashlib
import hmac
import re
import secrets
from typing import NoReturn

REDACTED = "h:REDACTED"

#: Field names that hold something that must not even be fingerprinted. Matched as words in the
#: name after splitting camelCase, snake_case and kebab-case ("userName" -> "user name").
_DENIED_WORDS = frozenset(
    {
        "password", "passwd", "pass", "pwd", "secret", "token", "auth", "authorization",
        "cookie", "session", "credential", "credentials", "key", "apikey", "otp", "pin", "code",
        "captcha", "cvv", "cvc", "card", "account", "acct", "iban", "ssn", "aadhaar", "pan",
        "name", "username", "firstname", "lastname", "fullname", "email", "mail", "phone",
        "mobile", "tel",
    }
)  # fmt: skip
#: Values shaped like an account, phone or card number: nine digits or more, spaces and dashes
#: between them allowed.
_ACCOUNT_SHAPE = re.compile(r"(?:\d[\s-]?){8}\d")


def _fp_words(field: str) -> set[str]:
    spaced = re.sub(r"([a-z0-9])([A-Z])", r"\1 \2", field)
    return {w for w in re.split(r"[^A-Za-z0-9]+", spaced.lower()) if w}


def denied(field: str, value: str) -> bool:
    """Whether this field's value must be ``h:REDACTED`` instead of fingerprinted."""
    words = _fp_words(field)
    return (
        bool(words & _DENIED_WORDS) or "".join(words) in _DENIED_WORDS or bool(_ACCOUNT_SHAPE.search(value))
    )


class RunKey:
    """One run's fingerprint key. Use it as a context manager around the run, or call
    :meth:`close` when the run ends; after that it fingerprints nothing."""

    def __init__(self) -> None:
        self._run_fp_key: bytearray | None = bytearray(secrets.token_bytes(32))

    def fingerprint(self, field: str, value: str, *, run_parameter: bool = False) -> str:
        """``run_parameter``: the value is the run's own declared input (the tracking number),
        fingerprinted whatever its shape (a long number is the account shape otherwise); a
        deny-listed field name still wins."""
        if denied(field, "" if run_parameter else value):
            return REDACTED
        if self._run_fp_key is None:
            raise RuntimeError("the run ended: its fingerprint key is gone")
        digest = hmac.new(bytes(self._run_fp_key), value.encode("utf-8"), hashlib.sha256).hexdigest()
        return f"h:{digest[:8]}"

    def close(self) -> None:
        if self._run_fp_key is not None:
            for i in range(len(self._run_fp_key)):
                self._run_fp_key[i] = 0
            self._run_fp_key = None

    def __enter__(self) -> RunKey:
        return self

    def __exit__(self, *exc_info: object) -> None:
        self.close()

    def __repr__(self) -> str:
        return "RunKey(<hidden>)"

    def __reduce__(self) -> NoReturn:
        # Never written: not to a file, a queue message or another process.
        raise TypeError("a run key cannot be pickled")

    def __copy__(self) -> NoReturn:
        raise TypeError("a run key cannot be copied")

    def __deepcopy__(self, memo: object) -> NoReturn:
        raise TypeError("a run key cannot be copied")
