"""Files of a run (DAF Phase 15): what a task adapter reads, what it gives back, and when."""

from __future__ import annotations

import json
from typing import Any, ClassVar

import httpx
import pytest

from courier_adapter_sdk import (
    JobContext,
    NotPossible,
    TaskAdapter,
    TaskFile,
    TaskRequest,
    csv_file,
    otp_required,
)
from courier_adapter_sdk import context as context_module
from courier_adapter_sdk.credentials import (
    CredentialDenied,
    CredentialServiceUnavailable,
    HttpCredentialResolver,
    file_name,
)

from .test_task_adapter import Person, run_message, work

ORDERS = b"\xef\xbb\xbfitem,quantity,price\r\npen,2,1.50\r\ncup,1,4\r\npen,1,1.50\r\n"


class Files(Person):
    """The Engine's side of a run's files."""

    def __init__(self, data: bytes = ORDERS, refuse: str | None = None, down: int = 0) -> None:
        super().__init__("123456")
        self.data, self.refuse, self.down = data, refuse, down
        self.given: list[tuple[str, str, bytes, bool]] = []

    async def read_file(self, job_id: str, attempt: int, file: str) -> tuple[str, bytes]:
        assert file == "file-1"
        return "orders.csv", self.data

    async def give_file(
        self,
        job_id: str,
        attempt: int,
        execution_id: str,
        artifact: str,
        name: str,
        data: bytes,
        generated: bool,
    ) -> str | None:
        if self.down:
            self.down -= 1
            raise CredentialServiceUnavailable("away")
        self.given.append((artifact, name, data, generated))
        return self.refuse


INPUTS = {"orders": "file-1", "week_ending": "2026-12-13"}


@pytest.fixture(autouse=True)
def no_waiting(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(context_module, "HAND_OVER_WAITS_S", (0.0, 0.0, 0.0))


async def test_the_demo_desk_makes_a_report_from_a_file_of_orders() -> None:
    engine = Files()
    publisher, delivery = await work(run_message("report", INPUTS), person=engine)
    payload = publisher.results[0]["payload"]
    assert (payload["outcome"], payload["result"]) == ("SUCCESS", {"lines": 3, "total": 8.5})
    assert engine.given == [
        (
            "report_csv",
            "orders-2026-12-13.csv",
            b"week_ending,item,quantity,total\n2026-12-13,cup,1,4.00\n2026-12-13,pen,3,4.50\n",
            False,
        )
    ]
    assert delivery.acked


async def test_with_nothing_to_report_it_says_that_it_made_the_page_itself() -> None:
    engine = Files(b"item,quantity,price\n")
    await work(run_message("report", INPUTS), person=engine)
    assert engine.given[0][3] is True


@pytest.mark.parametrize(
    "data",
    [
        b"item,quantity,price\npen,many,1\n",
        b"a,b\n1,2\n",
        b"\xff\xfe\x00",
        b"item,quantity,price\npen,1,NaN\n",
        b"item,quantity,price\npen,1\n",
    ],
)
async def test_a_file_it_cannot_use_is_said_without_quoting_it(data: bytes) -> None:
    engine = Files(data)
    publisher, _ = await work(run_message("report", INPUTS), person=engine)
    error = publisher.results[0]["payload"]["error"]
    assert error["class"] == "NOT_POSSIBLE"
    assert "many" not in error["message"]
    assert engine.given == []


async def test_a_file_the_engine_refuses_fails_the_run_with_its_reason() -> None:
    publisher, _ = await work(run_message("report", INPUTS), person=Files(refuse="it has no column total"))
    error = publisher.results[0]["payload"]["error"]
    assert error["class"] == "SCHEMA_DRIFT"
    assert "it has no column total" in error["message"]


async def test_an_engine_that_is_away_for_a_moment_costs_no_run() -> None:
    engine = Files(down=3)
    publisher, _ = await work(run_message("report", INPUTS), person=engine)
    assert publisher.results[0]["payload"]["outcome"] == "SUCCESS"
    assert len(engine.given) == 1
    publisher, _ = await work(run_message("report", INPUTS), person=Files(down=4))
    assert publisher.results[0]["payload"]["outcome"] == "FAILURE"


class Asks(TaskAdapter):
    key: ClassVar[str] = "demo_desk"
    version: ClassVar[str] = "1.0.0"
    early: ClassVar[bool] = False

    async def run(self, request: TaskRequest, ctx: JobContext) -> Any:
        if self.early:
            ctx.give_file("report_csv", "r.csv", b"a")
        raise otp_required("Code?", session={"n": 1})

    async def run_resumed(self, request: TaskRequest, ctx: JobContext, session: Any, response: Any) -> Any:
        ctx.give_file("report_csv", "r.csv", b"a")
        return {"ok": True}


async def test_a_file_given_before_a_question_is_a_fault_of_the_adapter() -> None:
    class Early(Asks):
        early = True

    engine = Files()
    publisher, _ = await work(run_message("report", INPUTS), adapter=Early(), person=engine)
    assert publisher.results[0]["payload"]["error"]["class"] == "SCHEMA_DRIFT"
    assert engine.given == []


async def test_a_file_is_bytes() -> None:
    class Text(Asks):
        async def run(self, request: TaskRequest, ctx: JobContext) -> Any:
            ctx.give_file("report_csv", "r.csv", "text")  # type: ignore[arg-type]

    publisher, _ = await work(run_message("report", INPUTS), adapter=Text(), person=Files())
    assert publisher.results[0]["payload"]["error"]["class"] == "SCHEMA_DRIFT"


def test_rows_of_a_csv_file() -> None:
    assert TaskFile("a.csv", 'name;città\nx;"a;b"\ny\n'.encode()).rows() == [
        {"name": "x", "città": "a;b"},
        {"name": "y", "città": ""},
    ]
    with pytest.raises(NotPossible):
        TaskFile("a.csv", b"\xff\xff").rows()
    assert csv_file(["a", "b"], [["1,5", 'say "x"']]) == b'a,b\n"1,5","say ""x"""\n'


async def test_what_the_worker_asks_the_engine() -> None:
    seen: list[httpx.Request] = []
    answers = [
        httpx.Response(200, content=b"a,b", headers={"Content-Disposition":
                       "attachment; filename=\"Gr__e.csv\"; filename*=UTF-8''Gr%C3%B6%C3%9Fe%2F1.csv"}),
        httpx.Response(403), httpx.Response(204),
        httpx.Response(422, json={"error": {"message": "file: no column total"}}),
        httpx.Response(422), httpx.Response(403), httpx.Response(503),
    ]  # fmt: skip

    def handler(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return answers.pop(0)

    engine = HttpCredentialResolver("http://e.internal", "t" * 40, transport=httpx.MockTransport(handler))
    assert await engine.read_file("j", 1, "f") == ("Größe_1.csv", b"a,b")
    assert json.loads(seen[0].content) == {"job_id": "j", "attempt": 1, "file": "f"}
    with pytest.raises(CredentialDenied):
        await engine.read_file("j", 1, "f")

    async def give() -> str | None:
        return await engine.give_file("j", 1, "e", "report_csv", "r&d.csv", b"data", True)

    assert await give() is None
    assert dict(seen[2].url.params) == {
        "job_id": "j", "attempt": "1", "execution_id": "e", "artifact": "report_csv", "name": "r&d.csv",
        "generated": "true",
    }  # fmt: skip
    assert seen[2].content == b"data"
    assert await give() == "file: no column total"
    assert "not the one" in str(await give())
    with pytest.raises(CredentialDenied):
        await give()
    with pytest.raises(CredentialServiceUnavailable):
        await give()


def test_a_name_is_never_a_path() -> None:
    assert file_name("attachment; filename*=UTF-8''..%2F..%2Fx") == ".._.._x"
    assert file_name("attachment") == "file"
