"""The Engine's public API, as far as this site uses it."""

from __future__ import annotations

from dataclasses import dataclass
from typing import Any
from urllib.parse import quote

import httpx


class NotSignedIn(Exception):
    """The Engine did not accept the API key."""


class NotAnAdmin(NotSignedIn):
    """The Engine refused this key the challenges (403). Since Review_1 part 2 organization
    admins and users may answer their own organization's, so this should no longer happen;
    it is still handled as a sign-out with an explanation."""


class EngineUnavailable(Exception):
    """The Engine could not be reached or failed."""


class EngineRateLimited(EngineUnavailable):
    """The Engine answered 429: too many requests from this site's address for now."""


@dataclass(frozen=True)
class Submitted:
    #: accepted | invalid | already_answered | cannot_continue | held_for_repair | expired | not_found
    outcome: str


def _error_code(response: httpx.Response) -> str:
    try:
        body = response.json()
    except ValueError:
        return ""
    error = body.get("error") if isinstance(body, dict) else None
    return str(error.get("code", "")) if isinstance(error, dict) else ""


def _object(response: httpx.Response) -> dict[str, Any]:
    """The body as a JSON object. Anything else (not JSON, a list, a number) is the Engine
    failing, the same as a connection error, never a crash of this site (L45)."""
    try:
        body = response.json()
    except ValueError:  # also a body that is not UTF-8 (UnicodeDecodeError)
        raise EngineUnavailable("not JSON") from None
    if not isinstance(body, dict):
        raise EngineUnavailable("not a JSON object")
    return body


#: Pages of open challenges read for one list: 2000 challenges, far more than can be open.
MAX_PAGES = 10


class EngineClient:
    def __init__(self, base_url: str, transport: httpx.AsyncBaseTransport | None = None) -> None:
        self._client = httpx.AsyncClient(base_url=base_url.rstrip("/"), timeout=10.0, transport=transport)

    async def aclose(self) -> None:
        await self._client.aclose()

    async def _call(self, method: str, path: str, api_key: str, json: Any = None) -> httpx.Response:
        try:
            response = await self._client.request(
                method, path, json=json, headers={"Authorization": f"Bearer {api_key}"}
            )
        except httpx.HTTPError as error:
            raise EngineUnavailable(type(error).__name__) from None
        if response.status_code == 401:
            raise NotSignedIn
        if response.status_code == 403:
            raise NotAnAdmin
        if response.status_code == 429:
            raise EngineRateLimited
        if response.status_code >= 500:
            raise EngineUnavailable(f"HTTP {response.status_code}")
        return response

    async def check_key(self, api_key: str) -> None:
        """Raises unless the Engine accepts the key. One request for one item: signing in does not
        wait for the whole list (L44)."""
        response = await self._call("GET", "/v1/interventions?limit=1", api_key)
        if response.status_code != 200:
            raise EngineUnavailable(f"HTTP {response.status_code}")
        _object(response)

    async def pending(self, api_key: str) -> list[dict[str, Any]]:
        """Every open challenge. The Engine answers a page at a time (bug fixes 4c4); the pages
        are followed, up to ``MAX_PAGES`` of them."""
        found: list[dict[str, Any]] = []
        path = "/v1/interventions"
        for _ in range(MAX_PAGES):
            response = await self._call("GET", path, api_key)
            if response.status_code != 200:
                raise EngineUnavailable(f"HTTP {response.status_code}")
            body = _object(response)
            items = body.get("items", [])
            if not isinstance(items, list):
                raise EngineUnavailable("items is not a list")
            found.extend(item for item in items if isinstance(item, dict))
            cursor = body.get("next_cursor")
            if not isinstance(cursor, str) or not cursor:
                break
            path = f"/v1/interventions?cursor={quote(cursor, safe='')}"
        return found

    async def one(self, api_key: str, intervention_id: str) -> dict[str, Any] | None:
        response = await self._call("GET", f"/v1/interventions/{intervention_id}", api_key)
        if response.status_code == 404:
            return None
        if response.status_code != 200:
            raise EngineUnavailable(f"HTTP {response.status_code}")
        return _object(response)

    async def answer(self, api_key: str, intervention_id: str, answer: str | dict[str, str]) -> Submitted:
        """Sends one text (a one-time code, a CAPTCHA) as ``response``, named values (a login,
        a relogin, a session) as ``answer``."""
        body: dict[str, Any] = {"answer": answer} if isinstance(answer, dict) else {"response": answer}
        response = await self._call("POST", f"/v1/interventions/{intervention_id}/response", api_key, body)
        outcomes = {
            202: "accepted",
            404: "not_found",
            409: "already_answered",
            410: "expired",
            422: "invalid",
        }
        if response.status_code not in outcomes:
            raise EngineUnavailable(f"HTTP {response.status_code}")
        if response.status_code == 409 and _error_code(response) == "lookup_cannot_continue":
            # The courier was switched off or refused the stored login meanwhile: the answer
            # was not stored (bug fixes 2, item 2).
            return Submitted("cannot_continue")
        if response.status_code == 409 and _error_code(response) == "lookup_held_for_repair":
            # The adapter is being repaired: the answer was not used, the lookup starts again
            # by itself afterwards (bug fixes 4c3).
            return Submitted("held_for_repair")
        return Submitted(outcomes[response.status_code])
