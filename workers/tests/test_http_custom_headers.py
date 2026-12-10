"""A courier's own key header at run time (Phase 5): an adapter fetches a short-lived key on
every lookup and sends it in whatever header the courier's page uses (SkyKing's KeyValue).

The SDK needs no new rule for this: ``ctx.http()`` takes any header name, and the fence decides
only where a request may go. These tests prove both halves.
"""

from __future__ import annotations

import http.server
import threading
from collections.abc import Iterator
from typing import Any, ClassVar

import httpx
import pytest

from courier_adapter_sdk.context import JobContext
from courier_adapter_sdk.contracts import new_id
from courier_adapter_sdk.fence import AddressRefused, Fence, fenced_transport
from courier_adapter_sdk.logging import get_logger

KEY = "invented-key-0001"


def courier(seen: list[httpx.Request]) -> httpx.MockTransport:
    def answer(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        if request.url.path == "/key":
            return httpx.Response(200, json={"k": KEY})
        return httpx.Response(200, json={"events": [], "key_seen": request.headers.get("keyvalue")})

    return httpx.MockTransport(answer)


def fenced_context(seen: list[httpx.Request]) -> tuple[JobContext, httpx.AsyncClient]:
    """A job's client whose requests pass the fence of an adapter naming only api.test.invalid."""
    ctx = JobContext(new_id(), 1, new_id(), 0, new_id(), get_logger())
    fence = Fence({("api.test.invalid", None)})
    return ctx, ctx.http(transport=fenced_transport(fence, courier(seen)))


async def lookup(client: httpx.AsyncClient, host: str) -> httpx.Response:
    """What an adapter does on every lookup: fetch the key, then send it in the custom header."""
    key = (await client.get(f"https://{host}/key")).json()["k"]
    return await client.get(f"https://{host}/track", headers={"KeyValue": key})


async def test_an_adapter_sends_a_key_it_fetched_in_a_custom_header() -> None:
    seen: list[httpx.Request] = []
    ctx, client = fenced_context(seen)
    try:
        reply = await lookup(client, "api.test.invalid")
        assert reply.json()["key_seen"] == KEY
        assert seen[-1].headers["KeyValue"] == KEY
    finally:
        await ctx._close(1.0)


async def test_the_same_request_to_another_host_is_refused_by_the_fence() -> None:
    seen: list[httpx.Request] = []
    ctx, client = fenced_context(seen)
    try:
        with pytest.raises(AddressRefused):
            await lookup(client, "evil.test.invalid")
        assert seen == [], "nothing reached the other host"
    finally:
        await ctx._close(1.0)


class _Courier(http.server.BaseHTTPRequestHandler):
    """A courier on this machine that notes every request it gets."""

    got: ClassVar[list[str]] = []

    def do_GET(self) -> None:
        self.got.append(self.path)
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(b"{}")

    def log_message(self, *args: Any) -> None:
        pass


@pytest.fixture
def local_courier() -> Iterator[int]:
    _Courier.got = []
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Courier)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield server.server_address[1]
    server.shutdown()


@pytest.mark.parametrize("value", [f"{KEY}\r\nX-Injected: 1", f"{KEY}\nHost: evil.test.invalid"])
async def test_a_header_value_with_a_line_break_raises_and_nothing_is_sent(
    local_courier: int, value: str
) -> None:
    """Over a real connection (the worker's fenced one): the line break never reaches the wire."""
    ctx = JobContext(new_id(), 1, new_id(), 0, new_id(), get_logger())
    client = ctx.http(transport=fenced_transport(Fence({("127.0.0.1", local_courier)}), None))
    try:
        assert (await client.get(f"http://127.0.0.1:{local_courier}/key")).status_code == 200
        with pytest.raises(httpx.LocalProtocolError):
            await client.get(f"http://127.0.0.1:{local_courier}/track", headers={"KeyValue": value})
        assert _Courier.got == ["/key"], "the request with the line break never left"
    finally:
        await ctx._close(1.0)
