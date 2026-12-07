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


def test_the_proxy_connects_only_to_approved_hosts(courier: int, monkeypatch: pytest.MonkeyPatch) -> None:
    """Bug fixes 9, L35: a redirect hop or a WebSocket to another public host is refused; it
    never even gets to be resolved and connected."""
    net = courier_net(courier)
    asked: list[str] = []
    real = Net.connect_address

    def recording(self: Net, host: str, port: int) -> str:
        asked.append(host)
        return real(self, host, port)

    monkeypatch.setattr(Net, "connect_address", recording)
    proxy = FenceProxy(net)
    try:
        with httpx.Client(proxy=proxy.url) as client:
            assert client.get("http://elsewhere.example/ws").status_code == 403
            with pytest.raises(httpx.ProxyError):
                client.get("https://elsewhere.example/")
            # Neighbour: the approved courier is still reached.
            assert "tracking page" in client.get(f"http://127.0.0.1:{courier}/").text
        refused = proxy.refused()
        assert len(refused) == 2
        assert all("not an approved host: elsewhere.example" in line for line in refused)
        assert asked == ["127.0.0.1"]
    finally:
        proxy.close()


def test_a_public_host_a_static_part_came_from_may_be_connected_to() -> None:
    net = Net({"track.example"}, pause_s=0)
    assert net.proxy_allowed("track.example")
    assert net.proxy_allowed("TRACK.example")
    assert not net.proxy_allowed("cdn.example.net")
    assert not net.static_allowed("https://cdn.example.net/collect", "xhr")
    assert not net.proxy_allowed("cdn.example.net"), "a refused part does not open the host"
    assert net.static_allowed("https://cdn.example.net/jquery.js", "script")
    assert net.proxy_allowed("cdn.example.net")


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


@pytest.mark.parametrize(
    "address",
    ["64:ff9b::7f00:1", "::127.0.0.1", "::ffff:10.0.0.1", "2002:7f00:1::", "64:ff9b:1::a00:1", "fe80::1"],
)
def test_an_ipv4_address_inside_written_as_ipv6_counts_as_inside(address: str) -> None:
    # Python calls 64:ff9b::7f00:1 and ::127.0.0.1 global; they lead to 127.0.0.1 (bug fixes 4b).
    import ipaddress

    from ai_repair import guard
    from ai_repair.agent.net import _leads_inside

    assert _leads_inside(ipaddress.ip_address(address))
    assert guard._local(address)


def test_nat64_to_a_public_address_is_not_inside() -> None:
    import ipaddress

    from ai_repair.agent.net import _leads_inside

    assert not _leads_inside(ipaddress.ip_address("64:ff9b::808:808"))  # 8.8.8.8 behind DNS64


def test_a_page_sends_no_udp_around_the_proxy(browser: Browser, courier: int) -> None:
    # WebRTC's UDP never passes the HTTP proxy: a page reached a local UDP port (bug fixes 4b).
    listener = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    listener.bind(("127.0.0.1", 0))
    listener.settimeout(6)
    port = listener.getsockname()[1]
    try:
        browser.open(f"http://127.0.0.1:{courier}/")
    except BrowserUnavailable as error:
        pytest.skip(str(error))
    page = browser._start()
    page.evaluate(
        "port => { const pc = new RTCPeerConnection({iceServers: [{urls: `stun:127.0.0.1:${port}`}]});"
        " pc.createDataChannel('x'); pc.createOffer().then(o => pc.setLocalDescription(o)); }",
        port,
    )
    with pytest.raises(TimeoutError):
        listener.recvfrom(2048)
    listener.close()


def test_the_browser_writes_only_its_own_tmp_and_profile(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    # The host's /tmp holds the task's clone and git's settings: a browser taken over by a page
    # wrote there (5a). A stand-in for the browser tries both.
    import shutil
    import subprocess
    import tempfile

    from ai_repair.agent import browser as browser_module

    if shutil.which("bwrap") is None:
        pytest.skip("bubblewrap is not installed")
    shell = tmp_path / "browsers" / "chromium" / "chrome-linux" / "headless_shell"
    shell.parent.mkdir(parents=True)
    host_tmp = Path(tempfile.mkdtemp(prefix="browser-host-"))
    shell.write_text(
        "#!/bin/sh\n"
        f"touch {host_tmp}/written 2>/dev/null && echo host-tmp-written\n"
        'touch "${1#--user-data-dir=}/profile-file" && echo profile-written\n'
        "touch /tmp/own && echo own-tmp-written\n"
    )
    shell.chmod(0o755)
    monkeypatch.setattr(browser_module, "_headless_shell", lambda: shell)
    profile = Path(tempfile.mkdtemp(prefix="browser-profile-"))
    try:
        wrapper = browser_module.contained_chromium(tmp_path)
        done = subprocess.run(
            [str(wrapper), f"--user-data-dir={profile}"],
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        assert done.stdout.split() == ["profile-written", "own-tmp-written"], done.stdout + done.stderr
        assert (profile / "profile-file").exists()
        assert not (host_tmp / "written").exists()
        assert not Path("/tmp/own").exists()
    finally:
        shutil.rmtree(host_tmp, ignore_errors=True)
        shutil.rmtree(profile, ignore_errors=True)


def test_a_lookup_dropped_for_the_moment_is_tried_again(monkeypatch: pytest.MonkeyPatch) -> None:
    # 2026-12-07: a resolver behind a VPN dropped one lookup and the whole site search failed.
    import ai_repair.agent.net as net

    monkeypatch.setattr(net, "LOOKUP_PAUSE_S", 0)
    asked: list[str] = []

    def flaky(host: str, *args: Any, **kwargs: Any) -> Any:
        asked.append(host)
        if host == "gone.example":
            raise socket.gaierror(socket.EAI_NONAME, "Name or service not known")
        if host == "down.example" or len(asked) == 1:
            raise socket.gaierror(socket.EAI_AGAIN, "Temporary failure in name resolution")
        return [(socket.AF_INET, socket.SOCK_STREAM, 6, "", ("93.184.215.14", 0))]

    monkeypatch.setattr(socket, "getaddrinfo", flaky)
    fence = Net({"track.example", "gone.example", "down.example"}, pause_s=0)
    assert fence.connect_address("track.example", 443) == "93.184.215.14"
    assert asked == ["track.example", "track.example"]
    asked.clear()
    with pytest.raises(NetRefused, match="cannot be resolved"):
        fence.connect_address("gone.example", 443)
    assert asked == ["gone.example"]  # a name that does not exist is not asked again
    asked.clear()
    with pytest.raises(NetRefused, match="cannot be resolved"):
        fence.connect_address("down.example", 443)
    assert asked == ["down.example"] * net.LOOKUP_TRIES
    asked.clear()
    # The earlier check (is the name local?) asks once: its answer is only "no" on a failure.
    assert fence.allowed("https://down.example/track")
    assert asked == ["down.example"]
