"""DAF Phase 12 (spec 12 §3.1, §5): the script-writer's session and its coverage map, and the
recorded actions wait_for, download and plan_burst. Every value here is invented."""

from __future__ import annotations

import http.server
import json
import time
from collections.abc import Iterator
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import httpx
import pytest
from structlog.testing import capture_logs

from ai_repair.agent import Net, Toolbox
from ai_repair.agent.actions import Action, BadAction
from ai_repair.agent.browser import NOT_CLICKED, Browser, Download
from ai_repair.config import Settings
from ai_repair.guard import ADAPTERS
from ai_repair.leaks import Leaks
from ai_repair.recording import Recorder
from ai_repair.sandbox import Bubblewrap
from ai_repair.service import PassedWork, Repairer
from ai_repair.synthesis import WriterTools, check_coverage, handlers, procedure_steps

from .conftest import PullRequests
from .test_agent import Folder
from .test_first_build_behind_login import NUMBER, act, task
from .test_first_build_behind_login import repairer as build_repairer
from .test_first_build_behind_login import site as site  # the fixture
from .test_live_fixes import LOGIN, LeavingRequester, otp_build
from .test_net_fence import courier_net, serve

PROCEDURE = (
    "# demo\n## Goal\nRead it.\n## Steps\n1. open the page\n2) send the number\n## Human inputs\n1. none"
)


def recorded(outcomes: list[str], irreversible: tuple[int, ...] = ()) -> list[dict[str, Any]]:
    lines: list[dict[str, Any]] = []
    for seq, outcome in enumerate(outcomes, 1):
        lines.append({"seq": seq, "phase": "intent", "kind": "click", "irreversible": seq in irreversible})
        lines.append({"seq": seq, "phase": "effect", "outcome": outcome})
    return lines


def step(number: int, first: int, last: int, handler: str = "track", **more: Any) -> dict[str, Any]:
    return {
        "step": number,
        "handler": handler,
        "evidence": "the table shows",
        "actions": [first, last],
        **more,
    }


# ----------------------------------------------------------------------------- the map


def test_the_steps_are_the_numbered_lines_of_the_steps_section() -> None:
    assert procedure_steps(PROCEDURE) == ["open the page", "send the number"]
    assert procedure_steps("## Steps\nopen\nsend\n## Goal\nx") == ["open", "send"]
    assert procedure_steps("## Goal\n1. x") == []
    assert handlers(["async def track(): ...\nclass A:\n    def resume(self): ...", "def ("]) == {
        "track", "resume"}  # fmt: skip


def test_a_complete_map_covers_every_step_and_every_action_that_was_done() -> None:
    actions = recorded(["ok", "error", "ok", "ok"])
    found = check_coverage(PROCEDURE, actions, {"track"}, [step(1, 1, 2), step(2, 3, 3)],
                           [{"actions": [4, 4], "why": "looked around"}])  # fmt: skip
    assert found.complete, found.problems
    assert (found.steps_total, found.actions_total, found.actions_mapped) == (2, 3, 3)


@pytest.mark.parametrize(
    ("steps", "skipped", "why"),
    [
        (None, None, "one entry per step"),
        ([], None, "one entry per step"),
        (["x"], None, "an object"),
        ([step(1, 1, 3)], None, "steps without a handler: 2"),
        ([step(1, 1, 1), step(2, 2, 2)], None, "no step covers: 3"),
        ([step(1, 1, 3), step(1, 1, 3)], None, "there twice"),
        ([step(1, 1, 3), step(3, 1, 3)], None, "steps 1 to 2"),
        ([step(True, 1, 3)], None, "steps 1 to 2"),
        ([step(1, 1, 3), step(2, 1, 3, "missing")], None, "no function 'missing'"),
        ([step(1, 1, 3), step(2, 3, 1)], None, "[first, last]"),
        ([step(1, 1, 3), step(2, 8, 9)], None, "no recorded action in 8-9"),
        ([step(1, 1, 3), step(2, 1, 3, evidence=" ")], None, "evidence"),
        ([step(1, 1, 1), step(2, 2, 2)], [{"actions": [3, 3]}], '"why"'),
        ([step(1, 1, 1), step(2, 2, 2)], [{"actions": [3, 3], "why": "no need"}], "is irreversible"),
    ],
)
def test_a_map_with_a_gap_is_not_complete_and_says_which(steps: Any, skipped: Any, why: str) -> None:
    actions = recorded(["ok", "ok", "ok"], irreversible=(3,))
    found = check_coverage(PROCEDURE, actions, {"track"}, steps, skipped)
    assert not found.complete
    assert why in "; ".join(found.problems)


def test_a_recording_without_steps_or_actions_is_never_complete() -> None:
    assert not check_coverage("## Steps\n", recorded(["ok"]), {"track"}, [step(1, 1, 1)]).complete
    assert not check_coverage(PROCEDURE, recorded(["error"]), {"track"}, [step(1, 1, 1)]).complete


# ----------------------------------------------------------------------------- the session


def bundle(tmp_path: Path) -> Path:
    rec = Recorder(tmp_path / "recordings", "demo")
    for target in ("#open", "#send"):
        rec.effect(rec.intent("click", why="go on", target=target), outcome="ok")
    rec.write_procedure("Steps", "1. open the page\n2. send the number")
    rec.close(outcome="success", usage={"steps": 2})
    return rec.root / rec.rec_id


class Adapter(Folder):
    """A clone holding the demo adapter."""

    def __init__(self, root: Path) -> None:
        super().__init__(root)
        self.write(f"{ADAPTERS}/demo/adapter.py", "async def track():\n    return 1\n")


def writer(tmp_path: Path, **options: Any) -> WriterTools:
    return WriterTools(Adapter(tmp_path), "demo", bundle(tmp_path), lambda text: text, **options)


def test_the_writer_reads_the_recording_and_hands_in_a_complete_map_only(tmp_path: Path) -> None:
    tools = writer(tmp_path)
    assert "procedure.md" in tools.run(Action("recording", {}))[0]
    assert "send the number" in tools.run(Action("recording", {"file": "procedure.md"}))[0]
    for name in ("../../secret", "bundle.json", "/etc/passwd"):
        with pytest.raises(BadAction, match="no such file"):
            tools.run(Action("recording", {"file": name}))
    assert tools.report() is None
    assert "not complete" in tools.run(Action("done", {}))[0]
    reply, done = tools.run(Action("coverage", {"steps": [step(1, 1, 1)]}))
    assert "steps without a handler: 2" in reply
    assert not done
    assert "is complete" in tools.run(Action("coverage", {"steps": [step(1, 1, 1), step(2, 2, 2)]}))[0]
    tools.run(Action("suspect", {"path": "P-long_range", "why": "a filter was there"}))
    for args in ({"path": "long", "why": "w"}, {"path": "P-x", "why": "ask jane@example.com"}):
        with pytest.raises(BadAction):
            tools.run(Action("suspect", args))
    assert tools.run(Action("done", {"summary": "mapped"})) == ("", True)
    assert tools.report() == {"stepsTotal": 2, "stepsMapped": 2, "actionsTotal": 2, "actionsMapped": 2,
                              "suspected": ["P-long_range"]}  # fmt: skip
    tools.write_notes()
    notes = json.loads((tools.folder / "script-notes.json").read_text())
    assert notes["steps"][0]["handler"] == "track"
    # The adapter changed after: the same map is checked again.
    tools.files.write(f"{ADAPTERS}/demo/adapter.py", "async def other():\n    return 1\n")
    assert not tools.check().complete


def test_the_writer_reaches_nothing_but_the_recording_and_the_adapter(tmp_path: Path) -> None:
    tools = writer(tmp_path)
    for name in ("open_page", "http", "click", "ask_person", "run_checks", "read_doc", "query", "finish",
                 "download", "plan_burst", "capture", "http_part", "read_local"):  # fmt: skip
        reply, done = tools.run(Action(name, {"url": "https://courier.example/", "why": "w"}))
        assert reply.startswith("Refused:"), name
        assert not done
    path = f"{ADAPTERS}/demo/adapter.py"
    change = Action("edit_file", {"path": path, "old": "return 1", "new": "return 2"})
    assert tools.run(change)[0].startswith("Refused:")
    allowed = writer(tmp_path, writable=True)
    assert allowed.run(change)[0].startswith("written")
    other = Action("write_file", {"path": "workers/sdk/x.py", "content": "x = 1"})
    assert allowed.run(other)[0].startswith("Not written")


def test_the_writers_session_ends_when_its_time_is_up(tmp_path: Path) -> None:
    tools = writer(tmp_path, stop_at=time.monotonic() - 1)
    assert tools.run(Action("recording", {}))[1]
    assert tools.report() is None


class Onboarding(LeavingRequester):
    """The Engine of a courier whose lifecycle waits for its script."""

    def __init__(self, site: str) -> None:
        super().__init__(site, answers=2)
        self.maps: list[dict[str, Any]] = []

    def __call__(self, request: httpx.Request) -> httpx.Response:
        if request.url.path.endswith("/recording"):
            return httpx.Response(200, json={"g1_passed": True, "state": "synthesising", "path_id": None})
        if request.url.path.endswith("/synthesis"):
            self.maps.append(json.loads(request.content))
            return httpx.Response(200, json={"passed": True})
        return super().__call__(request)


def test_a_first_build_is_followed_by_the_script_writer_and_published_as_it_passed(
    site: str, settings: Settings, sandbox: Bubblewrap, remote: Path, pull_requests: PullRequests
) -> None:
    engine = Onboarding(site)
    model = otp_build(site, [
        act("procedure", section="Steps", text="1. sign in\n2. enter the code and read the page"),
        act("finish", summary="signs in, hands the code to a person"),
        act("coverage", steps=[step(1, 1, 1), step(2, 2, 2, "resume")]),
        # A person was asked in this build: the writer may not change the adapter.
        act("edit_file", path=f"{ADAPTERS}/demoportal/adapter.py", old="DEFAULT", new="OTHER"),
        act("done", summary="mapped"),
    ])  # fmt: skip
    with capture_logs() as logs:
        done = build_repairer(settings, model, sandbox, engine).process(
            task(site, "demoportal", NUMBER), login=LOGIN
        )
    assert done.pushed, done
    (sent,) = engine.maps
    assert sent.pop("recId").startswith("rec_")
    assert sent == {"stepsTotal": 2, "stepsMapped": 2, "actionsTotal": 2, "actionsMapped": 2,
                    "suspected": []}  # fmt: skip
    assert model.asked[-1][-1]["content"].startswith("Refused: the adapter is not changed")
    assert len(engine.questions) == 2, "the writer asks nobody"
    assert [e["event"] for e in logs].count("trial_run") == 1, "and tries nothing again"


def test_a_script_writer_that_fails_never_costs_the_build(
    site: str, settings: Settings, sandbox: Bubblewrap, remote: Path, pull_requests: PullRequests
) -> None:
    engine = Onboarding(site)

    def broken(_: str) -> str:
        raise RuntimeError("the model's host is gone")

    model = otp_build(site, [act("finish", summary="done"), broken])  # type: ignore[list-item]
    done = build_repairer(settings, model, sandbox, engine).process(
        task(site, "demoportal", NUMBER), login=LOGIN
    )
    assert done.pushed, done
    assert engine.maps == []


def test_a_writers_change_that_fails_its_trial_is_dropped_with_what_the_trial_left(tmp_path: Path) -> None:
    files = {"a.py": "new"}
    state = dict.fromkeys(Repairer._TRIAL_STATE, "before")
    passed = PassedWork({"a.py": "passed"}, "passed note")
    ws: Any = SimpleNamespace(leaks=Leaks())
    me = SimpleNamespace(
        **dict.fromkeys(state, "after"),
        _passed=None,
        _built_method="api",
        _deadline=None,
        WRITER_LEAVES_S=300,
    )

    def fails() -> str:
        ws.leaks.add_result_strings(["Unit 7 Invented Lane Sampleville"])
        assert ws.leaks.find("Unit 7 Invented Lane Sampleville") is not None
        return "the trial failed"

    me._restore_passed = lambda ws, key, tools: files.update(me._passed.files)
    for verify in (fails, lambda: 1 / 0):
        files["a.py"] = "new"
        Repairer._keep_or_drop(me, ws, "demo", SimpleNamespace(verify_now=verify), passed, state)  # type: ignore[arg-type]
        assert files["a.py"] == "passed"
        assert all(getattr(me, name) == "before" for name in state)
        assert ws.leaks.find("Unit 7 Invented Lane Sampleville") is None
    # No time left: dropped without a trial.
    files["a.py"], me._deadline = "new", time.monotonic() + 10
    untried = SimpleNamespace(verify_now=lambda: None)
    Repairer._keep_or_drop(me, ws, "demo", untried, passed, state)  # type: ignore[arg-type]
    assert files["a.py"] == "passed"
    me._deadline = None
    files["a.py"] = "new"
    good = SimpleNamespace(verify_now=lambda: None, method_from_code=lambda said: "browser")
    Repairer._keep_or_drop(me, ws, "demo", good, passed, state)  # type: ignore[arg-type]
    assert files["a.py"] == "new"
    assert me._built_method == "browser"


# ----------------------------------------------------------------------------- the new actions


class Scripted:
    """Stands in for the browser: each action's answer, and what was done."""

    def __init__(self, **answers: str) -> None:
        self.answers, self.done = answers, []  # type: ignore[var-annotated]

    def address(self) -> str:
        return "https://courier.example/track"

    def content(self) -> str:
        return "<form><input name='code'></form>"

    def page_requests(self) -> list[Any]:
        return []

    def close(self) -> None: ...

    def _act(self, name: str) -> str:
        self.done.append(name)
        return self.answers.get(name, f"{name} done")

    def click(self, selector: str) -> str:
        return self._act("click")

    def type(self, selector: str, text: str) -> str:
        return self._act("type")

    def wait_for(self, selector: str, budget_ms: int) -> str:
        return self._act("wait_for")

    def download(self, selector: str) -> Download | str:
        said = self._act("download")
        return Download("https://elsewhere.example/a.csv", "a.csv", "", "x") if said == "file" else said


def scripted(tmp_path: Path, browser: Scripted, **more: Any) -> tuple[Toolbox, Recorder]:
    rec = Recorder(tmp_path, "demo")
    tools = Toolbox(Folder(tmp_path), "demo", Net({"courier.example"}), lambda saved: None,
                    browser=browser, recorder=rec, known_numbers=[NUMBER], **more)  # type: ignore[arg-type]  # fmt: skip
    tools._answers["code"] = "482913"
    return tools, rec


BURST = [{"action": "type", "selector": "#c", "text": "{{answer.code}}"},
         {"action": "click", "selector": "#go"},
         {"action": "wait_for", "selector": "table"}]  # fmt: skip


def test_a_burst_is_recorded_action_by_action_and_submits_once(tmp_path: Path) -> None:
    browser = Scripted()
    tools, rec = scripted(tmp_path, browser)
    burst = Action("plan_burst", {"why": "the code expires soon", "actions": BURST})
    tools.run(burst)
    assert browser.done == ["type", "click", "wait_for"]
    intents = [a for a in rec.actions if a["phase"] == "intent"]
    assert [a["burstId"] for a in intents] == ["b1"] * 3
    assert [a["irreversible"] for a in intents] == [False, True, False]
    assert "482913" not in json.dumps(rec.actions)
    # The same answer again: the click is refused, and nothing after it is done.
    reply, _ = tools.run(burst)
    assert "at most once" in reply
    assert "1 not done" in reply
    assert browser.done == ["type", "click", "wait_for", "type"]
    assert rec.burst is None


@pytest.mark.parametrize(
    "actions",
    [None, [BURST[0]], BURST * 3, [BURST[0], {"action": "http", "url": "https://courier.example"}],
     [BURST[0], {"action": "plan_burst", "actions": BURST}], [BURST[0], "click"]],
)  # fmt: skip
def test_a_burst_that_is_not_allowed_does_nothing_at_all(tmp_path: Path, actions: Any) -> None:
    browser = Scripted()
    tools, rec = scripted(tmp_path, browser)
    with pytest.raises(BadAction):
        tools.run(Action("plan_burst", {"why": "w", "actions": actions}))
    assert browser.done == []
    assert rec.actions == []


def test_a_click_the_browser_reports_as_failed_is_recorded_so_and_not_repeated(tmp_path: Path) -> None:
    tools, rec = scripted(tmp_path, Scripted(click="The browser reports: net::ERR_ABORTED"))
    reply, _ = tools.run(Action("plan_burst", {"why": "send it", "actions": BURST}))
    assert "The burst stopped here; 1 not done." in reply
    assert [a["outcome"] for a in rec.actions if a["phase"] == "effect"] == ["ok", "error"]
    # It may have reached the courier: the same submit is not made again.
    reply, _ = tools.run(Action("plan_burst", {"why": "send it", "actions": BURST}))
    assert "at most once" in reply


@pytest.mark.parametrize("answer", ["The browser reports: Timeout", "file"])
@pytest.mark.parametrize("typed", ["{{answer.code}}", "{{login.password}}"])
def test_a_download_click_submits_what_was_typed_and_only_once(
    tmp_path: Path, answer: str, typed: str
) -> None:
    """Review of Phase 12 (H1, M1): the click of a download is a submit too, also when no file
    came or its address was refused."""
    browser = Scripted(download=answer)
    tools, rec = scripted(tmp_path, browser, login={"password": "Zq8-invented"})
    tools.run(Action("type", {"why": "w", "selector": "#c", "text": typed}))
    tools.run(Action("download", {"why": "w", "selector": "#go"}))
    assert browser.done == ["type", "download"]
    assert [a["irreversible"] for a in rec.actions if a["phase"] == "intent"] == [False, True]
    assert rec.actions[-1]["outcome"] == "error"
    for name in ("click", "download"):
        tools.run(Action("type", {"why": "w", "selector": "#c", "text": typed}))
        reply, _ = tools.run(Action(name, {"why": "w", "selector": "#go"}))
        assert "at most once" in reply
        # Straight after the refusal the page is still filled: refused again.
        reply, _ = tools.run(Action(name, {"why": "w", "selector": "#go"}))
        assert "at most once" in reply
    assert "click" not in browser.done
    assert browser.done.count("download") == 1


def test_a_click_on_nothing_leaves_the_submit_to_be_made_once(tmp_path: Path) -> None:
    browser = Scripted(click=f"{NOT_CLICKED}: Timeout")
    tools, rec = scripted(tmp_path, browser)
    tools.run(Action("type", {"why": "w", "selector": "#c", "text": "{{answer.code}}"}))
    click = Action("click", {"why": "w", "selector": "#wrong"})
    tools.run(click)
    browser.answers.clear()
    tools.run(click)
    intents = [a for a in rec.actions if a["phase"] == "intent"]
    assert [a["irreversible"] for a in intents] == [False, True, True]
    assert browser.done == ["type", "click", "click"]


def test_a_name_and_a_password_on_two_pages_are_each_submitted_once(tmp_path: Path) -> None:
    browser = Scripted()
    login = {"username": "invented-user", "password": "Zq8-invented"}
    tools, rec = scripted(tmp_path, browser, login=login)

    def go(name: str, **args: Any) -> str:
        return tools.run(Action(name, {"why": "w", "selector": "#x", **args}))[0]

    for text in ("{{login.username}}", "{{login.password}}"):
        go("type", text=text)
        assert "at most once" not in go("click")
    # An ordinary click afterwards is one.
    go("click")
    assert rec.actions[-2]["irreversible"] is False
    for text in ("{{login.username}}", "{{login.password}}"):
        go("type", text=text)
    assert "at most once" in go("click")
    assert "at most once" in go("click")
    assert browser.done.count("click") == 3


class _Files(http.server.BaseHTTPRequestHandler):
    """A page with a late element, and files to download (one for its own session only)."""

    def do_GET(self) -> None:
        kind, extra, status = "text/html", {}, 200
        body = (
            b"<a id=csv href=/report.csv>csv</a><a id=big href=/big.csv>big</a>"
            b"<a id=bin href=/x.pdf>pdf</a><a id=away href=/away.csv>away</a><div id=late></div><script>"
            b"setTimeout(()=>{document.getElementById('late').innerHTML="
            b"'<b id=ready>ready</b>'},300)</script>"
        )
        if self.path == "/":
            extra = {"Set-Cookie": "sid=session-1; HttpOnly"}
        elif self.path == "/away.csv":
            status, extra = 302, {"Location": "http://169.254.169.254/latest"}
        else:
            kind, extra = "text/csv", {"Content-Disposition": "attachment"}
            signed_in = "sid=session-1" in self.headers.get("Cookie", "")
            body = b"status,city\ndelivered,Pune\n" if signed_in else b"signed out"
            if self.path == "/big.csv":
                body = b"x" * 2_100_000
            if self.path == "/x.pdf":
                kind, body = "application/pdf", b"%PDF\xff\xfe"
        self.send_response(status)
        self.send_header("Content-Type", kind)
        for name, value in extra.items():
            self.send_header(name, value)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args: Any) -> None:
        pass


@pytest.fixture(scope="module")
def files() -> Iterator[int]:
    yield from serve(_Files)


def test_waiting_and_downloading_in_the_real_browser(tmp_path: Path, files: int) -> None:
    net = courier_net(files)
    rec = Recorder(tmp_path, "demo")
    browser = Browser(net)
    tools = Toolbox(Folder(tmp_path), "demo", net, lambda saved: None, browser=browser, recorder=rec)

    def go(name: str, **args: Any) -> str:
        return tools.run(Action(name, {"why": "a step", **args}))[0]

    try:
        go("open_page", url=f"http://127.0.0.1:{files}/")
        assert "#ready is there after" in go("wait_for", selector="#ready", budget_ms=5000)
        assert "The browser reports" in go("wait_for", selector="#never", budget_ms=200)
        with pytest.raises(BadAction):
            go("wait_for", selector="#x", budget_ms=60_000)
        # A click that found nothing to click says so (it read as done before).
        browser._page.set_default_timeout(500)
        assert "The browser reports" in go("click", selector="#nothing-here")
        browser._page.set_default_timeout(15_000)
        shown = go("download", selector="#csv")
        assert "delivered,Pune" in shown, shown
        assert "session-1" not in shown
        assert "more than 2000000 bytes" in go("download", selector="#big")
        assert "not text" in go("download", selector="#bin")
        assert "delivered" not in go("download", selector="#away")
    finally:
        tools.close()
    effects = [a for a in rec.actions if a["phase"] == "effect"]
    assert [a["outcome"] for a in effects][:6] == ["ok", "ok", "error", "error", "error", "ok"]
    kept = next(a["evidence"]["download"] for a in effects if "download" in a["evidence"])
    assert kept["ext"] == ".csv"
    assert kept["bytes"] == 27
    assert "Pune" not in json.dumps(rec.actions)
