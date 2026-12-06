"""Where a running adapter's HTTP requests may go.

An adapter may reach the hosts written in its own code (the guard of the AI repair service
let only approved hosts in) and the hosts the operator set for it in the environment
(``<KEY>_BASE_URL`` only, e.g. the demo courier inside Docker).
Nothing else: not the Engine's internal API, not the broker, not a cloud metadata address,
whatever address the code puts together at run time.

The check is made when the connection is made: a name is resolved once and the connection
goes to exactly the address that was checked, so a name that answers with a public address
first and a private one later gains nothing. An address on this machine or in a private
network is reached only when it is written as one in the adapter (with its exact port) or set
by the operator.

``run()`` installs the fence for the worker process; every client ``ctx.http()`` makes then
obeys it. Adapters cannot reach this module: the guard lets them import neither it nor any
private name.
"""

from __future__ import annotations

import asyncio
import inspect
import ipaddress
import os
import re
import socket
from pathlib import Path
from typing import Any

import httpcore
import httpx

from .contracts import ErrorClass
from .errors import AdapterError

#: A user part (``user@``) is skipped: the host is what follows it, as httpx reads the address
#: (``http://other@courier.example`` names courier.example, not other). Like httpx, ``/``, ``?``
#: and ``#`` end the address's first part, so ``http://courier.example?x@other`` names
#: courier.example. courier-ai-repair's guard keeps a copy of this pattern (bug fixes 4b).
_ORIGIN = re.compile(r"https?://(?:[^/?#@\s\"'<>]*@)?([A-Za-z0-9.-]+|\[[0-9a-fA-F:]+\])(?::(\d{1,5}))?")
#: Client options that would send requests around the fence.
_REFUSED_OPTIONS = ("proxy", "mounts", "uds")


class AddressRefused(AdapterError):
    """The adapter asked for an address it may not reach. A bug in the adapter, or worse."""

    error_class = ErrorClass.INTERNAL
    retryable = False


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
        return _leads_inside(ipaddress.ip_address(host.strip("[]")))
    except ValueError:
        return False


def origins_in(text: str) -> set[tuple[str, int | None]]:
    return {(host.lower().strip("[]"), int(port) if port else None) for host, port in _ORIGIN.findall(text)}


class Fence:
    def __init__(
        self,
        origins: set[tuple[str, int | None]],
        trusted: set[str] | None = None,
    ) -> None:
        #: (host, port) written in the adapter's code; port None: the scheme's own.
        self.origins = set(origins)
        self.hosts = {host for host, _ in self.origins}
        #: Hosts the operator set: reached wherever they resolve to.
        self.trusted = {host.lower() for host in trusted or ()}

    @classmethod
    def for_adapter(cls, adapter: object, environ: dict[str, str] | None = None) -> Fence:
        """The hosts in the adapter's own files, and its address ``<KEY>_BASE_URL``."""
        environ = dict(os.environ) if environ is None else environ
        source = inspect.getsourcefile(type(adapter))
        origins: set[tuple[str, int | None]] = set()
        if source is not None:
            folder = Path(source).parent
            files = folder.glob("*.py") if (folder / "__init__.py").exists() else [Path(source)]
            for file in files:
                origins |= origins_in(file.read_text(encoding="utf-8", errors="replace"))
        # Only the adapter's own address: with every "<KEY>_..." variable, an adapter keyed
        # "worker" would have trusted the Engine's internal address (WORKER_ENGINE_INTERNAL_URL; 5a).
        key = str(getattr(adapter, "key", ""))
        trusted = (
            {host for host, _ in origins_in(environ.get(f"{key.upper()}_BASE_URL", ""))} if key else set()
        )
        return cls(origins, trusted)

    def _named(self, host: str, port: int) -> bool:
        return (host, port) in self.origins or (port in (80, 443) and (host, None) in self.origins)

    def check_url(self, url: httpx.URL) -> None:
        host = url.host.lower()
        if host in self.trusted:
            return
        if host not in self.hosts:
            raise AddressRefused(f"the adapter may not reach host {host!r}")
        if _local(host) and not self._named(host, url.port or (443 if url.scheme == "https" else 80)):
            raise AddressRefused(f"the adapter may not reach {host}:{url.port}")

    async def address(self, host: str, port: int) -> str:
        """The one address a connection to ``host:port`` may go to, checked now."""
        host = host.lower().strip("[]")
        trusted = host in self.trusted
        if not trusted and host not in self.hosts:
            raise AddressRefused(f"the adapter may not reach host {host!r}")
        if not trusted and _local(host) and not self._named(host, port):
            raise AddressRefused(f"the adapter may not reach {host}:{port}")
        try:
            infos = await asyncio.get_running_loop().getaddrinfo(host, port, proto=socket.IPPROTO_TCP)
        except (OSError, UnicodeError) as error:
            raise httpx.ConnectError(f"{host} cannot be resolved") from error
        addresses = [str(info[4][0]).split("%")[0] for info in infos]
        if not addresses:
            raise httpx.ConnectError(f"{host} cannot be resolved")
        # A public name must lead to public addresses only, now, at connecting.
        inside = any(_leads_inside(ipaddress.ip_address(address)) for address in addresses)
        if not trusted and not _local(host) and inside:
            raise AddressRefused(f"{host} leads into this machine or a private network")
        return addresses[0]


class _FencedBackend(httpcore.AnyIOBackend):
    def __init__(self, fence: Fence) -> None:
        self._fence = fence

    async def connect_tcp(
        self,
        host: str,
        port: int,
        timeout: float | None = None,  # noqa: ASYNC109 (httpcore's signature)
        local_address: str | None = None,
        socket_options: Any = None,
    ) -> httpcore.AsyncNetworkStream:
        # TLS still names the host (the request's), so certificates are checked as usual.
        address = await self._fence.address(host, port)
        return await super().connect_tcp(address, port, timeout, local_address, socket_options)


class _HostCheck(httpx.AsyncBaseTransport):
    """For a transport the adapter brought along: at least the host of each request."""

    def __init__(self, inner: httpx.AsyncBaseTransport, fence: Fence) -> None:
        self._inner, self._fence = inner, fence

    async def handle_async_request(self, request: httpx.Request) -> httpx.Response:
        self._fence.check_url(request.url)
        return await self._inner.handle_async_request(request)

    async def aclose(self) -> None:
        await self._inner.aclose()


def fenced_transport(fence: Fence, given: httpx.AsyncBaseTransport | None) -> httpx.AsyncBaseTransport:
    if given is not None:
        return _HostCheck(given, fence)
    transport = httpx.AsyncHTTPTransport()
    transport._pool = httpcore.AsyncConnectionPool(
        ssl_context=httpx.create_ssl_context(), network_backend=_FencedBackend(fence)
    )
    return _HostCheck(transport, fence)


_installed: list[Fence] = []


def install(fence: Fence) -> None:
    """Puts the fence in force for this process (``run()`` does). It cannot be taken away."""
    if _installed:
        raise RuntimeError("a fence is installed already")
    _installed.append(fence)


def installed() -> Fence | None:
    """The fence in force for this process, if one is."""
    return _installed[0] if _installed else None


def apply(options: dict[str, Any]) -> dict[str, Any]:
    """Client options with the fence in force, if one is installed."""
    if not _installed:
        return options
    refused = [name for name in _REFUSED_OPTIONS if name in options]
    # A transport the adapter brings would only get the host-name check, not the one made when
    # connecting (private addresses, DNS rebinding); in the worker none is needed (an adapter's
    # tests bring one, and run without a fence). Bug fixes 4b.
    if options.get("transport") is not None:
        refused.append("transport")
    if refused:
        raise AddressRefused(f"the client options {refused} are not allowed for adapters")
    return {**options, "transport": fenced_transport(_installed[0], None)}
