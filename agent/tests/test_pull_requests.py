"""S4: the AI's work reaches main only through a pull request a person merged."""

from __future__ import annotations

import json
from datetime import UTC, datetime, timedelta
from pathlib import Path

import httpx
import pytest

from ai_repair import deploy_gate
from ai_repair.__main__ import report_reviewed_pull_requests
from ai_repair.engine import AwaitingReview, EngineClient
from ai_repair.github import GitHub, GitHubError, repo_of

from .conftest import git

TOKEN = "ghp_secret0123456789"
TASK = "01936a5e-0000-7000-8000-00000000abcd"


# ------------------------------------------------------------------------------- the client


@pytest.mark.parametrize(
    ("given", "slug"),
    [
        ("owner/courier", "owner/courier"),
        ("https://github.com/owner/courier.git", "owner/courier"),
        ("git@github.com:owner/courier.git", "owner/courier"),
        ("https://github.com/owner/courier", "owner/courier"),
    ],
)
def test_the_repository_is_read_from_any_github_address(given: str, slug: str) -> None:
    assert repo_of(given) == slug


@pytest.mark.parametrize("given", ["", "owner", "owner/courier/extra", "../../etc/passwd", "owner/cour ier"])
def test_anything_else_is_not_a_repository(given: str) -> None:
    with pytest.raises(GitHubError):
        repo_of(given)


def test_the_token_goes_into_the_header_only_and_never_into_an_error() -> None:
    seen: list[httpx.Request] = []

    def answer(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return httpx.Response(401, json={"message": f"Bad credentials {TOKEN}"})

    github = GitHub("owner/courier", TOKEN, transport=httpx.MockTransport(answer))
    with pytest.raises(GitHubError) as raised:
        github.open_pull_request(head="ai-repair/x", base="main", title="t", body="b")
    assert TOKEN not in str(raised.value)
    assert "401" in str(raised.value)
    assert seen[0].headers["Authorization"] == f"Bearer {TOKEN}"
    assert TOKEN not in str(seen[0].url)


def test_an_unreachable_github_is_an_error_without_the_address() -> None:
    def cut(request: httpx.Request) -> httpx.Response:
        raise httpx.ConnectError(f"cannot reach {request.url}")

    with pytest.raises(GitHubError, match=r"could not be reached \(ConnectError\)$"):
        GitHub("owner/courier", TOKEN, transport=httpx.MockTransport(cut)).closed_unmerged("ai-repair/")


SHA = "a" * 40
OTHER_SHA = "b" * 40


def pull(
    head: str, number: int, *, merged: bool = False, state: str = "closed", repo: str | None = "owner/courier"
) -> dict[str, object]:
    return {"number": number, "html_url": f"https://github.com/{repo or 'gone'}/pull/{number}",
            "head": {"ref": head, "sha": SHA, "repo": {"full_name": repo} if repo else None},
            "base": {"ref": "main"}, "state": state,
            "merged_at": "2026-12-02T10:00:00Z" if merged else None}  # fmt: skip


def test_only_the_services_own_pull_requests_closed_without_merging_are_listed() -> None:
    pulls = [
        pull(f"ai-repair/{TASK}-1764660000", 7),
        pull("ai-repair/merged-one-1", 8, merged=True),
        pull("someone/feature", 9),
        # Bug fixes 3b: the AI's branch name, but from someone else's copy, or a deleted one.
        pull(f"ai-repair/{TASK}-1764660001", 10, repo="stranger/courier"),
        pull(f"ai-repair/{TASK}-1764660002", 11, repo=None),
    ]
    github = GitHub("owner/courier", transport=httpx.MockTransport(lambda r: httpx.Response(200, json=pulls)))
    assert [p.number for p in github.closed_unmerged("ai-repair/")] == [7]


def test_an_open_pull_request_from_someone_elses_copy_is_never_the_ais() -> None:
    # Bug fixes 3b: a task claimed again looks for its own earlier pull request; a stranger's
    # with the same branch name must not be reported as the AI's proposal for review.
    pulls = [pull(f"ai-repair/{TASK}-1764660009", 12, state="open", repo="stranger/courier")]
    github = GitHub("owner/courier", transport=httpx.MockTransport(lambda r: httpx.Response(200, json=pulls)))
    assert github.open_from(f"ai-repair/{TASK}-") is None


# ---------------------------------------------------------------- pull requests reviewed


class Engine:
    def __init__(self, *tasks: AwaitingReview) -> None:
        self.tasks = list(tasks)
        self.told: list[tuple[str, str, str]] = []

    def awaiting_review(self) -> list[AwaitingReview]:
        return list(self.tasks)

    def not_merged(self, task_id: str, pull_request: str, commit_sha: str, review_notes: str = "") -> bool:
        return self._tell((task_id, pull_request, commit_sha))

    def merged(self, task_id: str, commit_sha: str) -> bool:
        return self._tell((task_id, "merged", commit_sha))

    def never_linked(self, task_id: str, commit_sha: str, days: int) -> bool:
        return self._tell((task_id, f"never linked ({days} days)", commit_sha))

    def _tell(self, told: tuple[str, str, str]) -> bool:
        first = told not in self.told
        self.told.append(told)
        return first


def github_answering(
    by_commit: dict[str, list[dict[str, object]]],
    asked: list[str] | None = None,
    *,
    branches: dict[str, list[dict[str, object]]] | None = None,
    deleted: list[dict[str, object]] | None = None,
    pr_commits: dict[int, list[str]] | None = None,
    down: bool = False,
) -> GitHub:
    """GitHub as the review check meets it: pull requests by commit (merged and open only, as
    GitHub lists them for a commit not on the default branch), the repository's own branches,
    and the pull requests from a branch."""

    def answer(request: httpx.Request) -> httpx.Response:
        path = request.url.path
        if asked is not None:
            asked.append(path if request.method == "GET" else f"{request.method} {path}")
        if down:
            return httpx.Response(502, json={"message": "Bad Gateway"})
        if request.method == "DELETE" and "/git/refs/heads/" in path:
            return httpx.Response(204)
        if request.method == "PATCH" and path.endswith("/pulls/7"):
            return httpx.Response(200, json={})
        if "/commits/" in path:
            listed = by_commit.get(path.split("/commits/")[1].split("/")[0], [])
            return httpx.Response(200, json=[p for p in listed if p["state"] == "open" or p["merged_at"]])
        if "/git/matching-refs/heads/" in path:
            prefix = path.split("/git/matching-refs/heads/")[1]
            refs = [{"ref": f"refs/heads/{b}"} for b in (branches or {}) if b.startswith(prefix)]
            return httpx.Response(200, json=refs)
        if path.endswith("/commits") and "/pulls/" in path:
            number = int(path.split("/pulls/")[1].split("/")[0])
            return httpx.Response(200, json=[{"sha": c} for c in (pr_commits or {}).get(number, [])])
        if path.endswith("/pulls") and "head" not in request.url.params:  # the repository's list
            state = request.url.params.get("state", "open")
            every = [p for listed in (branches or {}).values() for p in listed] + (deleted or [])
            return httpx.Response(200, json=[p for p in every if state == "all" or p["state"] == state])
        if path.endswith("/pulls"):
            branch = request.url.params["head"].split(":", 1)[1]
            state = request.url.params.get("state", "open")
            listed = [p for p in (branches or {}).get(branch, []) if state == "all" or p["state"] == state]
            return httpx.Response(200, json=listed)
        return httpx.Response(404, json={"message": "Not Found"})

    return GitHub("owner/courier", transport=httpx.MockTransport(answer))


def test_the_engine_is_told_what_a_person_did_with_each_tasks_pull_request() -> None:
    merged_task, closed_task, open_task = TASK, TASK[:-4] + "0001", TASK[:-4] + "0002"
    engine = Engine(
        AwaitingReview(merged_task, "demosite", SHA),
        AwaitingReview(closed_task, "demopost", OTHER_SHA),
        AwaitingReview(open_task, "democargo", "c" * 40),
    )
    by_commit = {
        SHA: [pull("ai-repair/x-1", 7, merged=True)],
        OTHER_SHA: [pull("ai-repair/y-1", 8)],
        "c" * 40: [pull("ai-repair/z-1", 9, state="open")],
    }
    asked: list[str] = []
    # GitHub does not list a pull request closed without merging by its commit: it is found
    # from the task's own branch (bug fixes 3b).
    branch = f"ai-repair/{closed_task}-1764660000"
    rejected = pull(branch, 8)
    rejected["head"] = {"ref": branch, "sha": OTHER_SHA, "repo": {"full_name": "owner/courier"}}
    github = github_answering(by_commit, asked, branches={branch: [rejected]})
    assert report_reviewed_pull_requests(engine, github, "main", "ai-repair/") == 2  # type: ignore[arg-type]
    assert engine.told == [
        (merged_task, "merged", SHA),
        (closed_task, "https://github.com/owner/courier/pull/8", OTHER_SHA),
    ]
    commits = [p.split("/commits/")[1].split("/")[0] for p in asked if "/commits/" in p]
    assert commits == [SHA, OTHER_SHA, "c" * 40], "each task's own commit, not a list of closed pull requests"
    assert report_reviewed_pull_requests(engine, github, "main", "ai-repair/") == 0, "told twice: nothing new"  # type: ignore[arg-type]


def test_the_tasks_own_branch_is_deleted_once_the_engine_recorded_the_review() -> None:
    # The owner's choice (2026-12-06): one branch per pull request piled up on GitHub.
    closed_task = TASK[:-4] + "0001"
    engine = Engine(AwaitingReview(TASK, "demosite", SHA), AwaitingReview(closed_task, "demopost", OTHER_SHA))
    own = f"ai-repair/{TASK}-1764660000"
    branch = f"ai-repair/{closed_task}-1764660000"
    rejected = pull(branch, 8)
    rejected["head"] = {"ref": branch, "sha": OTHER_SHA, "repo": {"full_name": "owner/courier"}}
    asked: list[str] = []
    github = github_answering({SHA: [pull(own, 7, merged=True)]}, asked, branches={branch: [rejected]})
    assert report_reviewed_pull_requests(engine, github, "main", "ai-repair/") == 2  # type: ignore[arg-type]
    deleted = [a.split("/git/refs/heads/")[1] for a in asked if a.startswith("DELETE ")]
    assert deleted == [own, branch]
    asked.clear()
    assert report_reviewed_pull_requests(engine, github, "main", "ai-repair/") == 0  # type: ignore[arg-type]
    assert not any(a.startswith("DELETE ") for a in asked), "only once, when the Engine first records it"


def test_a_branch_not_named_for_the_task_is_never_deleted() -> None:
    # A person's branch the pull request came from (or another task's) stays.
    engine = Engine(AwaitingReview(TASK, "demosite", SHA))
    asked: list[str] = []
    github = github_answering({SHA: [pull("fix-by-hand", 7, merged=True)]}, asked)
    assert report_reviewed_pull_requests(engine, github, "main", "ai-repair/") == 1  # type: ignore[arg-type]
    assert not any(a.startswith("DELETE ") for a in asked)


@pytest.mark.parametrize("name", ["../main", "ai-repair/x y", "a/../b", ""])
def test_a_strange_branch_name_is_not_sent_to_github(name: str) -> None:
    with pytest.raises(GitHubError):
        github_answering({}).delete_branch(name)


def test_a_stranger_closing_a_pull_request_with_the_ais_branch_name_changes_nothing() -> None:
    # Bug fixes 3b: someone copies the repository with the AI's commit, opens a pull request
    # from a branch named like the AI's, and closes or merges it into their own copy. Only
    # the repository's own pull request counts; GitHub lists only the stranger's here.
    engine = Engine(AwaitingReview(TASK, "demosite", SHA))
    closed_by_stranger = pull(f"ai-repair/{TASK}-1764660000", 13, repo="stranger/courier")
    merged_by_stranger = pull(f"ai-repair/{TASK}-1764660001", 14, merged=True, repo="stranger/courier")
    github = github_answering({SHA: [closed_by_stranger, merged_by_stranger]})
    assert report_reviewed_pull_requests(engine, github, "main", "ai-repair/") == 0  # type: ignore[arg-type]
    assert engine.told == []


def test_a_strangers_closed_pull_request_from_a_branch_of_that_name_is_not_found() -> None:
    # The branches are the repository's own; a pull request GitHub returns for one that
    # comes from a fork anyway is not taken.
    engine = Engine(AwaitingReview(TASK, "demosite", SHA))
    branch = f"ai-repair/{TASK}-1764660000"
    github = github_answering({}, branches={branch: [pull(branch, 13, repo="stranger/courier")]})
    assert report_reviewed_pull_requests(engine, github, "main", "ai-repair/") == 0  # type: ignore[arg-type]
    assert engine.told == []


def test_an_earlier_attempts_closed_pull_request_does_not_fail_the_current_task() -> None:
    # Its branch has the task's name, but it proposed other work: not this commit.
    engine = Engine(AwaitingReview(TASK, "demosite", SHA))
    branch = f"ai-repair/{TASK}-1764600000"
    earlier = pull(branch, 5)
    earlier["head"] = {"ref": branch, "sha": OTHER_SHA, "repo": {"full_name": "owner/courier"}}
    github = github_answering({}, branches={branch: [earlier]}, pr_commits={5: [OTHER_SHA]})
    assert report_reviewed_pull_requests(engine, github, "main", "ai-repair/") == 0  # type: ignore[arg-type]
    # The same pull request with the task's commit among its commits (a person added one) counts.
    github = github_answering({}, branches={branch: [earlier]}, pr_commits={5: [SHA, OTHER_SHA]})
    assert report_reviewed_pull_requests(engine, github, "main", "ai-repair/") == 1  # type: ignore[arg-type]


def test_when_github_fails_the_round_ends_at_the_first_task() -> None:
    engine = Engine(*(AwaitingReview(TASK[:-4] + f"{n:04d}", "demosite", SHA) for n in range(50)))
    asked: list[str] = []
    with pytest.raises(GitHubError):
        report_reviewed_pull_requests(engine, github_answering({}, asked, down=True), "main", "ai-repair/")  # type: ignore[arg-type]
    assert len(asked) == 1, "not one timeout per task"


def test_a_task_whose_commit_cannot_be_asked_about_does_not_stop_the_others() -> None:
    engine = Engine(
        AwaitingReview(TASK[:-4] + "0001", "demopost", "unknown"), AwaitingReview(TASK, "demosite", SHA)
    )
    github = github_answering({SHA: [pull("ai-repair/x-1", 7, merged=True)]})
    assert report_reviewed_pull_requests(engine, github, "main", "ai-repair/") == 1  # type: ignore[arg-type]
    assert engine.told == [(TASK, "merged", SHA)]


def test_the_open_pull_request_of_a_withdrawn_task_is_closed_and_no_other() -> None:
    # Review of Phase 14: it stayed open, and a merge would have installed the task.
    for withdrawn in (True, False):
        task = AwaitingReview(TASK, "wordcount", SHA, None, "new_task", withdrawn)
        asked: list[str] = []
        github = github_answering({SHA: [pull("ai-repair/x-1", 7, state="open")]}, asked)
        assert report_reviewed_pull_requests(Engine(task), github, "main", "ai-repair/") == 0  # type: ignore[arg-type]
        assert any(line.startswith("PATCH") and line.endswith("/pulls/7") for line in asked) is withdrawn


def test_one_that_cannot_be_closed_does_not_stop_the_others() -> None:
    other = TASK[:-4] + "0001"
    engine = Engine(
        AwaitingReview(other, "wordcount", OTHER_SHA, None, "new_task", True),
        AwaitingReview(TASK, "demosite", SHA),
    )
    merged = pull("ai-repair/x-1", 7, merged=True)
    github = github_answering({OTHER_SHA: [pull("ai-repair/y-1", 8, state="open")], SHA: [merged]})
    assert report_reviewed_pull_requests(engine, github, "main", "ai-repair/") == 1  # type: ignore[arg-type]
    assert engine.told == [(TASK, "merged", SHA)]


def test_a_pull_request_into_another_branch_does_not_count() -> None:
    engine = Engine(AwaitingReview(TASK, "demosite", SHA))
    into_other = pull("ai-repair/x-1", 7, merged=True)
    into_other["base"] = {"ref": "experiments"}
    github = github_answering({SHA: [into_other]})
    assert report_reviewed_pull_requests(engine, github, "main", "ai-repair/") == 0  # type: ignore[arg-type]


def test_the_engine_client_reports_a_merge_with_its_commit() -> None:
    sent: list[httpx.Request] = []

    def answer(request: httpx.Request) -> httpx.Response:
        sent.append(request)
        return httpx.Response({1: 204, 2: 404}.get(len(sent), 409))

    engine = EngineClient("http://engine:8081", "repair-token", transport=httpx.MockTransport(answer))
    assert engine.merged(TASK, SHA)
    assert not engine.merged(TASK, SHA), "told already"
    assert not engine.merged(TASK, OTHER_SHA), "refused: not the task's commit"
    assert sent[0].url.path == f"/internal/v1/repairs/{TASK}/merged"
    assert json.loads(sent[0].content) == {"commit_sha": SHA}


def test_the_engine_client_says_which_pull_request_was_closed_and_its_commit() -> None:
    sent: list[httpx.Request] = []

    def answer(request: httpx.Request) -> httpx.Response:
        sent.append(request)
        return httpx.Response(204 if len(sent) == 1 else 404)

    engine = EngineClient("http://engine:8081", "repair-token", transport=httpx.MockTransport(answer))
    assert engine.not_merged(TASK, "https://github.com/owner/courier/pull/7", SHA)
    assert not engine.not_merged(TASK, "https://github.com/owner/courier/pull/7", SHA)
    assert sent[0].url.path == f"/internal/v1/repairs/{TASK}/not-merged"
    assert json.loads(sent[0].content) == {
        "reason": "the pull request was closed without being merged: https://github.com/owner/courier/pull/7",
        "commit_sha": SHA,
    }


def test_the_engine_client_lists_the_tasks_awaiting_review() -> None:
    def answer(request: httpx.Request) -> httpx.Response:
        assert (request.method, request.url.path) == ("GET", "/internal/v1/repairs/awaiting-review")
        return httpx.Response(
            200, json={"items": [{"id": TASK, "adapter_key": "demosite", "commit_sha": SHA}]}
        )

    engine = EngineClient("http://engine:8081", "repair-token", transport=httpx.MockTransport(answer))
    assert engine.awaiting_review() == [AwaitingReview(TASK, "demosite", SHA)]


def test_a_task_github_links_to_no_pull_request_for_days_is_reported_never_linked() -> None:
    now = datetime(2026, 12, 10, 12, 0, tzinfo=UTC)
    old, young, unknown, open_one = TASK, TASK[:-4] + "0001", TASK[:-4] + "0002", TASK[:-4] + "0003"
    engine = Engine(
        AwaitingReview(old, "demosite", SHA, now - timedelta(days=3)),
        AwaitingReview(young, "demopost", OTHER_SHA, now - timedelta(days=2, hours=23)),
        AwaitingReview(unknown, "democargo", "c" * 40, None),  # an Engine that does not say
        AwaitingReview(open_one, "demoparcel", "d" * 40, now - timedelta(days=30)),
    )
    # A pull request waiting for review, however long, is linked: it holds as long as it takes.
    github = github_answering({"d" * 40: [pull("ai-repair/w-1", 9, state="open")]})
    assert report_reviewed_pull_requests(engine, github, "main", "ai-repair/", now) == 1  # type: ignore[arg-type]
    assert engine.told == [(old, "never linked (3 days)", SHA)]
    assert report_reviewed_pull_requests(engine, github, "main", "ai-repair/", now) == 0, "told twice"  # type: ignore[arg-type]


def test_an_open_pull_request_github_no_longer_links_to_the_commit_still_holds() -> None:
    """Rebased, pushed over or pointed at another branch: still in review, never ended."""
    now = datetime(2026, 12, 10, 12, 0, tzinfo=UTC)
    rebased, retargeted, gone = TASK, TASK[:-4] + "0001", TASK[:-4] + "0002"
    engine = Engine(
        AwaitingReview(rebased, "demosite", SHA, now - timedelta(days=9)),
        AwaitingReview(retargeted, "demopost", OTHER_SHA, now - timedelta(days=9)),
        AwaitingReview(gone, "democargo", "c" * 40, now - timedelta(days=9)),
    )
    elsewhere = pull(f"ai-repair/{retargeted}-1", 8, state="open")
    elsewhere["base"] = {"ref": "release"}
    branches = {
        f"ai-repair/{rebased}-1": [pull(f"ai-repair/{rebased}-1", 7, state="open")],
        f"ai-repair/{retargeted}-1": [elsewhere],
        # A branch whose pull request was never opened, and someone else's copy's open one.
        f"ai-repair/{gone}-1": [pull(f"ai-repair/{gone}-1", 6, state="open", repo="someone/courier")],
    }
    github = github_answering({}, branches=branches)
    assert report_reviewed_pull_requests(engine, github, "main", "ai-repair/", now) == 1  # type: ignore[arg-type]
    assert engine.told == [(gone, "never linked (9 days)", "c" * 40)]


def test_the_engine_client_reports_a_task_never_linked() -> None:
    sent: list[httpx.Request] = []

    def answer(request: httpx.Request) -> httpx.Response:
        sent.append(request)
        return httpx.Response(204)

    engine = EngineClient("http://engine:8081", "repair-token", transport=httpx.MockTransport(answer))
    assert engine.never_linked(TASK, SHA, 4)
    assert sent[0].url.path == f"/internal/v1/repairs/{TASK}/not-merged"
    assert json.loads(sent[0].content) == {
        "reason": "no pull request on GitHub proposes this commit 4 days after its publication",
        "commit_sha": SHA,
        "unlinked": True,
    }


@pytest.mark.parametrize(
    ("published", "read"),
    [
        ("2026-12-01T10:00:00.123456Z", datetime(2026, 12, 1, 10, 0, 0, 123456, tzinfo=UTC)),
        ("2026-12-01T10:00:00", None),  # no zone: not trusted
        (None, None),
        (17, None),
        ("yesterday", None),
    ],
)
def test_the_publication_time_is_read_when_the_engine_gives_one(
    published: object, read: datetime | None
) -> None:
    def answer(request: httpx.Request) -> httpx.Response:
        item = {"id": TASK, "adapter_key": "demosite", "commit_sha": SHA, "published_at": published}
        return httpx.Response(200, json={"items": [item]})

    engine = EngineClient("http://engine:8081", "repair-token", transport=httpx.MockTransport(answer))
    assert engine.awaiting_review() == [AwaitingReview(TASK, "demosite", SHA, read)]


# ----------------------------------------------------------------------- the update's gate


class Merges:
    """GitHub's answer to "which merged pull request brought this commit?"."""

    def __init__(self) -> None:
        #: commit -> (pull request number, who merged it, into which branch)
        self.by_commit: dict[str, tuple[int, str, str]] = {}
        self.asked = 0

    def answer(self, request: httpx.Request) -> httpx.Response:
        self.asked += 1
        path = request.url.path.removeprefix("/repos/owner/courier")
        if path.startswith("/commits/") and path.endswith("/pulls"):
            sha = path.split("/")[2]
            if sha not in self.by_commit:
                return httpx.Response(200, json=[])
            number, _, base = self.by_commit[sha]
            return httpx.Response(200, json=[{"number": number, "merged_at": "2026-12-02T10:00:00Z",
                                              "base": {"ref": base}}])  # fmt: skip
        if path.startswith("/pulls/"):
            number = int(path.split("/")[2])
            for n, by, base in self.by_commit.values():
                if n == number:
                    return httpx.Response(200, json={"number": n, "merged": True, "base": {"ref": base},
                                                      "merged_by": {"login": by}})  # fmt: skip
        return httpx.Response(404, json={"message": "Not Found"})

    def github(self) -> GitHub:
        return GitHub("owner/courier", transport=httpx.MockTransport(self.answer))


def commit(repo: Path, name: str) -> str:
    (repo / f"{name}.txt").write_text(name)
    git(repo, "add", "-A")
    git(repo, "commit", "--quiet", "-m", name)
    return git(repo, "rev-parse", "HEAD")


def test_commits_merged_by_a_person_pass_and_anything_else_is_named(source: Path) -> None:
    start = git(source, "rev-parse", "HEAD")
    merges = Merges()
    reviewed = commit(source, "reviewed")
    merges.by_commit[reviewed] = (7, "a-person", "main")
    pushed = commit(source, "pushed-straight")  # no pull request at all
    other = commit(source, "into-another-branch")
    merges.by_commit[other] = (8, "a-person", "develop")
    itself = commit(source, "merged-by-the-ai")
    merges.by_commit[itself] = (9, "courier-ai-bot", "main")

    refusals = deploy_gate.not_merged(source, start, "HEAD", merges.github(), "main", "Courier-AI-Bot")
    assert len(refusals) == 3
    assert refusals[0].startswith(pushed[:12])
    assert "not part of a pull request merged into main" in refusals[0]
    assert refusals[1].startswith(other[:12])
    assert "#9 was merged by the AI service's own account (courier-ai-bot)" in refusals[2]
    assert deploy_gate.not_merged(source, start, reviewed, merges.github(), "main", "courier-ai-bot") == []
    # Without the AI's account named, a merge counts whoever made it.
    assert len(deploy_gate.not_merged(source, start, "HEAD", merges.github(), "main")) == 2
    # Bug fixes 3b: a stray space in the setting must not let the AI's own merge through.
    assert (
        len(deploy_gate.not_merged(source, start, "HEAD", merges.github(), "main", " courier-ai-bot ")) == 3
    )


def test_the_ai_login_from_the_environment_is_trimmed(source: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("AUTO_UPDATE_AI_LOGIN", " courier-ai-bot\t")
    monkeypatch.setenv("AUTO_UPDATE_GITHUB_REPO", "owner/courier")
    found = deploy_gate._github_for(source)
    assert found is not None
    assert found[2] == "courier-ai-bot"


def use(monkeypatch: pytest.MonkeyPatch, merges: Merges, ai_login: str = "courier-ai-bot") -> None:
    monkeypatch.setattr(deploy_gate, "_github_for", lambda repo: (merges.github(), "main", ai_login))


def test_the_gate_command_refuses_an_unreviewed_commit_and_passes_a_merged_one(
    source: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    start = git(source, "rev-parse", "HEAD")
    merges = Merges()
    use(monkeypatch, merges)
    sha = commit(source, "a-change")
    assert deploy_gate.main(["gate", str(source), start, "HEAD"]) == 1
    assert "REFUSED" in capsys.readouterr().out
    merges.by_commit[sha] = (7, "a-person", "main")
    assert deploy_gate.main(["gate", str(source), start, "HEAD"]) == 0
    assert "every new commit came through a pull request merged into main" in capsys.readouterr().out


@pytest.mark.parametrize("ai_login", ["", "   ", "not a login!", "-x"])
def test_without_the_ais_login_the_gate_takes_nothing(
    source: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str], ai_login: str
) -> None:
    # Bug fixes 2, item 12: unset, a merge by the AI's account would count as a person's.
    start = git(source, "rev-parse", "HEAD")
    merges = Merges()
    use(monkeypatch, merges, ai_login)
    merges.by_commit[commit(source, "a-change")] = (7, "courier-ai-bot", "main")
    assert deploy_gate.main(["gate", str(source), start, "HEAD"]) == 4
    out = capsys.readouterr().out
    assert "NOT CONFIGURED" in out
    assert "AUTO_UPDATE_AI_LOGIN" in out
    assert merges.asked == 0, "GitHub is not even asked"


def test_the_owners_own_account_is_accepted_with_a_warning_on_every_run(
    source: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    start = git(source, "rev-parse", "HEAD")
    merges = Merges()
    use(monkeypatch, merges, "Same-As-Owner")
    merges.by_commit[commit(source, "a-change")] = (7, "the-owner", "main")
    for _ in range(2):
        assert deploy_gate.main(["gate", str(source), start, "HEAD"]) == 0
        out = capsys.readouterr().out
        assert "WARNING the AI repair service uses your own GitHub account" in out
        assert "Do not allow bypassing" in out


def test_when_github_cannot_be_asked_the_gate_says_try_again_later(
    source: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    start = git(source, "rev-parse", "HEAD")
    commit(source, "a-change")
    down = GitHub("owner/courier", transport=httpx.MockTransport(lambda r: httpx.Response(503, json={})))
    monkeypatch.setattr(deploy_gate, "_github_for", lambda repo: (down, "main", "courier-ai-bot"))
    assert deploy_gate.main(["gate", str(source), start, "HEAD"]) == 3
    assert "GitHub could not be asked" in capsys.readouterr().out


def test_the_settings_come_from_the_environment_or_dotenv(
    source: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    names = ("REPO", "TOKEN", "BRANCH", "AI_LOGIN", "REQUIRE_PULL_REQUEST")
    for name in (
        f"AUTO_UPDATE_{n}" if n != "REPO" and n != "TOKEN" else f"AUTO_UPDATE_GITHUB_{n}" for n in names
    ):
        monkeypatch.delenv(name, raising=False)
    git(source, "remote", "add", "origin", "git@github.com:owner/courier.git")
    (source / ".env").write_text(
        "AUTO_UPDATE_AI_LOGIN=courier-ai-bot\nAUTO_UPDATE_GITHUB_TOKEN=from-dotenv\n"
    )
    monkeypatch.setenv("AUTO_UPDATE_BRANCH", "release")
    found = deploy_gate._github_for(source)
    assert found is not None
    github, base, ai_login = found
    assert (github._repo, github._token, base, ai_login) == (
        "owner/courier",
        "from-dotenv",
        "release",
        "courier-ai-bot",
    )
    monkeypatch.setenv("AUTO_UPDATE_REQUIRE_PULL_REQUEST", "false")
    assert deploy_gate._github_for(source) is None


def test_a_pull_request_merged_after_a_person_rebased_it_is_never_reported_unlinked() -> None:
    """Its branch deleted after the merge: the work went in; the task is held, as before."""
    now = datetime(2026, 12, 10, 12, 0, tzinfo=UTC)
    engine = Engine(AwaitingReview(TASK, "demosite", SHA, now - timedelta(days=9)))
    rebased = pull(f"ai-repair/{TASK}-1", 7, merged=True)
    rebased["head"] = {**rebased["head"], "sha": OTHER_SHA}  # type: ignore[dict-item]
    github = github_answering({}, deleted=[rebased])
    assert report_reviewed_pull_requests(engine, github, "main", "ai-repair/", now) == 0  # type: ignore[arg-type]
    assert engine.told == []
    # Merged from someone else's copy, or another task's branch: not this task's.
    for other in (pull(f"ai-repair/{TASK}-1", 8, merged=True, repo="someone/courier"),
                  pull(f"ai-repair/{TASK[:-4]}0009-1", 9, merged=True)):  # fmt: skip
        github = github_answering({}, deleted=[other])
        assert report_reviewed_pull_requests(engine, github, "main", "ai-repair/", now) == 1  # type: ignore[arg-type]
        engine.told.clear()


def test_opening_a_pull_request_is_tried_again_when_github_cannot_be_reached() -> None:
    # 2026-12-07: one network drop left pushed work without a pull request.
    from types import SimpleNamespace

    from ai_repair.github import PullRequest
    from ai_repair.service import Repairer

    made = PullRequest(7, "https://github.example/pull/7", "ai-repair/t-1")

    class Flaky:
        def __init__(self, drops: int, opened_meanwhile: bool = False) -> None:
            self.drops, self.opened_meanwhile, self.asked = drops, opened_meanwhile, 0

        def open_pull_request(self, **_: str) -> PullRequest:
            self.asked += 1
            if self.asked <= self.drops:
                raise GitHubError("GitHub could not be reached (ConnectError)")
            return made

        def open_from(self, branch: str) -> PullRequest | None:
            return made if self.opened_meanwhile else None

    def service(github: Flaky) -> SimpleNamespace:
        return SimpleNamespace(github=lambda: github, PULL_REQUEST_TRIES=3, pull_request_wait_s=0)

    once = Flaky(drops=1)
    assert Repairer._open_pull_request(service(once), "ai-repair/t-1", "main", "t", "b") == made  # type: ignore[arg-type]
    assert once.asked == 2
    # The lost answer of a try that worked: found, not opened a second time.
    lost = Flaky(drops=1, opened_meanwhile=True)
    assert Repairer._open_pull_request(service(lost), "ai-repair/t-1", "main", "t", "b") == made  # type: ignore[arg-type]
    assert lost.asked == 1
    always = Flaky(drops=9)
    with pytest.raises(GitHubError):
        Repairer._open_pull_request(service(always), "ai-repair/t-1", "main", "t", "b")  # type: ignore[arg-type]
    assert always.asked == 3

    class Refuses(Flaky):
        def open_pull_request(self, **_: str) -> PullRequest:
            self.asked += 1
            raise GitHubError("GitHub answered 422", 422)

    refused = Refuses(drops=0)
    with pytest.raises(GitHubError):
        Repairer._open_pull_request(service(refused), "ai-repair/t-1", "main", "t", "b")  # type: ignore[arg-type]
    assert refused.asked == 1  # an answer from GitHub is not asked again
