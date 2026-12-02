"""S2: the agent's reach is checked when connecting, at every redirect hop, and a login that a
shortened line cut off is still hidden."""

from __future__ import annotations

import http.server
import socket
import threading
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import httpx
import pytest

from ai_repair.agent.browser import Browser, BrowserUnavailable
from ai_repair.agent.net import FenceProxy, Net, NetRefused, checked_transport
from ai_repair.agent.tools import Toolbox

from .test_agent import Folder, act, run

SECRET = "internal-api-answer"


def serve(handler: type[http.server.BaseHTTPRequestHandler]) -> Iterator[int]:
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield server.server_address[1]
    server.shutdown()


class _Internal(http.server.BaseHTTPRequestHandler):
    """Stands in for the Engine's internal API: never to be reached by the agent."""

    def do_GET(self) -> None:
        self.send_response(200)
        self.send_header("Content-Type", "text/html")
        self.end_headers()
        self.wfile.write(f"<p>{SECRET}</p>".encode())

    def log_message(self, *args: Any) -> None:
        pass


@pytest.fixture(scope="module")
def internal() -> Iterator[int]:
    yield from serve(_Internal)


@pytest.fixture(scope="module")
def courier(internal: int) -> Iterator[int]:
    """The approved courier site; some of its pages redirect to the internal service."""

    class Courier(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            targets = {
                "/hop": f"http://127.0.0.1:{internal}/secret",
                "/hop-by-name": f"http://localhost:{internal}/secret",
                "/metadata": "http://169.254.169.254/latest/meta-data/",
            }
            if self.path in targets:
                self.send_response(302)
                self.send_header("Location", targets[self.path])
                self.end_headers()
                return
            self.send_response(200)
            self.send_header("Content-Type", "text/html")
            self.end_headers()
            self.wfile.write(b"<title>Courier</title><p>tracking page</p>")

        def log_message(self, *args: Any) -> None:
            pass

    yield from serve(Courier)


def courier_net(port: int) -> Net:
    return Net({"127.0.0.1"}, {("127.0.0.1", port)}, pause_s=0)


@pytest.fixture
def rebinding(monkeypatch: pytest.MonkeyPatch) -> list[str]:
    """track.example answers with a public address first, then with this machine."""
    asked: list[str] = []
    real = socket.getaddrinfo

    def fake(host: str, *args: Any, **kwargs: Any) -> Any:
        if host != "track.example":
            return real(host, *args, **kwargs)
        asked.append(host)
        address = "93.184.215.14" if len(asked) == 1 else "127.0.0.1"
        return [(socket.AF_INET, socket.SOCK_STREAM, 6, "", (address, 0))]

    monkeypatch.setattr(socket, "getaddrinfo", fake)
    return asked


# ------------------------------------------------------------------ the agent's HTTP client


def test_the_approved_local_origin_is_reached(courier: int) -> None:
    with httpx.Client(transport=checked_transport(courier_net(courier))) as client:
        assert "tracking page" in client.get(f"http://127.0.0.1:{courier}/").text


def test_dns_rebinding_gains_nothing(rebinding: list[str], internal: int) -> None:
    net = Net({"track.example"}, pause_s=0)
    assert net.allowed(f"http://track.example:{internal}/"), "public when looked at"
    with (
        httpx.Client(transport=checked_transport(net)) as client,
        pytest.raises(NetRefused, match="private network"),
    ):
        client.get(f"http://track.example:{internal}/secret")
    assert len(rebinding) == 2, "resolved again when connecting"


def test_the_agents_http_action_is_refused_on_rebinding(rebinding: list[str], internal: int) -> None:
    tools = Toolbox(Folder(Path("/nonexistent")), "x", Net({"track.example"}, pause_s=0), lambda s: None)
    result = run(tools, act("http", url=f"http://track.example:{internal}/secret"))
    assert result.startswith("Refused")
    assert SECRET not in result


# ------------------------------------------------------------------ the browser


@pytest.fixture
def browser(courier: int) -> Iterator[Browser]:
    made = Browser(courier_net(courier))
    yield made
    made.close()


@pytest.mark.parametrize("path", ["/hop", "/hop-by-name", "/metadata"])
def test_a_redirect_into_this_machine_is_refused_at_the_hop(
    browser: Browser, courier: int, path: str
) -> None:
    try:
        seen = browser.open(f"http://127.0.0.1:{courier}{path}")
    except BrowserUnavailable as error:
        pytest.skip(str(error))
    assert SECRET not in seen
    assert SECRET not in browser.content()
    assert "Refused" in seen


def test_the_proxy_refuses_what_the_net_refuses(courier: int, internal: int) -> None:
    proxy = FenceProxy(courier_net(courier))
    try:
        through = {"http": proxy.url, "https": proxy.url}
        with httpx.Client(proxy=through["http"]) as client:
            assert "tracking page" in client.get(f"http://127.0.0.1:{courier}/").text
            assert client.get(f"http://127.0.0.1:{internal}/secret").status_code == 403
        assert any(str(internal) in line for line in proxy.refused())
    finally:
        proxy.close()


# ------------------------------------------------------------------ a long login, cut off


def test_a_long_login_cut_by_a_shortened_line_stays_hidden() -> None:
    token = "tok_" + "".join(f"{n:02d}abc" for n in range(30))  # 184 characters
    tools = Toolbox(
        Folder(Path("/nonexistent")), "x", Net(set()), lambda saved: None, login={"api_key": token}
    )
    for cut in (token[:60], token[:300], token[50:160], "value=" + token[:61] + "…"):
        shown = tools.hide(f"field {cut} end")
        assert "{{login.api_key}}" in shown
        for start in range(len(token) - 5):
            assert token[start : start + 6] not in shown, shown
    assert tools.hide("nothing secret here") == "nothing secret here"
