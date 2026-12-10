"""Saved logins: a signed-in state an adapter keeps across lookups (Review_1 part 2).

Signing in on every lookup is slow and, at some couriers, sends a one-time code each time. An
adapter may therefore keep what signing in gave it (a session cookie, a token) with
``ctx.saved_login.save(...)`` and take it up again in a later lookup with ``load()``.

Whose login it is decides where it is kept. The name it is stored under is

    HMAC-SHA256(k, credential_ref + "\\0" + sha256(the login's values as canonical JSON))

where ``k`` is derived from ``WORKER_SESSION_KEY``. A lookup of another organization (another
``credential_ref``) never finds it, nor does one after the password was changed (other values):
it signs in afresh. Without the key nobody can tell from Redis whose login a name belongs to.

The value is encrypted like a session (AES-256-GCM with ``WORKER_SESSION_KEY``) and bound to
its name, and it expires by itself. Only a login the worker resolved from the Engine is kept:
without a ``credential_ref``, or when a person typed the login (a ``login``/``relogin`` answer,
which could be any organization's), ``load()`` finds nothing and ``save()`` keeps nothing.
"""

from __future__ import annotations

import hashlib
import hmac
import json
from collections.abc import Awaitable, Callable, Mapping
from typing import Any, Protocol

import structlog

from .sessions import MAX_SESSION_BYTES, SessionStoreUnavailable

#: How long a saved login lasts, at least and at most (seconds).
MIN_TTL_S, MAX_TTL_S = 60, 43_200
_DOMAIN = b"courier-sdk:saved-login:v1"


class LoginStore(Protocol):
    async def save_login(self, name: str, data: dict[str, str], ttl_s: int) -> None: ...

    async def load_login(self, name: str) -> dict[str, Any] | None: ...

    async def forget_login(self, name: str) -> None: ...


def login_key(session_key_hex: str) -> bytes:
    """The key the names are made with: derived from ``WORKER_SESSION_KEY``, so the same key is
    not used both for encryption and for the names."""
    key = bytes.fromhex(session_key_hex.strip())
    if len(key) != 32:
        raise ValueError("WORKER_SESSION_KEY must be 64 hexadecimal characters (256 bits)")
    return hmac.new(key, _DOMAIN, hashlib.sha256).digest()


def login_digest(secret: Mapping[str, str]) -> str:
    """SHA-256 of the login's values as canonical JSON (keys sorted, no spaces)."""
    canonical = json.dumps(
        {str(k): str(v) for k, v in secret.items()}, sort_keys=True, separators=(",", ":"), ensure_ascii=False
    )
    return hashlib.sha256(canonical.encode()).hexdigest()


def login_name(key: bytes, credential_ref: str, digest: str) -> str:
    """Where the saved login of ``credential_ref`` with these values is kept."""
    return hmac.new(key, f"{credential_ref}\0{digest}".encode(), hashlib.sha256).hexdigest()


def _checked_login(data: Any) -> dict[str, str]:
    if not isinstance(data, dict) or not all(
        isinstance(k, str) and isinstance(v, str) for k, v in data.items()
    ):
        raise TypeError("a saved login is a dict of text keys and text values")
    if len(json.dumps(data, separators=(",", ":")).encode()) > MAX_SESSION_BYTES:
        raise ValueError(f"a saved login may be at most {MAX_SESSION_BYTES} bytes as JSON")
    return dict(data)


class SavedLogin:
    """``ctx.saved_login``. Never raises because the store is down: a lookup then signs in as if
    nothing was saved. Values are never logged."""

    def __init__(
        self,
        store: LoginStore | None = None,
        key: bytes | None = None,
        credential_ref: str | None = None,
        resolve: Callable[[], Awaitable[str | None]] | None = None,
        log: structlog.stdlib.BoundLogger | None = None,
    ) -> None:
        self._saved_login_store, self._name_key, self._credential_ref, self._digest_of_login = (
            store,
            key,
            credential_ref,
            resolve,
        )
        self._saved_log = log
        #: Set when a person typed this lookup's login: nothing is loaded or kept.
        self._typed_by_person = False
        #: Whether ``load`` found something in this execution (the worker's relogin rule).
        self.used = False

    def typed_by_a_person(self) -> None:
        self._typed_by_person = True

    async def _stored_name(self) -> str | None:
        if (
            self._typed_by_person
            or self._saved_login_store is None
            or self._name_key is None
            or self._credential_ref is None
            or self._digest_of_login is None
        ):
            return None
        digest = await self._digest_of_login()  # fetches the login from the Engine if not done yet
        return login_name(self._name_key, self._credential_ref, digest) if digest else None

    def _store_unreachable(self, what: str, error: SessionStoreUnavailable) -> None:
        if self._saved_log is not None:
            self._saved_log.warning(
                "saved_login_store_unreachable", action=what, error_type=type(error).__name__
            )

    async def load(self) -> dict[str, str] | None:
        """What an earlier lookup with this same login saved, or None."""
        name = await self._stored_name()
        if name is None or self._saved_login_store is None:
            return None
        try:
            found = await self._saved_login_store.load_login(name)
        except SessionStoreUnavailable as error:
            self._store_unreachable("load", error)
            return None
        try:
            data = _checked_login(found) if found is not None else None
        except (TypeError, ValueError):
            data = None
        self.used = self.used or data is not None
        return data

    async def save(self, data: dict[str, str], ttl_s: int = 1800) -> None:
        """Keeps ``data`` for later lookups with this login, for ``ttl_s`` seconds (60 to 43200).
        At most 64 KiB as JSON. Does nothing when the login is not one the worker resolved."""
        if type(ttl_s) is not int or not MIN_TTL_S <= ttl_s <= MAX_TTL_S:
            raise ValueError(f"ttl_s must be {MIN_TTL_S} to {MAX_TTL_S} seconds")
        checked = _checked_login(data)
        name = await self._stored_name()
        if name is None or self._saved_login_store is None:
            return
        try:
            await self._saved_login_store.save_login(name, checked, ttl_s)
        except SessionStoreUnavailable as error:
            self._store_unreachable("save", error)

    async def forget(self) -> None:
        """Removes what was saved for this login (the courier no longer accepts it)."""
        name = await self._stored_name()
        if name is None or self._saved_login_store is None:
            return
        await self._saved_login_store.forget_login(name)
