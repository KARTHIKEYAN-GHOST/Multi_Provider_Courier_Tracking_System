"""The few GitHub API calls of S4: the AI's work reaches main only through a pull request a
person merges.

The repair service opens a pull request for its branch (``open_pull_request``) and later
notices one that was closed without merging (``closed_unmerged``); the automatic update asks
which merged pull request brought a commit to main (``merged_pull_request``).

The token goes into one request header and nowhere else: not into an address, a log line or
an error text.
"""

from __future__ import annotations

import contextlib
import re
from dataclasses import dataclass
from typing import Any

import httpx

_REPO = re.compile(r"^[A-Za-z0-9_.-]{1,100}/[A-Za-z0-9_.-]{1,100}$")
_SHA = re.compile(r"^[0-9a-f]{40}$")


class GitHubError(Exception):
    """GitHub could not be asked or refused the request. The text never holds the token."""


@dataclass(frozen=True)
class PullRequest:
    number: int
    url: str
    head: str
    #: The commit the branch points at (empty when GitHub did not say).
    sha: str = ""


@dataclass(frozen=True)
class Merged:
    number: int
    merged_by: str


def repo_of(url: str) -> str:
    """``owner/name`` from a GitHub address (https or ssh), or the text itself if it is one."""
    match = re.search(r"github\.com[:/]([^/]+/[^/]+?)(?:\.git)?/?$", url.strip())
    slug = match.group(1) if match else url.strip()
    if not _REPO.match(slug):
        raise GitHubError(f"not a GitHub repository: {slug[:120]!r}")
    return slug


class GitHub:
    def __init__(
        self,
        repo: str,
        token: str = "",
        *,
        api_url: str = "https://api.github.com",
        transport: httpx.BaseTransport | None = None,
        timeout_s: float = 30.0,
    ) -> None:
        self._repo = repo_of(repo)
        self._token = token
        headers = {"Accept": "application/vnd.github+json", "X-GitHub-Api-Version": "2022-11-28"}
        if token:
            headers["Authorization"] = f"Bearer {token}"
        self._client = httpx.Client(
            base_url=api_url.rstrip("/"), headers=headers, timeout=timeout_s, transport=transport,
            follow_redirects=False,
        )  # fmt: skip

    def _call(self, method: str, path: str, **kwargs: Any) -> Any:
        try:
            response = self._client.request(method, f"/repos/{self._repo}{path}", **kwargs)
        except httpx.HTTPError as error:
            raise GitHubError(f"GitHub could not be reached ({type(error).__name__})") from None
        if response.status_code >= 300:
            message = ""
            with contextlib.suppress(ValueError):
                message = str(response.json().get("message", ""))
            if self._token:
                message = message.replace(self._token, "[token]")
            raise GitHubError(f"GitHub answered {response.status_code} to {method} {path}: {message[:300]}")
        return response.json()

    def open_pull_request(self, *, head: str, base: str, title: str, body: str) -> PullRequest:
        data = self._call(
            "POST", "/pulls",
            json={"head": head, "base": base, "title": title[:250], "body": body[:60000],
                  "maintainer_can_modify": True},
        )  # fmt: skip
        return PullRequest(int(data["number"]), str(data["html_url"]), str(data["head"]["ref"]))

    def close_pull_request(self, number: int) -> None:
        self._call("PATCH", f"/pulls/{int(number)}", json={"state": "closed"})

    def _listed(self, state: str, head_prefix: str, pages: int) -> list[tuple[PullRequest, bool]]:
        """Pull requests in ``state`` from branches starting with ``head_prefix``, most recently
        changed first, each with whether it was merged."""
        found = []
        for page in range(1, pages + 1):
            data = self._call(
                "GET", "/pulls",
                params={"state": state, "sort": "updated", "direction": "desc",
                        "per_page": 50, "page": page},
            )  # fmt: skip
            for pull in data:
                head = pull.get("head") or {}
                ref = str(head.get("ref", ""))
                if ref.startswith(head_prefix):
                    listed = PullRequest(
                        int(pull["number"]), str(pull["html_url"]), ref, str(head.get("sha") or "")
                    )
                    found.append((listed, bool(pull.get("merged_at"))))
            if len(data) < 50:
                break
        return found

    def closed_unmerged(self, head_prefix: str, *, pages: int = 2) -> list[PullRequest]:
        """Pull requests from branches starting with ``head_prefix`` that were closed without
        being merged, most recently changed first."""
        return [pull for pull, merged in self._listed("closed", head_prefix, pages) if not merged]

    def closed_merged(self, head_prefix: str, *, pages: int = 2) -> list[PullRequest]:
        """Pull requests from branches starting with ``head_prefix`` that were merged, most
        recently changed first (bug fixes 2, item 4)."""
        return [pull for pull, merged in self._listed("closed", head_prefix, pages) if merged]

    def open_from(self, head_prefix: str, *, pages: int = 2) -> PullRequest | None:
        """The open pull request from a branch starting with ``head_prefix``, if there is one
        (bug fixes 2, item 9: the work of an earlier claim of the same task)."""
        return next((pull for pull, _ in self._listed("open", head_prefix, pages)), None)

    def merged_pull_request(self, sha: str, base: str) -> Merged | None:
        """The merged pull request into ``base`` that brought commit ``sha``, or ``None``."""
        if not _SHA.match(sha):
            raise GitHubError("not a full commit id")
        for listed in self._call("GET", f"/commits/{sha}/pulls"):
            if listed.get("merged_at") and listed.get("base", {}).get("ref") == base:
                # The list leaves out who merged; the pull request itself says.
                pull = self._call("GET", f"/pulls/{int(listed['number'])}")
                if pull.get("merged") and pull.get("base", {}).get("ref") == base:
                    return Merged(int(pull["number"]), str((pull.get("merged_by") or {}).get("login", "")))
        return None

    def close(self) -> None:
        self._client.close()
