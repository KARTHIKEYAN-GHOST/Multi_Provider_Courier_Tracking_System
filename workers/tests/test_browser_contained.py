"""Review_1 part 3d: the real browser, contained: no network of its own, every request through
the adapter's fence.

It needs bubblewrap, Playwright and its Chromium (make setup-browser), and cannot run inside the
deploy gate's sandbox: the gate runs it on the host (deploy_gate.HOST_TESTS), where a skipped
test counts as a failure like everywhere it runs."""

from __future__ import annotations

import asyncio
import contextlib
import os
import re
import shutil
from pathlib import Path
from typing import Any, cast

import pytest

from courier_adapter_sdk.base import Adapter, TrackingResult, TrackRequest
from courier_adapter_sdk.browser import BrowserUnavailable, ContainedBrowser, headless_shell
from courier_adapter_sdk.context import JobContext
from courier_adapter_sdk.contracts import new_id
from courier_adapter_sdk.fence import AddressRefused, Fence
from courier_adapter_sdk.logging import get_logger
from courier_adapter_sdk.transport import Step, _on_rung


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
            if path.split(b"?")[0] == b"/api":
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


def _parent(pid: int) -> int:
    """The parent of process ``pid`` (0 when it is gone)."""
    try:
        status = Path(f"/proc/{pid}/status").read_text()
    except OSError:
        return 0
    return next((int(line.split()[1]) for line in status.splitlines() if line.startswith("PPid:")), 0)


def _started_by_this_test(pid: int) -> bool:
    """Whether process ``pid`` descends from this test's process."""
    ours, seen = os.getpid(), 0
    while pid > 1 and seen < 64:
        if pid == ours:
            return True
        pid, seen = _parent(pid), seen + 1
    return False


def browser_namespaces() -> set[str]:
    """The network namespaces of the Chromium processes this test started (not of bubblewrap,
    which names Chromium among its arguments). Only its own: another browser on the machine,
    such as the AI repair service's agent exploring a site, is no part of the test and made it
    fail while an automatic update checked (bug fixes 2026-12-06)."""
    found = set()
    for entry in Path("/proc").iterdir():
        try:
            if not entry.name.isdigit():
                continue
            program = (entry / "cmdline").read_bytes().split(b"\0", 1)[0]
            if program.endswith(b"/chrome-headless-shell") and _started_by_this_test(int(entry.name)):
                found.add(os.readlink(entry / "ns" / "net"))
        except OSError:
            continue
    return found


def test_a_browser_this_test_did_not_start_is_not_counted(tmp_path: Path) -> None:
    """Bug fixes 2026-12-06: another program's headless Chromium (here a stand-in running under
    its name, left behind by a shell that ended) sat in this machine's network and failed the
    test."""
    import signal
    import subprocess
    import sys
    import time

    name = str(tmp_path / "chrome-headless-shell")
    pid_file = tmp_path / "pid"
    script = '(exec -a "$0" "$1" -c "import time; time.sleep(30)") >/dev/null 2>&1 & echo $! > "$2"'
    subprocess.run(["bash", "-c", script, name, sys.executable, str(pid_file)], check=True)
    pid = int(pid_file.read_text())
    try:
        running = False
        for _ in range(100):  # until it runs under that name
            with contextlib.suppress(OSError):
                running = Path(f"/proc/{pid}/cmdline").read_bytes().startswith(name.encode() + b"\0")
            if running:
                break
            time.sleep(0.02)
        assert running, "the stand-in runs"
        assert not _started_by_this_test(pid), "its shell ended: it is no descendant of the test"
        assert browser_namespaces() == set()
    finally:
        with contextlib.suppress(OSError):
            os.kill(pid, signal.SIGKILL)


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


ASKING = (
    b"<html><body><form><input type='hidden' name='k' value='Zq81bX0aLm4'></form>"
    b"<button onclick=\"fetch('/api?lang=en&q=' + encodeURIComponent('blue pen') + '&k='"
    b" + document.querySelector('input').value).then((r) => r.text())"
    b".then((t) => { document.getElementById('t').textContent = t; })\">Ask</button>"
    b"<p id='t'></p></body></html>"
)


class _Shadow:
    """The Engine's answer: compare the in-page way."""

    async def transport_plan(self, *_: object) -> dict[str, object]:
        return {"mode": "shadow", "transport": "hybrid:inpage", "budgetMs": 10_000}


@needs_browser
async def test_a_step_is_compared_in_the_page_and_its_request_is_explained() -> None:
    """DAF Phase 16: the page's own button, then the same request from inside the page; both
    through the fence, and every value of it known without one being written down."""
    async with Site(ASKING) as running:
        browser = ContainedBrowser(Fence({("127.0.0.1", running.port)}))
        ctx = JobContext(
            new_id(),
            1,
            new_id(),
            0,
            new_id(),
            get_logger(),
            None,
            cast(Any, _Shadow()),
            _browser=browser,
        )
        ctx._journal_v2.param("q", "blue pen")
        try:
            try:
                page = await ctx.browser()
            except BrowserUnavailable as error:
                pytest.skip(f"the browser cannot start here: {error}")
            await page.goto(f"http://127.0.0.1:{running.port}/form")

            async def by_hand() -> str:
                await page.click("button")
                for _ in range(100):
                    if said := await page.text("#t"):
                        return said
                    await asyncio.sleep(0.05)
                raise AssertionError("no answer")

            async def in_page() -> str:
                key = re.findall(r"value=\"(\w+)\"", await page.content())[0]
                answer = await page.fetch("/api", params={"lang": "en", "q": "blue pen", "k": key})
                return answer.text()

            step = Step(browser=by_hand, candidate=in_page, constants={"lang": "en"})
            assert await ctx.step("read", "read", step) == "Shipped by script"
            assert (await page.tapped("/api")).text() == "Shipped by script"
            await asyncio.sleep(0.1)
            telemetry = ctx._telemetry()
            (attempt,) = telemetry["transport"]
            assert (attempt["outcome"], attempt["sent"]) == ("equal", True), attempt
            asked = [x for x in telemetry["journal"] if x["phase"] == "request" and x["step"] == "read"]
            assert [x["path_template"] for x in asked] == ["/api", "/api"], "the page's and the probe's"
            known = set(telemetry["run_params"].values()) | {
                f["fp"] for x in telemetry["journal"] if x["phase"] == "response" for f in x["fields"]
            }
            for line in asked:
                assert {f["name"] for f in line["fields"]} == {"lang", "q", "k"}
                assert {f["fp"] for f in line["fields"]} <= known, "every value is explained"
            assert sum("GET /api?" in head for head in running.heads) == 2
            with pytest.raises(AddressRefused, match="own site"), _on_rung("hybrid:inpage"):
                await page.fetch(f"http://127.0.0.1:{running.other}/x")
        finally:
            await ctx._close(5)
            await browser.close()


@needs_browser
async def test_the_full_checks_pass_with_the_real_browser_and_ask_no_site() -> None:
    """DAF Phase 17."""
    from courier_adapter_sdk import preflight

    class Looker(Adapter):
        key = "looker"
        version = "1.0.0"
        uses_browser = True
        start_page_has = ("#made", "#absent")

        async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
            raise AssertionError("no work here")

    page = b"<p id=x></p><script>document.getElementById('x').innerHTML = '<b id=made>1</b>'</script>"
    async with Site(page) as running:
        Looker.start_page = f"http://127.0.0.1:{running.port}/start"
        browser = ContainedBrowser(Fence({("127.0.0.1", running.port)}))
        try:
            done = await preflight.check(Looker(), "full", browser)
            assert [(s.name, s.result, s.detail) for s in done.suites if s.result != "passed"] == []
            assert "browser" in {s.name for s in done.suites}
            assert running.heads == []
            # What a script draws is seen, what is not there is named, and one page was asked for.
            seen = await preflight.look(Looker(), browser)
            assert seen is not None
            assert (seen.result, seen.missing) == ("changed", ("#absent",))
            assert len([h for h in running.heads if h.startswith("GET /start ")]) == 1
        finally:
            await browser.close()


@needs_browser
async def test_a_browser_that_does_not_close_leaves_nothing_behind(monkeypatch: pytest.MonkeyPatch) -> None:
    """DAF Phase 17: each step of the stop has its own time, then the driver is killed."""
    from courier_adapter_sdk import browser as module

    monkeypatch.setattr(module, "STOP_STEP_S", 0.2)

    async def never() -> None:
        await asyncio.sleep(60)

    browser = ContainedBrowser(Fence(set()))
    await browser.new_page(20)
    work, driver = browser._work, cast(Any, browser)._playwright
    assert work is not None
    assert browser_namespaces()
    monkeypatch.setattr(browser._browser, "close", never)
    monkeypatch.setattr(driver, "stop", never)
    async with asyncio.timeout(5):
        await browser.close()
    assert not work.exists()
    for _ in range(100):
        if not browser_namespaces():
            break
        await asyncio.sleep(0.05)
    assert browser_namespaces() == set()
