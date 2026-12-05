"""The repair service's only link to the Engine: claim a task, report its outcome."""

from __future__ import annotations

from dataclasses import dataclass, field
from datetime import datetime
from typing import Any

import httpx
import structlog

log = structlog.get_logger()


class EngineUnavailable(Exception):
    """The Engine could not be reached or refused the token."""


@dataclass(frozen=True)
class Sample:
    """A provider answer the adapter could not read. Untrusted content."""

    id: str
    adapter_version: str
    error_class: str
    error_message: str
    tracking_number: str
    content_type: str
    body: Any


@dataclass(frozen=True)
class TrialNumber:
    """A tracking number the finished adapter looks up once before it is published."""

    tracking_number: str
    #: "found": the adapter read it before; "any": a user waits for it.
    expect: str
    events: int


@dataclass(frozen=True)
class Task:
    id: str
    kind: str  # "repair", "new_provider" or "discover" (find a courier's site, Phase 1)
    adapter_key: str
    adapter_version: str | None
    attempts: int
    request: dict[str, Any]
    samples: list[Sample] = field(default_factory=list)
    trial_numbers: list[TrialNumber] = field(default_factory=list)
    #: This claim's token: the Engine takes the result and hands out the login only with it
    #: (bug fixes 2, item 9). Never logged.
    claim_token: str = field(default="", repr=False)


@dataclass(frozen=True)
class AwaitingReview:
    id: str
    adapter_key: str
    commit_sha: str
    #: When the task was published (None from an Engine that does not say).
    published_at: datetime | None = None


def _time(value: Any) -> datetime | None:
    """An RFC 3339 time from the Engine, or None."""
    if not isinstance(value, str):
        return None
    try:
        parsed = datetime.fromisoformat(value)
    except ValueError:
        return None
    return parsed if parsed.tzinfo is not None else None


class EngineClient:
    def __init__(self, base_url: str, token: str, transport: httpx.BaseTransport | None = None) -> None:
        self._client = httpx.Client(
            base_url=base_url.rstrip("/"),
            headers={"Authorization": f"Bearer {token}"},
            timeout=20.0,
            transport=transport,
        )

    def _post(
        self, path: str, body: dict[str, Any] | None = None, *, claim_token: str | None = None
    ) -> httpx.Response:
        return self._request("POST", path, body, claim_token=claim_token)

    def _request(
        self, method: str, path: str, body: dict[str, Any] | None = None, *, claim_token: str | None = None
    ) -> httpx.Response:
        headers = {"X-Claim-Token": claim_token} if claim_token else None
        try:
            response = self._client.request(method, path, json=body, headers=headers)
        except httpx.HTTPError as error:
            # Only the kind of failure: the exception text can contain the address.
            raise EngineUnavailable(f"the Engine could not be reached ({type(error).__name__})") from None
        if response.status_code in (401, 403):
            raise EngineUnavailable("the Engine refused the repair token")
        if response.status_code >= 500:
            raise EngineUnavailable(f"the Engine answered HTTP {response.status_code}")
        return response

    def claim(self) -> Task | None:
        """The next task, or ``None`` when there is nothing to do."""
        response = self._post("/internal/v1/repairs/claim")
        if response.status_code == 204:
            return None
        if response.status_code != 200:
            raise EngineUnavailable(f"unexpected answer to a claim (HTTP {response.status_code})")
        try:
            return self._task(response.json())
        except (ValueError, KeyError, TypeError, AttributeError) as error:
            # An answer that cannot be read ended the service, again at every later claim of
            # the task; now it is reported, and the service goes on (bug fixes 4b).
            raise EngineUnavailable(
                f"the answer to a claim could not be read ({type(error).__name__})"
            ) from None

    @staticmethod
    def _task(data: Any) -> Task:
        if not isinstance(data, dict):
            raise TypeError("not an object")
        samples = [
            Sample(
                id=str(s["id"]),
                adapter_version=str(s["adapter_version"]),
                error_class=str(s["error_class"]),
                error_message=str(s["error_message"]),
                tracking_number=str(s["tracking_number"]),
                content_type=str(s["content_type"]),
                body=s["body"],
            )
            for s in data.get("samples", [])
        ]
        return Task(
            id=str(data["id"]),
            claim_token=str(data.get("claim_token") or ""),
            kind=str(data["kind"]),
            adapter_key=str(data["adapter_key"]),
            adapter_version=data.get("adapter_version"),
            attempts=int(data.get("attempts", 1)),
            request=dict(data.get("request") or {}),
            samples=samples,
            trial_numbers=[
                TrialNumber(
                    tracking_number=str(n["tracking_number"]),
                    expect="found" if n.get("expect") == "found" else "any",
                    events=int(n.get("events") or 0),
                )
                for n in data.get("trial_numbers", [])
                if isinstance(n, dict) and n.get("tracking_number")
            ],
        )

    def login(self, task: Task) -> dict[str, str] | None:
        """The courier's login for a task being worked on, or ``None``. Kept only in memory."""
        response = self._post(f"/internal/v1/repairs/{task.id}/login", claim_token=task.claim_token)
        if response.status_code in (204, 404):
            return None
        if response.status_code != 200:
            raise EngineUnavailable(f"unexpected answer to a login request (HTTP {response.status_code})")
        login = response.json().get("login")
        if not isinstance(login, dict):
            return None
        return {str(k): str(v) for k, v in login.items() if isinstance(v, (str, int))}

    def published(self, task: Task, commit_sha: str, summary: str) -> None:
        # The Engine refuses a NUL (PostgreSQL stores none); the text may come from a courier's
        # page or the sandbox (bug fixes 4c2b).
        self._finish(
            task, {"status": "published", "commit_sha": commit_sha, "summary": summary.replace("\x00", "")}
        )

    def failed(self, task: Task, reason: str, *, login_refused: bool = False, dry_run: bool = False) -> None:
        body: dict[str, Any] = {"status": "failed", "reason": reason.replace("\x00", "")[:2000]}
        if login_refused:
            body["login_refused"] = True
        if dry_run:
            # Shown by the Engine as a dry run, not as a failed repair (audit 2026-12-04 M16).
            body["dry_run"] = True
        self._finish(task, body)

    def discovered(self, task: Task, url: str, evidence: dict[str, Any]) -> str | None:
        """Reports the site a discovery task found. None: taken (the courier waits for a
        platform admin's approval) or the claim is gone; otherwise why the Engine refused it,
        to be reported as the task's failure."""
        response = self._post(
            f"/internal/v1/repairs/{task.id}/found",
            {"url": url.replace("\x00", ""), "evidence": evidence},
            claim_token=task.claim_token,
        )
        if response.status_code == 204:
            return None
        if response.status_code == 404:
            log.warning("result_not_accepted_claim_gone", task=task.id)
            return None
        if response.status_code == 422:
            try:
                problem = str(response.json()["error"]["message"])[:300]
            except (ValueError, KeyError, TypeError):
                problem = "refused"
            return f"the Engine refused the site found: {problem}"
        raise EngineUnavailable(f"unexpected answer to a found site (HTTP {response.status_code})")

    def awaiting_review(self) -> list[AwaitingReview]:
        """The published tasks whose pull request is not merged yet, with the commit each
        proposed (bug fixes 3b)."""
        response = self._request("GET", "/internal/v1/repairs/awaiting-review")
        if response.status_code != 200:
            raise EngineUnavailable(f"unexpected answer to a list of reviews (HTTP {response.status_code})")
        items = response.json().get("items", [])
        return [
            AwaitingReview(
                str(item["id"]),
                str(item["adapter_key"]),
                str(item["commit_sha"]),
                _time(item.get("published_at")),
            )
            for item in items
            if isinstance(item, dict) and item.get("id") and item.get("commit_sha")
        ]

    def merged(self, task_id: str, commit_sha: str) -> bool:
        """The pull request that proposed ``commit_sha`` for a published task was merged (bug
        fixes 2, items 3 and 4): the Engine lets the held lookups start once the fix is
        deployed. False when the Engine has no such unmerged published task (told already) or
        refuses the commit as not the task's (bug fixes 3b)."""
        response = self._post(f"/internal/v1/repairs/{task_id}/merged", {"commit_sha": commit_sha})
        return self._reported(response, "a merged pull request")

    def not_merged(self, task_id: str, pull_request: str, commit_sha: str) -> bool:
        """The pull request that proposed ``commit_sha`` for a published task was closed
        without being merged (S4): the task failed after all. False when the Engine has no
        such published task (told already) or refuses the commit as not the task's."""
        response = self._post(
            f"/internal/v1/repairs/{task_id}/not-merged",
            {
                "reason": f"the pull request was closed without being merged: {pull_request}"[:2000],
                "commit_sha": commit_sha,
            },
        )
        return self._reported(response, "a closed pull request")

    def never_linked(self, task_id: str, commit_sha: str, days: int) -> bool:
        """GitHub has linked no pull request to ``commit_sha`` for ``days`` days since the task
        was published (bug fixes 6c): nobody can review it, and it held its courier's lookups
        for good. The task ends like one whose pull request was closed."""
        response = self._post(
            f"/internal/v1/repairs/{task_id}/not-merged",
            {
                "reason": f"no pull request on GitHub proposes this commit {days} days after its publication",
                "commit_sha": commit_sha,
                "unlinked": True,
            },
        )
        return self._reported(response, "a closed pull request")

    @staticmethod
    def _reported(response: httpx.Response, what: str) -> bool:
        if response.status_code == 409:
            log.warning("pull_request_report_refused", what=what, reason="not the task's commit")
            return False
        if response.status_code not in (204, 404):
            raise EngineUnavailable(f"unexpected answer to {what} (HTTP {response.status_code})")
        return response.status_code == 204

    def _finish(self, task: Task, body: dict[str, Any]) -> None:
        response = self._post(f"/internal/v1/repairs/{task.id}/result", body, claim_token=task.claim_token)
        if response.status_code == 404:
            # The claim is gone (it expired, or another claim took the task): the result is
            # dropped. An operator should see that (bug fixes 9, L40); the task id only.
            log.warning("result_not_accepted_claim_gone", task=task.id)
            return
        if response.status_code != 204:
            raise EngineUnavailable(f"unexpected answer to a result (HTTP {response.status_code})")

    def close(self) -> None:
        self._client.close()
