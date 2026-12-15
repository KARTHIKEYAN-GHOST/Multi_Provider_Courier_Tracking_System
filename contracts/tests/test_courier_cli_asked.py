"""The command-line tool asking for a task the system does not have yet (DAF Phase 14)."""

from __future__ import annotations

import json
from typing import Any

import pytest

from test_courier_cli import _waiting, answers, cli, engine, env, home  # noqa: F401
from test_courier_cli_tasks import in_terminal

ID = "0193a1b2-dddd-7000-8000-000000000003"
ASKED = "0193a1b2-bbbb-7000-8000-000000000002"
DRAFT = {
    "title": "Example Books",
    "description": "Finds a book's price.\x1b[2J",
    "sites": ["www.examplebooks.com"],
    "requests": [
        {
            "request": "price",
            "title": "Find a book's price",
            "cannot_be_undone": False,
            "inputs": {
                "required": ["title"],
                "properties": {"title": {"type": "string", "description": "The title"},
                               "year": {"type": "integer"}},
            },
            "result": {"properties": {"price": {"type": "number"}, "currency": {"type": "string"}}},
        }
    ],
    "shared": "Everybody who uses this system will see this task.",
}  # fmt: skip


def asked(state: str, message: str = "", **more: Any) -> dict[str, Any]:
    draft = None if state == "drafting" else DRAFT
    return {"id": ID, "need": "the price\nof a book", "site": None, "state": state, "draft": draft,
            "message": message or f"It is {state}.", "task": "examplebooks", "first_results": None,
            **more}  # fmt: skip


def server(*views: dict[str, Any]) -> Any:
    left = list(views)

    def route(method: str, path: str, body: Any) -> Any:
        if path == f"/v1/interventions/{ASKED}":
            return 200, _waiting(id=ASKED), {}
        if path == f"/v1/interventions/{ASKED}/response":
            return 200, {}, {}
        if path.startswith("/v1/task-requests?"):
            return 200, {"items": [asked("drafting")], "next_cursor": None}, {}
        if method == "DELETE":
            return 204, None, {}
        if path.startswith("/v1/task-requests"):
            return 201 if method == "POST" else 200, left.pop(0) if len(left) > 1 else left[0], {}
        return 404, {"error": {"message": "not found"}}, {}

    return route


def sent(fake: Any) -> list[tuple[str, Any]]:
    return [
        (r["path"].removeprefix("/v1/task-requests"), r["body"])
        for r in fake.requests
        if r["method"] == "POST" and r["path"].startswith("/v1/task-requests")
    ]


def test_a_need_is_sent_and_where_it_stands_is_said(engine: Any, capsys: Any) -> None:  # noqa: F811
    fake = engine(server(asked("drafting")))
    words = ["ask", "the price", "of a book", "--site", "examplebooks.com"]
    assert cli.main(words, env(fake)) == 0
    assert sent(fake) == [("", {"need": "the price of a book", "site": "examplebooks.com"})]
    assert f"courier asked {ID}" in capsys.readouterr().out
    assert cli.main(["ask"], env(fake)) == 2
    assert cli.main(["asked"], env(fake)) == 0
    assert "drafting  the price of a book" in capsys.readouterr().out


def test_in_a_terminal_the_draft_is_shown_changed_approved_and_built(
    engine: Any, capsys: Any, monkeypatch: pytest.MonkeyPatch  # noqa: F811
) -> None:
    in_terminal(monkeypatch)
    question = asked("building", questions=[_waiting(id=ASKED)])
    done = asked("in_review", "A person reviews it.", first_results={"price": {"price": 12.5}})
    fake = engine(server(
        asked("drafting"), asked("waiting_for_approval", "Read it."), asked("drafting", "Again."),
        asked("waiting_for_approval", "Read it now."), asked("building"), question, question, done,
    ))  # fmt: skip
    choices = iter(["c", "y"])
    typed = answers({"What should": "only new books", "  The title": "Emma", "Answer": "123456"})
    monkeypatch.setattr(
        "builtins.input", lambda prompt="": next(choices) if prompt.startswith("Approve") else typed(prompt)
    )
    assert cli.main(["ask", "the price of a book"], env(fake)) == 0
    assert sent(fake) == [
        ("", {"need": "the price of a book"}),
        (f"/{ID}/revise", {"comment": "only new books"}),
        (f"/{ID}/approve", {"examples": {"price": {"title": "Emma"}}}),
    ]
    answered = [r for r in fake.requests if r["path"] == f"/v1/interventions/{ASKED}/response"]
    assert len(answered) == 1, "a question is asked once"
    text = capsys.readouterr().out
    assert "price gives: price, currency" in text
    assert "It uses: www.examplebooks.com" in text
    assert "\x1b" not in text
    assert '"price": 12.5' in text


def test_the_end_of_the_input_leaves_the_draft_for_later(
    engine: Any, capsys: Any, monkeypatch: pytest.MonkeyPatch  # noqa: F811
) -> None:
    in_terminal(monkeypatch)

    def ended(prompt: str = "") -> str:
        raise EOFError

    monkeypatch.setattr("builtins.input", ended)
    fake = engine(server(asked("waiting_for_approval")))
    assert cli.main(["asked", ID], env(fake)) == 0
    assert sent(fake) == []
    assert f"See it later with: courier asked {ID}" in capsys.readouterr().out


def test_a_draft_is_approved_without_a_terminal(engine: Any, capsys: Any) -> None:  # noqa: F811
    fake = engine(server(asked("waiting_for_approval"), asked("building")))
    words = ["asked", ID, "--approve", "title=Emma", "price.year=1815"]
    assert cli.main(words, env(fake)) == 0
    assert sent(fake) == [(f"/{ID}/approve", {"examples": {"price": {"title": "Emma", "year": 1815}}})]


@pytest.mark.parametrize(
    ("state", "words", "code"),
    [
        ("building", [ID, "--approve", "title=Emma"], 1),
        ("waiting_for_approval", [ID, "--approve", "author=x"], 2),
        ("waiting_for_approval", [ID, "--approve", "other.title=x"], 2),
        ("waiting_for_approval", [ID, "title=Emma"], 2),
        ("waiting_for_approval", [ID, "--approve", "--remove"], 2),
        ("waiting_for_approval", ["--remove"], 2),
        ("waiting_for_approval", ["zz"], 2),
        ("waiting_for_approval", [ID, "--change", " "], 2),
        ("waiting_for_approval", ["aaaaaaaa"], 1),
        ("not_possible", [ID], 1),
        ("failed", [ID], 1),
    ],
)
def test_what_makes_no_sense_or_cannot_be_done_is_said(
    engine: Any, capsys: Any, state: str, words: list[str], code: int  # noqa: F811
) -> None:
    fake = engine(server(asked(state, "The shop sells only by phone.")))
    assert cli.main(["asked", *words], env(fake)) == code
    assert sent(fake) == []
    if state in ("not_possible", "failed"):
        assert "only by phone" in capsys.readouterr().err


def test_changed_withdrawn_and_read_by_a_program(engine: Any, capsys: Any) -> None:  # noqa: F811
    fake = engine(server(asked("drafting")))
    assert cli.main(["asked", ID, "--change", "cheaper"], env(fake)) == 0
    assert sent(fake) == [(f"/{ID}/revise", {"comment": "cheaper"})]
    assert cli.main(["asked", ID[:8], "--remove"], env(fake)) == 0
    assert fake.requests[-1]["method"] == "DELETE"
    capsys.readouterr()
    assert cli.main(["asked", ID, "--json"], env(fake)) == 0
    assert json.loads(capsys.readouterr().out)["id"] == ID
