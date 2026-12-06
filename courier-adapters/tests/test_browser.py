"""Review_1 part 3d: a browser for adapters that need one, fenced like their HTTP clients."""

from __future__ import annotations

import asyncio
import os
import shutil
from pathlib import Path
from typing import Any, ClassVar

import pytest

from courier_adapter_sdk import Adapter, JobContext, RawResponse, TrackingEvent, TrackingResult, TrackRequest
from courier_adapter_sdk.browser import (
    _MAX_REQUESTS,
    BrowserUnavailable,
    ContainedBrowser,
    Page,
    Relay,
    headless_shell,
)
from courier_adapter_sdk.contracts import utc_now
from courier_adapter_sdk.fence import AddressRefused, Fence
from courier_adapter_sdk.worker import Worker

from .conftest import FakeDelivery, FakePublisher, job_message, make_settings


class Site:
    """A tiny HTTP server on 127.0.0.1 that records every request head. ``/api`` answers
    "Shipped by script", ``/hop`` redirects to ``/api`` on another port, ``/home`` redirects
    to ``/api`` here; every other path answers ``page``."""

    def __init__(self, page: bytes) -> None:
        self.page = page
        self.heads: list[str] = []
        self.port = 0
        self._server: asyncio.Server | None = None

    @property
    def other(self) -> int:
        return self.port + 1 if self.port < 65535 else self.port - 1

    async def __aenter__(self) -> Site:
        self._server = await asyncio.start_server(self._serve, "127.0.0.1", 0)
        self.port = self._server.sockets[0].getsockname()[1]
        return self

    async def __aexit__(self, *_: object) -> None:
        assert self._server is not None
        self._server.close()

    async def _serve(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            head = await reader.readuntil(b"\r\n\r\n")
            self.heads.append(head.decode("latin-1"))
            path = head.split(b" ", 2)[1]
            extra = ""
            if path == b"/api":
                status, body = "200 OK", b"Shipped by script"
            elif path in (b"/hop", b"/home"):
                port = self.other if path == b"/hop" else self.port
                status, body, extra = "302 Found", b"", f"Location: http://127.0.0.1:{port}/api\r\n"
            else:
                status = "200 OK"
                body = self.page.replace(b"{port}", str(self.port).encode()).replace(
                    b"{other}", str(self.other).encode()
                )
            writer.write(
                f"HTTP/1.1 {status}\r\nContent-Type: text/html\r\nConnection: close\r\n{extra}".encode()
                + f"Content-Length: {len(body)}\r\n\r\n".encode()
                + body
            )
            await writer.drain()
        except (asyncio.IncompleteReadError, ConnectionError):
            pass
        finally:
            writer.close()


def browser_available() -> bool:
    if shutil.which("bwrap") is None:
        return False
    try:
        headless_shell()
        import playwright  # noqa: F401
    except (BrowserUnavailable, ImportError):
        return False
    return True


needs_browser = pytest.mark.skipif(
    not browser_available(), reason="no bubblewrap, playwright or Chromium here"
)


def browser_namespaces() -> set[str]:
    """The network namespaces of the running Chromium processes (not of bubblewrap, which
    names Chromium among its arguments)."""
    found = set()
    for entry in Path("/proc").iterdir():
        try:
            program = (entry / "cmdline").read_bytes().split(b"\0", 1)[0]
            if entry.name.isdigit() and program.endswith(b"/chrome-headless-shell"):
                found.add(os.readlink(entry / "ns" / "net"))
        except OSError:
            continue
    return found


PAGE = (
    b"<html><body><p id='t'>loading</p><p id='h'>-</p><p id='w'>-</p>"
    b"<img src='http://127.0.0.1:{port}/x.png'>"
    b"<script>"
    b"fetch('/api').then((r) => r.text()).then((t) => { document.getElementById('t').textContent = t; });"
    b"fetch('/home').then((r) => r.text()).then((t) => { document.getElementById('h').textContent = t; });"
    b"fetch('/hop').catch(() => {});"
    b"fetch('http://127.0.0.1:{other}/x').catch(() => {});"
    b"fetch('http://169.254.169.254/').catch(() => {});"
    # Not relayed: only a network of the browser's own could carry it, and there is none.
    b"const w = new WebSocket('ws://127.0.0.1:{port}/ws');"
    b"w.onerror = () => { document.getElementById('w').textContent = 'no network'; };"
    b"</script></body></html>"
)


@needs_browser
async def test_the_contained_browser_reaches_only_the_adapters_address(tmp_path: Path) -> None:
    async with Site(PAGE) as running:
        browser = ContainedBrowser(Fence({("127.0.0.1", running.port)}))
        try:
            try:
                context, page = await browser.new_page(20)
            except BrowserUnavailable as error:
                pytest.skip(f"the browser cannot start here: {error}")
            await page.goto(f"http://127.0.0.1:{running.port}/track")
            # Chromium has no network of its own: every process of it is in another network
            # namespace than the worker.
            ours = os.readlink("/proc/self/ns/net")
            theirs = browser_namespaces()
            assert theirs, "no browser process found"
            assert ours not in theirs
            await page.wait_for_function("document.getElementById('w').textContent === 'no network'")
            await page.wait_for_function("document.getElementById('h').textContent !== '-'")
            assert await page.inner_text("#t") == "Shipped by script"
            assert await page.inner_text("#h") == "Shipped by script", "a redirect here is followed"
            await page.wait_for_timeout(300)
            await context.close()
            await asyncio.sleep(0.1)  # the relay reports when its context closes
            refused = " ".join(browser.refused)
            assert f"/hop (the adapter may not reach 127.0.0.1:{running.other})" in refused, (
                "a redirect elsewhere is checked again"
            )
            assert f"127.0.0.1:{running.other}/x" in refused
            assert "169.254.169.254" in refused
            paths = sorted(head.split(" ", 2)[1] for head in running.heads)
            assert paths == ["/api", "/api", "/home", "/hop", "/track"], "no picture, no WebSocket"
            # A fresh context each time: nothing carried over.
            context, page = await browser.new_page(20)
            await page.goto(f"http://127.0.0.1:{running.port}/again")
            await page.evaluate("document.cookie = 'kept=1'")
            await context.close()
            context, page = await browser.new_page(20)
            await page.goto(f"http://127.0.0.1:{running.port}/again")
            assert await page.evaluate("document.cookie") == ""
            await context.close()
        finally:
            await browser.close()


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


def test_the_seccomp_filter_is_the_same_as_the_ai_repair_services() -> None:
    ours = Path(__file__).parents[1] / "courier_adapter_sdk" / "seccomp.py"
    theirs = Path(__file__).parents[2] / "courier-ai-repair" / "ai_repair" / "seccomp.py"
    if not theirs.exists():
        pytest.skip("the AI repair service is not next to this checkout")
    assert ours.read_text() == theirs.read_text(), "keep the two copies the same"
