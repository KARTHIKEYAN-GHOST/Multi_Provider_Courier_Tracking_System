"""A copy of the real repository as a local Git remote, and the real sandbox."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
from collections.abc import Generator
from pathlib import Path

import httpx
import pytest

from ai_repair.config import Settings
from ai_repair.github import GitHub
from ai_repair.sandbox import Bubblewrap, SandboxUnavailable, python_roots

#: Set by CI, where bubblewrap, the browser and the kernel headers are installed: a test that
#: skips there (no sandbox, no browser) fails instead, so the sandbox and browser tests can
#: never stop running unnoticed (bug fixes 7a).
EVERY_TEST = os.environ.get("REQUIRE_EVERY_TEST") == "1"


@pytest.hookimpl(wrapper=True)
def pytest_runtest_makereport(
    item: pytest.Item, call: pytest.CallInfo[None]
) -> Generator[None, pytest.TestReport, pytest.TestReport]:
    report = yield
    if EVERY_TEST and report.skipped and not hasattr(report, "wasxfail"):
        report.outcome = "failed"
        report.longrepr = f"skipped where every test must run (REQUIRE_EVERY_TEST=1): {report.longrepr}"
    return report


ROOT = Path(__file__).resolve().parents[2]
VENV = ROOT / "courier-adapters" / ".venv"
_SKIP = shutil.ignore_patterns(".venv", "__pycache__", ".*_cache", "target")


def git(cwd: Path, *arguments: str) -> str:
    done = subprocess.run(
        ["git", "-c", "user.name=test", "-c", "user.email=test@example.com", *arguments],
        cwd=cwd, capture_output=True, text=True, check=True,
    )  # fmt: skip
    return done.stdout.strip()


@pytest.fixture
def source(tmp_path: Path) -> Path:
    """The parts of the repository the repair service touches, as a fresh Git repository."""
    repo = tmp_path / "source"
    for part in ("courier-adapters", "courier-contracts"):
        shutil.copytree(ROOT / part, repo / part, ignore=_SKIP)
    shutil.copytree(ROOT / "courier-engine" / "migrations", repo / "courier-engine" / "migrations")
    (repo / "infrastructure").mkdir()
    shutil.copy(ROOT / "infrastructure" / "docker-compose.yml", repo / "infrastructure")
    git(repo, "init", "--quiet", "-b", "main")
    git(repo, "add", "-A")
    git(repo, "commit", "--quiet", "-m", "start")
    return repo


@pytest.fixture
def remote(tmp_path: Path, source: Path) -> Path:
    """Stands in for GitHub: a bare repository the service clones from and pushes to."""
    bare = tmp_path / "remote.git"
    git(tmp_path, "clone", "--quiet", "--bare", str(source), str(bare))
    return bare


@pytest.fixture
def settings(tmp_path: Path, remote: Path) -> Settings:
    return Settings(
        _env_file=None,
        ai_repair_repo_url=f"file://{remote}",
        ai_repair_work_dir=tmp_path / "work",
        ai_repair_adapters_venv=str(VENV),
        openrouter_model="test/fake-model",
        # Said here, so the tests do not depend on what the default is.
        ai_repair_dry_run=False,
        # The browser has its own tests; whole tasks here are scripted and need none.
        ai_repair_agent_browser=False,
        # The trial run has its own tests, with a stand-in courier; here it would reach for
        # whatever listens on the demo site's address.
        ai_repair_trial=False,
    )


@pytest.fixture(scope="session")
def sandbox() -> Bubblewrap:
    if not (VENV / "bin" / "python").exists():
        pytest.skip("courier-adapters/.venv is missing (run: cd courier-adapters && uv sync)")
    try:
        return Bubblewrap(readonly=python_roots(VENV))
    except SandboxUnavailable as error:
        pytest.skip(f"no sandbox on this machine: {error}")


class PullRequests:
    """GitHub's API as the service meets it (S4): records the pull requests it opens."""

    def __init__(self) -> None:
        self.opened: list[dict[str, object]] = []
        #: An HTTP status to refuse new pull requests with (e.g. a token without the right).
        self.refuse: int | None = None
        #: Every pull request as GitHub lists it; a test may close or merge one.
        self.listed: list[dict[str, object]] = []
        #: Open the pull request, then answer as if it timed out (the answer was lost).
        self.lose_answer = False
        #: What GitHub says of the repository's visibility (None: it does not answer).
        self.private: bool | None = True

    def answer(self, request: httpx.Request) -> httpx.Response:
        if request.method == "POST" and request.url.path == "/repos/owner/courier/pulls":
            if self.refuse:
                return httpx.Response(
                    self.refuse, json={"message": "Resource not accessible by personal access token"}
                )
            body = json.loads(request.content)
            self.opened.append(body)
            number = len(self.opened)
            url = f"https://github.com/owner/courier/pull/{number}"
            self.listed.append(
                {"number": number, "html_url": url,
                 "head": {"ref": body["head"], "sha": "f" * 40, "repo": {"full_name": "owner/courier"}},
                 "state": "open", "merged_at": None}
            )  # fmt: skip
            if self.lose_answer:
                return httpx.Response(504, json={"message": "Gateway Timeout"})
            return httpx.Response(
                201, json={"number": number, "html_url": url, "head": {"ref": body["head"]}}
            )
        if request.method == "GET" and request.url.path == "/repos/owner/courier":
            if self.private is None:
                return httpx.Response(503, json={"message": "Service Unavailable"})
            return httpx.Response(200, json={"full_name": "owner/courier", "private": self.private})
        if request.method == "GET" and request.url.path == "/repos/owner/courier/pulls":
            state = request.url.params.get("state")
            return httpx.Response(200, json=[p for p in self.listed if p["state"] == state])
        return httpx.Response(404, json={"message": "Not Found"})


@pytest.fixture(autouse=True)
def pull_requests(monkeypatch: pytest.MonkeyPatch) -> PullRequests:
    from ai_repair.service import Repairer

    record = PullRequests()
    monkeypatch.setattr(
        Repairer,
        "github",
        lambda self: GitHub("owner/courier", "token", transport=httpx.MockTransport(record.answer)),
    )
    return record
