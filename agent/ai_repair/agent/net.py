"""Where the agent's browser and HTTP client may go, and how often.

The agent reads pages written by strangers and is steered by a model, so its reach is
fixed here in code: the approved hosts of the adapter it works on, nothing else. An
address on this machine or in a private network is reachable only with the exact port the
adapter itself names; otherwise "127.0.0.1" being approved for the demo site would open
every local service (the Engine's internal API, the database, the broker).

Names are checked when the connection is made, not only before: ``connect_address`` resolves
a name once, refuses it if any of its addresses is inside, and the connection goes to exactly
the address that was checked. A name that answers with a public address first and a local one
later (DNS rebinding) gains nothing. The agent's HTTP client (``checked_transport``) and the
browser (through ``FenceProxy``, which every connection of the browser passes, redirect hops
and WebSockets included) connect only this way. The proxy also connects only to an approved
host, or to a public host the page gate let a static part come from (``Net.proxy_allowed``).
"""

from __future__ import annotations

import contextlib
import ipaddress
import re
import selectors
import socket
import socketserver
import threading
import time
from collections.abc import Callable
from typing import Any
from urllib.parse import urlsplit

import httpcore
import httpx

from .. import psl

#: As the worker's fence reads an address (courier_adapter_sdk.fence._ORIGIN): a user part is
#: skipped (bug fixes 4b).
_ORIGIN = re.compile(r"https?://(?:[^/?#@\s\"'<>]*@)?([A-Za-z0-9.-]+|\[[0-9a-fA-F:]+\])(?::(\d{1,5}))?")
#: Page parts a site may load from other public hosts (libraries, fonts, pictures).
STATIC_KINDS = frozenset({"script", "stylesheet", "image", "font", "media"})


#: The methods that only read (DAF Phase 14).
READING = frozenset({"GET", "HEAD", "OPTIONS"})
#: Said when a request that could change something is held back while a task that cannot be
#: taken back is being built.
ONLY_READING = (
    "not sent: this task does something that cannot be taken back, so while its adapter is being "
    "built only requests that read (GET) are sent"
)


class NetRefused(Exception):
    """The address is outside what the agent may reach, or its allowance is used up."""


def origins_in(text: str) -> set[tuple[str, int | None]]:
    """(host, port) of the web addresses written in a text; port None = the scheme's own."""
    return {(host.lower(), int(port) if port else None) for host, port in _ORIGIN.findall(text)}


#: IPv6 forms that carry an IPv4 address: NAT64 (64:ff9b::/96 and the local 64:ff9b:1::/48)
#: and the old IPv4-compatible ::/96. Python calls 64:ff9b::7f00:1 and ::127.0.0.1 global,
#: though they lead to 127.0.0.1 (bug fixes 4b).
_NAT64 = (ipaddress.ip_network("64:ff9b::/96"), ipaddress.ip_network("64:ff9b:1::/48"))
_COMPATIBLE = ipaddress.ip_network("::/96")


def _leads_inside(address: ipaddress.IPv4Address | ipaddress.IPv6Address) -> bool:
    """Whether an address leads inside (loopback, private, link-local …), also when it is an
    IPv4 address written as IPv6 (mapped, 6to4, Teredo, NAT64, compatible)."""
    if isinstance(address, ipaddress.IPv6Address):
        embedded = address.ipv4_mapped or address.sixtofour or (address.teredo[1] if address.teredo else None)
        if embedded is None and (any(address in net for net in _NAT64) or address in _COMPATIBLE):
            embedded = ipaddress.IPv4Address(int(address) & 0xFFFFFFFF)
        if embedded is not None and (not embedded.is_global or not address.is_global):
            return True
    return not address.is_global


def _local(host: str) -> bool:
    if host == "localhost" or host.endswith((".localhost", ".local", ".internal")):
        return True
    try:
        address = ipaddress.ip_address(host.strip("[]"))
    except ValueError:
        return False
    return _leads_inside(address)


#: Tries of a name lookup that failed for the moment (EAI_AGAIN), and the pause between them: a
#: resolver behind a VPN drops a lookup now and then, which failed a whole site search on
#: 2026-12-07. A name that does not exist is answered at once and never asked again. Only the
#: lookup a connection goes to is tried again (``connect_address``): the earlier checks treat
#: a failed lookup as "not local" anyway, and a resolver that is down would slow them all.
LOOKUP_TRIES = 3
LOOKUP_PAUSE_S = 1.0


def _addresses(host: str, tries: int = 1) -> list[str]:
    for attempt in range(tries):
        try:
            infos = socket.getaddrinfo(host, None, proto=socket.IPPROTO_TCP)
        except socket.gaierror as error:
            if error.errno != socket.EAI_AGAIN or attempt == tries - 1:
                raise
            time.sleep(LOOKUP_PAUSE_S)
            continue
        return [str(info[4][0]).split("%")[0] for info in infos]
    raise AssertionError("unreachable")  # pragma: no cover


def _resolves_local(host: str) -> bool:
    """Whether a host name points into this machine or a private network (a public-looking
    name can). A name that does not resolve is not refused here: the request fails anyway.
    Asked afresh every time; the connection itself is checked again (``connect_address``)."""
    try:
        addresses = _addresses(host)
    except (OSError, UnicodeError):
        return False
    return any(_leads_inside(ipaddress.ip_address(address)) for address in addresses)


def _inside(host: str) -> bool:
    return _local(host) or _resolves_local(host)


class Net:
    """The agent's reach. ``hosts``: the hosts a person approved (or the courier's code names).
    ``domain`` (Phase 4): the registrable domain of the approved site; any host under it may be
    reached by a request that carries no secret. ``secret_hosts``: where a login or an answer may
    be sent (the approved hosts unless given; a host the courier's own page sends one to is
    added by the browser, ``learn_secret_host``). ``carries_secret``: whether a text holds a
    login or answer value, in any encoding (set by the Toolbox and the trial)."""

    def __init__(
        self,
        hosts: set[str],
        origins: set[tuple[str, int | None]] | None = None,
        *,
        max_requests: int = 60,
        pause_s: float = 1.0,
        domain: str | None = None,
        secret_hosts: set[str] | None = None,
        carries_secret: Callable[[str], bool] | None = None,
        doc_hosts: set[str] | None = None,
        read_only: bool = False,
    ) -> None:
        #: DAF Phase 14: only requests that read are sent (``method_allowed``), and no WebSocket.
        self.read_only = read_only
        self.hosts = {host.lower() for host in hosts}
        #: Hosts outside the domain a platform admin approved for READING ONLY (Phase 6, M6):
        #: ``read_doc`` reads one address there once, as plain text. ``allowed`` never includes
        #: them, so no http, browser or adapter request goes there, and no secret.
        self.doc_hosts = {
            h.lower() for h in doc_hosts or set()
            if psl.public_host(h.lower()) and not psl.paste_or_file_host(h.lower())
        }  # fmt: skip
        # Only a domain that is a company's own opens: never a public suffix or shared hosting.
        self.domain = domain if domain and psl.acceptable_domain(domain) else None
        self.secret_hosts = {h.lower() for h in secret_hosts} if secret_hosts is not None else set(self.hosts)
        self.carries_secret = carries_secret
        self._origins = origins or set()
        #: Public hosts the page gate let a static part load from (``static_allowed``): the
        #: browser's proxy connects to these besides the approved hosts.
        self._static_hosts: set[str] = set()
        #: In-domain hosts the courier's own page called by script (Phase 5, M2): a value the
        #: agent captures (a short-lived key) may come from their answers. Never a place a login
        #: goes: that stays ``secret_hosts``.
        self.page_hosts: set[str] = set()
        self._left, self._pause_s, self._last = max_requests, pause_s, 0.0

    def method_allowed(self, method: str) -> bool:
        return not self.read_only or method.upper() in READING

    def in_domain(self, host: str) -> bool:
        """Whether ``host`` is under the courier's domain (and not inside): reachable without
        secrets."""
        host = host.lower()
        return self.domain is not None and psl.under(host, self.domain) and not _inside(host)

    def allowed(self, url: str, *, secret: bool = False) -> bool:
        """May the agent itself ask for this address (a page, a form, an API call)? With
        ``secret``, the request carries a login or answer value: only to ``secret_hosts``."""
        try:
            parts = urlsplit(url)
            host, port = (parts.hostname or "").lower(), parts.port
        except ValueError:
            return False
        if parts.scheme not in ("http", "https") or not host or parts.username or parts.password:
            return False
        if host not in self.hosts:
            # Under the approved domain: requests without secrets anywhere; secrets only to a
            # host the courier sends them to (critique H1: a taken-over subdomain must not get
            # the login because a page asked for it).
            return self.in_domain(host) and (not secret or host in self.secret_hosts)
        if secret and host not in self.secret_hosts:
            return False
        if not _inside(host):
            return True
        # An address on this machine only when written as one (an IP address, localhost) and
        # named exactly: the Engine's API refuses those, so only its operator can set them. A
        # public-looking name that merely resolves here is never let through: any user of the
        # API can register such a name for a courier.
        return _local(host) and (host, port) in self._origins

    def _origin_named(self, host: str, port: int) -> bool:
        return (host, port) in self._origins or (port in (80, 443) and (host, None) in self._origins)

    def connect_address(self, host: str, port: int) -> str:
        """The one address a connection to ``host:port`` may go to, checked now.

        An address written as a local one (an IP address, localhost) only with the exact
        origin the adapter names; a name only if every address it resolves to is public.
        """
        host = host.lower().strip("[]")
        if _local(host):
            if not self._origin_named(host, port):
                raise NetRefused(f"not an approved address: {host}:{port}")
            try:
                return _addresses(host, LOOKUP_TRIES)[0]
            except (OSError, UnicodeError, IndexError):
                raise NetRefused(f"{host} cannot be resolved") from None
        try:
            addresses = _addresses(host, LOOKUP_TRIES)
        except (OSError, UnicodeError):
            raise NetRefused(f"{host} cannot be resolved") from None
        if not addresses or any(_leads_inside(ipaddress.ip_address(a)) for a in addresses):
            raise NetRefused(f"{host} leads into this machine or a private network")
        return addresses[0]

    def static_allowed(self, url: str, kind: str) -> bool:
        """May a page load this part? Approved hosts, and static parts from public hosts."""
        if self.allowed(url):
            return True
        try:
            parts = urlsplit(url)
        except ValueError:
            return False
        host = (parts.hostname or "").lower()
        if kind in STATIC_KINDS and parts.scheme == "https" and bool(host) and not _inside(host):
            self._static_hosts.add(host)
            return True
        return False

    def proxy_allowed(self, host: str) -> bool:
        """May the browser's proxy connect to ``host`` at all (bug fixes 9, L35)? An approved
        host, or a public one the page gate let a static part come from. The page gate never
        sees a redirect hop or a WebSocket; without this the proxy reached any public host.
        Where it may then connect is still decided by ``connect_address``."""
        host = host.lower().strip("[]")
        return (
            host in {h.strip("[]") for h in self.hosts}
            or host in self._static_hosts
            or (self.domain is not None and psl.under(host, self.domain))
        )

    def learn_secret_host(self, host: str) -> None:
        """A host under the domain that the courier's own page sent a secret to: the agent may
        send it there too."""
        host = host.lower()
        if self.in_domain(host):
            self.secret_hosts.add(host)

    def learn_page_host(self, host: str, frame_host: str) -> None:
        """A host under the domain that a document on a secret host called by script (xhr,
        fetch): the courier's own page uses it, so a key it answers with may be captured. A
        page on any other subdomain (a blog, a taken-over host) teaches nothing."""
        host = host.lower()
        if frame_host.lower() in self.secret_hosts and self.in_domain(host):
            self.page_hosts.add(host)

    def capture_allowed(self, host: str) -> bool:
        """May a value be captured from an answer of ``host`` (Phase 5, M2)?"""
        host = host.lower()
        return host in self.secret_hosts or host in self.page_hosts

    def allowed_for_captured(self, url: str, origin_host: str) -> bool:
        """May a request carrying a value captured from ``origin_host`` go to ``url``? Only
        back to where it came from, or to a host secrets may go to: another subdomain the
        model was talked into never gets the courier's key (M2)."""
        if not self.allowed(url):
            return False
        try:
            host = (urlsplit(url).hostname or "").lower()
        except ValueError:
            return False
        return host == origin_host.lower() or host in self.secret_hosts

    def doc_allowed(self, url: str, *, link_host: str | None = None) -> bool:
        """May ``read_doc`` read this address (Phase 6, M6)? Only on a read-only host a platform
        admin approved; the user's own link (``link_host``) also on the courier's own hosts or
        domain. A link elsewhere waits for that approval like any host (``note_user_link``):
        it is never read just because a user typed it. Never a paste site or file-sharing host,
        never inside. Where it connects is still ``connect_address``."""
        try:
            parts = urlsplit(url)
            host = (parts.hostname or "").lower()
        except ValueError:
            return False
        if parts.scheme not in ("http", "https") or not host or parts.username or parts.password:
            return False
        if psl.paste_or_file_host(host) or _inside(host) or not psl.public_host(host):
            return False
        if host in self.doc_hosts:
            return True
        return (
            link_host is not None
            and host == link_host.lower()
            and (host in self.hosts or self.in_domain(host))
        )

    def spend_doc(self, url: str, *, link_host: str | None = None) -> None:
        """Counts one ``read_doc`` request, from the same allowance."""
        if not self.doc_allowed(url, link_host=link_host):
            raise NetRefused(f"not a host approved for reading: {url[:200]}")
        if self._left <= 0:
            raise NetRefused("the allowance of requests for this task is used up")
        self._left -= 1

    def spend(self, url: str, *, secret: bool = False) -> None:
        """Counts one request of the agent and keeps a polite distance to the last one."""
        if not self.allowed(url, secret=secret):
            if secret and self.allowed(url):
                hosts = ", ".join(sorted(self.secret_hosts)) or "none"
                raise NetRefused(
                    f"secrets go only to {hosts}; this host is in the domain but never received "
                    "them from the courier's own page"
                )
            raise NetRefused(f"not an approved address: {url[:200]}")
        if self._left <= 0:
            raise NetRefused("the allowance of requests for this task is used up")
        self._left -= 1
        host = (urlsplit(url).hostname or "").lower()
        wait = self._last + self._pause_s - time.monotonic()
        if wait > 0 and not _local(host):
            time.sleep(wait)
        self._last = time.monotonic()


#: Request headers neither the agent nor an adapter under trial may set (Phase 5, M3): they
#: decide where a request goes or how it is framed (a proxy, a forwarded address, a smuggled
#: second request, a method other than the one checked), or carry this side's cookies.
_REFUSED_HEADERS = frozenset({
    "host", "cookie", "content-length", "transfer-encoding", "connection", "te", "upgrade",
    "forwarded", "x-real-ip", "x-rewrite-url", "trailer", "keep-alive", "expect",
})  # fmt: skip
_REFUSED_HEADER_PREFIXES = ("proxy-", "x-forwarded-", "x-original-")


def header_refused(name: str) -> bool:
    """Whether a request header of this name is never sent, whatever its value."""
    name = name.strip().lower()
    return (
        name in _REFUSED_HEADERS
        or name.startswith(_REFUSED_HEADER_PREFIXES)
        or name.endswith("-method-override")
    )


# ------------------------------------------------------------------ connecting only as checked


class _CheckedBackend(httpcore.SyncBackend):
    """Connects to the address ``Net.connect_address`` checked, never to a name."""

    def __init__(self, net: Net) -> None:
        self._net = net

    def connect_tcp(
        self,
        host: str,
        port: int,
        timeout: float | None = None,
        local_address: str | None = None,
        socket_options: Any = None,
    ) -> httpcore.NetworkStream:
        # TLS still names the host (server_hostname is the request's), so certificates hold.
        address = self._net.connect_address(host, port)
        return super().connect_tcp(address, port, timeout, local_address, socket_options)


def checked_transport(net: Net) -> httpx.HTTPTransport:
    """An HTTP transport whose every connection goes through ``Net.connect_address``."""
    transport = httpx.HTTPTransport(trust_env=False)
    transport._pool = httpcore.ConnectionPool(
        ssl_context=httpx.create_ssl_context(), network_backend=_CheckedBackend(net)
    )
    return transport


class _ProxyHandler(socketserver.BaseRequestHandler):
    server: _ProxyServer

    def handle(self) -> None:
        client: socket.socket = self.request
        client.settimeout(30)
        head = b""
        while b"\r\n\r\n" not in head:
            chunk = client.recv(65536)
            if not chunk or len(head) > 65536:
                return
            head += chunk
        head, _, rest = head.partition(b"\r\n\r\n")
        lines = head.decode("latin-1").split("\r\n")
        try:
            method, target, version = lines[0].split(" ", 2)
            if method == "CONNECT":
                host, _, port_text = target.rpartition(":")
                port = int(port_text)
            else:
                parts = urlsplit(target)
                if parts.scheme != "http" or not parts.hostname:
                    raise ValueError(target)
                host, port = parts.hostname, parts.port or 80
            if not self.server.net.proxy_allowed(host):
                raise NetRefused(f"not an approved host: {host.lower()}")
            address = self.server.net.connect_address(host, port)
            upstream = socket.create_connection((address, port), timeout=15)
        except (NetRefused, ValueError, OSError) as error:
            if len(self.server.refused) < 50:
                self.server.refused.append(f"{lines[0][:160]} ({error})"[:300])
            client.sendall(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            return
        with upstream:
            if method == "CONNECT":
                client.sendall(b"HTTP/1.1 200 Connection established\r\n\r\n")
            else:
                path = parts.path or "/"
                path += f"?{parts.query}" if parts.query else ""
                headers = [
                    line for line in lines[1:]
                    if line.split(":", 1)[0].strip().lower() not in ("proxy-connection", "connection")
                ]  # fmt: skip
                request = "\r\n".join([f"{method} {path} {version}", *headers, "Connection: close", "", ""])
                upstream.sendall(request.encode("latin-1") + rest)
            _pipe(client, upstream)


def _pipe(one: socket.socket, other: socket.socket) -> None:
    """Copies bytes both ways until either side closes or is idle for a minute."""
    with selectors.DefaultSelector() as selector:
        selector.register(one, selectors.EVENT_READ, other)
        selector.register(other, selectors.EVENT_READ, one)
        while True:
            ready = selector.select(timeout=60)
            if not ready:
                return
            for key, _ in ready:
                source: socket.socket = key.fileobj  # type: ignore[assignment]
                try:
                    data = source.recv(65536)
                    if not data:
                        return
                    key.data.sendall(data)
                except OSError:
                    return


class _ProxyServer(socketserver.ThreadingTCPServer):
    daemon_threads = True
    allow_reuse_address = True

    def __init__(self, net: Net) -> None:
        super().__init__(("127.0.0.1", 0), _ProxyHandler)
        self.net = net
        self.refused: list[str] = []


class FenceProxy:
    """A proxy on this machine that the browser must use for every connection.

    The browser's own request filter sees only the first address of a navigation: the hops
    of a redirect and WebSockets never reach it. Here every connection is checked, with the
    address resolved and checked once (``Net.connect_address``).
    """

    def __init__(self, net: Net) -> None:
        self._server = _ProxyServer(net)
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self._server.server_address[1]}"

    def refused(self) -> list[str]:
        """What was refused since the last call."""
        found, self._server.refused[:] = list(self._server.refused), []
        return found

    def close(self) -> None:
        with contextlib.suppress(Exception):
            self._server.shutdown()
            self._server.server_close()
