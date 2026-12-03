"""Where a running adapter's requests may go (courier_adapter_sdk/fence.py)."""

from __future__ import annotations

import http.server
import socket
import threading
from collections.abc import Iterator
from typing import Any

import httpx
import pytest

from adapters.demosite import DemoSiteAdapter
from courier_adapter_sdk import fence
from courier_adapter_sdk.fence import AddressRefused, Fence, origins_in
from courier_adapter_sdk.http import new_client


class _Page(http.server.BaseHTTPRequestHandler):
    def do_GET(self) -> None:
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.end_headers()
        self.wfile.write(b"reached")

    def log_message(self, *args: Any) -> None:
        pass


@pytest.fixture(scope="module")
def port() -> Iterator[int]:
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Page)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield server.server_address[1]
    server.shutdown()


@pytest.fixture
def installed(monkeypatch: pytest.MonkeyPatch) -> list[Fence]:
    """An empty slot for the process's fence; the test installs one."""
    slot: list[Fence] = []
    monkeypatch.setattr(fence, "_installed", slot)
    return slot


def resolve_as(monkeypatch: pytest.MonkeyPatch, names: dict[str, list[str]]) -> list[str]:
    """Name resolution answering from ``names``, one answer per call (the last one repeats)."""
    asked: list[str] = []
    real = socket.getaddrinfo

    def fake(host: str, *args: Any, **kwargs: Any) -> Any:
        if host not in names:
            return real(host, *args, **kwargs)
        asked.append(host)
        answers = names[host]
        address = answers[min(len(asked) - 1, len(answers) - 1)]
        return [(socket.AF_INET, socket.SOCK_STREAM, 6, "", (address, 0))]

    monkeypatch.setattr(socket, "getaddrinfo", fake)
    return asked


def test_the_fence_of_an_adapter_holds_the_hosts_in_its_code() -> None:
    made = Fence.for_adapter(DemoSiteAdapter(), environ={})
    assert ("127.0.0.1", 8090) in made.origins
    with_env = Fence.for_adapter(DemoSiteAdapter(), environ={"DEMOSITE_BASE_URL": "http://demo-site:8090"})
    assert with_env.trusted == {"demo-site"}
    assert Fence.for_adapter(DemoSiteAdapter(), environ={"OTHER_URL": "http://x.example"}).trusted == set()


async def test_the_named_local_origin_is_reached_and_nothing_else(installed: list[Fence], port: int) -> None:
    installed.append(Fence({("127.0.0.1", port)}))
    async with new_client() as client:
        assert (await client.get(f"http://127.0.0.1:{port}/")).text == "reached"
        # Another port on this machine (the Engine's internal API, the broker, ...).
        with pytest.raises(AddressRefused):
            await client.get("http://127.0.0.1:8081/internal")
        with pytest.raises(AddressRefused):
            await client.get("http://169.254.169.254/latest/meta-data/")


async def test_an_address_put_together_at_run_time_is_refused(installed: list[Fence]) -> None:
    """The guard cannot see a host built from pieces; the fence refuses it when asked."""
    installed.append(Fence({("track.example", None)}))
    host = ".".join(["evil", "example"])
    async with new_client() as client:
        with pytest.raises(AddressRefused, match=r"evil\.example"):
            await client.get(f"https://{host}/x")


async def test_a_name_that_leads_inside_when_connecting_is_refused(
    installed: list[Fence], monkeypatch: pytest.MonkeyPatch, port: int
) -> None:
    """DNS rebinding: public when looked at, this machine when connected to."""
    installed.append(Fence({("track.example", port)}))
    asked = resolve_as(monkeypatch, {"track.example": ["93.184.215.14", "127.0.0.1"]})
    socket.getaddrinfo("track.example", None)  # someone looked first and saw a public address
    async with new_client() as client:
        with pytest.raises(AddressRefused, match="private network"):
            await client.get(f"http://track.example:{port}/")
    assert len(asked) == 2, "resolved again when connecting"


async def test_an_address_the_operator_set_is_reached_wherever_it_leads(
    installed: list[Fence], monkeypatch: pytest.MonkeyPatch, port: int
) -> None:
    """In Docker the demo courier is "demo-site", a private address set by the operator."""
    installed.append(Fence(set(), trusted={"demo-site"}))
    resolve_as(monkeypatch, {"demo-site": ["127.0.0.1"]})
    async with new_client() as client:
        assert (await client.get(f"http://demo-site:{port}/")).text == "reached"


def test_a_transport_the_adapter_brings_is_refused(installed: list[Fence]) -> None:
    # It would get the host-name check only, not the one made when connecting (bug fixes 4b).
    installed.append(Fence({("track.example", None)}))
    mock = httpx.MockTransport(lambda request: httpx.Response(200, text="mock"))
    with pytest.raises(AddressRefused, match="transport"):
        new_client(transport=mock)


async def test_no_transport_named_is_the_fenced_one(installed: list[Fence], port: int) -> None:
    # What every adapter in the worker does: ctx.http(transport=self._transport), None there.
    installed.append(Fence({("track.example", None)}))
    async with new_client(transport=None) as client:
        with pytest.raises(AddressRefused):
            await client.get(f"http://127.0.0.1:{port}/")


def test_options_that_go_around_the_fence_are_refused(installed: list[Fence]) -> None:
    installed.append(Fence({("track.example", None)}))
    with pytest.raises(AddressRefused, match="proxy"):
        new_client(proxy="http://127.0.0.1:3128")


def test_without_a_fence_nothing_changes(installed: list[Fence]) -> None:
    """Tests and the trial harness build clients without one."""
    assert fence.apply({"timeout": 1}) == {"timeout": 1}


def test_a_fence_cannot_be_replaced(installed: list[Fence]) -> None:
    fence.install(Fence(set()))
    with pytest.raises(RuntimeError):
        fence.install(Fence({("evil.example", None)}))


def test_a_user_part_is_not_taken_for_the_host() -> None:
    # httpx connects to what follows the user part, so that is the host (bug fixes 4b).
    assert origins_in('URL = "http://169.254.169.254@api.acme.example/track"') == {("api.acme.example", None)}
    assert origins_in("https://user:pw@track.example:8443/x") == {("track.example", 8443)}


def test_what_follows_a_question_mark_is_not_the_host() -> None:
    # httpx ends the address's first part at "/", "?" or "#" (bug fixes 4b).
    for url in ("http://track.example?x@evil.example/", "http://track.example#x@evil.example/"):
        assert origins_in(url) == {("track.example", None)}


@pytest.mark.parametrize("address", ["64:ff9b::7f00:1", "::127.0.0.1", "::ffff:10.0.0.1", "2002:7f00:1::"])
def test_an_ipv4_address_inside_written_as_ipv6_is_refused(address: str) -> None:
    # Python calls 64:ff9b::7f00:1 and ::127.0.0.1 global; they lead to 127.0.0.1 (bug fixes 4b).
    # Named with port 80: an address inside is reached on that port only.
    fence = Fence({(address, 80)})
    fence.check_url(httpx.URL(f"http://[{address}]/"))
    with pytest.raises(AddressRefused):
        fence.check_url(httpx.URL(f"http://[{address}]:8090/"))


def test_only_the_adapters_own_address_is_trusted() -> None:
    # Any "<KEY>_..." variable was trusted: a courier keyed "worker" would have trusted the
    # Engine's internal address, WORKER_ENGINE_INTERNAL_URL (5a).
    environ = {"DEMOSITE_ENGINE_URL": "http://engine:8081", "DEMOSITE_BASE_URL": "http://demo-site:8090"}
    assert Fence.for_adapter(DemoSiteAdapter(), environ=environ).trusted == {"demo-site"}
