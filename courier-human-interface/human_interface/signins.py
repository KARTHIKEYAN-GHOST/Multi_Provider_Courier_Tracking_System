"""Who is signed in. Kept in memory only: a restart signs everyone out.

The browser holds a random session ID, never the API key. The key stays in this process and
is sent only to the Engine.
"""

from __future__ import annotations

import secrets
import time
from dataclasses import dataclass

MAX_SIGN_INS = 1000


@dataclass(frozen=True)
class SignIn:
    api_key: str
    #: Must come back with every form the user submits (cross-site request forgery guard).
    csrf: str
    expires: float


class SignIns:
    def __init__(self, ttl_s: int) -> None:
        self._ttl_s = ttl_s
        self._by_id: dict[str, SignIn] = {}

    def add(self, api_key: str) -> str:
        now = time.monotonic()
        self._by_id = {sid: s for sid, s in self._by_id.items() if s.expires > now}
        if len(self._by_id) >= MAX_SIGN_INS:
            del self._by_id[min(self._by_id, key=lambda sid: self._by_id[sid].expires)]
        session_id = secrets.token_urlsafe(32)
        self._by_id[session_id] = SignIn(api_key, secrets.token_urlsafe(32), now + self._ttl_s)
        return session_id

    def get(self, session_id: str | None) -> SignIn | None:
        found = self._by_id.get(session_id or "")
        if found is None or found.expires <= time.monotonic():
            self._by_id.pop(session_id or "", None)
            return None
        return found

    def remove(self, session_id: str | None) -> None:
        self._by_id.pop(session_id or "", None)


#: Failed sign-ins one client address may make in ``FAILED_LOGIN_WINDOW_S`` (L46). Every
#: sign-in reaches the Engine from this site's one address, and the Engine refuses wrong keys
#: at 30 a minute per address, so one client must not use up everybody's allowance.
#:
#: Behind Docker's port mapping (or a proxy) every browser arrives from one address, so this
#: counts the site's sign-ins together. The Engine already did (all of them reach it from this
#: site): the limit stays below its 30, and no forwarded address is trusted.
MAX_FAILED_LOGINS = 20
FAILED_LOGIN_WINDOW_S = 60.0
#: Client addresses remembered at most; the oldest is forgotten first.
MAX_TRACKED_ADDRESSES = 10_000


class LoginThrottle:
    """Counts failed sign-ins per client address over a sliding window."""

    def __init__(self, limit: int = MAX_FAILED_LOGINS, window_s: float = FAILED_LOGIN_WINDOW_S) -> None:
        self._limit = limit
        self._window_s = window_s
        self._failures: dict[str, list[float]] = {}

    def _recent(self, address: str, now: float) -> list[float]:
        recent = [t for t in self._failures.get(address, []) if t > now - self._window_s]
        if recent:
            self._failures[address] = recent
        else:
            self._failures.pop(address, None)
        return recent

    def blocked(self, address: str) -> bool:
        return len(self._recent(address, time.monotonic())) >= self._limit

    def begin(self, address: str) -> float | None:
        """Takes a place for a sign-in attempt, counted as failed until ``succeeded``; None
        when the address has no place left. Taken before the Engine is asked, so attempts
        sent at the same moment cannot all pass (review of L46)."""
        if self.blocked(address):
            return None
        self.failed(address)
        return self._failures[address][-1]

    def succeeded(self, address: str, at: float) -> None:
        """The attempt that took its place at ``at`` was no wrong key: it is not counted."""
        recent = self._failures.get(address)
        if recent and at in recent:
            recent.remove(at)
            if not recent:
                del self._failures[address]

    def failed(self, address: str) -> None:
        now = time.monotonic()
        recent = self._recent(address, now)
        if address not in self._failures and len(self._failures) >= MAX_TRACKED_ADDRESSES:
            # Forget the address whose last failure is oldest.
            del self._failures[min(self._failures, key=lambda a: self._failures[a][-1])]
        self._failures[address] = [*recent, now]
