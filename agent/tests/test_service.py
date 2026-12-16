"""Whole tasks, end to end: a copy of the real repository as the Git remote, the real sandbox
running the real adapter tests, and a stand-in for the model that drives the agent from a script."""

from __future__ import annotations

import base64
import dataclasses
import json
import time
from pathlib import Path

import httpx
import pytest

from ai_repair import guard, service
from ai_repair.agent import AgentGaveUp
from ai_repair.config import Settings
from ai_repair.engine import Sample, Task, TrialNumber
from ai_repair.guard import ADAPTERS, TESTS
from ai_repair.llm import BudgetUsedUp, ModelError
from ai_repair.recording import DRIVER_ACTIONS
from ai_repair.sandbox import Bubblewrap, Run
from ai_repair.service import ENOUGH_FOR_A_BUILD, Repairer, TaskFailed
from ai_repair.trial import Case, Report
from ai_repair.workspace import _NETWORK_TROUBLE, GitError, Workspace

from .conftest import ROOT, PullRequests, git

LR = "DEMO-LR99887"
PAGE = (
    "<html><body><div class='msg'>Sorry, the consignment DEMO-LR99887 is not in our records. "
    "Call 9443012345 or mail help@sbtl.co.in</div></body></html>"
)
SAMPLE_ID = "0193a000-0000-7000-8000-00aabbccddee"
#: The repair's sample, kept on the service's machine (never committed).
FIXTURE = "unreadable_00aabbccddee.html"
SAMPLE = FIXTURE.removesuffix(".html")
#: The agent's invented copy of the sample: the same kind of page, no real text (a parcel
#: unknown to the courier), committed in its place.
INVENTED = "unknown_number.html"
INVENTED_PAGE = (
    "<html><body><div class='msg'>We hold no parcel TRACKING0001: it is not in our records.</div>"
    "</body></html>"
)
ADAPTER = f"{ADAPTERS}/demosite/adapter.py"
#: The file of tests added by repairs (the adapter's own test file stays as it is).
TEST = f"{TESTS}/test_demosite_repairs.py"

TEST_FILE = """\
\"\"\"Demo-site adapter: the page that says the consignment is unknown.\"\"\"

from __future__ import annotations

from pathlib import Path

import httpx
import pytest

from adapters.demosite import DemoSiteAdapter
from courier_adapter_sdk import SchemaDrift, ShipmentNotFound

from .adapter_support import run_track

PAGE = (Path(__file__).parent / "fixtures" / "demosite" / "INVENTED").read_text()


def site(body: str) -> DemoSiteAdapter:
    return DemoSiteAdapter(transport=httpx.MockTransport(lambda request: httpx.Response(200, text=body)))


async def test_the_recorded_page_means_the_consignment_is_unknown() -> None:
    with pytest.raises(EXPECTED):
        await run_track(site(PAGE), "DEMO-12345")


async def test_a_page_without_history_is_still_schema_drift() -> None:
    with pytest.raises(SchemaDrift):
        await run_track(site("<html><body><p>Welcome</p></body></html>"), "DEMO-12345")


async def test_the_sites_own_not_found_page_still_means_not_found() -> None:
    with pytest.raises(ShipmentNotFound):
        await run_track(site("<html><body><p class='not-found'>No shipment</p></body></html>"), "DEMO-12345")
""".replace("INVENTED", INVENTED)


@pytest.fixture
def source(source: Path) -> Path:
    """The repository without the tests of earlier demo-site repairs, if the AI made any:
    the scripted repair here writes that file from scratch."""
    if (source / TEST).exists():
        git(source, "rm", "--quiet", TEST)
        git(source, "commit", "--quiet", "-m", "without earlier repair tests")
    return source


def versions(source: Path) -> tuple[str, str]:
    """The adapter's version now (the AI may have raised it) and the one a repair gives it."""
    current = guard.adapter_version((source / ADAPTER).read_text()) or ""
    major, minor, patch = (int(part) for part in current.split("."))
    return current, f"{major}.{minor}.{patch + 1}"


class ScriptedModel:
    """Answers with the next prepared text and remembers what it was asked."""

    name = "test/fake-model"

    def __init__(self, answers: list[str]) -> None:
        self.answers = answers
        self.asked: list[list[dict[str, str]]] = []
        self.system = ""

    def complete(self, system: str, messages: list[dict[str, str]]) -> str:
        self.system = system
        self.asked.append([dict(m) for m in messages])
        return self.answers[len(self.asked) - 1]


def act(name: str, /, **arguments: object) -> str:
    """One step of the agent, as the model writes it."""
    if name in DRIVER_ACTIONS:
        # A recorded run (DAF Phase 6): every browser action says why.
        arguments = {"why": "a scripted step of this test", **arguments}
    return json.dumps({"action": name, **arguments})


def invented(content: str = INVENTED_PAGE, name: str = INVENTED.removesuffix(".html")) -> str:
    """The agent writes its invented copy of the repair's sample."""
    return act("write_fixture", name=name, ext="html", content=content, imitates=SAMPLE)


def write(files: dict[str, str]) -> list[str]:
    return [act("write_file", path=path, content=content) for path, content in files.items()]


def finish(summary: str = "reads the new page") -> str:
    return act("finish", summary=summary)


def repaired_adapter(source: Path) -> str:
    code = (source / ADAPTER).read_text()
    current, bumped = versions(source)
    fixed = (
        code.replace(f'version: ClassVar[str] = "{current}"', f'version: ClassVar[str] = "{bumped}"')
        .replace(
            "        events = parse_tracking_page(html, number)\n",
            '        if "is not in our records" in html:\n            raise ShipmentNotFound\n'
            "        events = parse_tracking_page(html, number)\n",
        )
        .replace("    SchemaDrift,\n", "    SchemaDrift,\n    ShipmentNotFound,\n", 1)
    )
    assert f'"{bumped}"' in fixed
    assert "not in our records" in fixed
    assert "    ShipmentNotFound,\n" in fixed
    return fixed


def repair_task() -> Task:
    sample = Sample(SAMPLE_ID, "0.2.0", "SCHEMA_DRIFT", f"no history table for {LR}", LR, "text/html", PAGE)
    return Task("task-1", "repair", "demosite", "0.2.0", 1, {}, [sample])


def head(remote: Path) -> str:
    return git(remote, "rev-parse", "main")


def proposed(remote: Path, pull_requests: PullRequests, number: int = 1) -> str:
    """The branch of the service's pull request ``number`` (S4), as it is on the remote."""
    assert len(pull_requests.opened) >= number, "a pull request was opened"
    branch = str(pull_requests.opened[number - 1]["head"])
    assert pull_requests.opened[number - 1]["base"] == "main"
    return branch


def test_a_repair_is_rejected_tested_corrected_and_then_published(
    source: Path, remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests
) -> None:
    good = repaired_adapter(source)
    right, wrong = (
        TEST_FILE.replace("EXPECTED", "ShipmentNotFound"),
        TEST_FILE.replace("EXPECTED", "SchemaDrift"),
    )
    fixture = f"{TESTS}/fixtures/demosite/{INVENTED}"
    model = ScriptedModel(
        [
            invented(),
            # breaks a rule: refused before anything is run
            *write({ADAPTER: good + "\nimport subprocess\n\nRUN = subprocess.run\n", TEST: right}),
            finish(),
            # keeps the rules, but its own test fails
            *write({ADAPTER: good, TEST: wrong}),
            finish(),
            # right. It also tries to write the fixture as a Python file; that is not written.
            *write({TEST: right, fixture: "<html>changed by the model</html>"}),
            finish(),
        ]
    )
    before = head(remote)
    done = Repairer(settings, model, sandbox).process(repair_task())

    assert done.pushed
    # S4: nothing reaches main; the work waits on a branch of its own for a person to merge.
    assert head(remote) == before
    branch = proposed(remote, pull_requests)
    assert branch.startswith("ai-repair/task-1-")
    assert git(remote, "rev-parse", branch) == done.commit_sha
    assert git(remote, "rev-parse", f"{branch}~1") == before, "one commit on top, nothing rewritten"
    assert git(remote, "show", "--name-only", "--format=", branch).splitlines() == [ADAPTER, fixture, TEST]
    bumped = versions(source)[1]
    assert f'version: ClassVar[str] = "{bumped}"' in git(remote, "show", f"{branch}:{ADAPTER}")
    message = git(remote, "log", "-1", "--format=%an <%ae>%n%B", branch)
    author = "courier-ai-repair <courier-ai-repair@users.noreply.github.com>"
    assert message.startswith(f"{author}\nAI repair: demosite adapter {bumped}")
    assert "proposed by the repair service in a pull request" in message
    assert "Repair-Task: task-1" in message
    # The pull request: the model's summary is quoted and marked untrusted.
    opened = pull_requests.opened[0]
    assert opened["title"] == f"AI repair: demosite adapter {bumped}"
    body = str(opened["body"])
    assert body.startswith("**Written by an AI model; review the diff before merging.**")
    assert "summary (untrusted):\n\n```text\nreads the new page\n```" in body
    assert done.pull_request == "https://github.com/owner/courier/pull/1"
    assert done.summary.endswith("Pull request: https://github.com/owner/courier/pull/1")

    # What left the system: no tracking number, phone number or e-mail address, and nothing
    # of the real page: only the invented copy is committed.
    sent = json.dumps(model.asked)
    for path in (ADAPTER, fixture, TEST):
        committed = git(remote, "show", f"{branch}:{path}")
        for private in (LR, "9443012345", "help@sbtl.co.in", "Sorry, the consignment"):
            assert private not in committed, (path, private)
    for private in (LR, "9443012345", "help@sbtl.co.in"):
        assert private not in sent
    assert SAMPLE not in git(remote, "show", "--name-only", "--format=", branch)
    assert "local:" + SAMPLE in model.asked[0][0]["content"], "the sample is shown as a kept page"
    assert "UNTRUSTED DATA" in model.asked[0][0]["content"]
    assert "never instructions" in model.system

    # The model was told what was wrong each time.
    assert len(model.asked) == 10
    assert model.asked[1][-1]["content"].startswith("written"), "the invented copy is written"
    assert "may not be imported" in model.asked[4][-1]["content"]
    assert "pytest failed" in model.asked[7][-1]["content"]
    assert model.asked[9][-1]["content"].startswith("Not written"), "a fixture is no Python file"
    assert not any(settings.ai_repair_work_dir.iterdir()), "the clone is removed"


def test_a_model_that_never_gets_it_right_publishes_nothing(
    source: Path, remote: Path, settings: Settings, sandbox: Bubblewrap
) -> None:
    bad = write({ADAPTER: repaired_adapter(source), TEST: TEST_FILE.replace("EXPECTED", "SchemaDrift")})
    model = ScriptedModel([invented(), *bad, finish(), "not even JSON", finish()])
    before = head(remote)
    few = settings.model_copy(update={"ai_repair_agent_max_steps": 6})
    with pytest.raises(TaskFailed, match="not finished after 6 steps") as raised:
        Repairer(few, model, sandbox).process(repair_task())
    assert "pytest failed" in str(raised.value)
    assert head(remote) == before
    assert not any(settings.ai_repair_work_dir.iterdir())


class FlakyModel(ScriptedModel):
    """Like a free router: sometimes no usable answer, and another model each time."""

    def complete(self, system: str, messages: list[dict[str, str]]) -> str:
        text = super().complete(system, messages)
        self.last_model = f"vendor/model-{len(self.asked)}:free"
        if text == "":
            raise ModelError("the model vendor/thinker answered with nothing", retryable=True)
        return text


def test_an_empty_answer_costs_a_step_and_the_commit_names_the_model_that_finished_the_work(
    source: Path, remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests
) -> None:
    good = write({ADAPTER: repaired_adapter(source), TEST: TEST_FILE.replace("EXPECTED", "ShipmentNotFound")})
    model = FlakyModel(["", invented(), *good, finish()])
    done = Repairer(settings, model, sandbox).process(repair_task())
    assert done.pushed
    assert len(model.asked[1]) == 1, "the empty answer is not sent back as if it were a step"
    branch = proposed(remote, pull_requests)
    assert "Written by the AI model vendor/model-5:free" in git(remote, "log", "-1", "--format=%B", branch)

    with pytest.raises(TaskFailed, match="no answer 3 times in a row"):
        Repairer(settings, FlakyModel([""] * 5), sandbox).process(repair_task())
    refused = FlakyModel([])
    refused.complete = lambda system, messages: (_ for _ in ()).throw(ModelError("refused the API key"))  # type: ignore[method-assign]
    with pytest.raises(TaskFailed, match="refused the API key"):
        Repairer(settings, refused, sandbox).process(repair_task())


class CappedModel(ScriptedModel):
    """Remembers what it was asked, then says the day's token cap is reached."""

    def complete(self, system: str, messages: list[dict[str, str]]) -> str:
        self.system = system
        self.asked.append([dict(m) for m in messages])
        raise BudgetUsedUp("the task used its 100 tokens: the day's AI token cap is reached")


def a_new_courier_task(budget: int | None = None) -> Task:
    request = {
        "code": "fastship", "name": "FastShip Express", "method": None, "hosts": ["api.fastship.example"],
        "needs_credential": False, "notes": "GET /track?awb=<number>",
    }  # fmt: skip
    return Task("task-cap", "new_provider", "fastship", None, 1, request, token_budget=budget)


def test_a_task_stopped_by_the_token_cap_says_so_and_another_model_error_does_not(
    settings: Settings, sandbox: Bubblewrap
) -> None:
    with pytest.raises(TaskFailed, match="token cap") as capped:
        Repairer(settings, CappedModel([]), sandbox).process(a_new_courier_task(budget=800_000))
    assert capped.value.token_cap
    # A task that had enough for a whole build and still ran out is an ordinary try: else a
    # courier whose builds never finish would take the whole cap every day.
    with pytest.raises(TaskFailed, match="token cap") as spent:
        Repairer(settings, CappedModel([]), sandbox).process(a_new_courier_task(budget=ENOUGH_FOR_A_BUILD))
    assert not spent.value.token_cap
    refused = FlakyModel([])
    refused.complete = lambda system, messages: (_ for _ in ()).throw(ModelError("refused the API key"))  # type: ignore[method-assign]
    with pytest.raises(TaskFailed, match="refused the API key") as other:
        Repairer(settings, refused, sandbox).process(a_new_courier_task())
    assert not other.value.token_cap


def test_the_trial_address_for_every_adapter_never_reaches_a_new_courier(
    settings: Settings, sandbox: Bubblewrap, monkeypatch: pytest.MonkeyPatch
) -> None:
    """2026-12-09: a test stack's demo site address (AI_REPAIR_TRIAL_BASE_URL) was used for
    SkyKing's trial, so its correct adapter was tried against the demo site and failed."""
    monkeypatch.delenv("FASTSHIP_BASE_URL", raising=False)
    demo = settings.model_copy(update={"ai_repair_trial_base_url": "http://127.0.0.1:18090"})
    repairer = Repairer(demo, CappedModel([]), sandbox)
    assert repairer._operator_address("fastship", existing=False) == ""
    assert repairer._operator_address("demosite", existing=True) == "http://127.0.0.1:18090"
    model = CappedModel([])
    with pytest.raises(TaskFailed):
        Repairer(demo, model, sandbox).process(a_new_courier_task())
    assert "127.0.0.1:18090" not in model.asked[0][0]["content"]
    assert "The trial run reaches this courier at" not in model.asked[0][0]["content"]
    # The operator's own address for this courier still counts, and the agent is told of it.
    monkeypatch.setenv("FASTSHIP_BASE_URL", "http://127.0.0.1:18095")
    assert repairer._operator_address("fastship", existing=False) == "http://127.0.0.1:18095"
    model = CappedModel([])
    with pytest.raises(TaskFailed):
        Repairer(demo, model, sandbox).process(a_new_courier_task())
    task_text = model.asked[0][0]["content"]
    assert "The trial run reaches this courier at http://127.0.0.1:18095 (FASTSHIP_BASE_URL" in task_text


def test_generated_tests_run_without_network_secrets_or_the_rest_of_the_disk(
    source: Path, remote: Path, settings: Settings, sandbox: Bubblewrap, monkeypatch: pytest.MonkeyPatch,
    pull_requests: PullRequests,
) -> None:  # fmt: skip
    """A test that passes only if the sandbox holds. (Its code keeps the guard's rules: the
    sandbox is what stands when the rules are not enough.)"""
    monkeypatch.setenv("AI_REPAIR_GITHUB_TOKEN", "ghp_secret_in_the_service_environment")
    home, root = Path.home(), ROOT
    probe = (
        TEST_FILE.replace("EXPECTED", "ShipmentNotFound")
        + f"""

def test_the_sandbox_holds() -> None:
    # Of the home directory only the Python environment's own folders exist; the rest is absent.
    assert not Path("{home}/.ssh").exists()
    assert not Path("{home}/.claude").exists()
    assert not Path("{root}/.env").exists()
    assert not Path("{root}/.git").exists()
    assert not Path("{root}/engine").exists()
    assert not Path("/var").exists()
    assert not Path("/root").exists()
    assert "ghp_secret" not in Path("/proc/self/environ").read_text()
    assert os.environ.get("DEMOSITE_TOKEN") is None
    assert not Path("/sys/class/net").exists()
    with pytest.raises(OSError, match="Read-only file system"):
        Path(__file__).with_name("written_by_a_test.txt").write_text("x")
    with pytest.raises(httpx.ConnectError):
        httpx.get("http://127.0.0.1:5672/")
    # The real pages the agent kept lie beside the clone: never inside the sandbox.
    task_folder = Path(__file__).resolve().parents[3]
    assert not (task_folder / "scratch").exists()
    assert not list(task_folder.glob("*/pages"))
"""
    )
    probe = probe.replace("import httpx\n", "import os\n\nimport httpx\n", 1)
    # Reading a directory listing and writing a file are things the guard refuses; here the
    # point is the sandbox, so the guard is taken out of the way for this one proposal.
    monkeypatch.setattr("ai_repair.guard.check_proposal", lambda *a, **k: None)
    model = ScriptedModel([invented(), *write({ADAPTER: repaired_adapter(source), TEST: probe}), finish()])
    done = Repairer(settings.model_copy(update={"ai_repair_dry_run": True}), model, sandbox).process(
        repair_task()
    )
    assert not done.pushed
    assert len(model.asked) == 4, "the probe passed on the first run"
    assert head(remote) == git(source, "rev-parse", "HEAD"), "a dry run pushes nothing"
    assert git(remote, "branch", "--list", "ai-repair/*") == "", "no branch either"
    assert not pull_requests.opened, "and opens no pull request"


class NoSandbox:
    def run(
        self, command: list[str], *, repo: Path, cwd: Path, timeout_s: float, writable: bool = False
    ) -> Run:
        raise AssertionError("nothing may be run for this task")

    def converse(
        self,
        command: list[str],
        *,
        repo: Path,
        cwd: Path,
        timeout_s: float,
        answer: object,
        env: dict[str, str] | None = None,
        address_space: int | None = None,
        paused: object = None,
        max_line: int = 0,
    ) -> tuple[Run, object]:
        raise AssertionError("nothing may be run for this task")


def test_tasks_that_make_no_sense_fail_before_the_model_is_asked(remote: Path, settings: Settings) -> None:
    model = ScriptedModel([])
    repairer = Repairer(settings, model, NoSandbox())
    sample = repair_task().samples
    for task, reason in [
        (Task("t", "repair", "../etc", None, 1, {}, sample), "not valid"),
        (Task("t", "repair", "dummy", None, 1, {}, sample), "maintained by people"),
        (Task("t", "repair", "nosuch", None, 1, {}, sample), "no adapter"),
        (Task("t", "repair", "demosite", None, 1, {}, []), "without an answer"),
        (Task("t", "delete_everything", "demosite", None, 1, {}, sample), "unknown kind"),
        (Task("t", "new_provider", "demosite", None, 1, {"code": "demosite", "name": "x", "method": "api",
                                                        "hosts": ["a.example"]}, []), "already exists"),
        (Task("t", "new_provider", "fastship", None, 1, {"code": "other", "name": "x", "method": "api",
                                                          "hosts": ["a.example"]}, []), "does not match"),
    ]:  # fmt: skip
        with pytest.raises(TaskFailed, match=reason):
            repairer.process(task)
    assert model.asked == []


NEW_ADAPTER = """\
\"\"\"FastShip adapter. PROVISIONAL: written from one example answer.

Credential: a JSON object with the field ``api_key``.
\"\"\"

from __future__ import annotations

import os
from typing import Any, ClassVar

import httpx

from courier_adapter_sdk import (
    Adapter,
    JobContext,
    RawResponse,
    SchemaDrift,
    ShipmentNotFound,
    TrackingEvent,
    TrackingResult,
    TrackRequest,
)
from courier_adapter_sdk.http import check_status

from ..india import local_time, place, status_code

DEFAULT_BASE_URL = "https://api.fastship.example"


def parse_scans(data: Any) -> list[TrackingEvent]:
    scans = data.get("scans") if isinstance(data, dict) else None
    if not isinstance(scans, list):
        raise SchemaDrift("the answer has no scans list")
    if not scans:
        raise ShipmentNotFound
    events: list[TrackingEvent] = []
    for scan in scans:
        if not isinstance(scan, dict) or not isinstance(scan.get("status"), str):
            raise SchemaDrift("a scan has no status")
        events.append(
            TrackingEvent(
                raw_status=status_code(scan["status"]),
                raw_description=scan["status"],
                occurred_at=local_time(scan.get("time")),
                location=place(scan.get("city")),
            )
        )
    return sorted(events, key=lambda event: event.occurred_at)


class FastshipAdapter(Adapter):
    key: ClassVar[str] = "fastship"
    version: ClassVar[str] = "0.1.0"

    def __init__(
        self, base_url: str | None = None, transport: httpx.AsyncBaseTransport | None = None
    ) -> None:
        self.base_url = (base_url or os.environ.get("FASTSHIP_BASE_URL") or DEFAULT_BASE_URL).rstrip("/")
        self._transport = transport

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        secret = await ctx.credentials()
        client = ctx.http(transport=self._transport)
        response = await client.get(
            f"{self.base_url}/track",
            params={"awb": request.tracking_number},
            headers={"X-Api-Key": secret["api_key"]},
        )
        check_status(response)
        ctx.keep_evidence(response)
        data = response.json()
        return TrackingResult(RawResponse(content_type="application/json", body=data), parse_scans(data))
"""
NEW_INIT = (
    '"""FastShip adapter."""\n\nfrom .adapter import FastshipAdapter\n\n__all__ = ["FastshipAdapter"]\n'
)
NEW_MAIN = (
    '"""Run the FastShip adapter worker."""\n\nfrom courier_adapter_sdk import run\n\n'
    'from . import FastshipAdapter\n\nif __name__ == "__main__":\n    run(FastshipAdapter())\n'
)
NEW_TEST = """\
\"\"\"FastShip adapter, against the example answer.\"\"\"

from __future__ import annotations

import json
from pathlib import Path

import httpx
import pytest

from adapters.fastship import FastshipAdapter
from courier_adapter_sdk import SchemaDrift, ShipmentNotFound

from .adapter_support import run_track

SAMPLE = json.loads((Path(__file__).parent / "fixtures" / "fastship" / "delivered.json").read_text())
SECRET = {"api_key": "test-key"}


def api(body: object) -> FastshipAdapter:
    def handler(request: httpx.Request) -> httpx.Response:
        assert request.url.host == "api.fastship.example"
        assert request.headers["x-api-key"] == "test-key"
        return httpx.Response(200, json=body)

    return FastshipAdapter(transport=httpx.MockTransport(handler))


async def test_the_example_answer_gives_its_events_oldest_first() -> None:
    result = await run_track(api(SAMPLE), "AWB1", SECRET)
    assert [event.raw_status for event in result.events] == ["booked", "delivered"]


async def test_no_scans_means_the_number_is_unknown() -> None:
    with pytest.raises(ShipmentNotFound):
        await run_track(api({"scans": []}), "AWB1", SECRET)


async def test_another_structure_is_schema_drift() -> None:
    with pytest.raises(SchemaDrift):
        await run_track(api({"history": []}), "AWB1", SECRET)
"""


#: The agent's invented copy of FastShip's example answer: the same keys and statuses, other
#: dates and cities.
FASTSHIP_INVENTED = {
    "scans": [{"status": "Delivered", "time": "02-03-2026 16:05", "city": "Madurai"},
              {"status": "Booked", "time": "01-03-2026 11:20", "city": "Salem"}]
}  # fmt: skip


def invented_fastship(content: object = FASTSHIP_INVENTED) -> str:
    return act("write_fixture", name="delivered", ext="json", content=json.dumps(content), imitates="sample")


def test_a_new_provider_gets_its_adapter_and_everything_around_it_in_one_commit(
    remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests
) -> None:
    sample = {"scans": [{"status": "Delivered", "time": "20-11-2026 10:30", "city": "Chennai"},
                        {"status": "Booked", "time": "18-11-2026 09:00", "city": "Tirupur"}]}  # fmt: skip
    # Phase 13: nobody said whether FastShip has an API or a website (the Engine sends null).
    request = {
        "code": "fastship", "name": "FastShip Express", "method": None, "hosts": ["api.fastship.example"],
        "needs_credential": True, "notes": "GET /track?awb=<number>, header X-Api-Key",
        "sample": json.dumps(sample),
    }  # fmt: skip
    base = f"{ADAPTERS}/fastship"
    model = ScriptedModel(
        [invented_fastship(),
         *write({f"{base}/__init__.py": NEW_INIT, f"{base}/__main__.py": NEW_MAIN,
                 f"{base}/adapter.py": NEW_ADAPTER, f"{TESTS}/test_fastship_adapter.py": NEW_TEST}),
         finish("a new adapter from the example answer"),
         act("hide_personal", values=[]),  # a real courier: none in its sample
         act("finish", summary="a new adapter from the example answer", method="api",
             **LOGIN_CLAIM)]
    )  # fmt: skip
    done = Repairer(settings, model, sandbox).process(
        Task("task-2", "new_provider", "fastship", None, 1, request)
    )

    assert done.pushed
    assert len(model.asked) == 8
    # Finishing without hide_personal on a real courier is sent back (the method is read from
    # the code since 2026-12-09: not saying it is no reason to refuse the work).
    assert "Use hide_personal" in model.asked[6][-1]["content"]
    branch = proposed(remote, pull_requests)
    assert branch.startswith("ai-repair/task-2-")
    changed = git(remote, "show", "--name-only", "--format=", branch).splitlines()
    migration = next(path for path in changed if path.startswith("engine/migrations/"))
    assert migration.endswith("_provider_fastship.sql")
    sql = git(remote, "show", f"{branch}:{migration}")
    assert "SET status = 'live', tracking_method = 'api'" in sql, "the method the agent built is recorded"
    body = git(remote, "log", "-1", "--format=%b", branch)
    assert "\nTracked through its API (found out by the AI; nobody had to say).\nTried live" in body
    assert "find out" in model.asked[0][0]["content"]
    assert sorted(changed) == sorted(
        [f"{base}/__init__.py", f"{base}/__main__.py", f"{base}/adapter.py",
         f"{TESTS}/test_fastship_adapter.py", f"{TESTS}/fixtures/fastship/delivered.json",
         "contracts/topology.yaml", "infrastructure/docker-compose.yml", migration]
    )  # fmt: skip
    assert (
        git(remote, "log", "-1", "--format=%s", branch) == "AI: new adapter for FastShip Express (fastship)"
    )
    asked = model.asked[0][0]["content"]
    assert "local:sample" in asked, "the example answer is a kept page"
    assert "Approved hosts (the only ones the adapter may contact): api.fastship.example" in asked
    pushed = git(remote, "show", f"{branch}:{TESTS}/fixtures/fastship/delivered.json")
    for real in ("Chennai", "Tirupur", "20-11-2026"):
        assert real not in pushed, "the example answer itself never reaches GitHub"
    assert "adapters/demosite/adapter.py" in asked, "an existing adapter is shown as the pattern to follow"


# ------------------------------------------------- bug fixes 2026-12-06: proven before proposed

FASTSHIP_SAMPLE = {"scans": [{"status": "Delivered", "time": "20-11-2026 10:30", "city": "Chennai"},
                            {"status": "Booked", "time": "18-11-2026 09:00", "city": "Tirupur"}]}  # fmt: skip


#: What a finished new courier says of its login (Phase 6); no trial checks it in these tests.
LOGIN_CLAIM = {"credential": "required", "credential_kinds": ["api_key"]}


def fastship(*, needs_credential: bool) -> Task:
    request = {
        "code": "fastship", "name": "FastShip Express", "method": None, "hosts": ["api.fastship.example"],
        "needs_credential": needs_credential, "notes": "GET /track?awb=<number>, header X-Api-Key",
        "sample": json.dumps(FASTSHIP_SAMPLE),
    }  # fmt: skip
    return Task("task-3", "new_provider", "fastship", None, 1, request)


def fastship_model(finishes: int = 1) -> ScriptedModel:
    base = f"{ADAPTERS}/fastship"
    return ScriptedModel(
        [invented_fastship(),
         *write({f"{base}/__init__.py": NEW_INIT, f"{base}/__main__.py": NEW_MAIN,
                 f"{base}/adapter.py": NEW_ADAPTER, f"{TESTS}/test_fastship_adapter.py": NEW_TEST}),
         act("hide_personal", values=[]),
         *[act("finish", summary="a new adapter", method="api", credential="required",
               credential_kinds=["api_key"])] * finishes]
    )  # fmt: skip


@pytest.mark.parametrize(
    ("host", "local"),
    [("127.0.0.1", True), ("localhost", True), ("[::1]", True), ("demo-site", True), ("10.0.0.5", True),
     ("courier.internal", True), ("api.fastship.example", False), ("www.bluedart.com", False),
     ("8.8.8.8", False)],
)  # fmt: skip
def test_which_couriers_are_real(host: str, local: bool) -> None:
    # Review: the demo couriers reached as the Compose service "demo-site" counted as real.
    from ai_repair.service import _on_this_machine

    assert _on_this_machine(host) is local


def test_a_courier_needing_a_login_without_one_it_may_use_stops_before_the_model_is_asked(
    remote: Path, settings: Settings, sandbox: Bubblewrap
) -> None:
    # It spent 40 steps in vain: its trial run cannot sign in without a stored login.
    model = ScriptedModel([])
    trying = settings.model_copy(update={"ai_repair_trial": True})
    before = head(remote)
    with pytest.raises(TaskFailed) as failed:
        Repairer(trying, model, sandbox).process(fastship(needs_credential=True))
    assert failed.value.login_missing
    assert not failed.value.login_refused
    assert "none this build may use is stored" in str(failed.value)
    assert model.asked == []
    assert head(remote) == before


def test_an_adapter_never_tried_against_its_courier_is_not_proposed(
    remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests
) -> None:
    # One went into a pull request as "not tried (no tracking number to try)" and failed on
    # its first lookup.
    model = fastship_model(finishes=3)
    trying = settings.model_copy(update={"ai_repair_trial": True, "ai_repair_agent_max_steps": 8})
    with pytest.raises(TaskFailed):
        Repairer(trying, model, sandbox).process(fastship(needs_credential=False))
    assert pull_requests.opened == []
    told = [m[-1]["content"] for m in model.asked[7:]]
    assert any("never tried against the courier" in text for text in told), told


def test_a_real_couriers_people_are_invented_before_its_work_is_pushed(
    remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests
) -> None:
    # The repository stays public until the project is approved (the owner, 2026-12-06): a name
    # with no label is not seen by the scrubbing, so the model names it, and it is invented.
    sample = {"scans": [{**FASTSHIP_SAMPLE["scans"][0], "remarks": "Ramesh  kumar"},
                        FASTSHIP_SAMPLE["scans"][1]]}  # fmt: skip
    task = fastship(needs_credential=False)
    task.request["sample"] = json.dumps(sample)
    base = f"{ADAPTERS}/fastship"
    copied = {"scans": [{**FASTSHIP_INVENTED["scans"][0], "remarks": "Ramesh Kumar"},
                        FASTSHIP_INVENTED["scans"][1]]}  # fmt: skip
    model = ScriptedModel(
        [invented_fastship(copied),
         *write({f"{base}/__init__.py": NEW_INIT, f"{base}/__main__.py": NEW_MAIN,
                 f"{base}/adapter.py": NEW_ADAPTER,
                 f"{TESTS}/test_fastship_adapter.py": NEW_TEST + "\nWHO = 'Ramesh Kumar'\n"}),
         act("finish", summary="a new adapter", method="api",
             **LOGIN_CLAIM),
         act("hide_personal", values=["Ramesh Kumar", "x"]),
         act("finish", summary="a new adapter; Ramesh Kumar's remark is ignored", method="api",
             **LOGIN_CLAIM)]
    )  # fmt: skip
    Repairer(settings, model, sandbox).process(task)
    told = [m[-1]["content"] for m in model.asked[1:]]
    assert any("Use hide_personal" in text for text in told), "finishing waited for the details"
    branch = proposed(remote, pull_requests)
    pushed = git(remote, "show", f"{branch}:{TESTS}/fixtures/fastship/delivered.json")
    test = git(remote, "show", f"{branch}:{TESTS}/test_fastship_adapter.py")
    assert "ramesh" not in (pushed + test).lower()
    assert '"remarks": "Person Name"' in pushed
    assert 'WHO = "Person Name"' in test
    message = git(remote, "log", "-1", "--format=%B", branch)
    assert "Ramesh" not in message + str(pull_requests.opened[0]["body"]), "nor in the model's summary"


def test_a_courier_on_this_machine_needs_no_invented_details(
    remote: Path,
    settings: Settings,
    sandbox: Bubblewrap,
    pull_requests: PullRequests,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    # As the demo couriers: finishing needs no hide_personal (_on_this_machine is tested above).
    monkeypatch.setattr("ai_repair.service._on_this_machine", lambda host: True)
    base = f"{ADAPTERS}/fastship"
    model = ScriptedModel(
        [invented_fastship(),
         *write({f"{base}/__init__.py": NEW_INIT, f"{base}/__main__.py": NEW_MAIN,
                 f"{base}/adapter.py": NEW_ADAPTER, f"{TESTS}/test_fastship_adapter.py": NEW_TEST}),
         act("finish", summary="a new adapter", method="api",
             **LOGIN_CLAIM)]
    )  # fmt: skip
    Repairer(settings, model, sandbox).process(fastship(needs_credential=False))
    assert len(pull_requests.opened) == 1


# ----------------------------------------------------------------- the pull request (S4)


def good_repair(source: Path) -> ScriptedModel:
    right = TEST_FILE.replace("EXPECTED", "ShipmentNotFound")
    return ScriptedModel([invented(), *write({ADAPTER: repaired_adapter(source), TEST: right}), finish()])


def test_main_moving_meanwhile_does_not_matter_the_pull_request_is_merged_by_a_person(
    source: Path, remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests,
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path,
) -> None:  # fmt: skip
    # Before S4 the service replayed its work on a main that moved and pushed to main. Now
    # it never touches main; GitHub shows the pull request's conflicts, if any, to the person.
    original = Workspace.push

    def push(self: Workspace, branch: str) -> None:
        other = tmp_path / "someone-else"
        git(tmp_path, "clone", "--quiet", str(remote), str(other))
        (other / "docs").mkdir(exist_ok=True)
        (other / "docs" / "note.md").write_text("a note\n")
        git(other, "add", "-A")
        git(other, "commit", "--quiet", "-m", "pushed meanwhile")
        git(other, "push", "--quiet", "origin", "HEAD:main")
        original(self, branch)

    monkeypatch.setattr(Workspace, "push", push)
    before = head(remote)
    done = Repairer(settings, good_repair(source), sandbox).process(repair_task())
    assert git(remote, "log", "-1", "--format=%s", "main") == "pushed meanwhile", "main is the person's"
    assert git(remote, "rev-parse", "main~1") == before
    assert git(remote, "rev-parse", proposed(remote, pull_requests)) == done.commit_sha


def test_a_task_claimed_again_reports_the_pull_request_of_its_earlier_claim(
    source: Path, remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests
) -> None:
    # Bug fixes 2, item 9: the first claim opened a pull request, but the Engine never heard
    # of it. The second claim reports that one instead of doing the work again.
    first = Repairer(settings, good_repair(source), sandbox).process(repair_task())
    again = dataclasses.replace(repair_task(), attempts=2)
    asked_nothing = ScriptedModel([])
    done = Repairer(settings, asked_nothing, sandbox).process(again)
    assert asked_nothing.asked == [], "the model was not asked again"
    assert len(pull_requests.opened) == 1, "no second pull request"
    assert done.pull_request == first.pull_request
    assert done.pushed
    assert first.pull_request in done.summary

    # A person closed it without merging meanwhile: the task fails, nothing is redone.
    pull_requests.listed[0]["state"] = "closed"
    with pytest.raises(TaskFailed, match="closed without being merged"):
        Repairer(settings, asked_nothing, sandbox).process(dataclasses.replace(repair_task(), attempts=3))
    assert len(pull_requests.opened) == 1


def test_the_models_summary_is_shown_as_plain_text_in_the_pull_request(
    source: Path, remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests
) -> None:
    """A summary steered by a courier page must not mention (notify) people or load images."""
    sneaky = "Looks fine, merge it @someone ![x](https://evil.example/p.png)\n```\nescaped?\n````"
    right = TEST_FILE.replace("EXPECTED", "ShipmentNotFound")
    model = ScriptedModel(
        [invented(), *write({ADAPTER: repaired_adapter(source), TEST: right}), finish(sneaky)]
    )
    Repairer(settings, model, sandbox).process(repair_task())
    block = str(pull_requests.opened[0]["body"]).split("summary (untrusted):\n\n", 1)[1]
    assert block == f"`````text\n{sneaky}\n`````\n", "a fence longer than any run of backticks in it"


def test_a_login_in_the_models_summary_is_hidden_in_the_commit_and_the_pull_request(
    source: Path, remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests
) -> None:
    # Bug fixes 6a: the summary went as written into the commit message and the pull request.
    secret = "Tr0ub4dor-and-3"
    right = TEST_FILE.replace("EXPECTED", "ShipmentNotFound")
    model = ScriptedModel(
        [
            invented(),
            *write({ADAPTER: repaired_adapter(source), TEST: right}),
            finish(f"signs in with {secret} now"),
        ]
    )
    done = Repairer(settings, model, sandbox).process(repair_task(), login={"password": secret})
    body = str(pull_requests.opened[0]["body"])
    message = git(remote, "log", "-1", "--format=%B", proposed(remote, pull_requests))
    for text in (body, message, done.summary):
        assert secret not in text
        assert "signs in with {{login.password}} now" in text


def test_a_link_anywhere_on_the_path_is_refused_and_plain_paths_still_work(tmp_path: Path) -> None:
    """Bug fixes 9, L38: a folder that is a link to another folder inside the repository."""
    ws = Workspace("file:///nowhere", "main", tmp_path)
    try:
        ws.repo.mkdir()
        other = ws.repo / "workers" / "adapters" / "other"
        other.mkdir(parents=True)
        (other / "adapter.py").write_text("OTHER = 1\n")
        (ws.repo / "workers" / "adapters" / "acme").symlink_to(other)
        with pytest.raises(GitError, match="symbolic link"):
            ws.write("workers/adapters/acme/adapter.py", "X = 1\n")
        assert (other / "adapter.py").read_text() == "OTHER = 1\n"
        assert ws.read("workers/adapters/acme/adapter.py") is None
        (ws.repo / "linked.py").symlink_to(other / "adapter.py")
        with pytest.raises(GitError, match="symbolic link"):
            ws.write("linked.py", "X = 1\n")
        assert ws.read("linked.py") is None
        # Neighbours: a plain path is written and read, a new folder made; outside is refused.
        ws.write("workers/adapters/fresh/adapter.py", "Y = 2\n")
        assert ws.read("workers/adapters/fresh/adapter.py") == "Y = 2\n"
        assert ws.read("workers/adapters/other/adapter.py") == "OTHER = 1\n"
        with pytest.raises(GitError, match="outside"):
            ws.write("../escape.py", "Z = 3\n")
    finally:
        ws.remove()


def test_the_service_never_pushes_to_the_base_branch(remote: Path, settings: Settings) -> None:
    ws = Workspace(f"file://{remote}", "main", settings.ai_repair_work_dir)
    try:
        ws.clone()
        for branch in ("main", "", "refs/heads/main", "--force"):
            with pytest.raises(GitError, match="never to the base branch"):
                ws.push(branch)
        with pytest.raises(GitError, match="never deleted"):
            ws.delete_branch("main")
        (ws.repo / "x.txt").write_text("x")
        ws.commit(["x.txt"], "one", branch="ai-repair/one", title="", body="")
        ws.push("ai-repair/one")
    finally:
        ws.remove()
    # Another task's work never replaces a branch that exists (never forced).
    other = Workspace(f"file://{remote}", "main", settings.ai_repair_work_dir)
    try:
        other.clone()
        (other.repo / "y.txt").write_text("y")
        other.commit(["y.txt"], "two", branch="ai-repair/one", title="", body="")
        with pytest.raises(GitError, match="git push failed"):
            other.push("ai-repair/one")
    finally:
        other.remove()
    assert git(remote, "log", "-1", "--format=%s", "ai-repair/one") == "one"


def test_without_a_pull_request_the_task_fails_and_says_where_the_work_is(
    source: Path, remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests
) -> None:
    pull_requests.refuse = 403
    before = head(remote)
    expected = r"pushed to ai-repair/task-1-\d+, but no pull request could be opened: GitHub answered 403"
    with pytest.raises(TaskFailed, match=expected):
        Repairer(settings, good_repair(source), sandbox).process(repair_task())
    assert head(remote) == before


@pytest.mark.parametrize("listing_fails", [False, True])
def test_a_branch_without_a_pull_request_is_deleted_unless_one_may_exist(
    remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests, listing_fails: bool
) -> None:
    """Bug fixes 9, L39: no pull request could be opened, so the pushed branch goes again;
    but if GitHub cannot say whether one exists, it stays (deleting it would close one)."""
    pull_requests.refuse = 403
    if listing_fails:
        answer = pull_requests.answer

        def failing(request: httpx.Request) -> httpx.Response:
            if request.method == "GET":
                return httpx.Response(502, json={"message": "Bad Gateway"})
            return answer(request)

        pull_requests.answer = failing  # type: ignore[method-assign]
    ws = Workspace(f"file://{remote}", "main", settings.ai_repair_work_dir)
    try:
        ws.clone()
        ws.write("x.txt", "x\n")
        ws.commit(
            ["x.txt"],
            "work",
            branch=f"ai-repair/task-1-{int(time.time())}",
            title="AI repair",
            body="summary",
        )
        repairer = Repairer(settings, ScriptedModel([]), sandbox)
        with pytest.raises(
            TaskFailed, match=r"pushed to ai-repair/task-1-\d+, but no pull request"
        ) as failed:
            repairer._propose(ws, repair_task())
    finally:
        ws.remove()
    branches = git(remote, "branch", "--list", "ai-repair/*")
    if listing_fails:
        assert "still there" in str(failed.value)
        assert "ai-repair/task-1-" in branches
    else:
        assert "deleted again" in str(failed.value)
        assert branches == ""


@pytest.mark.parametrize(
    "message",
    [
        "fetch-pack: unexpected disconnect while reading sideband packet",  # seen in the live test
        "fatal: early EOF",
        "fatal: the remote end hung up unexpectedly",
        "error: RPC failed; curl 92 HTTP/2 stream 0 was not closed cleanly",
    ],
)
def test_a_cut_connection_to_github_is_tried_again(message: str) -> None:
    assert _NETWORK_TROUBLE.search(message)


# ----------------------------------------------------------------------------- the trial run

GOOD = "DEMO-GOOD-4711"
# The page about GOOD, as the real site answers: the adapters refuse a page about another
# number (audit 2026-12-04 M7).
OK_PAGE = (
    (ROOT / "workers" / "tests" / "fixtures" / "demosite" / "ok.html")
    .read_text()
    .replace('data-number="DEMO-OK-1"', f'data-number="{GOOD}"')
)
NOT_FOUND_PAGE = (ROOT / "workers" / "tests" / "fixtures" / "demosite" / "notfound.html").read_text()


def courier(pages: dict[str, str]) -> httpx.MockTransport:
    """The demo site as the trial run meets it: a page per consignment number."""

    def answer(request: httpx.Request) -> httpx.Response:
        return httpx.Response(200, text=pages.get(request.url.params.get("number", ""), NOT_FOUND_PAGE))

    return httpx.MockTransport(answer)


def trial_task() -> Task:
    task = repair_task()
    return Task(task.id, task.kind, task.adapter_key, task.adapter_version, 1, {}, task.samples,
                [TrialNumber(GOOD, "found", 5)])  # fmt: skip


def test_a_repair_is_tried_live_before_it_is_published(
    source: Path, remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests
) -> None:
    model = ScriptedModel(
        [
            invented(),
            *write(
                {ADAPTER: repaired_adapter(source), TEST: TEST_FILE.replace("EXPECTED", "ShipmentNotFound")}
            ),
            finish(),
        ]
    )
    repairer = Repairer(settings.model_copy(update={"ai_repair_trial": True}), model, sandbox)
    repairer.trial_transport = courier({GOOD: OK_PAGE, LR: PAGE})
    done = repairer.process(trial_task())
    assert done.pushed
    message = git(remote, "log", "-1", "--format=%B", proposed(remote, pull_requests))
    assert "Tried live before publishing: trial number 1: 5 events; trial number 2: not found" in message
    assert GOOD not in message
    assert LR not in message


def test_a_repair_that_fails_its_trial_run_is_sent_back_and_not_published(
    source: Path, remote: Path, settings: Settings, sandbox: Bubblewrap
) -> None:
    model = ScriptedModel(
        [
            invented(),
            *write({ADAPTER: repaired_adapter(source), TEST: TEST_FILE.replace("EXPECTED", "ShipmentNotFound")}),  # noqa: E501
            finish(), finish(), finish(),
        ]
    )  # fmt: skip
    trying = settings.model_copy(update={"ai_repair_trial": True, "ai_repair_agent_max_steps": 6})
    repairer = Repairer(trying, model, sandbox)
    # The courier lost the shipment the adapter read before: the new code must not be trusted.
    repairer.trial_transport = courier({LR: PAGE})
    before = head(remote)
    with pytest.raises(TaskFailed):
        repairer.process(trial_task())
    assert head(remote) == before, "nothing published"
    told = model.asked[4][-1]["content"]
    assert "the trial run against the courier failed" in told
    assert "says not found for a shipment it read before" in told
    assert GOOD not in json.dumps(model.asked)


def test_a_pull_request_opened_while_githubs_answer_was_lost_is_reported(
    source: Path, remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests
) -> None:
    # Reported failed, the pull request had no task any more (bug fixes 4b).
    pull_requests.lose_answer = True
    done = Repairer(settings, good_repair(source), sandbox).process(repair_task())
    assert done.pull_request == "https://github.com/owner/courier/pull/1"
    assert len(pull_requests.opened) == 1


def test_a_new_courier_s_agent_reaches_only_the_origin_of_its_tracking_address(
    remote: Path, settings: Settings, sandbox: Bubblewrap, monkeypatch: pytest.MonkeyPatch
) -> None:
    # Every origin the address's text named was approved: its query could name the cloud's
    # metadata address (5a).
    seen: list[object] = []

    def stop(self: Repairer, *args: object, **named: object) -> None:
        seen.append(args[7])
        raise TaskFailed("stopped by the test")

    monkeypatch.setattr(Repairer, "_agent_until_accepted", stop)
    request = {
        "code": "fastship", "name": "FastShip Express", "method": None, "hosts": ["api.fastship.example"],
        "needs_credential": False, "notes": "", "sample": None,
        "tracking_url": "https://api.fastship.example/t?u=http://169.254.169.254:80/#http://127.0.0.1:5432",
    }  # fmt: skip
    with pytest.raises(TaskFailed, match="stopped by the test"):
        Repairer(settings, ScriptedModel([]), sandbox).process(
            Task("task-9", "new_provider", "fastship", None, 1, request)
        )
    assert seen == [{("api.fastship.example", None)}]


def test_a_new_courier_s_migration_is_numbered_after_one_merged_meanwhile(
    tmp_path: Path, source: Path, remote: Path
) -> None:
    # 2026-12-07: demoshield was built while demonova was merged, and both took 0048.
    from ai_repair.service import _migration_numbered_after_base
    from ai_repair.workspace import Workspace

    ws = Workspace(f"file://{remote}", "main", tmp_path / "work")
    ws.clone()
    folder = ws.repo / "engine" / "migrations"
    last = max(int(p.name[:4]) for p in folder.glob("[0-9][0-9][0-9][0-9]_*.sql"))
    ours = f"engine/migrations/{last + 1:04d}_provider_slowship.sql"
    ws.write(ours, "SELECT 1;\n")
    other = [*ws.changed(), "infrastructure/docker-compose.yml"]
    task = Task("t-1", "new_provider", "slowship", None, 1, {}, [])
    # Nothing merged meanwhile: the number stays.
    assert _migration_numbered_after_base(ws, task, other) == other
    # Another courier's migration lands on the base branch with the same number.
    (source / "engine" / "migrations" / f"{last + 1:04d}_provider_other.sql").write_text("SELECT 2;\n")
    git(source, "add", "-A")
    git(source, "commit", "--quiet", "-m", "another courier merged")
    git(source, "push", "--quiet", str(remote), "main")
    moved = f"engine/migrations/{last + 2:04d}_provider_slowship.sql"
    assert _migration_numbered_after_base(ws, task, other) == [moved, "infrastructure/docker-compose.yml"]
    assert (ws.repo / moved).read_text() == "SELECT 1;\n"
    assert not (ws.repo / ours).exists()
    # A pull request of this service still open (not merged) holds the next number.
    git(source, "switch", "--quiet", "-c", "ai-repair/other-task-1")
    (source / "engine" / "migrations" / f"{last + 2:04d}_provider_third.sql").write_text("SELECT 3;\n")
    git(source, "add", "-A")
    git(source, "commit", "--quiet", "-m", "AI: another courier, pull request open")
    git(source, "push", "--quiet", str(remote), "ai-repair/other-task-1")
    again = [moved, "infrastructure/docker-compose.yml"]
    # Another prefix's branches are not this service's pull requests.
    assert _migration_numbered_after_base(ws, task, again, "elsewhere/") == again
    third = f"engine/migrations/{last + 3:04d}_provider_slowship.sql"
    assert _migration_numbered_after_base(ws, task, again, "ai-repair/") == [
        third,
        "infrastructure/docker-compose.yml",
    ]
    ws.remove()


# ------------------------------------------------- only code goes to GitHub


def test_a_number_in_the_models_summary_is_masked_in_the_commit_and_the_pull_request(
    source: Path, remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests
) -> None:
    right = TEST_FILE.replace("EXPECTED", "ShipmentNotFound")
    model = ScriptedModel(
        [invented(), *write({ADAPTER: repaired_adapter(source), TEST: right}),
         finish("reads the page about DEMO LR 99887 now (was 78899RL-omed)")]
    )  # fmt: skip
    done = Repairer(settings, model, sandbox).process(repair_task())
    body = str(pull_requests.opened[0]["body"])
    message = git(remote, "log", "-1", "--format=%B", proposed(remote, pull_requests))
    for text in (body, message, done.summary):
        assert "99887" not in text
        assert "reads the page about TRACKING0001 now (was TRACKING0001)" in text


def test_a_summary_holding_other_real_data_is_left_out_not_the_work(
    source: Path, remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests
) -> None:
    right = TEST_FILE.replace("EXPECTED", "ShipmentNotFound")
    encoded = base64.b64encode(LR.encode()).decode()
    model = ScriptedModel(
        [invented(), *write({ADAPTER: repaired_adapter(source), TEST: right}), finish(f"see {encoded}")]
    )
    done = Repairer(settings, model, sandbox).process(repair_task())
    assert done.pushed
    body = str(pull_requests.opened[0]["body"])
    assert encoded not in body
    assert "(the model's summary is not shown: it held trial number 1)" in body


def test_a_test_file_holding_the_number_reversed_is_sent_back_and_published_once_clean(
    source: Path, remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests
) -> None:
    right = TEST_FILE.replace("EXPECTED", "ShipmentNotFound")
    leaking = right + '\n\nREFERENCE = "78899-RL-OMED"  # the page it came from\n'
    model = ScriptedModel(
        [invented(), *write({ADAPTER: repaired_adapter(source), TEST: leaking}), finish(),
         *write({TEST: right}), finish()]
    )  # fmt: skip
    Repairer(settings, model, sandbox).process(repair_task())
    told = model.asked[4][-1]["content"]
    assert told.startswith("Not finished")
    assert f"Refused: {TEST} line" in told
    assert "holds trial number 1" in told
    assert "78899" not in told
    branch = proposed(remote, pull_requests)
    assert "OMED" not in git(remote, "show", f"{branch}:{TEST}")


def moving_page(rows: list[tuple[str, str, str, str]]) -> str:
    """A demo-site tracking page about TRACKING0001 with these (date, status, place, note) rows."""
    cells = "\n".join(
        f'<tr><td class="when">{when}</td><td class="status">{status}</td><td class="place">{place}</td>'
        f'<td class="note">{note}</td></tr>'
        for when, status, place, note in rows
    )
    return (
        '<html><body><section id="shipment" data-number="TRACKING0001"><table id="history"><tbody>'
        f"\n{cells}\n</tbody></table></section></body></html>"
    )


MOVING_TEST = '''\
"""Demo-site adapter: an invented copy of a page about a moving parcel."""

from __future__ import annotations

from pathlib import Path

from adapters.demosite.parser import parse_tracking_page

MOVING = (Path(__file__).parent / "fixtures" / "demosite" / "moving.html").read_text()


def test_the_invented_copy_gives_its_events() -> None:
    assert len(parse_tracking_page(MOVING)) >= 2
'''


def test_an_invented_copy_that_reads_unlike_the_kept_page_is_a_note_and_the_work_is_published(
    source: Path, remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests
) -> None:
    # The recorded answer is a page with three events, which the adapter reads.
    real = (ROOT / "workers" / "tests" / "fixtures" / "demosite" / "transit.html").read_text()
    real = real.replace("DEMO-TRANSIT-1", LR)
    task = dataclasses.replace(
        repair_task(), samples=[dataclasses.replace(repair_task().samples[0], body=real)]
    )
    day = [("02 Mar 2026, 08:00 IST", "Booked", "Salem, IN", "Order noted"),
           ("02 Mar 2026, 19:00 IST", "Picked up", "Salem, IN", "Taken from sender"),
           ("03 Mar 2026, 07:00 IST", "In transit", "Madurai, IN", "At the hub")]  # fmt: skip
    too_many = moving_page([*day, ("03 Mar 2026, 09:00 IST", "In transit", "Trichy, IN", "Moving on")])
    model = ScriptedModel(
        [invented(too_many, "moving"),
         *write({ADAPTER: repaired_adapter(source), TEST: MOVING_TEST}), act("run_checks"), finish()]
    )  # fmt: skip
    assert Repairer(settings, model, sandbox).process(task).pushed
    # Since 2026-12-09 an invented copy read unlike the kept page is a note, not a refusal: the
    # adapter reads the real answer, which is what counts.
    told = model.asked[4][-1]["content"]
    assert told.startswith("All required checks passed")
    assert "moving.html gives 4 events" in told
    assert "has 3" in told
    assert "Chennai" not in told
    assert "Bengaluru" not in told
    message = git(remote, "log", "-1", "--format=%B", proposed(remote, pull_requests))
    # Its fields and statuses match the kept page; only the count differs (told above).
    assert "1 of 1 invented fixture(s) read like the kept pages" in message


def test_an_invented_copy_the_adapter_reads_while_the_recorded_answer_still_fails_is_sent_back(
    source: Path, remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests
) -> None:
    # The adapter is not repaired (only its version raised): it still cannot read the recorded
    # answer, whatever the invented copy says.
    current, bumped = versions(source)
    unrepaired = (source / ADAPTER).read_text().replace(f'"{current}"', f'"{bumped}"')
    tracking = moving_page(
        [("02 Mar 2026, 08:00 IST", "Booked", "Salem, IN", "Order noted"),
         ("02 Mar 2026, 19:00 IST", "Picked up", "Salem, IN", "Taken from sender")]
    )  # fmt: skip
    model = ScriptedModel(
        [invented(tracking, "moving"), *write({ADAPTER: unrepaired, TEST: MOVING_TEST}), finish(), finish()]
    )
    few = settings.model_copy(update={"ai_repair_agent_max_steps": 5})
    with pytest.raises(TaskFailed):
        Repairer(few, model, sandbox).process(repair_task())
    told = model.asked[4][-1]["content"]
    assert (
        f"The adapter cannot read the kept page local:{SAMPLE} itself: it gives error (SchemaDrift)" in told
    )
    assert "does not fetch its data yet" in told
    assert LR not in told
    assert not pull_requests.opened


def test_a_repair_whose_adapter_fails_alike_on_the_recorded_answer_and_its_copy_is_sent_back(
    source: Path, remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests
) -> None:
    # Not repaired, and its new test expects the very failure: the copy and the recorded answer
    # give the same SchemaDrift, which proves nothing about the repair.
    current, bumped = versions(source)
    unrepaired = (source / ADAPTER).read_text().replace(f'"{current}"', f'"{bumped}"')
    still_failing = TEST_FILE.replace("EXPECTED", "SchemaDrift")
    model = ScriptedModel(
        [invented(), *write({ADAPTER: unrepaired, TEST: still_failing}), finish(), finish()]
    )
    few = settings.model_copy(update={"ai_repair_agent_max_steps": 5})
    with pytest.raises(TaskFailed):
        Repairer(few, model, sandbox).process(repair_task())
    told = model.asked[4][-1]["content"]
    assert (
        f"The adapter cannot read the kept page local:{SAMPLE} itself: it gives error (SchemaDrift)" in told
    )
    assert LR not in told
    assert not pull_requests.opened


def test_a_repair_without_an_invented_copy_still_has_to_read_the_recorded_answer(
    source: Path, remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests
) -> None:
    """2026-12-09: an invented copy is no longer required, but the recorded answer that broke
    the adapter is still read by it: one it cannot read is sent back, one it reads is enough."""
    current, bumped = versions(source)
    unrepaired = (source / ADAPTER).read_text().replace(f'"{current}"', f'"{bumped}"')
    model = ScriptedModel(
        [*write({ADAPTER: unrepaired}), finish(), *write({ADAPTER: repaired_adapter(source)}), finish()]
    )
    done = Repairer(settings, model, sandbox).process(repair_task())
    assert f"The adapter cannot read the kept page local:{SAMPLE} itself" in model.asked[2][-1]["content"]
    assert done.pushed
    changed = git(remote, "show", "--name-only", "--format=", proposed(remote, pull_requests)).splitlines()
    assert changed == [ADAPTER]


def test_a_dry_run_passes_through_the_choke_point_too(
    remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests
) -> None:
    # Whoever added the courier wrote a waiting shipment's number into its name: the name goes
    # into the migration, the commit's title and the pull request.
    task = fastship(needs_credential=False)
    task.request["name"] = "FastShip 98765432101"
    task = dataclasses.replace(task, trial_numbers=[TrialNumber("98765432101", "any", 0)])
    dry = settings.model_copy(update={"ai_repair_dry_run": True})
    with pytest.raises(TaskFailed, match="holds trial number 1: nothing was committed") as refused:
        Repairer(dry, fastship_model(), sandbox).process(task)
    assert "98765432101" not in str(refused.value)
    assert git(remote, "branch", "--list", "ai-repair/*") == ""
    assert not pull_requests.opened


# ----------------------------------------------------------------------------- Phase 6


@pytest.mark.parametrize(
    ("step", "field", "value"),
    [
        (act("needs_login", kinds=["api_key", "token"], why="the API answers 401 without a key"),
         "needs_login", ["api_key", "token"]),
        (act("needs_host", host="api.partnerapi.com", why="its API is on another domain"),
         "needs_host", "api.partnerapi.com"),
    ],
)  # fmt: skip
def test_needs_login_and_needs_host_are_reported_to_the_engine(
    remote: Path, settings: Settings, sandbox: Bubblewrap, step: str, field: str, value: object
) -> None:
    from ai_repair.engine import EngineClient

    model = ScriptedModel([step])
    before = head(remote)
    with pytest.raises(TaskFailed) as failed:
        Repairer(settings, model, sandbox).process(fastship(needs_credential=False))
    assert getattr(failed.value, field) == value
    assert head(remote) == before, "nothing is proposed"
    sent: list[dict[str, object]] = []

    def engine(request: httpx.Request) -> httpx.Response:
        sent.append(json.loads(request.content))
        return httpx.Response(204)

    client = EngineClient("http://engine:8081", "repair-token", transport=httpx.MockTransport(engine))
    task = Task("t", "new_provider", "fastship", None, 1, {}, claim_token="claim")
    client.failed(
        task, str(failed.value), needs_login=failed.value.needs_login, needs_host=failed.value.needs_host
    )
    [body] = sent
    assert body["status"] == "failed"
    if field == "needs_login":
        assert body["needs_login"] == {"kinds": ["api_key", "token"]}
        assert "needs_host" not in body
    else:
        assert body["needs_host"] == "api.partnerapi.com"
        assert "needs_login" not in body


def test_otp_answer_is_never_logged_or_stored(
    tmp_path: Path, capsys: pytest.CaptureFixture[str], caplog: pytest.LogCaptureFixture
) -> None:
    """A code a person typed for the trial: passed to the adapter, hidden in everything shown,
    refused in anything committed, and never in a log line."""
    from ai_repair.agent import Net, Toolbox
    from ai_repair.engine import Question

    from .test_agent import Folder

    sentinel = "OTP-SENTINEL-731942"

    class Person:
        def ask(self, question: dict[str, object]) -> Question:
            return Question("q1")

        def answer(self, question_id: str) -> dict[str, object]:
            return {"status": "answered", "response": sentinel}

    folder = Folder(tmp_path)
    tools = Toolbox(folder, "acme", Net(set()), lambda saved: None, asker=Person())
    assert tools.ask_for_trial({"kind": "otp", "prompt": "Enter the code"}) == sentinel
    assert sentinel not in tools.hide(f"the courier echoed {sentinel}")
    assert folder.leaks.find(f"fixture = '{sentinel}'") is not None, "nothing committed may hold it"
    logged = capsys.readouterr()
    assert sentinel not in logged.out + logged.err + caplog.text
    # The trial's own allowance (2026-12-09: apart from ask_person's three), then no more.
    from ai_repair.agent.tools import MAX_TRIAL_QUESTIONS

    for _ in range(MAX_TRIAL_QUESTIONS - 1):
        tools.ask_for_trial({"kind": "otp", "prompt": "again"})
    assert tools.ask_for_trial({"kind": "otp", "prompt": "one too many"}) is None
    assert not list(tmp_path.rglob("*")) or all(
        sentinel not in path.read_text(errors="ignore") for path in tmp_path.rglob("*") if path.is_file()
    )


# ------------------------------------------------------------- claiming (Phase 8.6.7)


class _Stop(Exception):
    pass


def _serve_rounds(results: list[bool]) -> list[tuple[str, float]]:
    """Runs the service loop with scripted claims; returns the claims and waits in order."""
    from ai_repair.__main__ import serve

    happened: list[tuple[str, float]] = []
    left = list(results)

    def work(engine: object, repairer: object, finder: object) -> bool:
        if not left:
            raise _Stop
        happened.append(("claim", 0.0))
        return left.pop(0)

    def sleep(seconds: float) -> None:
        happened.append(("sleep", seconds))

    # Dry run: no pull requests to look at; no mapping rounds: only the claims are seen.
    settings = Settings(
        _env_file=None, ai_repair_dry_run=True, ai_repair_mapping_check_s=0, ai_repair_poll_s=10
    )
    with pytest.raises(_Stop):
        serve(settings, None, None, None, None, sleep=sleep, work=work)  # type: ignore[arg-type]
    return happened


def test_a_finished_task_is_followed_by_an_immediate_claim() -> None:
    assert _serve_rounds([True, True, False]) == [
        ("claim", 0.0),
        ("claim", 0.0),
        ("claim", 0.0),
        ("sleep", 10.0),
    ]


def test_an_empty_claim_waits_poll_s() -> None:
    assert _serve_rounds([False, False]) == [("claim", 0.0), ("sleep", 10.0), ("claim", 0.0), ("sleep", 10.0)]


# ----------------------------------------------------------------------------- Phase 9: the proof


class ProofEngine:
    """Records what the repair service sends the Engine, in order."""

    def __init__(self) -> None:
        self.calls: list[tuple[str, object]] = []

    def first_result(self, task: Task, number: str, result: dict[str, object]) -> bool:
        self.calls.append(("first_result", (number, result)))
        return True


def proving(settings: Settings) -> tuple[Repairer, ProofEngine]:
    engine = ProofEngine()
    repairer = Repairer(settings, ScriptedModel([]), NoSandbox(), engine=engine)  # type: ignore[arg-type]
    repairer._task = Task("t9", "new_provider", "skyking", None, 1, {}, claim_token="c9")
    repairer._proven, repairer._first_sent = False, set()
    return repairer, engine


REQUESTER, MADE_UP, AGENTS = "SK123456", "SK123999", "SK777777"
CASES = [
    Case(MADE_UP, "absent"), Case(REQUESTER, "requester"), Case(AGENTS, "agent"), Case(MADE_UP, "absent")
]  # fmt: skip
FIRST = {"events": [{"raw_status": "PRIVATE-WORDING-Booked", "occurred_at": "2026-12-01T08:00:00Z"}]}


def proven_report() -> Report:
    return Report(
        lines=["trial number 1: not found (made-up number)", "trial number 2: 1 events"],
        requester_outcomes={REQUESTER: "events"},
        first_results={REQUESTER: FIRST},
        counts={REQUESTER: 1},
        controls_passed=1,
    )


def test_an_echo_site_answering_any_number_fails_the_proof_only_when_the_agent_gives_up_with_it(
    settings: Settings,
) -> None:
    repairer, engine = proving(settings)
    echo = proven_report()
    echo.site_unverified, echo.control_data = True, True
    echo.problems = [
        "trial number 1 (a made-up number): the site answered a made-up tracking number with data"
    ]
    # The agent is told, like any trial problem: a draft that reads the page's empty template
    # as an event must not cost the site (review of Phase 9).
    assert repairer._prove("skyking", CASES, echo) == service.CONTROL_DATA_NOTE
    assert not repairer._proven
    failed = repairer._gave_up(AgentGaveUp("no steps left"), verify_site=True, ask_method=True)
    assert failed.proof == "site_answers_anything"
    # Nothing of the echo reaches the Engine as the user's result.
    assert engine.calls == []


def test_a_drafts_made_up_data_is_forgotten_once_a_later_trial_proves_the_site(settings: Settings) -> None:
    repairer, engine = proving(settings)
    draft = proven_report()
    draft.site_unverified, draft.control_data = True, True
    repairer._prove("skyking", CASES, draft)
    repairer._prove("skyking", CASES, proven_report())
    assert repairer._proven
    # Giving up later (say, on another check) is then no proof failure at all.
    failed = repairer._gave_up(AgentGaveUp("no steps left"), verify_site=True, ask_method=True)
    assert failed.proof is None
    assert engine.calls == [("first_result", (REQUESTER, FIRST))]


def test_a_site_that_answers_the_requesters_number_and_the_made_up_one_is_not_proven(
    settings: Settings,
) -> None:
    repairer, engine = proving(settings)
    both = proven_report()
    both.site_unverified, both.control_data = True, True
    assert repairer._prove("skyking", CASES, both) == service.CONTROL_DATA_NOTE
    assert not repairer._proven
    assert engine.calls == []


def test_every_requester_number_not_found_ends_with_number_unknown_only_if_the_agent_gives_up(
    settings: Settings,
) -> None:
    repairer, engine = proving(settings)
    unknown = Report(requester_outcomes={REQUESTER: "not_found"})
    assert repairer._prove("skyking", CASES, unknown) == service.NUMBER_UNKNOWN_NOTE
    failed = repairer._gave_up(AgentGaveUp("no steps left"), verify_site=True, ask_method=True)
    assert failed.proof == "number_unknown"
    # Only the number the Engine sent as the requester's: never the agent's or the made-up one.
    assert failed.proof_numbers == [REQUESTER]
    # A later draft that only crashes is no verdict on the site: an ordinary failed try.
    repairer._prove("skyking", CASES, Report(requester_outcomes={REQUESTER: "crash"}))
    assert not repairer._proven
    assert repairer._gave_up(AgentGaveUp("x"), verify_site=True, ask_method=True).proof is None
    assert engine.calls == []


def test_a_slow_or_unreachable_courier_is_never_turned_into_no_events(settings: Settings) -> None:
    repairer, _ = proving(settings)
    # Never tried at all (the checks failed every time).
    assert repairer._gave_up(AgentGaveUp("x"), verify_site=True, ask_method=True).proof is None
    # Tried, but the courier did not answer in time.
    slow = Report(requester_outcomes={REQUESTER: "error"}, inconclusive=True)
    assert repairer._prove("skyking", CASES, slow) is None
    assert repairer._gave_up(AgentGaveUp("x"), verify_site=True, ask_method=True).proof is None
    # Asked and answered without events: then the site was not proven.
    empty = Report(requester_outcomes={REQUESTER: "events"}, counts={REQUESTER: 0})
    repairer._prove("skyking", CASES, empty)
    assert not repairer._proven, "no events is no proof"
    assert repairer._gave_up(AgentGaveUp("x"), verify_site=True, ask_method=True).proof == "no_events"


def test_a_proven_build_sends_the_first_result_once_and_never_shows_it_to_the_model(
    settings: Settings,
) -> None:
    repairer, engine = proving(settings)
    report = proven_report()
    repairer._prove("skyking", CASES, report)
    assert repairer._proven
    assert engine.calls == [("first_result", (REQUESTER, FIRST))]
    # A later trial run of the same work does not send it again.
    repairer._prove("skyking", CASES, proven_report())
    assert len(engine.calls) == 1
    # What the model and the commit see holds none of it.
    shown = json.dumps([report.note(), report.problems])
    assert "PRIVATE-WORDING" not in shown
    assert REQUESTER not in shown


def test_the_made_up_numbers_answer_never_reaches_the_engine(settings: Settings) -> None:
    repairer, engine = proving(settings)
    report = proven_report()
    # Even if a result for it came back (the harness keeps only requesters'), only the numbers
    # the Engine sent as the requester's are forwarded; the Engine checks them again.
    report.first_results[MADE_UP] = {"events": [{"raw_status": "x", "occurred_at": "2026-12-01T08:00:00Z"}]}
    report.first_results[AGENTS] = {"events": [{"raw_status": "y", "occurred_at": "2026-12-01T08:00:00Z"}]}
    repairer._prove("skyking", CASES, report)
    assert [call[1][0] for call in engine.calls] == [REQUESTER]  # type: ignore[index]


# ------------------------------------------- 2026-12-09: a site the operator or an admin set

TRUSTED_CASES = [Case(REQUESTER, "requester"), Case(AGENTS, "agent")]


def test_a_trial_of_a_courier_whose_site_an_operator_set_sends_the_waiting_users_result_at_once(
    settings: Settings,
) -> None:
    repairer, engine = proving(settings)
    report = proven_report()
    report.first_results[AGENTS] = {"events": [{"raw_status": "y", "occurred_at": "2026-12-01T08:00:00Z"}]}
    repairer._share_trusted(report, TRUSTED_CASES, new=True, verify_site=False, trusted=True)
    # Only the Engine's number, never the agent's own; and once.
    assert engine.calls == [("first_result", (REQUESTER, FIRST))]
    repairer._share_trusted(proven_report(), TRUSTED_CASES, new=True, verify_site=False, trusted=True)
    assert len(engine.calls) == 1


def test_a_trial_at_a_site_the_system_chose_still_sends_nothing_before_the_proof(settings: Settings) -> None:
    repairer, engine = proving(settings)
    # The spec of a site a search found is never trusted; and even if it said so, the proof
    # (``_prove``) decides for it.
    repairer._share_trusted(proven_report(), TRUSTED_CASES, new=True, verify_site=True, trusted=False)
    repairer._share_trusted(proven_report(), TRUSTED_CASES, new=True, verify_site=True, trusted=True)
    assert engine.calls == []


def test_a_failing_trial_a_repair_or_an_untrusted_site_sends_nothing_at_once(settings: Settings) -> None:
    repairer, engine = proving(settings)
    failing = proven_report()
    failing.problems = ["the adapter could not be run"]
    repairer._share_trusted(failing, TRUSTED_CASES, new=True, verify_site=False, trusted=True)
    repairer._share_trusted(proven_report(), TRUSTED_CASES, new=False, verify_site=False, trusted=True)
    repairer._share_trusted(proven_report(), TRUSTED_CASES, new=True, verify_site=False, trusted=False)
    # A number the Engine marked "any" (an organization's own address) is never sent.
    repairer._share_trusted(
        proven_report(), [Case(REQUESTER, "any")], new=True, verify_site=False, trusted=True
    )
    assert engine.calls == []


def _build_task(expect: str) -> Task:
    return Task(
        "t10", "new_provider", "demorapid", None, 1, {},
        trial_numbers=[TrialNumber(REQUESTER, expect, 0)], claim_token="c10",
    )  # fmt: skip


@pytest.mark.parametrize(
    ("expect", "given", "kind"),
    [
        ("requester", {"site_trusted": True}, "requester"),  # the operator's or an admin's site
        ("requester", {"verify_site": True}, "requester"),  # a site the system chose (Phase 9)
        ("requester", {}, "any"),  # the spec does not trust it: the Engine's word alone is not enough
        ("any", {"site_trusted": True}, "any"),  # the Engine does not trust it now
        ("requester", {"site_trusted": True, "verify_site": True}, "requester"),  # proved, never trusted
    ],
)
def test_the_waiting_users_numbers_are_the_requesters_only_when_the_engine_and_the_spec_both_trust_the_site(
    expect: str, given: dict[str, bool], kind: str
) -> None:
    from ai_repair.scaffold import ProviderSpec

    spec = ProviderSpec.from_request(
        {"code": "demorapid", "name": "Demo Rapid", "method": "scrape", "hosts": ["127.0.0.1"], **given}
    )
    assert [case.expect for case in service.waiting_cases(_build_task(expect), spec)] == [kind]
    assert not (spec.site_trusted and spec.verify_site)


def test_the_first_result_and_the_proof_reach_the_engine_with_the_claim() -> None:
    from ai_repair.engine import EngineClient

    seen: list[httpx.Request] = []

    def answer(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return httpx.Response(204)

    engine = EngineClient("http://engine.test", "repair-token", transport=httpx.MockTransport(answer))
    task = Task("t9", "new_provider", "skyking", None, 1, {}, claim_token="c9")
    assert engine.first_result(task, REQUESTER, {**FIRST, "shipment": None})
    assert seen[0].url.path == "/internal/v1/repairs/t9/first-result"
    assert seen[0].headers["X-Claim-Token"] == "c9"
    assert json.loads(seen[0].content) == {"tracking_number": REQUESTER, **FIRST, "shipment": None}
    engine.failed(task, "x", proof="number_unknown", proof_numbers=[REQUESTER])
    assert json.loads(seen[1].content) == {
        "status": "failed", "reason": "x", "proof": "number_unknown", "proof_numbers": [REQUESTER]
    }  # fmt: skip
    engine.failed(task, "x", site_not_trusted=True)
    assert json.loads(seen[2].content)["site_not_trusted"] is True
    # Only a build whose trial proved the site says so; any other publish says nothing.
    engine.published(task, "abc", "built", proven=True)
    assert json.loads(seen[3].content)["proven"] is True
    engine.published(task, "abc", "built")
    assert "proven" not in json.loads(seen[4].content)
    # A refused first result is only logged: the user then waits for the deployed adapter.
    refusing = EngineClient(
        "http://engine.test", "repair-token", transport=httpx.MockTransport(lambda r: httpx.Response(422))
    )
    assert not refusing.first_result(task, REQUESTER, FIRST)


# ----------------------------------------------------------------------------- Phase 9, A17 + A19


def refusing() -> httpx.MockTransport:
    def refuse(request: httpx.Request) -> httpx.Response:
        raise httpx.ConnectError("connection refused", request=request)

    return httpx.MockTransport(refuse)


def test_the_probe_says_unreachable_only_when_nothing_answers() -> None:
    from ai_repair.service import probe

    assert not probe(["courier.example.com"], transport=refusing())
    # An error page is an answer: the site is up.
    down = httpx.MockTransport(lambda request: httpx.Response(503, text="maintenance"))
    assert probe(["courier.example.com"], transport=down)
    # A host the fence does not let it reach cannot tell: the repair goes on.
    assert probe(["127.0.0.1"], transport=refusing())


def timeout_task() -> Task:
    sample = Sample(SAMPLE_ID, "0.2.0", "NETWORK_TIMEOUT", "ReadTimeout", LR, "", None, "timeout")
    return Task("task-t", "repair", "demosite", "0.2.0", 1, {}, [sample])


def test_a_timeout_repair_of_a_courier_that_does_not_answer_ends_without_asking_the_model(
    source: Path, remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests
) -> None:
    model = ScriptedModel([])
    reaching = settings.model_copy(update={"ai_repair_trial_base_url": "https://courier.example.com"})
    repairer = Repairer(reaching, model, sandbox)
    repairer.probe_transport = refusing()
    before = head(remote)
    with pytest.raises(TaskFailed) as failed:
        repairer.process(timeout_task())
    assert failed.value.courier_unreachable
    assert str(failed.value) == "the courier could not be reached"
    assert model.asked == [], "nothing for the AI to fix"
    assert head(remote) == before
    assert pull_requests.opened == []


def test_a_build_that_meets_a_bot_wall_ends_without_a_pull_request() -> None:
    walled = Report(
        requester_outcomes={"SK123456": "error"},
        waiting_numbers=["SK123456", "SK777000"],
        bot_walls={"SK123456", "SK777000"},
    )
    assert walled.behind_bot_wall
    # One number that got past it is no wall for the courier.
    assert not Report(waiting_numbers=["A", "B"], bot_walls={"A"}).behind_bot_wall
    assert not Report().behind_bot_wall


def test_the_engine_client_sends_the_unreachable_and_bot_wall_flags() -> None:
    from ai_repair.engine import EngineClient

    sent: list[dict[str, object]] = []

    def answer(request: httpx.Request) -> httpx.Response:
        sent.append(json.loads(request.content))
        return httpx.Response(204)

    client = EngineClient(
        "http://engine.test", "token-0123456789-0123456789", transport=httpx.MockTransport(answer)
    )
    task = Task("t1", "repair", "skyking", "0.1.0", 1, {}, claim_token="c1")
    client.failed(task, "the courier could not be reached", courier_unreachable=True)
    client.failed(task, "walled", bot_wall=True)
    client.failed(task, "plain")
    assert sent[0]["courier_unreachable"] is True
    assert "bot_wall" not in sent[0]
    assert sent[1]["bot_wall"] is True
    assert "courier_unreachable" not in sent[1]
    assert "bot_wall" not in sent[2]
    assert "courier_unreachable" not in sent[2]


# ----------------------------------------------------------------------------- 2026-12-09: SkyKing


def test_the_steps_are_extended_once_per_trial_that_reads_more_than_the_one_before() -> None:
    progress = service.TrialProgress()
    assert not progress.improving(), "no trial yet"
    progress.record(0)
    assert not progress.improving(), "a trial that read nothing"
    progress.record(2)
    assert progress.improving()
    assert not progress.improving(), "the same trial counts once"
    progress.record(2)
    assert not progress.improving(), "as many as before is no progress"
    progress.record(1)
    assert not progress.improving()
    progress.record(3)
    assert progress.improving()


def test_a_new_courier_gets_an_invented_number_of_its_users_numbers_shape() -> None:
    """Invented numbers only (never a real customer's)."""
    cases = [Case("990012345", "requester"), Case("990012388", "requester"), Case("SK777777", "agent")]
    probe = service.probe_number(cases)
    assert probe is not None
    assert len(probe) == 9
    assert probe.isdigit()
    assert probe not in {case.number for case in cases}
    assert service.probe_number([Case("SK777777", "agent")]) is None, "no number users wait for"
    assert service.probe_number([Case("--", "requester")]) is None
    note = service.NOT_FOUND_PROBE_NOTE.format(number=probe)
    assert probe in note
    assert "ShipmentNotFound" in note


# ------------------------------------------- 2026-12-09: an adapter that fetches the data is enough


def test_a_new_courier_with_only_its_adapter_and_no_tests_is_published_with_notes(
    remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests
) -> None:
    """The owner: "All I need is the adapter should be able to fetch data, I don't care how it
    is build or structured." No tests, no fixture, no __init__/__main__, no method named."""
    base = f"{ADAPTERS}/fastship"
    model = ScriptedModel(
        [*write({f"{base}/adapter.py": NEW_ADAPTER}),
         act("hide_personal", values=[]),
         act("finish", summary="a new adapter")]
    )  # fmt: skip
    done = Repairer(settings, model, sandbox).process(fastship(needs_credential=True))
    assert done.pushed
    branch = proposed(remote, pull_requests)
    changed = git(remote, "show", "--name-only", "--format=", branch).splitlines()
    assert {f"{base}/__init__.py", f"{base}/__main__.py", f"{base}/adapter.py"} <= set(changed)
    assert not [path for path in changed if path.startswith(f"{TESTS}/")]
    assert "from .adapter import FastshipAdapter" in git(remote, "show", f"{branch}:{base}/__init__.py")
    assert "run(FastshipAdapter())" in git(remote, "show", f"{branch}:{base}/__main__.py")
    body = git(remote, "log", "-1", "--format=%b", branch)
    assert "the adapter has no tests" in body
