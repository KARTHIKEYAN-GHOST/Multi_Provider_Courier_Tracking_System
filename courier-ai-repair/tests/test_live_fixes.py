"""Fixes from the whole-system live test of 2026-12-09. Every number, login and page here is
invented.

A: a build reopened after the user gave a login finished at steps 1-3 without writing a file,
   and the repeat detector stopped it at step 3.
B: at a courier with short sequential numbers, the made-up number of the negative control was
   often a real parcel: a passed build flipped to "a site that answers anything".
C: the trial asked the requester for a CAPTCHA only until the agent's three questions were
   used up; then it put the challenge to nobody, and the build stalled in a minute.
"""

from __future__ import annotations

import re
from collections.abc import Callable
from pathlib import Path
from typing import Any

import httpx
import pytest
from structlog.testing import capture_logs

from ai_repair import prompts
from ai_repair import trial as trial_module
from ai_repair.agent import Net, Toolbox
from ai_repair.agent.tools import MAX_QUESTIONS, MAX_TRIAL_QUESTIONS, NOTHING_WRITTEN_LIMIT, UNASKED_LIMIT
from ai_repair.config import Settings
from ai_repair.engine import Question
from ai_repair.guard import ADAPTERS
from ai_repair.sandbox import Bubblewrap
from ai_repair.service import TaskFailed
from ai_repair.trial import Case, Report, Trial, invented_like

from .conftest import PullRequests, git
from .test_agent import Folder
from .test_first_build_behind_login import (
    EMAIL,
    NUMBER,
    PASSWORD,
    Agent,
    Requester,
    act,
    repairer,
    task,
    written,
)
from .test_first_build_behind_login import site as site  # the fixture
from .test_service import ScriptedModel

LOCAL: set[tuple[str, int | None]] = {("127.0.0.1", 8090)}


# ----------------------------------------------------------------------------- A


def test_a_build_reopened_after_the_login_was_given_is_told_to_build_and_is_not_stopped_at_step_3(
    settings: Settings, sandbox: Bubblewrap, site: str
) -> None:
    said = f"Cannot sign in as {EMAIL} with {PASSWORD} for {NUMBER}"
    model = ScriptedModel([act("finish", summary=said)] * (NOTHING_WRITTEN_LIMIT + 2))
    reopened = task(site, "demoportal", NUMBER)
    reopened.request["needs_credential"] = True
    with (
        capture_logs() as logs,
        pytest.raises(TaskFailed, match=f"stalled after {NOTHING_WRITTEN_LIMIT} steps"),
    ):
        repairer(settings, model, sandbox, Requester(site)).process(  # type: ignore[arg-type]
            reopened, login={"username": EMAIL, "password": PASSWORD}
        )
    first = model.asked[0][0]["content"]
    assert prompts.LOGIN_BUILD_START.replace("<key>", "demoportal") in first
    assert "{{login.<field>}}" in first
    assert PASSWORD not in first
    told = model.asked[1][-1]["content"]
    assert "write courier-adapters/adapters/demoportal/adapter.py first" in told
    assert "needs_login, login_refused, needs_host or no_online_tracking" in told
    assert "the build stops" not in model.asked[2][-1]["content"], "not warned at the second finish"
    refused = [entry for entry in logs if entry["event"] == "finish_refused"]
    assert len(refused) == NOTHING_WRITTEN_LIMIT
    logged = refused[0]["summary"]
    assert logged.startswith("Cannot sign in as")
    for secret in (PASSWORD, NUMBER):
        assert secret not in logged
    assert "[number]" in logged


def test_the_start_of_a_login_build_names_the_steps() -> None:
    text = " ".join(prompts.LOGIN_BUILD_START.split())
    for step in ("open the tracking page", "ask_person", "{{answer.code}}", "otp_required / captcha_required",
                 "run_checks"):  # fmt: skip
        assert step in text


# ----------------------------------------------------------------------------- B


def test_the_made_up_number_is_the_same_in_every_trial_of_a_task() -> None:
    first = invented_like("482913", ["482913"], seed="task-1:482913")
    assert first == invented_like("482913", ["482913", "482999"], seed="task-1:482913")
    assert first != "482913"
    assert len(first) == 6
    assert first.isdigit()
    others = {invented_like("482913", ["482913"], seed=f"task-{n}:482913") for n in range(20)}
    assert len(others) > 1, "another task, another number"


class Answers:
    """In place of the sandbox: each lookup answered as given, and the pages the courier sent
    for each case (``pages``: case -> text) passed through the trial's forwarding."""

    def __init__(self, outcomes: list[dict[str, Any]], pages: dict[int, str] | None = None) -> None:
        self.outcomes, self.pages = outcomes, pages or {}

    def converse(self, *args: object, answer: Callable[[dict[str, Any]], Any], **kwargs: object) -> object:
        return type("Run", (), {"output": ""})(), self.outcomes


def control_trial(outcomes: list[dict[str, Any]], **options: Any) -> Report:
    made = Trial(
        Answers(outcomes), "python", lambda: Net({"127.0.0.1"}, LOCAL, pause_s=0),  # type: ignore[arg-type]
        holds=lambda text: False, **options,
    )  # fmt: skip
    cases = trial_module.with_negative_control([Case("482913", "requester")], "482170")
    return made.run(Path("/nonexistent"), "x", cases, [], new=True)


def events(fingerprint: str, count: int = 3) -> dict[str, Any]:
    return {"outcome": "events", "events": count, "print": fingerprint}


def test_another_parcels_data_for_the_made_up_number_is_no_spoof() -> None:
    report = control_trial([events("a" * 32), events("b" * 32), events("c" * 32)])
    assert report.ok, report.problems
    assert not report.site_unverified
    assert not report.control_data
    assert "data of another shipment (made-up number)" in report.note()


def test_the_requesters_own_events_for_the_made_up_number_is_a_spoof() -> None:
    report = control_trial([events("b" * 32), events("b" * 32), {"outcome": "not_found"}])
    assert not report.ok
    assert report.control_data
    assert report.site_unverified


def test_data_that_cannot_be_compared_still_counts_against_the_site() -> None:
    # No digest from inside (an older harness): as before, data for a made-up number is doubt.
    report = control_trial([{"outcome": "events", "events": 3}, events("b" * 32), {"outcome": "not_found"}])
    assert report.control_data


def test_the_same_page_but_for_the_number_is_an_echo() -> None:
    page = "<h1>Docket {n}</h1><p>Delivered at Testpur hub</p>"
    seen: dict[int, tuple[Any, str, str]] = {}
    real = {2: (200, "text/html", page.format(n="482913"))}
    seen[1] = (200, "text/html", page.format(n="482170"))
    cases = trial_module.with_negative_control([Case("482913", "requester")], "482170")
    outcomes: list[Any] = [{"outcome": "events", "events": 1, "print": "a" * 32}, events("b" * 32)]
    assert trial_module._echoes(1, outcomes[0], seen[1], cases, outcomes, real)
    other = (200, "text/html", "<h1>Docket 482170</h1><p>Booked at Elsewhere</p>")
    assert not trial_module._echoes(1, outcomes[0], other, cases, outcomes, real)


def test_a_control_that_meets_a_person_never_blocks_when_the_requesters_number_got_data() -> None:
    asks = {"outcome": "person", "kind": "captcha"}
    report = control_trial([asks, events("b" * 32), asks])
    assert report.ok, report.problems
    assert not report.site_unverified


# ----------------------------------------------------------------------------- C


class Person:
    """The Engine, for the trial's questions: every one answered."""

    def __init__(self) -> None:
        self.asked = 0

    def ask(self, question: dict[str, Any]) -> Question:
        self.asked += 1
        return Question(f"q{self.asked}")

    def answer(self, question_id: str) -> dict[str, Any]:
        return {"status": "answered", "response": "4711"}


def test_the_trial_has_its_own_questions_after_the_agent_used_its_three(tmp_path: Path) -> None:
    person = Person()
    tools = Toolbox(Folder(tmp_path), "acme", Net(set()), lambda saved: None, asker=person)
    tools._asked = MAX_QUESTIONS  # the agent asked its three while it looked at the site
    for _ in range(MAX_TRIAL_QUESTIONS):
        assert tools.ask_for_trial({"kind": "captcha", "prompt": "The digits"}) == "4711"
    assert tools.ask_for_trial({"kind": "captcha", "prompt": "The digits"}) is None
    assert f"the trial's {MAX_TRIAL_QUESTIONS} questions for this task are used up" in tools.why_not_asked()
    assert person.asked == MAX_TRIAL_QUESTIONS


class Challenging:
    """In place of the sandbox: the requester's lookup raises a CAPTCHA, which the trial is
    asked to put to a person; the outcome is what the adapter does after."""

    def __init__(self, outcome: dict[str, Any]) -> None:
        self.outcome = outcome

    def converse(self, *args: object, answer: Callable[[dict[str, Any]], Any], **kwargs: object) -> object:
        answer({"case": 2, "ask": {"kind": "captcha", "prompt": "The digits"}})
        return type("Run", (), {"output": ""})(), [
            {"outcome": "not_found"},
            self.outcome,
            {"outcome": "not_found"},
        ]


def challenged(tools: Toolbox, outcome: dict[str, Any]) -> Report:
    made = Trial(
        Challenging(outcome), "python", lambda: Net({"127.0.0.1"}, LOCAL, pause_s=0),  # type: ignore[arg-type]
        holds=lambda text: False, ask=tools.ask_for_trial, why_not_asked=tools.why_not_asked,
    )  # fmt: skip
    cases = trial_module.with_negative_control([Case("482913", "requester")], "482170")
    return made.run(Path("/nonexistent"), "x", cases, [], new=True)


def test_a_challenge_put_to_nobody_says_why_and_is_not_counted_as_the_same_failure(tmp_path: Path) -> None:
    tools = Toolbox(Folder(tmp_path), "acme", Net(set()), lambda saved: None, asker=Person())
    tools._trial_asked = MAX_TRIAL_QUESTIONS
    report = challenged(tools, {"outcome": "person", "kind": "captcha"})
    assert report.unasked
    assert any("no answer came from a person" in p and "used up" in p for p in report.problems), (
        report.problems
    )
    problem = "The checks pass, but the trial run against the courier failed:\n- " + "\n- ".join(
        report.problems
    )
    for _ in range(UNASKED_LIMIT - 1):
        tools._checked(problem)
    assert tools.stalled is None, "counted on its own, with a higher limit"


def test_a_crash_in_resume_reaches_the_agent_with_its_trace(tmp_path: Path) -> None:
    tools = Toolbox(Folder(tmp_path), "acme", Net(set()), lambda saved: None, asker=Person())
    trace = (
        "Traceback (most recent call last):\n"
        + '  File "adapter.py", line 40, in resume\nValidationError: 1 error'
    )
    crash = {
        "outcome": "crash",
        "class": "ValidationError",
        "message": "1 error",
        "trace": trace,
        "answered": True,
    }
    report = challenged(tools, crash)
    assert not report.unasked, "the person was asked and answered"
    (problem,) = [p for p in report.problems if "crashed" in p]
    assert "in resume, after the person answered" in problem
    assert "line 40, in resume" in problem


# ----------------------------------------------------------------------------- D (2026-12-10)


class LeavingRequester(Requester):
    """The requester answers the first ``answers`` questions, then has gone (their CLI exited
    with their result): every later question expires unanswered."""

    def __init__(self, site: str, answers: int) -> None:
        super().__init__(site)
        self.left = answers

    def __call__(self, request: httpx.Request) -> httpx.Response:
        if re.search(r"/questions/[0-9a-f-]{36}/answer$", request.url.path):
            if self.left <= 0:
                return httpx.Response(200, json={"status": "expired"})
            self.left -= 1
        return super().__call__(request)


SIGN_IN = [
    act("http", method="POST", url="{site}/portal/login", follow=True,
        form={"email": "{{login.username}}", "password": "{{login.password}}"}),
    act("ask_person", kind="otp", prompt="Demo Portal sent a 6-digit code. Enter it."),
    act("http", method="POST", url="{site}/portal/otp", follow=True,
        form={"code": "{{answer.code}}", "next": f"/portal/track?number={NUMBER}"}),
]  # fmt: skip
CHANGED = act(
    "edit_file", path=f"{ADAPTERS}/demoportal/adapter.py",
    old='"""Demo Portal: its tracking page',
    new='"""Demo Portal (changed after it passed): its tracking page',
)  # fmt: skip


def otp_build(site: str, then: list[str]) -> Agent:
    return Agent(
        [*(step.replace("{site}", site) for step in SIGN_IN), *written(site), act("run_checks"), *then]
    )


def published_adapter(remote: Path, pull_requests: PullRequests) -> str:
    branch = str(pull_requests.opened[0]["head"])
    return git(remote, "show", f"{branch}:{ADAPTERS}/demoportal/adapter.py")


LOGIN = {"username": EMAIL, "password": PASSWORD}


def test_after_a_passed_trial_the_agent_is_told_to_finish_and_the_same_files_are_not_tried_again(
    site: str, settings: Settings, sandbox: Bubblewrap, remote: Path, pull_requests: PullRequests
) -> None:
    requester = LeavingRequester(site, answers=2)  # the agent's code, then the trial's
    model = otp_build(site, [act("finish", summary="signs in, hands the code to a person")])
    with capture_logs() as logs:
        done = repairer(settings, model, sandbox, requester).process(
            task(site, "demoportal", NUMBER), login=LOGIN
        )
    assert done.pushed, done
    told = model.asked[-1][-1]["content"]
    assert "The trial passed and the user has their result. Call finish now" in told
    assert [entry["event"] for entry in logs].count("trial_reused") == 1, "finish did not try again"
    assert len(requester.questions) == 2, "nobody was asked a third time"


def test_a_change_after_the_pass_that_nobody_can_check_can_be_dropped_with_keep_passed(
    site: str, settings: Settings, sandbox: Bubblewrap, remote: Path, pull_requests: PullRequests
) -> None:
    requester = LeavingRequester(site, answers=2)
    model = otp_build(site, [CHANGED, act("run_checks"),
                             act("finish", summary="the version that passed", keep_passed=True)])  # fmt: skip
    done = repairer(settings, model, sandbox, requester).process(
        task(site, "demoportal", NUMBER), login=LOGIN
    )
    assert done.pushed, done
    told = model.asked[-1][-1]["content"]
    assert "no answer came from a person" in told
    assert '"keep_passed": true hands in that version' in told
    assert "changed after it passed" not in published_adapter(remote, pull_requests)


def test_a_person_who_never_answers_stops_the_build_and_the_passed_version_is_handed_in(
    site: str, settings: Settings, sandbox: Bubblewrap, remote: Path, pull_requests: PullRequests
) -> None:
    requester = LeavingRequester(site, answers=2)
    model = otp_build(site, [CHANGED, *[act("run_checks")] * 10])
    with capture_logs() as logs:
        done = repairer(settings, model, sandbox, requester).process(
            task(site, "demoportal", NUMBER), login=LOGIN
        )
    assert done.pushed, done
    events = [entry["event"] for entry in logs]
    assert "nobody_answers" in events
    assert "passed_version_kept" in events
    assert "changed after it passed" not in published_adapter(remote, pull_requests)
    assert len(model.asked) <= len(SIGN_IN) + 5 + 1 + 1 + UNASKED_LIMIT, "stopped, not run to the step limit"


def test_without_a_passed_version_a_person_who_never_answers_stalls_the_build_as_person(
    tmp_path: Path,
) -> None:
    tools = Toolbox(Folder(tmp_path), "acme", Net(set()), lambda saved: None)
    problem = (
        "The checks pass, but the trial run against the courier failed:\n- trial number 2: the adapter "
        "asked a person, but no answer came from a person (the person did not answer in time)"
    )
    for _ in range(UNASKED_LIMIT - 1):
        tools._checked(problem)
    assert tools.stalled is None
    tools._checked(problem)
    assert tools.stalled == "person"


# ----------------------------------------------------------------------------- A, its cause


def test_a_password_holding_the_couriers_name_does_not_hide_the_key_but_is_hidden_and_refused_whole(
    tmp_path: Path,
) -> None:
    """2026-12-10: the password "Portal-..." hid every "portal" piece by piece, so the key
    "demoportal" read "demo{{login.password}}" in every path and address the agent saw."""
    from ai_repair.agent.tools import nothing_written

    password = "Portal-abc123"
    folder = Folder(tmp_path)
    tools = Toolbox(
        folder, "demoportal", Net({"127.0.0.1"}), lambda saved: nothing_written("demoportal"),
        login={"username": "ops@portal.example", "password": password},
        public=["Demo Portal", "http://127.0.0.1:8090/portal/track"],
    )  # fmt: skip
    seen = tools.hide("courier-adapters/adapters/demoportal/adapter.py at http://127.0.0.1:8090/portal/track")
    assert seen == "courier-adapters/adapters/demoportal/adapter.py at http://127.0.0.1:8090/portal/track"
    told = run_tool(tools, act("finish", summary="done"))
    assert "courier-adapters/adapters/demoportal/adapter.py first" in told
    assert "{{login.password}}" not in told
    # The whole value, and a piece of it that is not public, are still hidden.
    assert tools.hide(f"the page echoed {password}") == "the page echoed {{login.password}}"
    assert password not in tools.hide(f"echoed {password.lower()} and {password.upper()}")
    assert "abc123" not in tools.hide("a cut echo: tal-abc123")
    # Nothing committed may hold it.
    assert folder.leaks.find(f"TOKEN = '{password}'") is not None


def run_tool(tools: Toolbox, reply: str) -> str:
    from ai_repair.agent import parse_action

    return tools.run(parse_action(reply))[0]


# ----------------------------------------------------------------------------- the review of 2026-12-10


def test_an_implausible_number_of_the_same_shape_is_made_deterministically() -> None:
    from ai_repair.trial import implausible_like, with_negative_control

    assert implausible_like("SK482913", ["SK482913"]) == "SK000001"
    assert implausible_like("482913", []) == "000001"
    assert implausible_like("000001", []) == "000002", "never the number itself"
    assert implausible_like("ABCD", []) is None
    cases = with_negative_control([Case("482913", "requester")], "482170", "000001")
    assert [(c.number, c.expect) for c in cases] == [
        ("482170", "absent"), ("482913", "requester"), ("000001", "absent"), ("482170", "absent"),
    ]  # fmt: skip


def implausible_trial(outcomes: list[dict[str, Any]]) -> Report:
    made = Trial(
        Answers(outcomes), "python", lambda: Net({"127.0.0.1"}, LOCAL, pause_s=0),  # type: ignore[arg-type]
        holds=lambda text: False,
    )  # fmt: skip
    cases = trial_module.with_negative_control([Case("482913", "requester")], "482170", "000001")
    return made.run(Path("/nonexistent"), "x", cases, [], new=True)


def test_two_made_up_numbers_given_the_same_events_are_an_echo() -> None:
    report = implausible_trial([events("a" * 32), events("b" * 32), events("a" * 32), events("a" * 32)])
    assert report.control_data
    assert report.site_unverified


def test_only_a_not_found_counts_as_a_passed_control() -> None:
    asks = {"outcome": "person", "kind": "captcha"}
    other = implausible_trial([events("a" * 32), events("b" * 32), asks, events("a" * 32)])
    assert other.ok
    assert other.controls_passed == 0
    proven = implausible_trial(
        [events("a" * 32), events("b" * 32), {"outcome": "not_found"}, events("a" * 32)]
    )
    assert proven.ok
    assert proven.controls_passed == 1


def proof_report(controls_passed: int) -> Report:
    return Report(
        lines=["trial number 1: data of another shipment (made-up number)", "trial number 2: 1 events"],
        requester_outcomes={"SK123456": "events"},
        first_results={
            "SK123456": {"events": [{"raw_status": "Booked", "occurred_at": "2026-12-01T08:00:00Z"}]}
        },
        counts={"SK123456": 1},
        controls_passed=controls_passed,
    )


def test_a_chosen_site_is_proven_only_by_a_made_up_number_answered_not_found(settings: Settings) -> None:
    from .test_service import proving

    cases = [Case("SK123999", "absent"), Case("SK123456", "requester"), Case("SK000001", "absent"),
             Case("SK123999", "absent")]  # fmt: skip
    repairer, engine = proving(settings)
    repairer._prove("skyking", cases, proof_report(0))
    assert not repairer._proven, "another shipment's data, or a CAPTCHA, proves nothing"
    assert not engine.calls, "no result goes to the user early"
    repairer._prove("skyking", cases, proof_report(1))
    assert repairer._proven
    assert engine.calls


def test_a_later_version_reading_a_made_up_number_as_data_fails_after_a_pass() -> None:
    from ai_repair.service import after_a_pass

    said = "trial number 1 (a made-up number): the site answered a made-up number with data"
    data = Report(problems=[said], site_unverified=True, control_data=True)
    assert not after_a_pass(data)
    assert not data.ok, "the adapter reads a no-record page as events: this version fails"
    said = "trial number 1 (a made-up number): the made-up number could not be checked"
    unchecked = Report(problems=[said], site_unverified=True)
    assert after_a_pass(unchecked)
    assert unchecked.ok


class Tree:
    """A workspace in memory: the last commit (``head``) and the files now."""

    def __init__(self, head: dict[str, str]) -> None:
        self.head, self.now = dict(head), dict(head)

    def changed(self) -> list[str]:
        return sorted(p for p in {*self.head, *self.now} if self.head.get(p) != self.now.get(p))

    def read(self, path: str) -> str | None:
        return self.now.get(path)

    def committed(self, path: str) -> str | None:
        return self.head.get(path)

    def discard(self, path: str, original: str | None) -> None:
        if original is None:
            self.now.pop(path, None)
        else:
            self.now[path] = original


def test_restoring_the_passed_version_of_a_repair_never_deletes_an_existing_file(settings: Settings) -> None:
    from ai_repair.service import PassedWork, Repairer, _digest

    adapter, parser, extra = (
        f"{ADAPTERS}/acme/adapter.py",
        f"{ADAPTERS}/acme/parser.py",
        f"{ADAPTERS}/acme/old.py",
    )
    ws = Tree({adapter: "v1", parser: "p1", extra: "o1"})
    tools = type("Tools", (), {"fixtures": {}})()
    repairer = Repairer(settings, ScriptedModel([]), None)  # type: ignore[arg-type]
    # The version that passed: adapter.py changed, old.py removed, parser.py untouched.
    ws.now[adapter] = "v2"
    del ws.now[extra]
    repairer._passed = PassedWork(repairer._work_files(ws, "acme", tools), "5 events")  # type: ignore[arg-type]
    assert repairer._passed.files == {adapter: "v2", extra: None}
    # Afterwards: parser.py (an existing file) edited, old.py back, a new file, adapter.py changed.
    ws.now.update({parser: "p2", extra: "o2", f"{ADAPTERS}/acme/new.py": "n", adapter: "v3"})
    repairer._restore_passed(ws, "acme", tools)  # type: ignore[arg-type]
    assert ws.now == {adapter: "v2", parser: "p1"}, "parser.py back as committed, never deleted"
    assert _digest(repairer._work_files(ws, "acme", tools)) == repairer._passed.digest  # type: ignore[arg-type]


def test_a_refused_finish_with_real_data_in_its_summary_is_logged_withheld(tmp_path: Path) -> None:
    from ai_repair.agent.tools import nothing_written

    folder = Folder(tmp_path)
    folder.leaks.add_result_strings({"Testpur Central Sorting Hub"})
    tools = Toolbox(folder, "acme", Net(set()), lambda saved: nothing_written("acme"))
    with capture_logs() as logs:
        run_tool(tools, act("finish", summary="it reads Testpur Central Sorting Hub as the last scan"))
    (refused,) = [entry for entry in logs if entry["event"] == "finish_refused"]
    assert refused["summary"] == "[withheld]"


@pytest.mark.parametrize(
    ("name", "page"),
    [("DHL", b"<p>Call us and help is here</p>"), ("Sky King", b"<p>a risky kingdom of parcels</p>"),
     ("North Superfast", b"<p>north of the city, a superb fast lane</p>")],
)  # fmt: skip
def test_a_name_run_together_must_be_a_few_whole_words_of_the_page(name: str, page: bytes) -> None:
    from ai_repair.discover import name_on_page

    assert not name_on_page(name, page)
