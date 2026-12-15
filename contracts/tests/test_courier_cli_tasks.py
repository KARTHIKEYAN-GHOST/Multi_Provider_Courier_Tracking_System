"""The command-line tool for any task (DAF Phase 13): list, run, answer, result, and a clear word
when something cannot be done."""

from __future__ import annotations

import json
import sys
from typing import Any

import pytest

from test_courier_cli import _waiting, answers, cli, engine, env, home  # noqa: F401

RUN_ID = "0193a1b2-aaaa-7000-8000-000000000001"
ASKED = "0193a1b2-bbbb-7000-8000-000000000002"
DESK = {
    "task": "demo_desk",
    "title": "Demo Desk",
    "description": "A made-up task.",
    "needs_login": False,
    "requests": [
        {
            "request": "order",
            "title": "Order",
            "cannot_be_undone": True,
            "inputs": {
                "required": ["item", "quantity"],
                "properties": {
                    "item": {"type": "string", "description": "What to order"},
                    "quantity": {"type": "integer"},
                    "gift": {"type": "boolean"},
                },
            },
        },
        {
            "request": "summary",
            "title": "Count",
            "cannot_be_undone": False,
            "inputs": {"required": ["text"], "properties": {"text": {"type": "string"}}},
        },
    ],
}
TRACKING = {"task": "courier_tracking", "title": "Courier tracking", "command": "track", "requests": []}


def run_view(state: str = "waiting", message: str = "Waiting.", **more: Any) -> dict[str, Any]:
    ended = state in ("done", "failed", "not_possible", "nothing_found")
    return {"id": RUN_ID, "task": "demo_desk", "request": "order", "state": state, "ended": ended,
            "message": message, "result": None, **more}  # fmt: skip


def server(*views: dict[str, Any], created: int = 201) -> Any:
    """Answers the start with the first view, and each later look with the next one."""
    left = list(views)

    def route(method: str, path: str, body: Any) -> Any:
        if path == "/v1/tasks":
            return 200, {"items": [TRACKING, DESK]}, {}
        if path in ("/v1/tasks/demo-desk", "/v1/tasks/demo_desk"):
            return 200, DESK, {}
        if path == "/v1/tasks/courier-tracking":
            return 200, TRACKING, {}
        if path.startswith("/v1/tasks/") and method == "GET":
            message = "this system has no task named fly, so it cannot be done"
            return 404, {"error": {"code": "unknown_task", "message": message}}, {}
        if path == "/v1/tasks/demo_desk/runs":
            return created, left.pop(0), {}
        if path.endswith("/questions"):
            return 200, {"items": [_waiting(id=ASKED)], "answered_by_others": 0}, {}
        if path == f"/v1/interventions/{ASKED}":
            return 200, _waiting(id=ASKED, request_id=RUN_ID, is_run=True), {}
        if path == f"/v1/interventions/{ASKED}/response":
            return 200, {}, {}
        if path.startswith("/v1/runs?"):
            return 200, {"items": [run_view("done")], "next_cursor": None}, {}
        if path == f"/v1/runs/{RUN_ID}" and method == "DELETE":
            return 204, None, {}
        if path == f"/v1/runs/{RUN_ID}":
            return 200, left.pop(0) if len(left) > 1 else left[0], {}
        return 404, {"error": {"message": "not found"}}, {}

    return route


def in_terminal(monkeypatch: pytest.MonkeyPatch) -> None:
    """Called in the test itself: pytest gives each phase of a test its own stdout."""
    monkeypatch.setattr(sys.stdin, "isatty", lambda: True, raising=False)
    monkeypatch.setattr(sys.stdout, "isatty", lambda: True, raising=False)
    monkeypatch.setattr(cli.Cli, "sleep", staticmethod(lambda s: None))


def posted(fake: Any) -> list[Any]:
    return [r["body"] for r in fake.requests if r["path"].endswith("/runs") and r["method"] == "POST"]


def test_every_task_is_listed_and_one_is_explained(engine: Any, capsys: Any) -> None:  # noqa: F811
    fake = engine(server())
    assert cli.main(["tasks"], env(fake)) == 0
    text = capsys.readouterr().out
    assert "courier_tracking" in text and "demo_desk  Demo Desk" in text
    assert cli.main(["tasks", "demo-desk"], env(fake)) == 0
    text = capsys.readouterr().out
    assert "order: Order  (cannot be undone)" in text
    assert "item (string): What to order" in text
    assert "gift (boolean, optional)" in text


def test_inputs_are_sent_as_the_types_the_task_asks_for(engine: Any, capsys: Any) -> None:  # noqa: F811
    fake = engine(server(run_view()))
    words = ["item=pen=blue", "quantity=2", "gift=yes", "--yes"]
    assert cli.main(["run", "demo-desk", "order", *words], env(fake)) == 0
    assert posted(fake) == [
        {"request": "order", "inputs": {"item": "pen=blue", "quantity": 2, "gift": True}}
    ]
    assert f"courier result {RUN_ID}" in capsys.readouterr().out


@pytest.mark.parametrize(
    ("words", "code", "said"),
    [
        (["demo-desk"], 2, "say which one: this task does order, summary"),
        (["demo-desk", "refund"], 2, "does not do refund"),
        (["demo-desk", "order", "colour=red"], 2, "colour is no input"),
        (["demo-desk", "order", "quantity=two"], 2, "quantity: must be a number"),
        (["demo-desk", "order", "gift=maybe"], 2, "gift: answer yes or no"),
        (["demo-desk", "order", "item=pen", "quantity=1"], 3, "cannot be undone; add --yes"),
        (["courier-tracking"], 2, "courier track"),
        (["fly"], 1, "no task named fly, so it cannot be done"),
    ],
)
def test_what_cannot_be_run_says_why_and_sends_nothing(
    engine: Any, capsys: Any, words: list[str], code: int, said: str  # noqa: F811
) -> None:
    fake = engine(server(run_view()))
    assert cli.main(["run", *words], env(fake)) == code
    assert said in capsys.readouterr().err
    assert posted(fake) == []


def test_in_a_terminal_everything_is_asked_and_the_result_printed(
    engine: Any, capsys: Any, monkeypatch: pytest.MonkeyPatch  # noqa: F811
) -> None:
    in_terminal(monkeypatch)
    done = run_view("done", "Done.", result={"confirmation": "DD-1\x1b[2J", "gift": False, "rows": [1]})
    fake = engine(server(run_view(), run_view("needs_answer", "The site asks."), done, done))
    prompts = {"What to order": "pen", "quantity": "3", "This cannot be undone": "y", "Answer": "123456"}
    monkeypatch.setattr("builtins.input", answers(prompts))
    assert cli.main(["run", "demo-desk", "order"], env(fake)) == 0
    assert posted(fake)[0]["inputs"] == {"item": "pen", "quantity": 3}
    assert any(r["path"].endswith(f"{ASKED}/response") for r in fake.requests)
    text = capsys.readouterr().out
    assert "Answer sent." in text
    assert "confirmation: DD-1[2J" in text and "\x1b" not in text
    assert "gift: no" in text


def test_saying_no_does_nothing(engine: Any, monkeypatch: Any) -> None:  # noqa: F811
    in_terminal(monkeypatch)
    fake = engine(server(run_view()))
    monkeypatch.setattr("builtins.input", lambda prompt="": "n")
    assert cli.main(["run", "demo-desk", "order", "item=pen", "quantity=1"], env(fake)) == 1
    assert posted(fake) == []


@pytest.mark.parametrize("state", ["not_possible", "failed"])
def test_an_ended_run_without_a_result_fails_with_the_reason(engine: Any, capsys: Any, state: str) -> None:  # noqa: F811
    fake = engine(server(run_view(state, "This cannot be done: the shop is closed.")))
    assert cli.main(["result", RUN_ID[:13]], env(fake)) == 1
    assert "the shop is closed" in capsys.readouterr().err


def test_runs_are_listed_removed_and_given_as_json(engine: Any, capsys: Any) -> None:  # noqa: F811
    fake = engine(server(run_view("done", "Done.", result={"a": 1})))
    assert cli.main(["runs"], env(fake)) == 0
    assert "demo_desk  order  done" in capsys.readouterr().out
    assert cli.main(["result", RUN_ID, "--json"], env(fake)) == 0
    assert json.loads(capsys.readouterr().out)["result"] == {"a": 1}
    assert cli.main(["result", RUN_ID, "--remove"], env(fake)) == 0
    assert fake.requests[-1]["method"] == "DELETE"


def test_a_long_result_is_printed_whole(engine: Any, capsys: Any) -> None:  # noqa: F811
    fake = engine(server(run_view("done", "Done.", result={"text": "x y" * 3000 + "END"})))
    assert cli.main(["result", RUN_ID], env(fake)) == 0
    assert "x y" * 3000 + "END" in capsys.readouterr().out


def test_a_task_is_paused_by_its_name(engine: Any) -> None:  # noqa: F811
    desk = server(run_view())

    def route(method: str, path: str, body: Any) -> Any:
        return (200, {}, {}) if path.startswith("/v1/kill-switch/") else desk(method, path, body)

    fake = engine(route)
    assert cli.main(["pause", "demo-desk", "--reason", "broken", "--yes"], env(fake)) == 0
    assert fake.requests[-1]["path"] == "/v1/kill-switch/demo_desk"


def test_a_question_of_a_run_is_answered_by_the_runs_id(
    engine: Any, capsys: Any, monkeypatch: pytest.MonkeyPatch  # noqa: F811
) -> None:
    in_terminal(monkeypatch)
    fake = engine(server(run_view("done", "Done.", result={"a": 1})))
    monkeypatch.setattr("builtins.input", answers({"Answer": "123456"}))
    assert cli.main(["answer", RUN_ID], env(fake)) == 0
    assert "a: 1" in capsys.readouterr().out
