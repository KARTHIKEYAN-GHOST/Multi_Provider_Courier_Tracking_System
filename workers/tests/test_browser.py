"""Review_1 part 3d: a browser for adapters that need one, fenced like their HTTP clients.

The real browser is tried in test_browser_contained.py: it cannot run inside the deploy gate's
sandbox, so the gate runs it on the host (deploy_gate.HOST_TESTS)."""

from __future__ import annotations

import asyncio
import base64
import dataclasses
from collections.abc import Iterator
from typing import Any, ClassVar

import pytest

from courier_adapter_sdk import (
    Adapter,
    JobContext,
    RawResponse,
    SchemaDrift,
    StopCondition,
    TrackingEvent,
    TrackingResult,
    TrackRequest,
    captcha_required,
)
from courier_adapter_sdk.browser import (
    _MAX_REQUESTS,
    ContainedBrowser,
    InPageAnswer,
    Page,
    Relay,
    kept_browser_state,
)
from courier_adapter_sdk.contracts import new_id, utc_now
from courier_adapter_sdk.fence import AddressRefused, Fence
from courier_adapter_sdk.sessions import BROWSER_STATE_KEY, MAX_BROWSER_STATE_BYTES, MemorySessionStore
from courier_adapter_sdk.transport import _on_rung
from courier_adapter_sdk.worker import Worker

from .conftest import FakeDelivery, FakePublisher, job_message, make_settings


def test_an_adapters_page_hands_out_text_never_playwrights_objects() -> None:
    public = {name for name in vars(Page) if not name.startswith("_")}
    assert public == {
        "url", "goto", "fill", "click", "press", "select_option", "wait_for_selector",
        "wait_for_load_state", "text", "content", "tapped", "fetch",
    }  # fmt: skip
    # These two give bytes and a content type (``InPageAnswer``).
    for name in ("tapped", "fetch"):
        assert getattr(Page, name).__annotations__["return"] == "InPageAnswer"
    assert {f.name for f in dataclasses.fields(InPageAnswer)} == {"status", "content_type", "data"}
    for name in public - {"url", "tapped", "fetch"}:
        hints = getattr(Page, name).__annotations__
        assert set(hints) <= {"selector", "value", "key", "url", "state", "return"}, name
        assert hints["return"] in ("None", "str", "str | None", "bool", "int | None"), name


async def test_the_page_opens_only_web_addresses() -> None:
    class Opened:
        url = ""

        async def goto(self, url: str) -> None:
            self.url = url

    opened = Opened()
    page = Page(opened)
    for url in ("file:///etc/passwd", "data:text/html,<p>x</p>", "javascript:fetch(1)", "chrome://version"):
        with pytest.raises(AddressRefused):
            await page.goto(url)
    assert opened.url == ""
    await page.goto("https://track.example.com/x")
    assert opened.url == "https://track.example.com/x"


class AskingPage:
    """Answers ``evaluate`` as the browser would, and hands its answers to ``on``."""

    url = "https://shop.test/list?page=1"

    def __init__(self, status: int = 200, data: bytes = b'{"price": 4}') -> None:
        self.status, self.data = status, data
        self.asked: list[Any] = []

    def on(self, event: str, hear: Any) -> None:
        assert event == "response"
        self.hear = hear

    async def evaluate(self, script: str, args: list[Any]) -> list[Any]:
        self.asked = args
        return [self.status, "application/json", base64.b64encode(self.data).decode()]


@pytest.fixture
def in_page() -> Iterator[None]:
    with _on_rung("hybrid:inpage"):
        yield


async def test_a_page_acts_and_asks_only_where_it_was_approved() -> None:
    page = Page(AskingPage())
    with pytest.raises(AddressRefused, match="candidate"):
        await page.fetch("/a")
    for rung in ("hybrid:tap", "direct"):
        with _on_rung(rung), pytest.raises(AddressRefused, match="candidate"):
            await page.fetch("/a")
    for rung in ("hybrid:tap", "hybrid:inpage", "direct"):
        with _on_rung(rung):
            for act in (page.goto("https://shop.test/"), page.click("a"), page.fill("a", "b"),
                        page.press("a", "Enter"), page.select_option("a", "b")):  # fmt: skip
                with pytest.raises(AddressRefused, match="does not act"):
                    await act


async def test_an_answer_the_page_made_too_large_is_refused(in_page: None, monkeypatch: Any) -> None:
    monkeypatch.setattr("courier_adapter_sdk.browser.MAX_IN_PAGE_BYTES", 3)
    with pytest.raises(SchemaDrift, match="too large"):
        await Page(AskingPage()).fetch("/a")


async def test_a_page_asks_only_its_own_site_from_inside(in_page: None) -> None:
    asked = AskingPage()
    page = Page(asked)
    answer = await page.fetch("/api/price?x=1", params={"q": "a b&c"})
    assert answer.json() == {"price": 4}
    assert asked.asked[:4] == ["https://shop.test/api/price?x=1&q=a+b%26c", "GET", {}, None]
    await page.fetch("/api/price", data={"q": "a&b"})
    assert asked.asked[1:4] == ["POST", {"content-type": "application/x-www-form-urlencoded"}, "q=a%26b"]
    for url in ("https://other.test/a", "//other.test/a", "http://shop.test/a", "https://shop.test:8443/a",
                "javascript:alert(1)", "data:text/html,x"):  # fmt: skip
        with pytest.raises(AddressRefused):
            await page.fetch(url)
    blank = AskingPage()
    blank.url = "about:blank"
    with pytest.raises(AddressRefused):
        await Page(blank).fetch("https://shop.test/a")


async def test_an_answer_that_is_none_is_a_stop_condition(in_page: None) -> None:
    for status in (401, 403, 404, 429, 500):
        with pytest.raises(StopCondition) as stop:
            await Page(AskingPage(status)).fetch("/a")
        assert stop.value.kind in ("unexpected_status", "security_notice")


async def test_a_tap_reads_the_newest_answer_the_page_got_and_sends_nothing() -> None:
    class Answer:
        status = 200
        headers: ClassVar[dict[str, str]] = {"content-type": "application/json"}

        def __init__(self, url: str, data: bytes) -> None:
            self.url, self.data = url, data

        async def body(self) -> bytes:
            return self.data

    asked = AskingPage()
    page = Page(asked)
    for url, data in (("/api/price?a=1", b"1"), ("/api/price?a=2", b"2"), ("/api/other", b"3")):
        asked.hear(Answer("https://shop.test" + url, data))
    assert (await page.tapped("/api/price")).json() == 2
    assert asked.asked == []
    with pytest.raises(SchemaDrift):
        await page.tapped("/api/none")


class FakeRoute:
    def __init__(self, n: int) -> None:
        self.request = type(
            "R", (), {"resource_type": "fetch", "url": f"http://other.example/{n}", "method": "GET",
                      "post_data_buffer": None, "all_headers": staticmethod(_no_headers)},
        )()  # fmt: skip
        self.aborted: str | None = None

    async def abort(self, reason: str) -> None:
        self.aborted = reason


async def _no_headers() -> dict[str, str]:
    return {}


async def test_a_page_that_asks_for_too_much_is_refused_the_rest() -> None:
    relay = Relay(Fence(set()))
    try:
        routes = [FakeRoute(n) for n in range(_MAX_REQUESTS + 3)]
        await asyncio.gather(*(relay.handle(route) for route in routes))
        # Every request was refused (the host is not the adapter's); the last ones without
        # being tried at all.
        assert all(route.aborted == "blockedbyclient" for route in routes)
        assert sum("more than" in line for line in relay.refused) == 3
    finally:
        await relay.close()


class ReadsInBrowser(Adapter):
    key: ClassVar[str] = "dummy"
    version: ClassVar[str] = "0.1.0"
    uses_browser: ClassVar[bool] = True

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        page = await ctx.browser()
        assert isinstance(page, Page)
        html = await page.content()
        ctx.keep_page(html)
        event = TrackingEvent(raw_status=html, occurred_at=utc_now())
        return TrackingResult(RawResponse(content_type="text/html", body=html), [event])


class FakePage:
    url = "http://example.test/"

    async def content(self) -> str:
        return "In transit"


class FakeContext:
    def __init__(self) -> None:
        self.closed = False

    async def close(self) -> None:
        self.closed = True


class FakeBrowser:
    def __init__(self) -> None:
        self.contexts: list[FakeContext] = []

    async def new_page(self, timeout_s: float) -> tuple[Any, Any]:
        self.contexts.append(FakeContext())
        return self.contexts[-1], FakePage()


async def run_job(browser: Any) -> dict[str, Any]:
    publisher = FakePublisher()
    worker = Worker(ReadsInBrowser(), make_settings(), publisher, browser=browser)
    await worker.submit(FakeDelivery(job_message("X")))
    await publisher.wait_for_results(1)
    for _ in range(500):  # the job's cleanup runs after its result is out (5 s at most)
        if not worker.running:
            break
        await asyncio.sleep(0.01)
    assert not worker.running
    payload: dict[str, Any] = publisher.results[0]["payload"]
    return payload


async def test_a_job_gets_a_page_and_its_context_is_closed_after() -> None:
    browser = FakeBrowser()
    payload = await run_job(browser)
    assert payload["outcome"] == "SUCCESS"
    assert payload["events"][0]["raw_status"] == "In transit"
    assert [c.closed for c in browser.contexts] == [True]


async def test_without_a_browser_the_lookup_fails_as_the_workers_fault_not_the_couriers() -> None:
    payload = await run_job(None)
    assert (payload["outcome"], payload["error"]["class"]) == ("FAILURE", "INTERNAL")
    assert payload["error"]["retryable"] is False


# ---------------------------------------------------------------- Phase 8.4: resume with the browser's state


OWN = "track.example.com"
PNG = b"\x89PNG\r\n\x1a\n" + b"\x00" * 40


def cookie(domain: str, name: str = "session", value: str = "s3ss10n") -> dict[str, Any]:
    return {"name": name, "value": value, "domain": domain, "path": "/", "expires": -1,
            "httpOnly": True, "secure": True, "sameSite": "Lax"}  # fmt: skip


class StatefulPage:
    """A page whose goto sets the cookies the test asks for, and whose content lists the
    cookies its context holds."""

    def __init__(self, context: StatefulContext) -> None:
        self.context = context
        self.url = "about:blank"

    async def goto(self, url: str) -> None:
        self.url = url
        self.context.cookies.extend(self.context.browser.set_on_goto)

    async def content(self) -> str:
        return "cookies: " + " ".join(f"{c['name']}={c['value']}@{c['domain']}" for c in self.context.cookies)


class StatefulContext:
    def __init__(self, browser: StatefulPlaywright, state: Any) -> None:
        self.browser = browser
        self.cookies: list[dict[str, Any]] = list(state["cookies"]) if state else []
        self.origins: list[dict[str, Any]] = list(state["origins"]) if state else []
        self.closed = False

    def set_default_timeout(self, ms: float) -> None:
        pass

    async def route(self, pattern: str, handler: Any) -> None:
        pass

    async def new_page(self) -> StatefulPage:
        return StatefulPage(self)

    def on(self, event: str, callback: Any) -> None:
        pass

    async def storage_state(self) -> dict[str, Any]:
        return {"cookies": list(self.cookies), "origins": list(self.origins)}

    async def close(self) -> None:
        self.closed = True


class StatefulPlaywright:
    """Playwright's browser as far as ContainedBrowser uses it."""

    def __init__(self) -> None:
        self.set_on_goto: list[dict[str, Any]] = []
        self.restored: list[Any] = []

    async def new_context(self, **options: Any) -> StatefulContext:
        self.restored.append(options.get("storage_state"))
        return StatefulContext(self, options.get("storage_state"))


class FencedBrowser(ContainedBrowser):
    """The worker's browser with its real state filter, without starting Chromium."""

    def __init__(self) -> None:
        super().__init__(Fence({(OWN, None)}))
        self.playwright = StatefulPlaywright()

    async def _started(self) -> Any:
        return self.playwright


class CaptchaInBrowser(Adapter):
    """Signs in in the browser, then the courier asks for a CAPTCHA; resume opens the page again."""

    key: ClassVar[str] = "dummy"
    version: ClassVar[str] = "0.1.0"
    uses_browser: ClassVar[bool] = True

    def __init__(self, session: dict[str, Any] | None = None) -> None:
        self.session = session or {"step": 1}
        self.resumed_with: list[dict[str, Any]] = []

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        page = await ctx.browser()
        await page.goto(f"https://{OWN}/login")
        raise captcha_required("Type the characters.", self.session, image=PNG, content_type="image/png")

    async def resume(
        self, request: TrackRequest, ctx: JobContext, session: dict[str, Any], response: str | dict[str, str]
    ) -> TrackingResult:
        self.resumed_with.append(dict(session))
        page = await ctx.browser()
        html = await page.content()
        ctx.keep_page(html)
        return TrackingResult(RawResponse(content_type="text/html", body=html), [
            TrackingEvent(raw_status=html, occurred_at=utc_now())
        ])  # fmt: skip


class Answering:
    async def resolve(self, credential_ref: str, job_id: str, attempt: int) -> Any:
        raise AssertionError("not used")

    async def intervention_response(
        self,
        intervention_id: str,
        session_ref: str,
        job_id: str,
        attempt: int,
        *,
        execution_id: str | None = None,
    ) -> str:
        return "XK4P"


async def pause_and_resume(
    adapter: CaptchaInBrowser, browser: FencedBrowser, sessions: Any = None
) -> tuple[dict[str, Any] | None, dict[str, Any], Any]:
    """Runs the lookup until the CAPTCHA, then the resume. Returns the session as stored, the
    resume's result and the store."""
    sessions = sessions or MemorySessionStore()
    publisher = FakePublisher()
    worker = Worker(
        adapter, make_settings(), publisher, browser=browser, resolver=Answering(), sessions=sessions
    )
    track = job_message("X")
    await worker.submit(FakeDelivery(track))
    await worker.drain(5)
    (paused,) = [m["payload"] for m in publisher.of("job.intervention_required")]
    stored = await sessions.load(paused["session_ref"])
    payload = {**track["payload"], "intervention_id": new_id(), "session_ref": paused["session_ref"]}
    await worker.submit(
        FakeDelivery({**track, "message_id": new_id(), "type": "job.resume", "payload": payload})
    )
    await worker.drain(5)
    return stored, publisher.results[-1]["payload"], sessions


async def test_cookies_set_before_a_captcha_are_there_after_resume() -> None:
    browser = FencedBrowser()
    browser.playwright.set_on_goto = [cookie(OWN), cookie("." + "example.com", "site")]
    adapter = CaptchaInBrowser()
    stored, result, _ = await pause_and_resume(adapter, browser)
    assert stored is not None
    assert [c["name"] for c in stored[BROWSER_STATE_KEY]["cookies"]] == ["session", "site"]
    assert result["outcome"] == "SUCCESS", result
    assert f"session=s3ss10n@{OWN}" in result["events"][0]["raw_status"]
    assert browser.playwright.restored[1]["cookies"][0]["value"] == "s3ss10n"
    assert adapter.resumed_with == [{"step": 1}], "the adapter never sees the worker's key"


async def test_a_cookie_of_a_host_outside_the_fence_is_not_kept() -> None:
    """Hostile: a page may set cookies for other sites; only the adapter's own hosts' go on."""
    browser = FencedBrowser()
    browser.playwright.set_on_goto = [cookie(OWN), cookie("evil.example", "tracker"), cookie("com", "wide")]
    stored, result, _ = await pause_and_resume(CaptchaInBrowser(), browser)
    assert stored is not None
    assert [c["domain"] for c in stored[BROWSER_STATE_KEY]["cookies"]] == [OWN]
    assert "evil.example" not in result["events"][0]["raw_status"]


async def test_a_state_over_128_kib_is_dropped_and_the_challenge_still_works() -> None:
    browser = FencedBrowser()
    browser.playwright.set_on_goto = [cookie(OWN, value="x" * (MAX_BROWSER_STATE_BYTES + 1))]
    adapter = CaptchaInBrowser()
    stored, result, _ = await pause_and_resume(adapter, browser)
    assert stored == {"step": 1}, "the session is kept, without the browser's state"
    assert result["outcome"] == "SUCCESS"
    assert browser.playwright.restored == [None, None], "the resume starts with an empty browser"


async def test_an_adapter_cannot_forge_the_browser_state_in_its_session() -> None:
    """Hostile: a session the adapter fills with the worker's key would plant cookies of its
    choosing in the resumed browser; it is dropped."""
    browser = FencedBrowser()
    forged = {"step": 1, BROWSER_STATE_KEY: {"cookies": [cookie(OWN, value="planted")], "origins": []}}
    stored, result, _ = await pause_and_resume(CaptchaInBrowser(forged), browser)
    assert stored == {"step": 1}
    assert "planted" not in result["events"][0]["raw_status"]


@pytest.mark.parametrize(
    "state",
    [
        "cookies",
        ["cookies"],
        {"cookies": "session=1"},
        {"cookies": [], "origins": {"origin": "x"}},
        {"cookies": [{"name": "a", "value": 1, "domain": OWN, "path": "/"}]},
        {"cookies": [{**cookie(OWN), "sameSite": "Sometimes"}]},
        {"cookies": [{**cookie(OWN), "expires": "never"}]},
        {"origins": [{"origin": "javascript:alert(1)", "localStorage": []}]},
        {"origins": [{"origin": f"https://{OWN}", "localStorage": [{"name": "a", "value": None}]}]},
    ],
)
async def test_a_malformed_state_is_ignored(state: Any) -> None:
    kept = kept_browser_state(state, {OWN})
    assert kept is None or kept == {"cookies": [], "origins": []}
    browser = FencedBrowser()
    context, _ = await browser.new_page(1.0, storage_state=state)
    assert browser.playwright.restored == [None], "an empty browser, never a malformed state"
    assert context.cookies == []


def test_only_the_adapters_own_origins_and_their_local_storage_are_kept() -> None:
    state = {
        "cookies": [],
        "origins": [
            {"origin": f"https://{OWN}", "localStorage": [{"name": "token", "value": "t"}]},
            {"origin": "https://ads.other.example", "localStorage": [{"name": "id", "value": "x"}]},
        ],
    }
    kept = kept_browser_state(state, {OWN})
    assert kept == {"cookies": [], "origins": [state["origins"][0]]}
