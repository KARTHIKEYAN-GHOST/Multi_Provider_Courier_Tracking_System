"""S4: the AI's work reaches main only through a pull request a person merged."""

from __future__ import annotations

import json
from pathlib import Path

import httpx
import pytest

from ai_repair import deploy_gate
from ai_repair.__main__ import report_closed_pull_requests
from ai_repair.engine import EngineClient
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


def closed(head: str, number: int, merged: bool) -> dict[str, object]:
    return {"number": number, "html_url": f"https://github.com/owner/courier/pull/{number}",
            "head": {"ref": head}, "merged_at": "2026-12-02T10:00:00Z" if merged else None}  # fmt: skip


def test_only_the_services_own_pull_requests_closed_without_merging_are_listed() -> None:
    pulls = [
        closed(f"ai-repair/{TASK}-1764660000", 7, merged=False),
        closed("ai-repair/merged-one-1", 8, merged=True),
        closed("someone/feature", 9, merged=False),
    ]
    github = GitHub("owner/courier", transport=httpx.MockTransport(lambda r: httpx.Response(200, json=pulls)))
    assert [p.number for p in github.closed_unmerged("ai-repair/")] == [7]


# ------------------------------------------------------------------- closed pull requests


class Engine:
    def __init__(self) -> None:
        self.told: list[tuple[str, str]] = []

    def not_merged(self, task_id: str, pull_request: str) -> bool:
        first = (task_id, pull_request) not in self.told
        self.told.append((task_id, pull_request))
        return first

    def merged(self, task_id: str) -> bool:
        first = (task_id, "merged") not in self.told
        self.told.append((task_id, "merged"))
        return first


def test_the_engine_is_told_about_each_closed_pull_request_of_a_task() -> None:
    pulls = [
        closed(f"ai-repair/{TASK}-1764660000", 7, merged=False),
        closed("ai-repair/selfcheck-1764660000", 8, merged=False),  # the self-check's: no task
        closed("ai-repair/not-a-task-1", 9, merged=False),
    ]
    github = GitHub("owner/courier", transport=httpx.MockTransport(lambda r: httpx.Response(200, json=pulls)))
    engine = Engine()
    assert report_closed_pull_requests(engine, github, "ai-repair/") == 1  # type: ignore[arg-type]
    assert engine.told == [(TASK, "https://github.com/owner/courier/pull/7")]
    assert report_closed_pull_requests(engine, github, "ai-repair/") == 0, "told twice: nothing new"  # type: ignore[arg-type]


def test_the_engine_is_told_about_each_merged_pull_request_of_a_task() -> None:
    # Bug fixes 2, item 4: held lookups start once the fix is deployed; a new courier whose
    # adapter is not deployed in time is marked failed.
    pulls = [
        closed(f"ai-repair/{TASK}-1764660000", 7, merged=True),
        closed("ai-repair/merged-one-1", 8, merged=True),
    ]
    github = GitHub("owner/courier", transport=httpx.MockTransport(lambda r: httpx.Response(200, json=pulls)))
    engine = Engine()
    assert report_closed_pull_requests(engine, github, "ai-repair/") == 1  # type: ignore[arg-type]
    assert engine.told == [(TASK, "merged")]
    assert report_closed_pull_requests(engine, github, "ai-repair/") == 0  # type: ignore[arg-type]


def test_the_engine_client_reports_a_merge() -> None:
    sent: list[httpx.Request] = []

    def answer(request: httpx.Request) -> httpx.Response:
        sent.append(request)
        return httpx.Response(204 if len(sent) == 1 else 404)

    engine = EngineClient("http://engine:8081", "repair-token", transport=httpx.MockTransport(answer))
    assert engine.merged(TASK)
    assert not engine.merged(TASK), "told already"
    assert sent[0].url.path == f"/internal/v1/repairs/{TASK}/merged"


def test_the_engine_client_says_which_pull_request_was_closed() -> None:
    sent: list[httpx.Request] = []

    def answer(request: httpx.Request) -> httpx.Response:
        sent.append(request)
        return httpx.Response(204 if len(sent) == 1 else 404)

    engine = EngineClient("http://engine:8081", "repair-token", transport=httpx.MockTransport(answer))
    assert engine.not_merged(TASK, "https://github.com/owner/courier/pull/7")
    assert not engine.not_merged(TASK, "https://github.com/owner/courier/pull/7")
    assert sent[0].url.path == f"/internal/v1/repairs/{TASK}/not-merged"
    assert json.loads(sent[0].content) == {
        "reason": "the pull request was closed without being merged: https://github.com/owner/courier/pull/7"
    }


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
