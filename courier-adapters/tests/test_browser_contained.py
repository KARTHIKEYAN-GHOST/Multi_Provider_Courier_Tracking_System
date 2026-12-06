"""Review_1 part 3d: the real browser, contained: no network of its own, every request through
the adapter's fence.

It needs bubblewrap, Playwright and its Chromium (make setup-browser), and cannot run inside the
deploy gate's sandbox: the gate runs it on the host (deploy_gate.HOST_TESTS), where a skipped
test counts as a failure like everywhere it runs."""

from __future__ import annotations

import asyncio
import os
import shutil
from pathlib import Path

import pytest

from courier_adapter_sdk.browser import BrowserUnavailable, ContainedBrowser, headless_shell
from courier_adapter_sdk.fence import Fence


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
