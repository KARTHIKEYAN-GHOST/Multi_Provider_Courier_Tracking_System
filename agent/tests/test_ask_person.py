"""Review_1 part 2: the agent asks a person (a code, a CAPTCHA, a login) and never sees the answer."""

from __future__ import annotations

import json
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

import httpx
import pytest

from ai_repair.agent import BadAction, Net, Toolbox, parse_action
from ai_repair.agent.tools import MAX_QUESTIONS, QUESTION_POLL_S, QUESTION_WAIT_S
from ai_repair.engine import EngineClient, EngineUnavailable, Question, QuestionRefused, Task, TaskQuestions
from ai_repair.leaks import Leaks
from ai_repair.recording import DRIVER_ACTIONS

CODE = "735190"
PASSWORD = "typed-pa55word-xyz"
QID = "01a2111d-b3a8-7cc2-a6b1-c5e86fea3eba"
TASK = Task(id="t1", kind="new_provider", adapter_key="acme", adapter_version=None, attempts=1, request={},
            claim_token="claim-1")  # fmt: skip


def act(name: str, /, **arguments: object) -> str:
    if name in DRIVER_ACTIONS:
        # A recorded run (DAF Phase 6): every browser action says why.
        arguments = {"why": "a scripted step of this test", **arguments}
    return json.dumps({"action": name, **arguments})


class Folder:
    def __init__(self, repo: Path) -> None:
        self.repo = repo
        self.scratch = repo / "scratch"
        self.leaks = Leaks()

    def read(self, path: str) -> str | None:
        return None

    def write(self, path: str, content: str) -> None:
        raise AssertionError("nothing is written")


class Person:
    """Stands in for the Engine's questions: answers after ``after`` looks."""

    def __init__(self, answer: dict[str, Any] | None, after: int = 2) -> None:
        self.reply, self.after = answer, after
        self.asked: list[dict[str, Any]] = []
        self.looks = 0

    def ask(self, question: dict[str, Any]) -> Question:
        self.asked.append(question)
        return Question(QID, datetime.now(UTC) + timedelta(minutes=15))

    def answer_of(self) -> dict[str, Any]:
        self.looks += 1
        if self.reply is None or self.looks <= self.after:
            return {"status": "pending"}
        return {"status": "answered", **self.reply}

    def answer(self, question_id: str) -> dict[str, Any]:
        assert question_id == QID
        return self.answer_of()


class Clock:
    def __init__(self) -> None:
        self.now = 0.0
        self.slept: list[float] = []

    def __call__(self) -> float:
        return self.now

    def sleep(self, seconds: float) -> None:
        self.slept.append(seconds)
        self.now += seconds


def tools(
    tmp_path: Path, person: Any, *, handler: Any = None, browser: Any = None, deadline: float | None = None
) -> tuple[Toolbox, Clock]:
    clock = Clock()
    box = Toolbox(
        Folder(tmp_path), "acme", Net({"api.acme.example"}, pause_s=0), lambda saved: None,
        transport=httpx.MockTransport(handler or (lambda r: httpx.Response(200))), browser=browser,
        asker=person, deadline=deadline, sleep=clock.sleep, clock=clock,
    )  # fmt: skip
    return box, clock


def run(box: Toolbox, reply: str) -> str:
    return box.run(parse_action(reply))[0]


def test_a_code_becomes_a_placeholder_filled_in_requests_and_hidden_everywhere(tmp_path: Path) -> None:
    seen: list[httpx.Request] = []

    def server(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return httpx.Response(200, text=f"you typed {CODE}; again: {request.url.params.get('otp')}")

    person = Person({"response": CODE})
    box, clock = tools(tmp_path, person, handler=server)
    said = run(box, act("ask_person", kind="otp", prompt="The courier texted a code.\nPlease enter it."))
    assert person.asked == [{"kind": "otp", "prompt": "The courier texted a code.\nPlease enter it."}]
    assert "{{answer.code}}" in said
    assert CODE not in said
    assert clock.slept == [QUESTION_POLL_S, QUESTION_POLL_S], "looked for the answer every 5 seconds"
    shown = run(box, act("http", method="GET", url="https://api.acme.example/verify?otp={{answer.code}}"))
    assert seen[0].url.params["otp"] == CODE
    assert CODE not in shown
    assert "{{answer.code}}" in shown
    assert box.hide(f"code={CODE}") == "code={{answer.code}}"


def test_a_login_is_asked_with_fields_and_each_value_hidden(tmp_path: Path) -> None:
    person = Person({"answer": {"username": "someone@acme.example", "password": PASSWORD, "extra": "x"}})
    box, _ = tools(tmp_path, person)
    fields = [
        {"name": "username", "label": "Email", "secret": False},
        {"name": "password", "label": "Password"},
    ]
    said = run(box, act("ask_person", kind="login", prompt="Sign in to the courier.", fields=fields))
    assert person.asked[0]["fields"] == [
        {"name": "username", "label": "Email", "secret": False, "optional": False, "max_length": 256},
        {"name": "password", "label": "Password", "secret": True, "optional": False, "max_length": 256},
    ]
    assert "{{answer.password}}" in said
    assert "{{answer.username}}" in said
    assert "extra" not in said, "only what was asked for"
    assert PASSWORD not in box.hide(f"pw={PASSWORD} cut={PASSWORD[:8]}")
    assert "someone@acme.example" not in box.hide("user someone@acme.example")
    with pytest.raises(BadAction, match="no answer 'extra'"):
        run(box, act("http", method="GET", url="https://api.acme.example/?x={{answer.extra}}"))


def test_nobody_answering_ends_the_wait_after_fifteen_minutes(tmp_path: Path) -> None:
    box, clock = tools(tmp_path, Person(None))
    said = run(box, act("ask_person", kind="otp", prompt="Code, please."))
    assert "Nobody answered" in said
    assert clock.now == QUESTION_WAIT_S
    assert max(clock.slept) == QUESTION_POLL_S


def test_the_wait_never_goes_past_the_tasks_deadline(tmp_path: Path) -> None:
    box, clock = tools(tmp_path, Person(None), deadline=60.0)
    assert "Nobody answered" in run(box, act("ask_person", kind="otp", prompt="Code, please."))
    assert clock.now == 60.0


@pytest.mark.parametrize("state", ["expired", "closed"])
def test_a_question_that_ended_is_not_waited_for(tmp_path: Path, state: str) -> None:
    class Ended(Person):
        def answer(self, question_id: str) -> dict[str, Any]:
            return {"status": state}

    box, clock = tools(tmp_path, Ended(None))
    assert "Nobody answered" in run(box, act("ask_person", kind="otp", prompt="Code, please."))
    assert clock.slept == []


def test_at_most_three_questions_and_none_without_the_engine(tmp_path: Path) -> None:
    person = Person({"response": CODE}, after=0)
    box, _ = tools(tmp_path, person)
    for _ in range(MAX_QUESTIONS):
        assert "A person answered" in run(box, act("ask_person", kind="otp", prompt="Code."))
    assert "at most 3" in run(box, act("ask_person", kind="otp", prompt="Code."))
    assert len(person.asked) == MAX_QUESTIONS
    lonely, _ = tools(tmp_path, None)
    assert "no person can be asked" in run(lonely, act("ask_person", kind="otp", prompt="Code."))


def test_an_earlier_answer_stays_hidden_after_a_new_one(tmp_path: Path) -> None:
    person = Person({"response": CODE}, after=0)
    box, _ = tools(tmp_path, person)
    run(box, act("ask_person", kind="otp", prompt="Code."))
    person.reply = {"response": "918273"}
    run(box, act("ask_person", kind="otp", prompt="Code again."))
    assert CODE not in box.hide(f"old {CODE}")
    assert "918273" not in box.hide("new 918273")


@pytest.mark.parametrize(
    ("arguments", "problem"),
    [
        ({"kind": "password", "prompt": "x"}, "kind"),
        ({"kind": "otp", "prompt": "\x00\x01 "}, "prompt"),
        ({"kind": "otp", "prompt": "x", "fields": [{"name": "a", "label": "A"}]}, "only for a login"),
        ({"kind": "login", "prompt": "x"}, "fields"),
        ({"kind": "login", "prompt": "x", "fields": [{"name": "Bad", "label": "A"}]}, "field name"),
        ({"kind": "login", "prompt": "x", "fields": [{"name": "a", "label": "A"}] * 2}, "differ"),
        (
            {"kind": "login", "prompt": "x", "fields": [{"name": "a", "label": "A", "secret": "no"}]},
            "true or",
        ),
    ],
)
def test_a_question_that_is_not_well_formed_is_not_asked(
    tmp_path: Path, arguments: dict[str, Any], problem: str
) -> None:
    person = Person({"response": CODE})
    box, _ = tools(tmp_path, person)
    with pytest.raises(BadAction, match=problem):
        run(box, act("ask_person", **arguments))
    assert person.asked == []


class Shots:
    def __init__(self, shot: tuple[str, bytes] | None) -> None:
        self.shot = shot
        self.selectors: list[str | None] = []

    def screenshot(self, selector: str | None = None, *, limit: int = 100_000) -> tuple[str, bytes] | None:
        self.selectors.append(selector)
        return self.shot

    def close(self) -> None:
        pass


def test_a_captcha_question_shows_a_picture_of_the_page_when_there_is_one(tmp_path: Path) -> None:
    person = Person({"response": "AB12C"}, after=0)
    box, _ = tools(tmp_path, person, browser=Shots(("image/png", b"\x89PNG-picture")))
    said = run(box, act("ask_person", kind="captcha", prompt="Type the letters.", selector="#captcha"))
    assert person.asked[0]["image"]["content_type"] == "image/png"
    assert "a picture of the CAPTCHA was shown" in said
    none, _ = tools(tmp_path, person, browser=Shots(None))
    said = run(none, act("ask_person", kind="captcha", prompt="Type the letters.", selector="#captcha"))
    assert "no picture could be shown" in said
    assert "image" not in person.asked[1]


def test_a_captcha_picture_is_of_its_element_never_of_the_whole_page(tmp_path: Path) -> None:
    # A picture of the whole page could show a login typed into it.
    person = Person({"response": "AB12C"}, after=0)
    shots = Shots(("image/png", b"\x89PNG-picture"))
    box, _ = tools(tmp_path, person, browser=shots)
    said = run(box, act("ask_person", kind="captcha", prompt="Type the letters."))
    assert shots.selectors == []
    assert "image" not in person.asked[0]
    assert 'give the CAPTCHA picture\'s "selector"' in said
    run(box, act("ask_person", kind="captcha", prompt="Type the letters.", selector="img#captcha"))
    assert shots.selectors == ["img#captcha"]


def test_a_refused_question_is_reported_to_the_model(tmp_path: Path) -> None:
    class Refusing(Person):
        def ask(self, question: dict[str, Any]) -> Question:
            raise QuestionRefused("at most 3 questions may be asked per task")

    box, _ = tools(tmp_path, Refusing(None))
    assert "Not asked: at most 3" in run(box, act("ask_person", kind="otp", prompt="Code."))


# ----------------------------------------------------------------------------- the Engine's side


def engine(handler: Any) -> EngineClient:
    return EngineClient("http://engine.internal:8081", "token", transport=httpx.MockTransport(handler))


def test_a_question_is_sent_with_the_claim_token_in_its_header() -> None:
    seen: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        if request.url.path.endswith("/questions"):
            return httpx.Response(201, json={"id": QID, "expires_at": "2026-12-05T10:15:00Z"})
        return httpx.Response(200, json={"status": "answered", "answer": {"password": PASSWORD}})

    questions = TaskQuestions(engine(handler), TASK)
    asked = questions.ask({"kind": "otp", "prompt": "Code."})
    assert asked == Question(QID, datetime(2026, 12, 5, 10, 15, tzinfo=UTC))
    assert questions.answer(QID) == {"status": "answered", "answer": {"password": PASSWORD}}
    assert [r.url.path for r in seen] == [
        "/internal/v1/repairs/t1/questions", f"/internal/v1/repairs/t1/questions/{QID}/answer",
    ]  # fmt: skip
    assert [r.headers["x-claim-token"] for r in seen] == ["claim-1", "claim-1"]
    assert json.loads(seen[0].content) == {"kind": "otp", "prompt": "Code."}
    assert seen[1].content == b"", "the answer is asked for without a body"


@pytest.mark.parametrize(
    ("status", "body", "error", "says"),
    [
        (409, {"error": {"code": "too_many_questions"}}, QuestionRefused, "at most 3"),
        (404, {"error": {"code": "not_found"}}, QuestionRefused, "no longer"),
        (422, {"error": {"code": "validation_failed"}}, QuestionRefused, "validation_failed"),
        (201, {"id": "../../claim"}, EngineUnavailable, "UUID"),
        (500, {}, EngineUnavailable, "500"),
    ],
)
def test_a_question_the_engine_does_not_take_is_explained(
    status: int, body: dict[str, Any], error: type[Exception], says: str
) -> None:
    client = engine(lambda request: httpx.Response(status, json=body))
    with pytest.raises(error, match=says):
        client.ask_person(TASK, {"kind": "otp", "prompt": "Code."})


@pytest.mark.parametrize(
    "body",
    [
        {"status": "answered"},
        {"status": "answered", "response": CODE, "answer": {"a": "b"}},
        {"status": "answered", "answer": {"a": 1}},
        {"status": "maybe"},
        [CODE],
    ],
)
def test_an_answer_that_cannot_be_read_is_never_quoted(body: Any) -> None:
    client = engine(lambda request: httpx.Response(200, json=body))
    with pytest.raises(EngineUnavailable) as raised:
        client.question_answer(TASK, QID)
    assert CODE not in str(raised.value)


def test_a_question_the_engine_no_longer_knows_is_closed() -> None:
    client = engine(lambda request: httpx.Response(404, json={"error": {"code": "not_found"}}))
    assert client.question_answer(TASK, QID) == {"status": "closed"}
    client = engine(lambda request: httpx.Response(200, json={"status": "pending"}))
    assert client.question_answer(TASK, QID) == {"status": "pending"}
