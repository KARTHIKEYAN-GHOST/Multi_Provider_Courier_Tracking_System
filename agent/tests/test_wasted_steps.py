"""2026-12-09: Delhivery's three builds failed at about 1.4M tokens each. The agent searched with
'find' some 40 times (many the same), read the demosite reference again and again, and its last
build ended at step 80 with only mypy errors left (date_order typed as str, a str where a
RawResponse belongs). These tests keep that from happening again: a compact SDK reference with
an example that passes the checks, repeated finds answered from the earlier result, a nudge and
then a stop after many finds in a row, ten more steps once when only ruff or mypy fail at the
limit, and a build that got nowhere said to be so (``stalled``) so that the Engine does not
start a third one that ends the same way."""

# ruff: noqa: E501  (adapters and pages written as the agent writes them, in strings)

from __future__ import annotations

import json
import shutil
import subprocess
from pathlib import Path
from typing import Any

import httpx
import pytest

from ai_repair import prompts
from ai_repair.agent import Action, Agent, AgentGaveUp
from ai_repair.agent.tools import LINT_FAILURES, stalled_kind
from ai_repair.engine import EngineClient, Task
from ai_repair.recording import DRIVER_ACTIONS
from ai_repair.service import TaskFailed, TrialProgress

from .conftest import ROOT


def act(name: str, /, **arguments: object) -> str:
    if name in DRIVER_ACTIONS:
        # A recorded run (DAF Phase 6): every browser action says why.
        arguments = {"why": "a scripted step of this test", **arguments}
    return json.dumps({"action": name, **arguments})


class Scripted:
    """Answers with the next prepared reply (the last one again when they run out)."""

    name = "test/scripted"

    def __init__(self, replies: list[str]) -> None:
        self.replies = replies
        self.asked: list[list[dict[str, str]]] = []

    def complete(self, system: str, messages: list[dict[str, str]]) -> str:
        self.asked.append([dict(m) for m in messages])
        return self.replies[min(len(self.asked) - 1, len(self.replies) - 1)]


class Tools:
    """A stand-in toolbox that counts what it really ran."""

    summary = "done"

    def __init__(self, checks: str | None = None) -> None:
        self.ran: list[Action] = []
        self.checks = checks

    def run(self, action: Action) -> tuple[str, bool]:
        self.ran.append(action)
        if action.name == "find":
            return f"at 10: ...{action.args.get('text')}... (search {len(self.ran)})", False
        if action.name == "run_checks":
            return self.checks or "All checks passed.", False
        return f"{action.name} done", action.name == "finish"


# ----------------------------------------------------------------------------- the SDK reference


def test_every_task_carries_the_sdk_reference_and_its_brief_keeps_the_types_without_the_example() -> None:
    task = prompts.agent_task("Task: write a new adapter.", {"api.swift.example"}, browser=True)
    assert prompts.SDK_REFERENCE in task
    for needed in (
        'date_order: ClassVar[Literal["DMY", "MDY", "YMD"]]',
        "TrackingResult(RawResponse(",
        "never from courier_adapter_sdk.contracts",
        "ctx.http(transport=self._transport)",
        "event(raw_status, when_text, adapter=self",
    ):
        assert needed in task, needed
    brief = prompts.brief(task)
    assert prompts.SDK_REFERENCE_BRIEF in brief, "the types stay after step 3, in brief"
    assert 'date_order: ClassVar[Literal["DMY", "MDY", "YMD"]]' in brief
    assert prompts.SDK_EXAMPLE not in brief, "the example is shown in the first steps only"
    assert len(prompts.SDK_REFERENCE_BRIEF) < 800
    assert len(brief) < len(task) - 2_000


def test_the_rules_no_longer_type_date_order_as_a_plain_str() -> None:
    assert "date_order: ClassVar[str]" not in prompts.AGENT_SYSTEM
    assert 'date_order: ClassVar[Literal["DMY", "MDY", "YMD"]]' in prompts.AGENT_SYSTEM


def test_the_example_adapter_passes_ruff_and_mypy_strict_and_reads_an_invented_answer(tmp_path: Path) -> None:
    venv = ROOT / "workers" / ".venv" / "bin" / "python"
    if not venv.exists():
        pytest.skip("workers/.venv is missing (make setup)")
    adapters = tmp_path / "workers"
    shutil.copytree(ROOT / "workers", adapters, ignore=shutil.ignore_patterns(".venv", "*cache*"))
    package = adapters / "adapters" / "swiftparcel"
    package.mkdir()
    (package / "__init__.py").write_text(
        '"""Swift Parcel (invented)."""\n\nfrom .adapter import SwiftParcelAdapter\n\n__all__ = ["SwiftParcelAdapter"]\n'
    )
    (package / "adapter.py").write_text(prompts.SDK_EXAMPLE)
    (adapters / "tests" / "test_swiftparcel_adapter.py").write_text(
        '"""The example adapter of the SDK reference."""\n\n'
        "from __future__ import annotations\n\nimport httpx\nimport pytest\n\n"
        "from adapters.swiftparcel import SwiftParcelAdapter\nfrom courier_adapter_sdk import ShipmentNotFound\n\n"
        "from .adapter_support import run_track\n\n\n"
        "def site(body: object) -> SwiftParcelAdapter:\n"
        "    return SwiftParcelAdapter(transport=httpx.MockTransport(lambda r: httpx.Response(200, json=body)))\n\n\n"
        "async def test_scans_become_events() -> None:\n"
        '    answer = {"scans": [{"status": "Out for delivery", "time": "2026-12-01 09:30", "city": "Salem"}]}\n'
        '    result = await run_track(site(answer), "SP12345678")\n'
        '    assert [e.raw_status for e in result.events] == ["out-for-delivery"]\n\n\n'
        "async def test_not_found() -> None:\n"
        "    with pytest.raises(ShipmentNotFound):\n"
        '        await run_track(site({"status": "NOT_FOUND", "scans": []}), "SP00000000")\n'
    )
    targets = ["adapters/swiftparcel", "tests/test_swiftparcel_adapter.py"]
    # As the repair service's checks do (Repairer._checks): formatting and import order first.
    for fix in (["format", "--no-cache"], ["check", "--no-cache", "--fix", "--select", "I,UP,F401"]):
        subprocess.run(
            [str(venv), "-m", "ruff", *fix, *targets], cwd=adapters, capture_output=True, timeout=120
        )
    for check in (
        ["-m", "ruff", "check", "--no-cache", *targets],
        ["-m", "mypy", "--no-incremental", "--cache-dir", "/dev/null", *targets],
        ["-m", "pytest", "-q", "-p", "no:cacheprovider", "tests/test_swiftparcel_adapter.py"],
    ):
        done = subprocess.run([str(venv), *check], cwd=adapters, capture_output=True, text=True, timeout=300)
        assert done.returncode == 0, check[1] + ":\n" + done.stdout + done.stderr


# ----------------------------------------------------------------------------- repeated finds


def test_the_same_find_again_is_answered_from_the_earlier_result_without_a_step() -> None:
    same = act("find", **{"in": "page", "text": "unified-tracking"})
    again = act("find", **{"in": "PAGE", "text": "  Unified-Tracking "})
    model = Scripted([same, again, again, act("finish", summary="s")])
    tools = Tools()
    Agent(model, "system", max_steps=3).run("task", tools)  # type: ignore[arg-type]
    assert [a.name for a in tools.ran] == ["find", "finish"], "the repeats ran no search"
    told = model.asked[2][-1]["content"]
    assert told.startswith("(The same find as at step 1, and nothing changed since")
    assert "(search 1)" in told, "the earlier result is shown again"
    # Four replies within a budget of three steps: the two repeats were not counted.
    assert len(model.asked) == 4


def test_a_find_after_the_page_changed_searches_again() -> None:
    find = act("find", **{"in": "page", "text": "awb"})
    model = Scripted([find, act("click", selector="#go"), find, act("finish", summary="s")])
    tools = Tools()
    Agent(model, "system", max_steps=10).run("task", tools)  # type: ignore[arg-type]
    assert [a.name for a in tools.ran] == ["find", "click", "find", "finish"]


def test_many_finds_in_a_row_are_nudged_and_then_refused_until_the_agent_acts() -> None:
    finds = [act("find", **{"in": "page", "text": f"word{n}"}) for n in range(10)]
    model = Scripted([*finds, act("http", url="https://a.example/x"), finds[0].replace("word0", "other"),
                      act("finish", summary="s")])  # fmt: skip
    tools = Tools()
    Agent(model, "system", max_steps=30).run("task", tools)  # type: ignore[arg-type]
    results = [conversation[-1]["content"] for conversation in model.asked[1:]]
    assert "finds in a row. Stop searching" not in results[3], "four finds are fine"
    assert "5 finds in a row. Stop searching and act" in results[4]
    assert results[8].startswith("Refused: 8 finds in a row"), results[8]
    assert results[9].startswith("Refused: 9 finds in a row")
    ran = [a.name for a in tools.ran]
    assert ran.count("find") == 9, "the refused ones ran nothing"
    assert ran[-3:] == ["http", "find", "finish"], "after another action find works again"


# ----------------------------------------------------------------------------- ten more steps for lint


def test_ten_more_steps_once_when_only_ruff_or_mypy_failed_at_the_limit() -> None:
    mypy = "mypy failed:\nadapters/x/adapter.py:37: error: Incompatible types in assignment [assignment]"
    tools = Tools()
    lint_left = {"now": True}
    model = Scripted([act("run_checks")] * 30)
    agent = Agent(model, "system", max_steps=5, only_lint_left=lambda: lint_left["now"])
    tools.checks = mypy
    with pytest.raises(AgentGaveUp, match="not finished after 15 steps"):
        agent.run("task", tools)  # type: ignore[arg-type]
    told = [c[-1]["content"] for c in model.asked[1:]]
    assert any("Only ruff or mypy failed last time: you get 10 more steps" in t for t in told)
    assert sum("you get 10 more steps" in t for t in told) == 1, "once only"


def test_no_extra_steps_when_tests_or_the_trial_failed() -> None:
    model = Scripted([act("run_checks")] * 30)
    agent = Agent(model, "system", max_steps=5, only_lint_left=lambda: False)
    with pytest.raises(AgentGaveUp, match="not finished after 5 steps"):
        agent.run("task", Tools("pytest failed:\n1 failed"))  # type: ignore[arg-type]


def test_the_toolbox_knows_when_only_lint_is_left() -> None:
    assert "mypy failed:\nx".startswith(LINT_FAILURES)
    assert "ruff check failed:\nx".startswith(LINT_FAILURES)
    assert not "pytest failed:\nx".startswith(LINT_FAILURES)
    assert not "The checks pass, but the trial run against the courier failed".startswith(LINT_FAILURES)


# ----------------------------------------------------------------------------- builds that get nowhere


@pytest.mark.parametrize(
    ("last_check", "kind"),
    [
        (None, "no_checks"),
        ("Nothing was written yet.", "nothing_written"),
        ("mypy failed:\nadapter.py:37: error", "lint"),
        ("Not finished, the checks do not pass yet:\nruff check failed:\nE501", "lint"),
        ("pytest failed:\n1 failed", "tests"),
        ("rejected by the code rules: eval is not allowed", "rules"),
        ("Refused: tests/x.py line 3 holds a real tracking number.", "rules"),
        ("The checks pass, but the trial run against the courier failed:\n- x", "trial"),
        ("passed", None),
        ("something nobody planned for", None),
    ],
)
def test_how_a_build_got_nowhere_is_one_word_the_engine_knows(
    last_check: str | None, kind: str | None
) -> None:
    assert stalled_kind(last_check) == kind


def test_a_trial_that_passed_once_means_the_build_got_somewhere() -> None:
    progress = TrialProgress()
    progress.record(0)
    assert not progress.passed
    progress.record(2, passed=True)
    progress.record(1)
    assert progress.passed


def test_the_engine_is_told_how_the_build_got_nowhere() -> None:
    sent: list[Any] = []

    def engine(request: httpx.Request) -> httpx.Response:
        sent.append(json.loads(request.content))
        return httpx.Response(204)

    client = EngineClient("http://engine.test", "t" * 40, transport=httpx.MockTransport(engine))
    task = Task("t1", "new_provider", "delhiveryx", None, 1, {}, claim_token="c1")
    client.failed(task, "not finished after 80 steps", stalled="lint")
    client.failed(task, "the courier needs a login")
    assert sent[0]["stalled"] == "lint"
    assert "stalled" not in sent[1], "said only when set"
    failed = TaskFailed("not finished after 80 steps")
    assert failed.stalled is None
