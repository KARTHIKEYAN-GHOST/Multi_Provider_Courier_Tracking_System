"""Review_1 part 3d: a browser for adapters that need one, fenced like their HTTP clients.

The real browser is tried in test_browser_contained.py: it cannot run inside the deploy gate's
sandbox, so the gate runs it on the host (deploy_gate.HOST_TESTS)."""

from __future__ import annotations

import asyncio
from typing import Any, ClassVar

import pytest

from courier_adapter_sdk import Adapter, JobContext, RawResponse, TrackingEvent, TrackingResult, TrackRequest
from courier_adapter_sdk.browser import (
    _MAX_REQUESTS,
    Page,
    Relay,
)
from courier_adapter_sdk.contracts import utc_now
from courier_adapter_sdk.fence import AddressRefused, Fence
from courier_adapter_sdk.worker import Worker

from .conftest import FakeDelivery, FakePublisher, job_message, make_settings


def test_an_adapters_page_hands_out_text_never_playwrights_objects() -> None:
    public = {name for name in vars(Page) if not name.startswith("_")}
    assert public == {
        "url", "goto", "fill", "click", "press", "select_option", "wait_for_selector",
        "wait_for_load_state", "text", "content",
    }  # fmt: skip
    for name in public - {"url"}:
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
