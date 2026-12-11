"""Evidence of a failed lookup (DAF Phase 3, M7): a sanitised network journal.

One line per request the job made: method, scheme, host, a path with every part that could be
a value masked, and the status. Never headers, bodies, query strings, fragments or cookies,
and no path part with a digit, an ``@``, a ``%`` escape or more than 24 characters: a tracking
number, a login or a key does not survive. Sent with a failure only, at most
``MAX_ENTRIES`` lines (the newest), so a repair sees where the lookup went without seeing
what it carried.
"""

from __future__ import annotations

from typing import Literal
from urllib.parse import urlsplit

#: Lines kept per job (the newest).
MAX_ENTRIES = 50
#: A path part longer than this is masked (it is more likely a value than a name).
MAX_PART = 24
MASK = ":x"
_METHODS = frozenset({"GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"})

#: How a lookup's cleanup ended (09 §7): a verified sign-out, a session the courier had
#: already ended, the job's resources closed without a sign-out, or not known.
CleanupResult = Literal["logout_verified", "external_expiry", "resource_closed", "unknown"]
CLEANUP_RESULTS: frozenset[str] = frozenset(
    {"logout_verified", "external_expiry", "resource_closed", "unknown"}
)


def _masked_part(part: str) -> str:
    if len(part) > MAX_PART or any(c.isdigit() for c in part) or any(c in part for c in "@%;=~+,:"):
        return MASK
    return part


def line(method: str, url: str, status: int | None) -> dict[str, object] | None:
    """One journal line, or None for an address that is not http(s) or cannot be read."""
    try:
        parts = urlsplit(str(url))
        host = (parts.hostname or "").lower()
    except (ValueError, TypeError):
        return None
    if parts.scheme.lower() not in ("http", "https") or not host:
        return None
    path = "/".join(_masked_part(p) for p in parts.path.split("/"))[:300] or "/"
    verb = str(method).upper()
    entry: dict[str, object] = {
        "method": verb if verb in _METHODS else "OTHER",
        "url": f"{parts.scheme.lower()}://{host}{path}",
    }
    if isinstance(status, int) and 100 <= status <= 599:
        entry["status"] = status
    return entry


class NetworkJournal:
    """The job's journal; ``note`` never raises (a journal must not fail a lookup)."""

    def __init__(self) -> None:
        self._journal_lines: list[dict[str, object]] = []

    def note(self, method: str, url: str, status: int | None) -> None:
        try:
            entry = line(method, url, status)
        except Exception:  # pragma: no cover - defensive: never fail the lookup
            return
        if entry is not None:
            self._journal_lines.append(entry)
            del self._journal_lines[:-MAX_ENTRIES]

    def lines(self) -> list[dict[str, object]]:
        return list(self._journal_lines)
