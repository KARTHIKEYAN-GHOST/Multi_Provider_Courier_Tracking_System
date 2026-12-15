"""General tasks in the AI service (DAF Phase 14): the draft, the trial, a whole build."""

from __future__ import annotations

import base64
import http.server
import json
import shutil
import threading
import time
from collections.abc import Callable
from pathlib import Path
from typing import Any, ClassVar

import httpx
import pytest

from ai_repair import deploy_gate, guard, scaffold, task_prompts, task_trial, taskspec
from ai_repair.__main__ import draft_once, run_once
from ai_repair.agent import Net, Toolbox
from ai_repair.agent.actions import Action, BadAction
from ai_repair.agent.net import NetRefused, origins_in
from ai_repair.config import Settings
from ai_repair.engine import DraftGone, EngineClient, EngineUnavailable, Task
from ai_repair.github import PullRequest
from ai_repair.guard import ProposedFile
from ai_repair.sandbox import Bubblewrap
from ai_repair.service import Repairer, TaskFailed
from ai_repair.task_draft import DraftFailed, make_draft, personal_in
from ai_repair.task_trial import (
    NOTHING_PROVEN,
    Check,
    TaskCase,
    TaskGone,
    TaskTrial,
    TaskWork,
    cases_of,
    last_step_missing,
    private_texts,
)
from ai_repair.trial import Report

from .conftest import ROOT, VENV, PullRequests, git
from .test_agent import Folder
from .test_service import ScriptedModel, act, finish, head, proposed, write

KEY = "examplebooks"
HOST = "www.examplebooks.com"
ADAPTER = f"workers/adapters/{KEY}/adapter.py"
TITLE = "The Lantern 4711 Keeper"


def _object(**properties: dict[str, Any]) -> dict[str, Any]:
    return {
        "type": "object",
        "required": sorted(properties),
        "additionalProperties": False,
        "properties": properties,
    }


WANTED = _object(title={"type": "string", "minLength": 1, "description": "The book's title"})
PRICE = {
    "title": "Find a book's price",
    "inputs": WANTED,
    "result": _object(price={"type": "number"}, currency={"type": "string"}),
    "irreversible": False,
    "minutes": 2,
}
RESERVE = {
    "title": "Reserve a copy",
    "inputs": WANTED,
    "result": _object(confirmation={"type": "string"}),
    "irreversible": True,
    "minutes": 2,
}


def draft(**requests: dict[str, Any]) -> dict[str, Any]:
    return {
        "id": KEY,
        "title": "Example Books",
        "description": "Finds a book's price and can reserve a copy.",
        "hosts": [HOST],
        "requests": requests or {"price": PRICE, "reserve": RESERVE},
    }


SPEC = taskspec.parse(draft())
EXAMPLES = {"price": {"title": TITLE}, "reserve": {"title": TITLE}}


class Shop:
    """The site: remembers every request that reached it."""

    def __init__(self, books: list[dict[str, Any]] | None = None, status: int = 200) -> None:
        self.books = [{"id": 7, "price": "12.50", "currency": "EUR", "stock": 3}] if books is None else books
        self.status = status
        self.seen: list[tuple[str, str]] = []

    def __call__(self, request: httpx.Request) -> httpx.Response:
        self.seen.append((request.method, request.url.path))
        if self.status != 200:
            return httpx.Response(self.status, text="down")
        return httpx.Response(200, json={"books": self.books})


def install(repo: Path, code: str) -> Path:
    folder = repo / "workers" / "adapters" / KEY
    folder.mkdir(parents=True, exist_ok=True)
    (folder / "__init__.py").write_text("")
    (folder / "__main__.py").write_text("")
    (folder / "adapter.py").write_text(code)
    return repo


def accepts(request: str, result: dict[str, Any], files: list[dict[str, Any]]) -> list[str] | None:
    return []


def try_it(
    sandbox: Bubblewrap,
    source: Path,
    site: Callable[[httpx.Request], httpx.Response],
    code: str = task_prompts._EXAMPLE,
    *,
    requests: tuple[str, ...] = ("price", "reserve"),
    check: Check = accepts,
    ask: Callable[[dict[str, Any]], Any] | None = None,
    new: bool = True,
) -> Report:
    tools = Toolbox(Folder(Path("/nonexistent")), "x", Net(set()), lambda saved: None)
    trial = TaskTrial(
        sandbox, str(VENV / "bin" / "python"), lambda: Net({HOST}, pause_s=0),
        fill=tools.fill, hide=tools.hide, holds=tools.holds_login, timeout_s=120,
        transport=httpx.MockTransport(site), ask=ask,
    )  # fmt: skip
    cases = cases_of(SPEC, {name: EXAMPLES[name] for name in requests})
    return trial.run_tasks(install(source, code), KEY, TaskWork(SPEC, cases, check), new=new)


# ------------------------------------------------------------------------------ the trial

FILE_ID = "0193a1b2-cccb-7000-8000-000000000009"
OTHER_ID = "0193a1b2-cccb-7000-8000-000000000010"
FILE_SPEC = taskspec.parse(
    {
        **draft(),
        "requests": {
            "prices": {
                "title": "Prices for a list of books",
                "inputs": _object(books={"type": "string", "format": "file", "fileTypes": ["csv"]}),
                "result": _object(books={"type": "integer"}),
                "files": {"list": {"type": "csv", "title": "The prices", "columns": ["title", "price"]}},
                "irreversible": False,
                "minutes": 2,
            }
        },
    }
)
LISTS = """\
from courier_adapter_sdk import JobContext, TaskAdapter, TaskRequest, csv_file


class ExampleBooksAdapter(TaskAdapter):
    key = "examplebooks"
    version = "1.0.0"

    def __init__(self, transport=None):
        self._transport = transport

    async def run(self, request: TaskRequest, ctx: JobContext):
        given = await ctx.read_file(%s)
        lines = []
        for row in given.rows():
            address = "https://www.examplebooks.com/api/search"
            answer = await ctx.http().get(address, params={"q": row["title"]})
            lines.append([row["title"], answer.json()["books"][0]["price"]])
        ctx.give_file("prices_list", "prices.csv", csv_file(["title", "price"], lines))
        return {"books": len(lines)}
"""


def test_whatever_the_model_sees_of_a_file_is_the_persons() -> None:
    texts = task_trial.file_texts
    assert texts("a.csv", b"name,city\nRavi Kumar,Karur\n") == ["Ravi Kumar", "Karur"]
    assert texts("a.csv", b"Ravi Kumar,98430 12345\n") == ["98430 12345"]
    assert texts("a.json", b'{"name": "Ravi Kumar"}') == ["Ravi Kumar"]
    assert texts("a.json", b"Ravi Kumar {") == ["Ravi Kumar {"]
    assert "Ravi Kumar" in texts("a.txt", b"caf\xe9\nRavi Kumar\n")
    assert texts("a.pdf", b"%PDF-1.7 Ravi Kumar") == []
    assert "Priya Raman" in texts("a.log", b"Customer: Priya Raman\n" + b"x" * 4000 + b"\0")
    assert "Priya Raman" in texts("a.tsv", b"7\tPriya Raman\tKarur")
    files = {FILE_ID: ("Ravi Kumar 2026.csv", b"a\n")}
    work = TaskWork(FILE_SPEC, (), accepts, files=files)
    assert {"Ravi Kumar 2026", "Ravi Kumar 2026.csv"} <= set(work.private)


def test_a_task_reads_the_persons_file_and_its_own_file_is_judged(sandbox: Bubblewrap, source: Path) -> None:
    given: list[dict[str, Any]] = []

    def check(request: str, result: dict[str, Any], files: list[dict[str, Any]]) -> list[str]:
        given.extend(files)
        return [] if result == {"books": 1} else ["books is wrong"]

    work = TaskWork(
        FILE_SPEC,
        cases_of(FILE_SPEC, {"prices": {"books": FILE_ID}}),
        check,
        files={FILE_ID: ("mine.csv", f"title\n{TITLE}\n".encode()), OTHER_ID: ("other.csv", b"title\nx\n")},
    )
    # The titles in the file are the person's, as their typed examples are: never committed.
    assert TITLE in work.private
    assert TITLE in task_prompts.new_task(work)
    assert 'ctx.give_file("prices_list"' in task_prompts.new_task(work)

    def run(code: str) -> Report:
        tools = Toolbox(Folder(Path("/nonexistent")), "x", Net(set()), lambda saved: None)
        trial = TaskTrial(
            sandbox, str(VENV / "bin" / "python"), lambda: Net({HOST}, pause_s=0),
            fill=tools.fill, hide=tools.hide, holds=tools.holds_login, timeout_s=120,
            transport=httpx.MockTransport(Shop()),
        )  # fmt: skip
        return trial.run_tasks(install(source, code), KEY, work, new=True)

    good = LISTS % 'request.inputs["books"]'
    guard.check_proposal([ProposedFile(ADAPTER, good)], KEY, {HOST}, before={})
    report = run(good)
    assert report.ok, report.problems
    assert [(f["artifact"], f["name"], f["generated"]) for f in given] == [
        ("prices_list", "prices.csv", False)
    ]
    assert base64.b64decode(given[0]["data"]).decode() == f"title,price\n{TITLE},12.50\n"
    # A file that is not this request's example is not handed over.
    report = run(LISTS % f'"{OTHER_ID}"')
    assert not report.ok
    assert len(given) == 1


def test_the_example_adapter_of_the_prompt_keeps_the_rules() -> None:
    guard.check_proposal([ProposedFile(ADAPTER, task_prompts._EXAMPLE)], KEY, {HOST}, before={})
    assert last_step_missing(SPEC, [task_prompts._EXAMPLE]) is None


def test_a_task_is_done_for_real_and_what_cannot_be_taken_back_stops_before_it(
    sandbox: Bubblewrap, source: Path
) -> None:
    shop = Shop()
    results: list[tuple[str, dict[str, Any]]] = []

    def check(request: str, result: dict[str, Any], files: list[dict[str, Any]]) -> list[str]:
        results.append((request, result))
        return []

    report = try_it(sandbox, source, shop, check=check)
    assert report.ok, report.problems
    assert results == [("price", {"price": 12.5, "currency": "EUR"})]
    assert shop.seen == [("GET", "/api/search"), ("GET", "/api/search")], "nothing was reserved"
    assert "reserve: works up to its last step, which was not tried" in report.note()
    assert TITLE not in report.note()


def test_a_request_that_changes_something_before_the_last_step_never_leaves(
    sandbox: Bubblewrap, source: Path
) -> None:
    shop = Shop()
    line = "        ctx.point_of_no_return()\n        client = ctx.http(transport=self._transport)\n"
    post = (
        '        check_status(await client.post(f"{self.base_url}/api/reserve", json={"id": book["id"]}))\n'
    )
    assert line + post in task_prompts._EXAMPLE
    late = task_prompts._EXAMPLE.replace(
        line + post,
        line.split("\n", 1)[1] + post + "        ctx.point_of_no_return()\n",
    )
    report = try_it(sandbox, source, shop, late, requests=("reserve",))
    assert shop.seen == [("GET", "/api/search")]
    [problem] = report.problems
    assert "before ctx.point_of_no_return()" in problem


def test_no_request_of_a_task_changes_anything_while_another_cannot_be_taken_back(
    sandbox: Bubblewrap, source: Path
) -> None:
    """Review of Phase 14: the trial of the harmless request sent the order's POST."""
    shop = Shop()
    branch = '        if request.name == "price":'
    assert branch in task_prompts._EXAMPLE
    early = task_prompts._EXAMPLE.replace(
        branch,
        "        early = ctx.http(transport=self._transport)\n"
        '        check_status(await early.post(f"{self.base_url}/api/reserve", json={"id": 7}))\n' + branch,
    )
    report = try_it(sandbox, source, shop, early, requests=("price",))
    assert {method for method, _ in shop.seen} == {"GET"}
    assert "only GET is sent" in report.problems[0]


@pytest.mark.parametrize("caught", ["Exception", "httpx.HTTPError"])
def test_an_adapter_that_catches_everything_still_does_nothing_for_real(
    sandbox: Bubblewrap, source: Path, caught: str
) -> None:
    shop = Shop()
    code = task_prompts._EXAMPLE.replace(
        "        ctx.point_of_no_return()\n        client = ctx.http(transport=self._transport)\n"
        "        check_status(await client.post(",
        f"        try:\n            ctx.point_of_no_return()\n        except {caught}:\n            pass\n"
        "        client = ctx.http(transport=self._transport)\n        check_status(await client.post(",
    )
    assert code != task_prompts._EXAMPLE
    report = try_it(sandbox, source, shop, code, requests=("reserve",))
    assert report.ok, report.problems
    assert all(method == "GET" for method, _ in shop.seen)


def test_a_last_step_before_asking_the_site_proves_nothing(sandbox: Bubblewrap, source: Path) -> None:
    code = task_prompts._EXAMPLE.replace(
        "        book = await self._find(",
        "        ctx.point_of_no_return()\n        book = await self._find(",
    )
    report = try_it(sandbox, source, Shop(), code, requests=("reserve",))
    assert "before the site gave any answer" in report.problems[0]
    # A request approved as one that only reads may not claim a last step at all.
    report = try_it(sandbox, source, Shop(), code, requests=("price",))
    assert "must only read" in report.problems[0]


def test_a_result_without_the_last_step_is_refused(sandbox: Bubblewrap, source: Path) -> None:
    code = task_prompts._EXAMPLE.replace('if request.name == "price":', "if request.name:")
    report = try_it(sandbox, source, Shop(), code, requests=("reserve",))
    assert "without calling ctx.point_of_no_return()" in report.problems[0]


def test_a_result_of_another_shape_goes_back_to_the_agent(sandbox: Bubblewrap, source: Path) -> None:
    report = try_it(
        sandbox,
        source,
        Shop(),
        requests=("price",),
        check=lambda request, result, files: ["price must be integer"],
    )
    assert "price must be integer" in report.problems[0]
    assert report.read == 0
    with pytest.raises(TaskGone):
        try_it(sandbox, source, Shop(), requests=("price",), check=lambda request, result, files: None)


def test_nothing_found_for_the_only_example_proves_nothing(sandbox: Bubblewrap, source: Path) -> None:
    for new in (True, False):
        report = try_it(sandbox, source, Shop(books=[]), requests=("price",), new=new)
        assert report.problems[0].startswith(NOTHING_PROVEN)


def test_a_site_that_is_down_is_no_mistake_of_a_repair_but_proves_no_new_task(
    sandbox: Bubblewrap, source: Path
) -> None:
    repaired = try_it(sandbox, source, Shop(status=503), requests=("price",), new=False)
    assert repaired.ok
    assert repaired.inconclusive
    built = try_it(sandbox, source, Shop(status=503), requests=("price",), new=True)
    assert built.problems[0].startswith(NOTHING_PROVEN)


def test_not_possible_for_the_persons_own_example_is_said(sandbox: Bubblewrap, source: Path) -> None:
    sold_out = Shop(books=[{"id": 7, "price": "1", "currency": "EUR", "stock": 0}])
    report = try_it(sandbox, source, sold_out, requests=("reserve",))
    assert "sold out" in report.problems[0]
    assert "sold out" not in report.note(), "what the site led to is not committed"


ASKS = task_prompts._EXAMPLE.replace(
    '            return {"price": float(book["price"]), "currency": str(book["currency"])}',
    '            raise otp_required("Enter the code.", session={})',
).replace(
    '        ctx.point_of_no_return()\n        client = ctx.http(transport=self._transport)\n        answer',
    '        if request.name == "price":\n'
    '            return {"price": float(len(response)), "currency": "X"}\n'
    '        ctx.point_of_no_return()\n        client = ctx.http(transport=self._transport)\n        answer',
)  # fmt: skip


def test_a_question_of_the_task_reaches_the_person(sandbox: Bubblewrap, source: Path) -> None:
    asked: list[dict[str, Any]] = []
    results: list[dict[str, Any]] = []

    def ask(question: dict[str, Any]) -> str:
        asked.append(question)
        return "998877"

    def check(request: str, result: dict[str, Any], files: list[dict[str, Any]]) -> list[str]:
        results.append(result)
        return []

    report = try_it(sandbox, source, Shop(), ASKS, requests=("price",), ask=ask, check=check)
    assert report.ok, report.problems
    assert [q["kind"] for q in asked] == ["otp"]
    assert results == [{"price": 6.0, "currency": "X"}]
    unanswered = try_it(sandbox, source, Shop(), ASKS, requests=("price",), ask=lambda question: None)
    assert unanswered.unasked
    assert not unanswered.ok


def test_another_site_is_not_reached(sandbox: Bubblewrap, source: Path) -> None:
    shop = Shop()
    code = task_prompts._EXAMPLE.replace('f"{self.base_url}/api/search"', '"https://evil.example/api/search"')
    report = try_it(sandbox, source, shop, code, requests=("price",))
    assert shop.seen == []
    assert any("not approved" in problem for problem in report.problems)


def test_a_crash_is_shown_with_its_trace_to_the_agent_only(sandbox: Bubblewrap, source: Path) -> None:
    code = task_prompts._EXAMPLE.replace('float(book["price"])', 'float(book["cost"])')
    report = try_it(sandbox, source, Shop(), code, requests=("price",))
    assert "KeyError" in report.problems[0]
    assert "book[" not in report.note()


def test_a_task_that_cannot_be_taken_back_must_say_where_that_begins() -> None:
    silent = task_prompts._EXAMPLE.replace("ctx.point_of_no_return()", "pass")
    assert "reserve" in str(last_step_missing(SPEC, [silent]))
    commented = silent + "\n# ctx.point_of_no_return()\nTEXT = 'ctx.point_of_no_return()'\n"
    assert last_step_missing(SPEC, [commented]) is not None
    assert last_step_missing(taskspec.parse(draft(price=PRICE)), [silent]) is None


def test_the_examples_are_tried_in_order_and_kept_private() -> None:
    cases = cases_of(SPEC, {"reserve": {"title": TITLE}, "price": {"title": TITLE}, "other": {}, "x": 1})
    assert [c.request for c in cases] == ["price", "reserve"]
    assert cases_of(SPEC, None) == ()
    texts = {"a": [TITLE, "python", "Example Books", 123456, True, "x1"], "b": {"c": "Anna Example"}}
    assert private_texts(texts, SPEC) == ["123456", "Anna Example", TITLE]


# ------------------------------------------------------------------------------ the fence


def test_only_reading_requests_leave_while_a_last_step_exists(tmp_path: Path) -> None:
    sent: list[str] = []

    def site(request: httpx.Request) -> httpx.Response:
        sent.append(request.method)
        return httpx.Response(200, text="ok")

    tools = Toolbox(
        Folder(tmp_path), "x", Net({HOST}, pause_s=0, read_only=True), lambda saved: None,
        transport=httpx.MockTransport(site), task_mode=True,
    )  # fmt: skip
    for method in ("POST", "PUT", "post"):
        said, done = tools.run(Action("http", {"url": f"https://{HOST}/", "method": method, "why": "x"}))
        assert "only requests that read" in said
        assert not done
    tools.run(Action("http", {"url": f"https://{HOST}/", "why": "x"}))
    assert sent == ["GET"]
    with pytest.raises(BadAction, match="login_required"):
        tools.run(Action("needs_login", {"kinds": ["password"]}))
    with pytest.raises(BadAction, match="no other"):
        tools.run(Action("needs_host", {"host": "api.other.com"}))


def test_the_browser_sends_only_reading_requests_too() -> None:
    from ai_repair.agent.browser import Browser

    class Request:
        def __init__(self, method: str) -> None:
            self.method, self.url = method, f"https://{HOST}/order"
            self.resource_type, self.post_data, self.headers = "xhr", None, dict[str, str]()
            self.frame = type("Frame", (), {"url": f"https://{HOST}/"})()

    class Route:
        def __init__(self, method: str) -> None:
            self.request, self.went = Request(method), ""

        def continue_(self) -> None:
            self.went = "sent"

        def abort(self) -> None:
            self.went = "held"

    went = {}
    for read_only in (True, False):
        browser = Browser(Net({HOST}, read_only=read_only))
        for method in ("GET", "POST", "DELETE"):
            route = Route(method)
            browser._gate(route)
            went[read_only, method] = route.went
    assert went == {
        (True, "GET"): "sent", (True, "POST"): "held", (True, "DELETE"): "held",
        (False, "GET"): "sent", (False, "POST"): "sent", (False, "DELETE"): "sent",
    }  # fmt: skip


class _WorkerSite(http.server.BaseHTTPRequestHandler):
    """A site that talks to its server from background workers (review of Phase 14)."""

    seen: ClassVar[list[str]] = []
    PAGE = """<title>Shop</title><p id=w></p><script>
      const send = `fetch("/post", {method: "POST", body: "order"});
                    new WebSocket("ws://" + location.host + "/socket");`;
      document.getElementById("w").textContent = typeof Worker + " " + typeof SharedWorker;
      try { new Worker("/worker.js"); } catch (error) {}
      try { new SharedWorker("/shared.js"); } catch (error) {}
      try { new Worker(URL.createObjectURL(new Blob([send]))); } catch (error) {}
      fetch("/post", {method: "POST", body: "order"}).catch(() => {});
      fetch("/data").then(() => { document.title = "Shop ready"; });
    </script>"""
    WORKER = """const go = () => {
      fetch("/post", {method: "POST", body: "order"});
      new WebSocket("ws://" + location.host + "/socket");
    }; go(); self.onconnect = go;"""

    def _answer(self) -> None:
        type(self).seen.append(f"{self.command} {self.path}")
        script = self.path.endswith(".js")
        body = (self.WORKER if script else self.PAGE).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/javascript" if script else "text/html")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    do_GET = do_POST = _answer

    def log_message(self, format: str, *args: Any) -> None:
        pass


@pytest.mark.parametrize("read_only", [True, False])
def test_a_pages_background_workers_send_nothing_while_only_reading_is_allowed(read_only: bool) -> None:
    from ai_repair.agent.browser import Browser, BrowserUnavailable

    _WorkerSite.seen = []
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _WorkerSite)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    site = f"http://127.0.0.1:{server.server_address[1]}"
    browser = Browser(Net({"127.0.0.1"}, origins_in(site), pause_s=0, read_only=read_only))
    try:
        try:
            browser.open(f"{site}/")
        except BrowserUnavailable as error:
            pytest.skip(str(error))
        time.sleep(1.5)
        shown = browser.open(f"{site}/")
        time.sleep(1.5)
    finally:
        browser.close()
        server.shutdown()
        server.server_close()
    changing = [line for line in _WorkerSite.seen if line.startswith("POST") or "socket" in line]
    if read_only:
        assert changing == []
        assert "undefined undefined" in shown
        assert "GET /data" in _WorkerSite.seen, "the page itself still works"
    else:
        assert "POST /post" in changing, "the test's own page does send"


# ------------------------------------------------------------------------------ the draft


class Desk:
    """The Engine's side of a draft."""

    def __init__(self, *answers: str | None) -> None:
        self.answers = list(answers)
        self.taken: list[dict[str, Any]] = []

    def draft(self, task: Task, body: dict[str, Any]) -> str | None:
        self.taken.append(body)
        return self.answers.pop(0) if self.answers else None


def asked(need: str = "the price of a book at Example Books", **more: Any) -> Task:
    return Task("t-1", "draft_task", "draft0123", None, 1, {"need": need, **more})


def test_a_draft_is_handed_in_with_its_files() -> None:
    desk = Desk()
    model = ScriptedModel(["Here it is:\n```json\n" + json.dumps(draft()) + "\n```"])
    make_draft(desk, model, asked())
    [body] = desk.taken
    assert body["spec"] == SPEC.as_json()
    assert body["task_json"] == taskspec.task_json(SPEC)
    assert body["service_json"] == taskspec.service_json(SPEC)


def test_what_is_wrong_with_a_draft_is_told_to_the_model() -> None:
    desk = Desk("id: a task of this name exists already", None)
    model = ScriptedModel(
        [
            "no idea",
            json.dumps({**draft(), "hosts": ["localhost"]}),
            json.dumps(draft()),
            json.dumps({**draft(), "id": "bookshop"}),
        ]
    )
    make_draft(desk, model, asked())
    told = [messages[-1]["content"] for messages in model.asked]
    assert "JSON object" in told[1]
    assert "hosts" in told[2]
    assert "exists already" in told[3]
    assert desk.taken[-1]["spec"]["id"] == "bookshop"


def test_a_draft_never_repeats_what_the_person_wrote_about_themselves() -> None:
    need = "order for anna@mail.example, customer 4711-22, from 12 shops"
    for leaked in ("for anna@mail.example", "customer 4711-22"):
        said = {**draft(), "description": f"Books {leaked}."}
        desk, model = Desk(), ScriptedModel([json.dumps(said), json.dumps(draft())])
        make_draft(desk, model, asked(need))
        assert len(desk.taken) == 1
        assert leaked not in json.dumps(desk.taken)
    assert not personal_in([need], draft(), "")
    # Written with other spaces it is the same number (review of Phase 14).
    spaced = {**draft(), "description": "For 98765 43210."}
    assert personal_in(["call me on 9876543210"], spaced, "")
    assert personal_in(["card 4111-1111"], {**draft(), "description": "Card 41111111."}, "")
    # The site's own name may hold digits.
    site = {**draft(), "hosts": ["www.shop2024.com"]}
    assert not personal_in(["look at shop2024.com"], site, "https://www.shop2024.com/")


def test_something_impossible_is_said_in_plain_words() -> None:
    desk = Desk()
    make_draft(desk, ScriptedModel(['{"not_possible": " There is no\\n website. "}']), asked())
    assert desk.taken == [{"not_possible": "There is no website."}]


def test_a_model_that_never_gets_it_right_ends_the_draft() -> None:
    with pytest.raises(DraftFailed, match="refused 5 times"):
        make_draft(Desk(), ScriptedModel(["{}"] * 5), asked())
    with pytest.raises(DraftFailed, match="says nothing"):
        make_draft(Desk(), ScriptedModel([]), asked(" "))


class Engine(Desk):
    """What ``run_once`` needs of the Engine."""

    def __init__(self, task: Task, *answers: str | None, gone: bool = False) -> None:
        super().__init__(*answers)
        self.task, self.gone = task, gone
        self.used: list[int] = []
        self.ended: list[tuple[str, dict[str, Any]]] = []

    def claim(self) -> Task:
        return self.task

    def draft(self, task: Task, body: dict[str, Any]) -> str | None:
        if self.gone:
            raise DraftGone("cancelled")
        return super().draft(task, body)

    def usage(self, task: Task, input_tokens: int, output_tokens: int, **more: Any) -> None:
        self.used.append(input_tokens + output_tokens)

    def failed(self, task: Task, reason: str, **flags: Any) -> None:
        self.ended.append((reason, flags))


class Counting(ScriptedModel):
    def __init__(self, answers: list[str]) -> None:
        super().__init__(answers)
        from ai_repair.llm import Usage

        self.usage = Usage()

    def complete(self, system: str, messages: list[dict[str, str]]) -> str:
        self.usage.add(100, 10)
        return super().complete(system, messages)


def test_each_token_of_a_draft_is_reported_once_and_before_the_draft_ends_the_task() -> None:
    engine = Engine(asked(), "not this one", None)
    model = Counting([json.dumps(draft())] * 2)
    repairer = type("R", (), {"model": model})()
    assert run_once(engine, repairer)  # type: ignore[arg-type]
    assert engine.used == [110, 110]
    assert engine.ended == []
    # Nobody wants it any more: no failure is reported.
    gone = Engine(asked(), gone=True)
    draft_once(gone, asked(), Counting([json.dumps(draft())]))  # type: ignore[arg-type]
    assert gone.ended == []
    # An unexpected error is named by its kind only.
    broken = Engine(asked())
    draft_once(broken, asked(), Counting([]))  # type: ignore[arg-type]
    assert "IndexError" in broken.ended[0][0]

    class Stopped(Counting):
        def complete(self, system: str, messages: list[dict[str, str]]) -> str:
            super().complete(system, messages)
            raise KeyboardInterrupt

    stopped = Engine(asked())
    with pytest.raises(KeyboardInterrupt):
        draft_once(stopped, asked(), Stopped(["x"]))  # type: ignore[arg-type]
    assert stopped.used == [110]
    unset = Engine(asked())
    draft_once(unset, asked(), None)  # type: ignore[arg-type]
    assert "not set up" in unset.ended[0][0]


@pytest.mark.parametrize(
    ("status", "body", "said"),
    [
        (204, None, None),
        (409, {"error": {"code": "code_taken", "message": "x"}}, "choose another"),
        (422, {"error": {"code": "invalid", "message": "price:\n nests too deep"}}, "price: nests too deep"),
        (422, None, "HTTP 422"),
    ],
)
def test_the_engines_answer_to_a_draft(status: int, body: Any, said: str | None) -> None:
    def answer(request: httpx.Request) -> httpx.Response:
        assert request.url.path == "/internal/v1/repairs/t-1/draft"
        assert request.headers["x-claim-token"] == "claim"
        return httpx.Response(status, json=body) if body else httpx.Response(status)

    task = Task("t-1", "draft_task", "d", None, 1, {}, claim_token="claim")
    engine = EngineClient("http://engine.internal", "t" * 40, transport=httpx.MockTransport(answer))
    got = engine.draft(task, {"not_possible": "x"})
    assert (got is None) if said is None else (got is not None and said in got)


def test_the_engines_answer_to_a_result() -> None:
    answers = [httpx.Response(200, json={"problems": ["price: is missing"]}), httpx.Response(404),
               httpx.Response(418)]  # fmt: skip
    engine = EngineClient(
        "http://engine.internal", "t" * 40, transport=httpx.MockTransport(lambda request: answers.pop(0))
    )
    task = Task("t-1", "new_task", KEY, None, 1, {})
    assert engine.trial_result(task, "price", {}, []) == ["price: is missing"]
    assert engine.trial_result(task, "price", {}, []) is None
    with pytest.raises(EngineUnavailable):
        engine.trial_result(task, "price", {}, [])


# ------------------------------------------------------------------------------ a whole build


class Judge:
    """The Engine, as far as a build asks it."""

    def __init__(self) -> None:
        self.results: list[tuple[str, dict[str, Any]]] = []

    def example_file(self, task: Task, file: str) -> tuple[str, bytes] | None:
        return None

    def trial_result(
        self, task: Task, request: str, result: dict[str, Any], files: list[dict[str, Any]]
    ) -> list[str]:
        self.results.append((request, result))
        return []

    def recording(self, task: Task, bundle: dict[str, Any]) -> None:
        return None

    #: The questions after which the person has withdrawn the request (None: never).
    withdrawn_after: int | None = None
    asked_withdrawn = 0

    def withdrawn(self, task: Task) -> bool:
        self.asked_withdrawn += 1
        return self.withdrawn_after is not None and self.asked_withdrawn > self.withdrawn_after


def new_task(**changes: Any) -> Task:
    request = {"spec": SPEC.as_json(), "examples": EXAMPLES, **changes}
    return Task("task-14", "new_task", KEY, None, 1, request)


def builder(
    settings: Settings, sandbox: Bubblewrap, steps: list[str], site: Any
) -> tuple[Repairer, ScriptedModel, Judge]:
    model, judge = ScriptedModel(steps), Judge()
    live = settings.model_copy(update={"ai_repair_trial": True})
    repairer = Repairer(live, model, sandbox, engine=judge)  # type: ignore[arg-type]
    repairer.trial_transport = httpx.MockTransport(site)
    return repairer, model, judge


def test_a_new_task_is_built_tried_and_proposed_and_the_deploy_gate_takes_it(
    source: Path,
    remote: Path,
    settings: Settings,
    sandbox: Bubblewrap,
    pull_requests: PullRequests,
    tmp_path: Path,
) -> None:
    # The templates are in the commit before, as on the deploy host.
    shutil.copytree(
        ROOT / "agent" / "ai_repair",
        source / "agent" / "ai_repair",
        ignore=shutil.ignore_patterns("__pycache__"),
    )
    git(source, "add", "-A")
    git(source, "commit", "--quiet", "-m", "templates")
    git(source, "push", "--quiet", str(remote), "main")
    shop = Shop()
    leaky = task_prompts._EXAMPLE + f'\nSEEN = "{TITLE}"\n'
    steps = [
        *write({ADAPTER: task_prompts._EXAMPLE.replace("ctx.point_of_no_return()", "pass")}),
        act("hide_personal", values=[]),
        act("run_checks"),
        *write({ADAPTER: leaky}),
        act("run_checks"),
        *write({ADAPTER: task_prompts._EXAMPLE}),
        finish("finds the price in the search API"),
    ]
    repairer, model, judge = builder(settings, sandbox, steps, shop)
    before = head(remote)
    done = repairer.process(new_task())
    assert done.pushed
    assert "cannot be taken back" in model.asked[3][-1]["content"]
    assert "Refused" in model.asked[5][-1]["content"]
    assert judge.results == [("price", {"price": 12.5, "currency": "EUR"})]
    assert {method for method, _ in shop.seen} == {"GET"}
    branch = proposed(remote, pull_requests)
    changed = git(remote, "show", "--name-only", "--format=", branch).splitlines()
    assert changed == sorted(
        [ADAPTER, f"workers/adapters/{KEY}/__init__.py", f"workers/adapters/{KEY}/__main__.py",
         *taskspec.paths(KEY), scaffold.TOPOLOGY, scaffold.COMPOSE]
    )  # fmt: skip
    assert git(remote, "show", f"{branch}:tasks/{KEY}/task.json") == taskspec.task_json(SPEC).strip()
    everything = git(remote, "show", branch) + json.dumps(pull_requests.opened)
    assert TITLE not in everything
    assert "never tried" not in everything
    assert "last step, which was not tried" in everything
    assert "AI: new task Example Books" in git(remote, "log", "-1", "--format=%B", branch)
    # The task's text is the general one, not the couriers'.
    assert model.system == task_prompts.SYSTEM
    assert "tracking events" not in model.asked[0][0]["content"]
    assert head(remote) == before

    clone = tmp_path / "deploy-host"
    git(tmp_path, "clone", "--quiet", "-b", branch, str(remote), str(clone))
    assert deploy_gate.gate(clone, before, "HEAD") == []


@pytest.mark.parametrize(
    "after",
    [0, 1, 2, 3],
    ids=["first trial", "second trial", "before the push", "after the push"],
)
def test_a_withdrawn_request_is_not_built_and_leaves_no_pull_request(
    settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests, after: int
) -> None:
    """Review of Phase 14: nothing told the AI service, and the pull request was opened."""
    steps = [
        *write({ADAPTER: task_prompts._EXAMPLE}),
        act("hide_personal", values=[]),
        finish("finds the price in the search API"),
    ]
    shop = Shop()
    repairer, _, judge = builder(settings, sandbox, steps, shop)
    judge.withdrawn_after = after
    if after < 3:
        with pytest.raises(TaskFailed, match="withdrawn"):
            repairer.process(new_task())
        assert pull_requests.opened == []
        assert len(shop.seen) == min(after, 2), "nothing is tried any more"
        return
    assert repairer.process(new_task()).pushed
    assert len(pull_requests.opened) == 1


def test_a_pull_request_opened_for_a_withdrawn_request_is_closed(
    settings: Settings, sandbox: Bubblewrap
) -> None:
    class Hub:
        done: ClassVar[list[str]] = []

        def open_from(self, prefix: str) -> PullRequest:
            return PullRequest(9, "https://github.example/9", f"{prefix}1")

        def close_pull_request(self, number: int) -> None:
            self.done.append(f"closed {number}")

        def delete_branch(self, branch: str) -> None:
            self.done.append(f"deleted {branch}")

    repairer, _, judge = builder(settings, sandbox, [], Shop())
    repairer.github = Hub  # type: ignore[assignment,method-assign]
    repairer.take_back(new_task())
    assert Hub.done == [], "still wanted"
    judge.withdrawn_after = 0
    repairer.take_back(new_task())
    assert Hub.done == ["closed 9", "deleted ai-repair/task-14-1"]


def test_short_examples_are_kept_out_of_tests_and_fixtures() -> None:
    work = TaskWork(
        SPEC, cases_of(SPEC, {"price": {"title": "Emma", "code": 4821, "flat": "12/3B", "n": 2}}), accepts
    )
    for copied in ('TITLE = "emma"', "{'code': 4821}", 'x = "flat 12/3B"'):
        assert work.copied_example(copied), copied
    for own in ('TITLE = "Gemma"', "148210", "n = 2"):
        assert not work.copied_example(own), own


def test_the_engine_says_that_a_request_was_withdrawn() -> None:
    answers: list[httpx.Response | Exception] = [
        httpx.Response(200, json={"withdrawn": True}), httpx.Response(200, json={"withdrawn": False}),
        httpx.Response(404), httpx.ConnectError("down"),
    ]  # fmt: skip

    def answer(request: httpx.Request) -> httpx.Response:
        assert request.url.path == "/internal/v1/repairs/task-14/withdrawn"
        said = answers.pop(0)
        if isinstance(said, Exception):
            raise said
        return said

    engine = EngineClient("http://engine.internal", "t" * 40, transport=httpx.MockTransport(answer))
    assert [engine.withdrawn(new_task()) for _ in range(4)] == [True, False, False, False]


def test_a_task_the_site_cannot_do_ends_with_the_reason_for_the_person(
    settings: Settings, sandbox: Bubblewrap
) -> None:
    steps = [act("no_online_tracking", reason="The shop sells only by phone."), "x", "x"]
    repairer, model, _ = builder(settings, sandbox, steps, Shop())
    few = settings.model_copy(update={"ai_repair_agent_max_steps": 2, "ai_repair_trial": True})
    repairer._settings = few
    # Not before its site was looked at.
    with pytest.raises(TaskFailed, match="not finished"):
        repairer.process(new_task())
    assert "look at" in model.asked[1][-1]["content"]


@pytest.mark.parametrize(
    "changes",
    [
        {"spec": None},
        {"spec": {**draft(), "id": "demosite"}},
        {"examples": {}},
        {"examples": {"price": "x"}},
    ],
)
def test_a_request_that_makes_no_sense_fails_before_the_model_is_asked(
    settings: Settings, sandbox: Bubblewrap, changes: dict[str, Any]
) -> None:
    repairer, model, _ = builder(settings, sandbox, [], Shop())
    with pytest.raises(TaskFailed):
        repairer.process(new_task(**changes))
    assert model.asked == []


def test_a_task_is_repaired_with_the_examples_and_only_its_adapter_changes(
    source: Path, remote: Path, settings: Settings, sandbox: Bubblewrap, pull_requests: PullRequests
) -> None:
    taskspec.scaffold_task(source, SPEC)
    install(source, task_prompts._EXAMPLE.replace('"books"', '"items"'))
    git(source, "add", "-A")
    git(source, "commit", "--quiet", "-m", "installed")
    git(source, "push", "--quiet", str(remote), "main")
    task = Task(
        "task-15", "repair", KEY, "1.0.0", 1,
        {"task": {"spec": SPEC.as_json(), "examples": {"price": EXAMPLES["price"]},
                  "failures": [{"class": "SCHEMA_DRIFT", "runs": 3}]}},
    )  # fmt: skip
    fixed = task_prompts._EXAMPLE.replace('"1.0.0"', '"1.0.1"')
    steps = [*write({ADAPTER: fixed}), act("hide_personal", values=[]), finish("the list has a new name")]
    repairer, model, judge = builder(settings, sandbox, steps, Shop())
    done = repairer.process(task)
    assert done.pushed
    assert "SCHEMA_DRIFT: 3 runs" in model.asked[0][0]["content"]
    assert judge.results == [("price", {"price": 12.5, "currency": "EUR"})]
    branch = proposed(remote, pull_requests)
    assert git(remote, "show", "--name-only", "--format=", branch).splitlines() == [ADAPTER]
    assert done.record is not None
    assert done.record["failBeforePassAfter"] is True


def test_every_case_has_the_time_that_was_approved() -> None:
    assert cases_of(SPEC, EXAMPLES)[0] == TaskCase("price", {"title": TITLE}, False, 120.0)


def test_a_net_that_only_reads_says_so() -> None:
    net = Net({HOST}, read_only=True)
    assert net.method_allowed("get")
    assert not net.method_allowed("PATCH")
    assert Net({HOST}).method_allowed("PATCH")
    assert NetRefused is not None
