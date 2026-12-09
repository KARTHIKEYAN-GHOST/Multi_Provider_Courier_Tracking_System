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

    def __init__(self, message: str, status: int | None = None) -> None:
        super().__init__(message)
        #: GitHub's HTTP status, ``None`` when it could not be reached, 0 for a request that
        #: was never sent (it was not valid).
        self.status = status

    @property
    def about_github(self) -> bool:
        """GitHub itself is unreachable, failing or refusing the token: asking again about
        something else now would fail the same way."""
        return self.status is None or self.status >= 500 or self.status in (401, 403, 429)


@dataclass(frozen=True)
class PullRequest:
    number: int
    url: str
    head: str
    #: The commit the branch points at (empty when GitHub did not say).
    sha: str = ""


@dataclass(frozen=True)
class Reviewed:
    """The repository's own pull request that proposed a commit, and what a person did."""

    pull: PullRequest
    #: open | merged | closed (closed without being merged)
    state: str


@dataclass(frozen=True)
class Merged:
    number: int
    merged_by: str
    #: The branch the pull request came from (empty when GitHub did not say).
    head: str = ""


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
        #: Phase 9: the token's own login and the logins whose reviews are taken, asked once.
        self._own_login: str | None = None
        self._trusted: dict[str, bool] = {}
        headers = {"Accept": "application/vnd.github+json", "X-GitHub-Api-Version": "2022-11-28"}
        if token:
            headers["Authorization"] = f"Bearer {token}"
        self._client = httpx.Client(
            base_url=api_url.rstrip("/"), headers=headers, timeout=timeout_s, transport=transport,
            follow_redirects=False,
        )  # fmt: skip

    def _call(self, method: str, path: str, *, root: bool = False, **kwargs: Any) -> Any:
        """One API call on this repository (``root``: on the API itself, ``/user``)."""
        try:
            response = self._client.request(method, path if root else f"/repos/{self._repo}{path}", **kwargs)
        except httpx.HTTPError as error:
            raise GitHubError(f"GitHub could not be reached ({type(error).__name__})") from None
        if response.status_code >= 300:
            message = ""
            with contextlib.suppress(ValueError):
                message = str(response.json().get("message", ""))
            if self._token:
                message = message.replace(self._token, "[token]")
            raise GitHubError(
                f"GitHub answered {response.status_code} to {method} {path}: {message[:300]}",
                response.status_code,
            )
        if response.status_code == 204 or not response.content:
            return None  # a deleted branch: nothing to read
        return response.json()

    def open_pull_request(self, *, head: str, base: str, title: str, body: str) -> PullRequest:
        data = self._call(
            "POST", "/pulls",
            json={"head": head, "base": base, "title": title[:250], "body": body[:60000],
                  "maintainer_can_modify": True},
        )  # fmt: skip
        return PullRequest(int(data["number"]), str(data["html_url"]), str(data["head"]["ref"]))

    def delete_branch(self, branch: str) -> None:
        """Deletes one of this repository's branches. The name is checked here as well: only
        letters, digits and ``._/-`` (a branch the service named itself)."""
        if not re.fullmatch(r"[A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)*", branch) or ".." in branch:
            raise GitHubError(f"not a branch name the service makes: {branch[:80]!r}")
        self._call("DELETE", f"/git/refs/heads/{branch}")

    def close_pull_request(self, number: int) -> None:
        self._call("PATCH", f"/pulls/{int(number)}", json={"state": "closed"})

    def _ours(self, pull: dict[str, Any]) -> bool:
        """Whether a pull request comes from a branch of this repository. One from someone
        else's copy (a fork) can have any branch name, the AI's included: it is never taken
        for the AI's work (bug fixes 3b). A fork that was deleted has no repository at all."""
        repo = ((pull.get("head") or {}).get("repo") or {}).get("full_name")
        return isinstance(repo, str) and repo.lower() == self._repo.lower()

    def _listed(self, state: str, head_prefix: str, pages: int) -> list[tuple[PullRequest, bool]]:
        """This repository's pull requests in ``state`` from branches starting with
        ``head_prefix``, most recently changed first, each with whether it was merged."""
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
                if ref.startswith(head_prefix) and self._ours(pull):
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

    def pull_request_of(self, sha: str, base: str) -> Reviewed | None:
        """This repository's pull request into ``base`` that proposed commit ``sha``, and
        whether it is open, merged or closed (bug fixes 3b). Asked per commit, so a merge is
        never missed however many other pull requests closed meanwhile. ``None`` when GitHub
        knows none (yet)."""
        if not _SHA.match(sha):
            raise GitHubError("not a full commit id", status=0)
        found: list[Reviewed] = []
        for pull in self._call("GET", f"/commits/{sha}/pulls"):
            if not self._ours(pull) or (pull.get("base") or {}).get("ref") != base:
                continue
            head = pull.get("head") or {}
            listed = PullRequest(
                int(pull["number"]),
                str(pull["html_url"]),
                str(head.get("ref", "")),
                str(head.get("sha") or ""),
            )
            state = "merged" if pull.get("merged_at") else "open" if pull.get("state") == "open" else "closed"
            found.append(Reviewed(listed, state))
        # A merged one decides; then an open one (a person may have reopened the work).
        for wanted in ("merged", "open", "closed"):
            reviewed = next((r for r in found if r.state == wanted), None)
            if reviewed is not None:
                return reviewed
        return None

    def closed_from(self, branch_prefix: str, base: str, sha: str) -> PullRequest | None:
        """This repository's pull request into ``base`` from a branch starting with
        ``branch_prefix`` that was closed without being merged, if any. GitHub does not list
        such pull requests for a commit that is not on the default branch, so they are found
        through the repository's own branches (``git/matching-refs``) and the pull requests
        from each (``head=owner:branch``): a fork's branch is never among them (bug fixes 3b).
        A branch deleted after the close is not found. The pull request must hold commit ``sha``:
        one of an earlier attempt at the same task, closed with other work, is not this one."""
        owner = self._repo.split("/")[0]
        refs = self._call("GET", f"/git/matching-refs/heads/{branch_prefix}")
        for ref in refs if isinstance(refs, list) else []:
            branch = str(ref.get("ref", "")).removeprefix("refs/heads/")
            if not branch.startswith(branch_prefix):
                continue
            pulls = self._call(
                "GET", "/pulls", params={"state": "closed", "head": f"{owner}:{branch}", "base": base}
            )
            for pull in pulls:
                if (
                    self._ours(pull)
                    and not pull.get("merged_at")
                    and (pull.get("base") or {}).get("ref") == base
                ):
                    head = pull.get("head") or {}
                    if head.get("sha") != sha and not self._holds(int(pull["number"]), sha):
                        continue
                    return PullRequest(
                        int(pull["number"]), str(pull["html_url"]), branch, str(head.get("sha") or "")
                    )
        return None

    def open_from_branches(self, branch_prefix: str) -> PullRequest | None:
        """This repository's open pull request from one of its own branches starting with
        ``branch_prefix``, into any base and whatever commits it now holds: a person may have
        rebased it, pushed to it or pointed it at another branch, and it still waits for review
        (bug fixes 6c). Found through the branches, as ``closed_from``, so however many other
        pull requests are open."""
        owner = self._repo.split("/")[0]
        refs = self._call("GET", f"/git/matching-refs/heads/{branch_prefix}")
        for ref in refs if isinstance(refs, list) else []:
            branch = str(ref.get("ref", "") if isinstance(ref, dict) else "").removeprefix("refs/heads/")
            if not branch.startswith(branch_prefix):
                continue
            pulls = self._call("GET", "/pulls", params={"state": "open", "head": f"{owner}:{branch}"})
            for pull in pulls if isinstance(pulls, list) else []:
                if isinstance(pull, dict) and self._ours(pull) and pull.get("state") == "open":
                    head = pull.get("head") or {}
                    return PullRequest(
                        int(pull["number"]), str(pull["html_url"]), branch, str(head.get("sha") or "")
                    )
        return None

    def _holds(self, number: int, sha: str) -> bool:
        """Whether pull request ``number`` holds commit ``sha`` (a person may have added
        commits after the AI's, so it need not be the last)."""
        commits = self._call("GET", f"/pulls/{number}/commits", params={"per_page": 100})
        return any(isinstance(c, dict) and c.get("sha") == sha for c in commits)

    def merged_pull_request(self, sha: str, base: str) -> Merged | None:
        """The merged pull request into ``base`` that brought commit ``sha``, or ``None``."""
        if not _SHA.match(sha):
            raise GitHubError("not a full commit id", status=0)
        for listed in self._call("GET", f"/commits/{sha}/pulls"):
            if listed.get("merged_at") and listed.get("base", {}).get("ref") == base:
                # The list leaves out who merged; the pull request itself says.
                pull = self._call("GET", f"/pulls/{int(listed['number'])}")
                if pull.get("merged") and pull.get("base", {}).get("ref") == base:
                    return Merged(
                        int(pull["number"]),
                        str((pull.get("merged_by") or {}).get("login", "")),
                        str((pull.get("head") or {}).get("ref") or ""),
                    )
        return None

    #: The most of a pull request's review notes kept (characters), and the permissions whose
    #: holders' words are taken.
    MAX_REVIEW_NOTES = 4000
    TRUSTED_PERMISSIONS = frozenset({"admin", "maintain", "write"})

    def trusted(self, login: str) -> bool:
        """Whether ``login`` may steer a rebuild with its review (Phase 9, 0b): the token's own
        account (the owner's, AUTO_UPDATE_AI_LOGIN=same-as-owner) or a collaborator with write,
        maintain or admin permission. Asked once per login and kept for this client."""
        cache = self._trusted
        if login in cache:
            return cache[login]
        if not re.fullmatch(r"[A-Za-z0-9](?:[A-Za-z0-9-]{0,38})", login):
            cache[login] = False
            return False
        if self._own_login is None:
            me = self._call("GET", "/user", root=True)
            self._own_login = str(me.get("login") or "") if isinstance(me, dict) else ""
        own = self._own_login
        if own and login.lower() == own.lower():
            cache[login] = True
            return True
        try:
            answer = self._call("GET", f"/collaborators/{login}/permission")
        except GitHubError as error:
            if error.status != 404:
                raise
            answer = None
        permission = str((answer or {}).get("permission") or "") if isinstance(answer, dict) else ""
        cache[login] = permission in self.TRUSTED_PERMISSIONS
        return cache[login]

    def review_notes(self, number: int) -> str:
        """What the owner or a writer said on pull request ``number`` (its reviews, its review
        comments with their file and line, its conversation), one page each, oldest first. A
        stranger's words are left out: anyone can comment on a public repository. Control
        characters are dropped; cut to ``MAX_REVIEW_NOTES``."""
        notes: list[str] = []
        for path in (
            f"/pulls/{int(number)}/reviews",
            f"/pulls/{int(number)}/comments",
            f"/issues/{int(number)}/comments",
        ):
            found = self._call("GET", path, params={"per_page": 50})
            for item in found if isinstance(found, list) else []:
                if not isinstance(item, dict):
                    continue
                body = _plain(str(item.get("body") or "")).strip()
                login = str((item.get("user") or {}).get("login") or "")
                if not body or not self.trusted(login):
                    continue
                where = item.get("path")
                line = item.get("line") or item.get("original_line")
                prefix = (
                    f"{_plain(str(where))[:200]}:{int(line)}: " if where and isinstance(line, int) else ""
                )
                notes.append(f"- {prefix}{body}")
        return "\n".join(notes)[: self.MAX_REVIEW_NOTES]

    def close(self) -> None:
        self._client.close()


def _plain(text: str) -> str:
    """Text without control characters (but line breaks and tabs) and direction marks."""
    hidden = {"\u202a", "\u202b", "\u202c", "\u202d", "\u202e", "\u2066", "\u2067", "\u2068", "\u2069",
              "\u200e", "\u200f", "\u061c"}  # fmt: skip
    return "".join(c for c in text if c in "\n\t" or (c.isprintable() and c not in hidden))
