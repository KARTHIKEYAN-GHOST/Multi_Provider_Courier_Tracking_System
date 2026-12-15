"""DAF Phase 17: what a worker checks before it takes work."""

from __future__ import annotations

import asyncio
from typing import Any, ClassVar, cast

import httpx
import pytest

from courier_adapter_sdk import fence, preflight, worker
from courier_adapter_sdk.base import Adapter, TrackingResult, TrackRequest
from courier_adapter_sdk.browser import BrowserUnavailable
from courier_adapter_sdk.context import JobContext
from courier_adapter_sdk.preflight import Environment, Suite
from courier_adapter_sdk.worker import WorkerProcess

from .conftest import make_settings


class Shop(Adapter):
    key: ClassVar[str] = "dummy"
    version: ClassVar[str] = "1.0.0"
    start_page: ClassVar[str] = "https://shop.test/"
    start_page_has: ClassVar[tuple[str, ...]] = ("form#search", "input[name=q]")

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        raise AssertionError("no work in these tests")


class Engine:
    """Answers as the Engine's preflight routes do, and records what it was told."""

    def __init__(self, *answers: dict[str, Any] | Exception | None) -> None:
        self.answers = list(answers)
        self.told: list[tuple[str, dict[str, Any]]] = []

    async def preflight(self, about: str, body: dict[str, Any]) -> dict[str, Any] | None:
        self.told.append((about, body))
        answer = self.answers.pop(0) if self.answers else {}
        if isinstance(answer, Exception):
            raise answer
        return answer

    async def aclose(self) -> None:
        pass


def process(engine: Engine | None, adapter: Adapter | None = None) -> WorkerProcess:
    made = WorkerProcess(adapter or Shop(), make_settings())
    made.resolver = cast(Any, engine)
    return made


@pytest.fixture(autouse=True)
def no_waiting(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(worker, "PREFLIGHT_WAITS_S", (0.0,))
    monkeypatch.setattr(worker, "REPORT_AGAIN_S", 0.01)
    monkeypatch.setattr(worker, "CHECK_AGAIN_S", 0.01)


@pytest.fixture
def fenced(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(fence, "_installed", [fence.Fence({("shop.test", None)})])


async def test_the_quick_checks_pass_and_start_no_browser(fenced: None) -> None:
    class Never:
        async def new_page(self, *_: Any) -> Any:
            raise AssertionError("a quick check started the browser")

    done = await preflight.check(Shop(), "fast", cast(Any, Never()))
    assert done.passed
    assert {s.name for s in done.suites} == {"program", "messages", "fence"}


async def test_a_browser_that_does_not_start_fails_the_full_checks(fenced: None) -> None:
    class Broken:
        async def new_page(self, *_: Any) -> Any:
            raise BrowserUnavailable("bubblewrap is not installed")

    done = await preflight.check(Shop(), "full", cast(Any, Broken()))
    assert not done.passed
    assert [(s.name, s.result, s.detail) for s in done.suites if s.result != "passed"] == [
        ("browser", "failed", "bubblewrap is not installed")
    ]


async def test_a_check_that_hangs_is_a_failure(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(preflight, "BROWSER_S", 0.05)

    class Hangs:
        async def new_page(self, *_: Any) -> Any:
            await asyncio.sleep(60)

    done = await preflight.check(Shop(), "full", cast(Any, Hangs()))
    assert [s.result for s in done.suites if s.name == "browser"] == ["timeout"]
    assert not done.passed


async def test_a_fence_that_lets_everything_through_fails(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(fence, "_installed", [fence.Fence(set(), trusted={"169.254.169.254"})])
    done = await preflight.check(Shop(), "fast", None)
    assert [s.name for s in done.suites if s.result == "failed"] == ["fence"]


async def test_nothing_checked_is_not_a_pass() -> None:
    assert not preflight.Outcome("fast", []).passed


def test_any_change_gives_another_environment() -> None:
    one = Environment.of(Shop(), "aa")
    assert one == Environment.of(Shop(), "aa")
    assert one != Environment.of(Shop(), "bb")
    assert one.browser_version is None
    assert "browser_version" not in one.wire()


async def test_the_worker_asks_checks_and_reports(fenced: None) -> None:
    engine = Engine({"mode": "fast", "trigger": "unchanged", "look": False}, {"passed": True})
    look, left = await process(engine)._preflight()
    assert (look, left) == (False, None)
    assert [about for about, _ in engine.told] == ["open", "done"]
    assert engine.told[1][1]["mode"] == "fast"


async def test_a_worker_the_engine_does_not_pass_tries_again(fenced: None) -> None:
    engine = Engine({"mode": "fast"}, {"passed": False}, {"mode": "full", "look": True}, {"passed": True})
    look, _ = await process(engine)._preflight()
    assert look is True
    assert [b["mode"] for a, b in engine.told if a == "done"] == ["fast", "full"]


async def test_without_the_engine_its_own_checks_decide_and_the_report_waits(fenced: None) -> None:
    down = ConnectionError("down")
    made = process(engine := Engine(down, down, {"passed": True}))
    look, left = await made._preflight()
    assert left is not None
    assert left["mode"] == "full"
    later = asyncio.create_task(made._after_preflight(look, left))
    async with asyncio.timeout(5):
        while len(engine.told) < 4:  # noqa: ASYNC110
            await asyncio.sleep(0.005)
    later.cancel()
    assert engine.told[2] == ("done", left)
    assert engine.told[3][0] == "open"
    assert engine.told[3][1]["working"] is True


async def test_an_older_engine_is_no_obstacle(fenced: None) -> None:
    assert await process(Engine(None, None))._preflight() == (False, None)


async def test_a_worker_asked_to_stop_does_not_finish_its_checks(monkeypatch: pytest.MonkeyPatch) -> None:
    async def forever(*_: Any) -> Any:
        await asyncio.sleep(60)

    monkeypatch.setattr(preflight, "check", forever)
    made = process(Engine())
    checking = asyncio.create_task(made._preflight())
    await asyncio.sleep(0.05)
    made.stop()
    async with asyncio.timeout(2):
        assert await checking == (False, None)


async def test_a_worker_that_never_passes_takes_no_work(monkeypatch: pytest.MonkeyPatch) -> None:
    async def bad(*_: Any) -> Any:
        return preflight.Outcome("full", [Suite("browser", "failed", 1, "x")])

    monkeypatch.setattr(preflight, "check", bad)
    made = process(Engine())

    async def session(*_: Any, **__: Any) -> None:
        raise AssertionError("it connected to the queue")

    monkeypatch.setattr(made, "_session", session)
    running = asyncio.create_task(made.run())
    await asyncio.sleep(0.1)
    assert not made.consuming.is_set()
    assert not running.done()
    made.stop()
    async with asyncio.timeout(5):
        await running


async def test_old_checks_run_again_beside_the_work(fenced: None) -> None:
    engine = Engine({"trigger": "failed"}, {"trigger": "old"}, {"mode": "full"}, {"passed": True})
    later = asyncio.create_task(process(engine)._after_preflight(False, None))
    made = None
    async with asyncio.timeout(5):
        while made is None:
            made = next((b for a, b in engine.told if a == "done"), None)
            await asyncio.sleep(0.005)
    later.cancel()
    # Another copy's failure asks for nothing; old checks do.
    assert [a for a, _ in engine.told][:4] == ["open", "open", "open", "done"]


def site(monkeypatch: pytest.MonkeyPatch, answer: httpx.Response | Exception) -> list[httpx.Request]:
    """The shop answers this; the requests it got."""
    asked: list[httpx.Request] = []

    def handle(request: httpx.Request) -> httpx.Response:
        asked.append(request)
        if isinstance(answer, Exception):
            raise answer
        return answer

    def client(**options: Any) -> httpx.AsyncClient:
        return httpx.AsyncClient(transport=httpx.MockTransport(handle), **options)

    monkeypatch.setattr(preflight, "new_client", client)
    return asked


PAGE = '<form id="search"><input name="q" type="text"><input name="csrf1234" type="hidden" value="s"></form>'


@pytest.mark.parametrize(
    ("answer", "result", "missing"),
    [
        (httpx.Response(200, text=PAGE), "as_expected", ()),
        (httpx.Response(200, text="<p>new shop</p>"), "changed", Shop.start_page_has),
        (httpx.Response(404, text=PAGE), "changed", ()),
        (httpx.Response(503, text="later"), "unreachable", ()),
        (httpx.Response(403, text="no"), "blocked", ()),
        (httpx.Response(403, headers={"cf-mitigated": "challenge"}), "blocked", ()),
    ],
)
async def test_the_look_says_what_the_start_page_is(
    answer: httpx.Response, result: str, missing: tuple[str, ...], monkeypatch: pytest.MonkeyPatch
) -> None:
    asked = site(monkeypatch, answer)
    seen = await preflight.look(Shop(), None)
    assert seen is not None
    assert (seen.result, seen.missing) == (result, missing)
    assert [(r.method, str(r.url)) for r in asked] == [("GET", "https://shop.test/")]


async def test_a_site_that_does_not_answer_is_unreachable(monkeypatch: pytest.MonkeyPatch) -> None:
    site(monkeypatch, httpx.ConnectError("no"))
    seen = await preflight.look(Shop(), None)
    assert seen is not None
    assert seen.result == "unreachable"


async def test_a_selector_that_cannot_be_read_is_named(monkeypatch: pytest.MonkeyPatch) -> None:
    class Odd(Shop):
        start_page_has: ClassVar[tuple[str, ...]] = ("form[[",)

    site(monkeypatch, httpx.Response(200, text=PAGE))
    seen = await preflight.look(Odd(), None)
    assert seen is not None
    assert (seen.result, seen.missing) == ("changed", ("form[[",))


async def test_an_adapter_without_a_start_page_is_not_looked_at() -> None:
    class Plain(Shop):
        start_page: ClassVar[str] = ""

    assert await preflight.look(Plain(), None) is None


def test_the_page_digest_is_of_its_fields_not_their_values() -> None:
    same = PAGE.replace("csrf1234", "csrf77").replace('value="s"', 'value="t"')
    digest = preflight._read_page(PAGE, ())[0]
    assert digest == preflight._read_page(same, ())[0]
    assert digest != preflight._read_page(PAGE.replace('name="q"', 'name="query"'), ())[0]


async def test_a_browser_that_never_closes_is_left_behind(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(preflight, "BROWSER_S", 0.05)
    monkeypatch.setattr(preflight, "CLEANUP_S", 0.05)

    class Stuck:
        async def new_page(self, *_: Any) -> Any:
            return self, self

        async def set_content(self, *_: Any) -> None:
            await asyncio.sleep(60)

        async def close(self) -> None:
            await asyncio.sleep(60)

    async with asyncio.timeout(3):
        done = await preflight.check(Shop(), "full", cast(Any, Stuck()))
    assert [s.result for s in done.suites if s.name == "browser"] == ["timeout"]


async def test_an_adapter_whose_results_the_engine_cannot_read_fails() -> None:
    class Short(Shop):
        version: ClassVar[str] = "1.0 ä"

    done = await preflight.check(Short(), "fast", None)
    assert [s.name for s in done.suites if s.result == "failed"] == ["messages"]
    assert Environment.of(Short(), "x").adapter_version == "1.0??"


async def test_a_round_that_breaks_is_tried_again(monkeypatch: pytest.MonkeyPatch, fenced: None) -> None:
    real, tries = Environment.of, iter([OSError("unreadable")])

    def of(adapter: Adapter, code: str | None) -> Environment:
        if (error := next(tries, None)) is not None:
            raise error
        return real(adapter, code)

    monkeypatch.setattr(Environment, "of", of)
    assert await process(Engine())._preflight() == (False, None)


async def test_a_late_report_the_engine_does_not_pass_is_checked_again(fenced: None) -> None:
    engine = Engine({"passed": False}, {"mode": "full"}, {"passed": True})
    later = asyncio.create_task(process(engine)._after_preflight(False, {"mode": "fast"}))
    async with asyncio.timeout(5):
        while len(engine.told) < 3:  # noqa: ASYNC110
            await asyncio.sleep(0.005)
    later.cancel()
    assert [(a, b.get("mode")) for a, b in engine.told][:3] == [
        ("done", "fast"),
        ("open", None),
        ("done", "full"),
    ]


async def test_a_site_that_was_paused_is_looked_at_once_later(
    monkeypatch: pytest.MonkeyPatch, fenced: None
) -> None:
    asked = site(monkeypatch, httpx.Response(200, text=PAGE))
    yes = {"trigger": "unchanged", "look": True}
    engine = Engine({"trigger": "unchanged", "look": False}, yes, {}, yes, yes, yes)
    later = asyncio.create_task(process(engine)._after_preflight(False, None))
    async with asyncio.timeout(5):
        while len(engine.told) < 6:  # noqa: ASYNC110
            await asyncio.sleep(0.005)
    later.cancel()
    assert [a for a, _ in engine.told][:3] == ["open", "open", "look"]
    assert len(asked) == 1


def test_what_is_reported_is_on_one_line() -> None:
    assert Suite("browser", "failed", 1, "a\n\x1b[31mb").wire()["detail"] == "a  [31mb"
    assert preflight.Look("changed", 1, missing=("p\tq",)).wire()["missing"] == ["p q"]
