"""Getting a provider credential for the job being executed.

Secrets never arrive in a message. ``job.track`` carries only an opaque ``credential_ref``;
the worker exchanges it for the secret over the Engine's internal HTTP API, identifying
itself with its worker token. The Engine allows this only for a job of this worker's adapter
that is currently in flight, and records every request in its audit log.

The secret lives in memory for the duration of one job. It is never logged, never cached
across jobs and never written to disk.
"""

from __future__ import annotations

import urllib.parse
from collections.abc import Iterator, Mapping
from typing import Any, Protocol

import httpx

from .contracts import ErrorClass
from .errors import AdapterError


class CredentialDenied(AdapterError):
    """The Engine refused the credential, or this worker is not set up to ask for one.
    Trying again will not help until an operator has fixed the cause.

    INTERNAL, not AUTH_INVALID (bug fixes 2, item 1): the Engine marks a login refused, and
    stops every lookup with it, on AUTH_INVALID. That is for the courier saying no
    (``errors.AuthInvalid``), never for our own token or set-up being wrong."""

    error_class = ErrorClass.INTERNAL
    retryable = False


class CredentialServiceUnavailable(AdapterError):
    """The Engine's internal API could not be reached. Worth retrying."""

    error_class = ErrorClass.INTERNAL
    retryable = True


class Secret(Mapping[str, str]):
    """Named secret values, e.g. ``secret["api_key"]``. Printing it never shows a value."""

    __slots__ = ("_fields", "credential_id")

    def __init__(self, fields: Mapping[str, str], credential_id: str | None = None) -> None:
        self._fields = dict(fields)
        #: Which stored login this is, as the Engine names it (none from an older Engine).
        self.credential_id = credential_id

    def __getitem__(self, name: str) -> str:
        try:
            return self._fields[name]
        except KeyError:
            # Not KeyError: its message would be reported as an unexpected adapter bug.
            raise CredentialDenied(f"the stored credential has no field {name!r}") from None

    def __iter__(self) -> Iterator[str]:
        return iter(self._fields)

    def __len__(self) -> int:
        return len(self._fields)

    def __repr__(self) -> str:
        return f"Secret(fields={sorted(self._fields)})"

    __str__ = __repr__


#: A file of 10 MB takes longer than a credential.
FILE_TIMEOUT_S = 120.0


def file_name(disposition: str) -> str:
    """The exact name in a ``Content-Disposition`` (``filename*=UTF-8''...``), without a path."""
    coded = disposition.partition("filename*=UTF-8''")[2].partition(";")[0].strip()
    return urllib.parse.unquote(coded).replace("/", "_").replace("\\", "_") or "file"


class CredentialResolver(Protocol):
    async def resolve(self, credential_ref: str, job_id: str, attempt: int) -> Secret: ...

    async def intervention_response(
        self,
        intervention_id: str,
        session_ref: str,
        job_id: str,
        attempt: int,
        *,
        execution_id: str | None = None,
    ) -> str | dict[str, str]:
        """The user's answer to a challenge, for the job being resumed: one text (a one-time
        code, a CAPTCHA) or the named values of a login, relogin or session.

        ``session_ref`` names the session the worker is about to continue. The Engine hands
        the answer out only if it is the session that challenge was raised with, and only once
        (DAF M3). ``execution_id`` names the execution asking: the Engine records which one
        received the answer, so a failure of another copy of the resume does not end the
        lookup while this one submits it."""
        ...


class HttpCredentialResolver:
    """Asks the Engine's internal API. One instance (and one connection pool) per worker."""

    def __init__(
        self,
        base_url: str,
        token: str,
        *,
        timeout_s: float = 5.0,
        transport: httpx.AsyncBaseTransport | None = None,
    ) -> None:
        self._client = httpx.AsyncClient(
            base_url=base_url.rstrip("/"),
            headers={"Authorization": f"Bearer {token}"},
            timeout=timeout_s,
            transport=transport,
        )

    async def _post(
        self, path: str, body: dict[str, object], *, within_s: float | None = None
    ) -> httpx.Response:
        try:
            if within_s is not None:
                return await self._client.post(path, json=body, timeout=within_s)
            return await self._client.post(path, json=body)
        except httpx.HTTPError as error:
            # The exception text can include the URL but never the token (it is a header).
            raise CredentialServiceUnavailable(
                f"the Engine's internal API is unreachable ({type(error).__name__})"
            ) from None

    async def intervention_response(
        self,
        intervention_id: str,
        session_ref: str,
        job_id: str,
        attempt: int,
        *,
        execution_id: str | None = None,
    ) -> str | dict[str, str]:
        body: dict[str, object] = {
            "intervention_id": intervention_id,
            "session_ref": session_ref,
            "job_id": job_id,
            "attempt": attempt,
        }
        if execution_id is not None:
            body["execution_id"] = execution_id
        response = await self._post("/internal/v1/interventions/resolve", body)
        if response.status_code == 200:
            # {"response": "<text>"} for a code or a CAPTCHA, {"answer": {...}} for named
            # values. Never both; the values are not quoted in any error.
            try:
                found = response.json()
            except ValueError:
                found = None
            if isinstance(found, dict) and ("response" in found) != ("answer" in found):
                text, named = found.get("response"), found.get("answer")
                if isinstance(text, str) and text:
                    return text
                # An empty set of values is a person's skip of a question whose every value
                # is optional (``details_required``, 2026-12-10).
                if isinstance(named, dict) and all(
                    isinstance(k, str) and isinstance(v, str) for k, v in named.items()
                ):
                    return dict(named)
            raise CredentialServiceUnavailable("the Engine returned an unreadable answer")
        if response.status_code >= 500:
            raise CredentialServiceUnavailable(f"the Engine's internal API answered {response.status_code}")
        reason = "worker token rejected" if response.status_code == 401 else "not permitted for this job"
        raise CredentialDenied(f"the Engine refused the answer: {reason}")

    async def resolve(self, credential_ref: str, job_id: str, attempt: int) -> Secret:
        body: dict[str, object] = {"credential_ref": credential_ref, "job_id": job_id, "attempt": attempt}
        response = await self._post("/internal/v1/credentials/resolve", body)
        if response.status_code == 200:
            try:
                answer = response.json()
                fields = answer["secret"]
                credential_id = answer.get("credential_id")
                return Secret(
                    {str(k): str(v) for k, v in fields.items()},
                    credential_id if isinstance(credential_id, str) else None,
                )
            except (ValueError, KeyError, AttributeError):
                raise CredentialServiceUnavailable("the Engine returned an unreadable credential") from None
        if response.status_code in (401, 403):
            reason = "worker token rejected" if response.status_code == 401 else "not permitted for this job"
            raise CredentialDenied(f"the Engine refused the credential: {reason}")
        if response.status_code >= 500:
            raise CredentialServiceUnavailable(f"the Engine's internal API answered {response.status_code}")
        raise CredentialDenied(f"the Engine's internal API answered {response.status_code}")

    async def login_refused(self, job_id: str, attempt: int) -> None:
        """DAF Phase 18: the site asked for the sign-in again after this job gave it the stored
        login; the Engine does not hand that login out again."""
        response = await self._post(
            "/internal/v1/credentials/refused", {"job_id": job_id, "attempt": attempt}
        )
        if response.status_code != 200:
            raise CredentialServiceUnavailable(f"the Engine's internal API answered {response.status_code}")

    async def begin_run(self, job_id: str, attempt: int, execution_id: str) -> bool:
        """DAF Phase 13: whether this execution may begin a run that cannot be taken back. The
        Engine says yes to one execution of a run ever and keeps that in its database. Every
        other answer than a clear one is an error: then it is not begun."""
        response = await self._post(
            "/internal/v1/runs/begin",
            {"job_id": job_id, "attempt": attempt, "execution_id": execution_id},
        )
        if response.status_code == 200:
            try:
                answer = response.json()
            except ValueError:
                answer = None
            if isinstance(answer, dict) and isinstance(answer.get("begin"), bool):
                return bool(answer["begin"])
            raise CredentialServiceUnavailable("the Engine returned an unreadable answer")
        if response.status_code >= 500:
            raise CredentialServiceUnavailable(f"the Engine's internal API answered {response.status_code}")
        reason = "worker token rejected" if response.status_code == 401 else "not permitted for this job"
        raise CredentialDenied(f"the Engine did not let the run begin: {reason}")

    async def read_file(self, job_id: str, attempt: int, file: str) -> tuple[str, bytes]:
        """DAF Phase 15: the name and content of a file this running job was given."""
        response = await self._post(
            "/internal/v1/runs/files/read",
            {"job_id": job_id, "attempt": attempt, "file": file},
            within_s=FILE_TIMEOUT_S,
        )
        if response.status_code == 200:
            return file_name(response.headers.get("content-disposition", "")), response.content
        if response.status_code >= 500:
            raise CredentialServiceUnavailable(f"the Engine's internal API answered {response.status_code}")
        raise CredentialDenied("the Engine did not hand over the file: it is gone, or not this job's")

    async def give_file(
        self,
        job_id: str,
        attempt: int,
        execution_id: str,
        artifact: str,
        name: str,
        data: bytes,
        generated: bool,
    ) -> str | None:
        """DAF Phase 15: hands a file of this running job to the Engine. Returns why it is not
        the one the task promises, or None when it was taken."""
        try:
            response = await self._client.post(
                "/internal/v1/runs/files",
                params={
                    "job_id": job_id,
                    "attempt": attempt,
                    "execution_id": execution_id,
                    "artifact": artifact,
                    "name": name,
                    "generated": "true" if generated else "false",
                },
                content=data,
                headers={"Content-Type": "application/octet-stream"},
                timeout=FILE_TIMEOUT_S,
            )
        except httpx.HTTPError as error:
            raise CredentialServiceUnavailable(
                f"the Engine's internal API is unreachable ({type(error).__name__})"
            ) from None
        if response.status_code == 204:
            return None
        if response.status_code == 422:
            # The Engine's own words: a rule's name, never what the file holds.
            try:
                return str(response.json()["error"]["message"])[:500]
            except (ValueError, KeyError, TypeError):
                return "the file is not the one the task promises"
        if response.status_code >= 500:
            raise CredentialServiceUnavailable(f"the Engine's internal API answered {response.status_code}")
        raise CredentialDenied("the Engine did not take the file: the job is not this worker's any more")

    async def preflight(self, about: str, body: dict[str, object]) -> dict[str, Any] | None:
        """DAF Phase 17: ``open`` asks which checks are needed, ``done`` and ``look`` report. None:
        this Engine is older and does not know them, or never takes this report. Raises while it
        cannot be reached."""
        response = await self._post(f"/internal/v1/preflight/{about}", body)
        if response.status_code in (404, 422):
            return None
        if response.status_code != 200:
            raise CredentialServiceUnavailable(f"the Engine answered {response.status_code}")
        answer = response.json()
        return answer if isinstance(answer, dict) else None

    async def transport_plan(
        self, job_id: str, attempt: int, stage: str, step: str, code: str | None = None
    ) -> dict[str, Any] | None:
        """DAF Phase 7 (M15): the Engine's transport decision for one step of this job; None
        (the browser) when it has none. ``code`` tells one state of the adapter's files from
        another: what was compared with other files is compared again."""
        response = await self._post(
            "/internal/v1/transport/plan",
            {
                "job_id": job_id,
                "attempt": attempt,
                "stage": stage,
                "step": step,
                **({"code": code} if code else {}),
            },
        )
        if response.status_code != 200:
            return None
        answer = response.json()
        return answer if isinstance(answer, dict) else None

    async def aclose(self) -> None:
        await self._client.aclose()
