"""The command-line tool with files, deliveries and schedules (DAF Phase 15)."""

from __future__ import annotations

import hashlib
from pathlib import Path
from typing import Any

import pytest

from test_courier_cli import cli, engine, env, home  # noqa: F401

RUN = "0193a1b2-aaaa-7000-8000-000000000001"
FILE = "0193a1b2-ffff-7000-8000-000000000003"
PLAN = "0193a1b2-dddd-7000-8000-000000000004"
REPORT = b"item,total\npen,3\n"
DESK = {
    "task": "demo_desk",
    "title": "Demo Desk",
    "requests": [
        {
            "request": "report",
            "title": "Report",
            "cannot_be_undone": False,
            "inputs": {
                "required": ["orders"],
                "properties": {"orders": {"type": "string", "format": "file", "fileTypes": ["csv"]}},
            },
            "files": [{"file": "report_csv", "title": "The report", "type": "csv", "optional": False}],
            "deliver": ["folder", "email", "webhook"],
        },
        {"request": "order", "title": "Order", "cannot_be_undone": True, "inputs": {"properties": {}}},
    ],
}
SCHEDULE = {
    "id": PLAN, "task": "demo_desk", "request": "report", "deliver": ["email"], "cron": "0 8 * * 1",
    "timezone": "Asia/Kolkata", "next_run_at": "2026-12-21T02:30:00Z", "paused": None,
    "last_times": [{"at": "2026-12-14T02:30:00Z", "run_id": None, "note": "Missed: the system was not running."}],
}  # fmt: skip


def run_view(state: str = "done", **more: Any) -> dict[str, Any]:
    files = [{"id": FILE, "file": "report_csv", "name": "report.csv", "type": "csv", "size": len(REPORT),
              "sha256": hashlib.sha256(REPORT).hexdigest(), "generated": True, "deleted": False}]  # fmt: skip
    return {"id": RUN, "task": "demo_desk", "request": "report", "state": state, "ended": True,
            "message": "Done.", "result": {"total": 3}, "files": files, "deliveries": [], **more}  # fmt: skip


def server(run: dict[str, Any] | None = None) -> Any:
    def route(method: str, path: str, body: Any) -> Any:
        if path.startswith("/v1/tasks/demo-desk"):
            return 200, DESK, {}
        if path == "/v1/files?name=my+orders.csv" and method == "POST":
            return 201, {"id": FILE}, {}
        if path.startswith("/v1/files?"):
            return 422, {"error": {"message": "the file is not a csv file"}}, {}
        if path == f"/v1/files/{FILE}":
            return 200, REPORT, {}
        if path == "/v1/schedules":
            return (201, SCHEDULE, {}) if method == "POST" else (200, {"items": [SCHEDULE]}, {})
        if path.startswith(f"/v1/schedules/{PLAN}"):
            return (204, None, {}) if method == "DELETE" else (200, {**SCHEDULE, "paused": "You paused it."}, {})
        if path.startswith("/v1/recipients"):
            if method == "DELETE":
                return 204, None, {}
            answer = {"address": "b@x.com"} if method == "POST" else {"items": ["b@x.com"]}
            return 200, answer, {}
        return 201 if path.endswith("/runs") else 200, run or run_view(), {}

    return route


def sent(fake: Any, path: str) -> list[Any]:
    return [r["body"] for r in fake.requests if r["path"].startswith(path) and r["method"] == "POST"]


def test_a_file_is_uploaded_and_its_id_sent(engine: Any, home: Path, capsys: Any) -> None:  # noqa: F811
    (home / "my orders.csv").write_bytes(b"item\npen\n")
    fake = engine(server())
    words = ["run", "demo-desk", "report", "orders=my orders.csv", "--deliver", "folder", "--deliver", "email:b@x.com"]
    assert cli.main(words, env(fake)) == 0, capsys.readouterr().err
    assert sent(fake, "/v1/files") == [b"item\npen\n"]
    body = {"request": "report", "inputs": {"orders": FILE}, "deliver": ["folder", "email:b@x.com"]}
    assert sent(fake, "/v1/tasks/") == [body]


def test_a_file_that_is_not_there_or_not_taken_starts_nothing(engine: Any, home: Path, capsys: Any) -> None:  # noqa: F811
    fake = engine(server())
    (home / "big.csv").write_bytes(b"a" * (10 * 1024 * 1024 + 1))
    (home / "other.csv").write_bytes(b"\x00")
    for name, code, said in (("none.csv", 2, "there is no file"), (".", 2, "there is no file"),
                             ("big.csv", 2, "larger than 10 MB"), ("other.csv", 1, "not a csv file")):  # fmt: skip
        assert cli.main(["run", "demo-desk", "report", f"orders={name}"], env(fake)) == code
        assert said in capsys.readouterr().err
    assert sent(fake, "/v1/tasks/") == []


def test_what_a_task_takes_and_gives_is_explained(engine: Any, capsys: Any) -> None:  # noqa: F811
    assert cli.main(["tasks", "demo-desk"], env(engine(server()))) == 0
    text = capsys.readouterr().out
    assert "orders (a file: csv)" in text
    assert "gives back a csv file: The report" in text
    assert "can be delivered to: folder, email, webhook" in text


def test_the_files_of_a_run_are_saved_and_nothing_is_overwritten(engine: Any, home: Path, capsys: Any) -> None:  # noqa: F811
    fake = engine(server())
    assert cli.main(["result", RUN], env(fake)) == 0
    text = capsys.readouterr().out
    assert "report.csv, 17 bytes (made by the task itself" in text and "--save" in text
    assert cli.main(["result", RUN, "--save", "out"], env(fake)) == 0
    assert (home / "out" / "report.csv").read_bytes() == REPORT
    (home / "out" / "report.csv").write_text("mine")
    assert cli.main(["result", RUN, "--save", "out"], env(fake)) == 1
    assert (home / "out" / "report.csv").read_text() == "mine"


def test_a_name_never_leaves_the_folder_and_a_changed_file_is_not_saved(engine: Any, home: Path, capsys: Any) -> None:  # noqa: F811
    run = run_view()
    run["files"][0]["name"] = "../../.bashrc"
    assert cli.main(["result", RUN, "--save", "out"], env(engine(server(run)))) == 0
    (saved,) = (home / "out").iterdir()
    assert saved.parent == home / "out" and not (home / ".bashrc").exists()
    run["files"][0] |= {"name": "a.csv", "sha256": "0" * 64}
    assert cli.main(["result", RUN, "--save", "out"], env(engine(server(run)))) == 1
    assert not (home / "out" / "a.csv").exists()


def test_two_files_of_one_name_are_both_saved(engine: Any, home: Path) -> None:  # noqa: F811
    run = run_view()
    run["files"] = [dict(run["files"][0]) for _ in range(3)]
    assert cli.main(["result", RUN, "--save", "out"], env(engine(server(run)))) == 0
    assert sorted(p.name for p in (home / "out").iterdir()) == ["report-2.csv", "report-3.csv", "report.csv"]


def test_a_delivery_nobody_is_sure_of_is_decided_by_the_person(engine: Any, capsys: Any) -> None:  # noqa: F811
    run = run_view("undelivered", deliveries=[
        {"id": "d-1", "target": "email", "recipient": "b@x.com", "status": "uncertain"},
        {"id": "d-2", "target": "folder", "recipient": None, "status": "failed"},
        {"id": "d-3", "target": "webhook", "recipient": None, "status": "sent"}])  # fmt: skip
    fake = engine(server(run))
    assert cli.main(["result", RUN], env(fake)) == 0
    assert "courier delivery" in capsys.readouterr().out
    assert cli.main(["delivery", RUN, "send"], env(fake)) == 2
    assert "email:b@x.com, folder" in capsys.readouterr().err
    assert cli.main(["delivery", RUN, "arrived"], env(fake)) == 0
    assert cli.main(["delivery", RUN, "send", "folder"], env(fake)) == 0
    assert sent(fake, f"/v1/runs/{RUN}/deliveries/d-1") == [{"action": "arrived"}]
    assert sent(fake, f"/v1/runs/{RUN}/deliveries/d-2") == [{"action": "send"}]
    assert cli.main(["delivery", RUN, "send", "webhook"], env(fake)) == 1


def test_a_schedule_is_made_from_plain_words(engine: Any, home: Path, capsys: Any) -> None:  # noqa: F811
    (home / "my orders.csv").write_bytes(b"item\npen\n")
    fake = engine(server())
    words = ["schedule", "demo-desk", "report", "orders=my orders.csv", "--every", "Monday", "--at", "08:30",
             "--zone", "Asia/Kolkata", "--deliver", "email"]  # fmt: skip
    assert cli.main(words, env(fake)) == 0, capsys.readouterr().err
    (body,) = sent(fake, "/v1/schedules")
    assert (body["cron"], body["timezone"], body["deliver"]) == ("30 8 * * 1", "Asia/Kolkata", ["email"])
    assert (body["inputs"], body["confirm_repeats"]) == ({"orders": FILE}, False)
    text = capsys.readouterr().out
    assert "Missed: the system was not running." in text


@pytest.mark.parametrize(
    ("words", "code", "said"),
    [
        (["report", "--at", "08:00"], 2, "--every takes one of"),
        (["report", "--every", "day", "--at", "25:00"], 2, "--at takes a time"),
        (["report", "--every", "day", "--at", "8:00", "--cron", "0 8 * * *"], 2, "give --cron, or"),
        (["order", "--every", "day", "--at", "8:00", "--zone", "UTC"], 3, "every time; add --yes"),
    ],
)
def test_a_schedule_that_makes_no_sense_is_not_sent(
    engine: Any, capsys: Any, words: list[str], code: int, said: str  # noqa: F811
) -> None:
    fake = engine(server())
    assert cli.main(["schedule", "demo-desk", *words], env(fake)) == code
    assert said in capsys.readouterr().err
    assert sent(fake, "/v1/schedules") == []


def test_schedules_are_listed_paused_and_removed(engine: Any, capsys: Any) -> None:  # noqa: F811
    fake = engine(server())
    assert cli.main(["schedules"], env(fake)) == 0
    assert f"{PLAN}  demo_desk report  -> email" in capsys.readouterr().out
    assert cli.main(["schedules", PLAN[:13], "--pause"], env(fake)) == 0
    assert "paused: You paused it." in capsys.readouterr().out
    assert cli.main(["schedules", PLAN, "--remove"], env(fake)) == 0
    assert fake.requests[-1]["method"] == "DELETE"
    assert cli.main(["schedules", "abcdef"], env(fake)) == 1
    assert cli.main(["schedules", "--pause"], env(fake)) == 2


def test_recipients(engine: Any, capsys: Any) -> None:  # noqa: F811
    fake = engine(server())
    assert cli.main(["recipients"], env(fake)) == 0
    assert "b@x.com" in capsys.readouterr().out
    assert cli.main(["recipients", "add", "b@x.com"], env(fake)) == 0
    assert cli.main(["recipients", "remove", "b@x.com"], env(fake)) == 0
    assert fake.requests[-1]["path"] == "/v1/recipients/b%40x.com"


def test_this_machines_zone(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("TZ", ":America/Argentina/Buenos_Aires")
    assert cli.local_zone() == "America/Argentina/Buenos_Aires"
