"""HTTP helpers for adapters that call a courier's API or website."""

from __future__ import annotations

import zlib
from collections.abc import AsyncIterator, Callable
from email.utils import parsedate_to_datetime
from typing import Any

import httpx

from . import botwall, fence
from .contracts import utc_now
from .errors import AuthInvalid, Blocked, ProviderServerError, RateLimited

USER_AGENT = "courier-tracking-adapter/0.1"
#: Connect quickly or fail; allow the provider a while to answer.
DEFAULT_TIMEOUT = httpx.Timeout(10.0, connect=5.0)
#: A page or API answer larger than this is not a tracking result.
MAX_RESPONSE_BYTES = 2_000_000


def new_client(**options: Any) -> httpx.AsyncClient:
    """An HTTP client with the SDK's defaults. Prefer ``ctx.http()``, which also closes it.

    No answer is read past ``MAX_RESPONSE_BYTES``, compressed or not (bug fixes 6b): the size
    was checked once the whole answer was in memory, so a page of gigabytes, or a small one
    that unpacks to gigabytes, ran the worker out of memory."""
    # Phase 6: the job's context watches each answer's status and address (``JobContext.http``).
    observe: Callable[[httpx.Request, httpx.Response], None] | None = options.pop("observe", None)
    # Only the encodings the SDK unpacks itself, counting what it unpacks.
    headers = httpx.Headers({"User-Agent": USER_AGENT, "Accept-Encoding": "gzip, deflate"})
    headers.update(options.pop("headers", {}))  # a name in any case replaces the default
    options.setdefault("timeout", DEFAULT_TIMEOUT)
    # Redirects are not followed: a tracking endpoint that redirects (usually to a login or
    # block page) is something the adapter should see and classify.
    options.setdefault("follow_redirects", False)
    # In a running worker the fence decides where its requests may go (see fence.py).
    client = httpx.AsyncClient(headers=headers, **fence.apply(options))
    client._transport = _SizeLimited(client._transport, observe)
    # Proxies (from the environment, without the fence) are transports of their own.
    client._mounts = {
        pattern: None if mounted is None else _SizeLimited(mounted, observe)
        for pattern, mounted in client._mounts.items()
    }
    return client


class _SizeLimited(httpx.AsyncBaseTransport):
    """Answers read up to ``MAX_RESPONSE_BYTES``, unpacked here (gzip, deflate) as they arrive."""

    def __init__(
        self,
        inner: httpx.AsyncBaseTransport,
        observe: Callable[[httpx.Request, httpx.Response], None] | None = None,
    ) -> None:
        self._inner = inner
        self._observe = observe

    async def handle_async_request(self, request: httpx.Request) -> httpx.Response:
        response = await self._inner.handle_async_request(request)
        if self._observe is not None:
            # Status and headers only; the body is not read here.
            self._observe(request, response)
        coding = response.headers.get("Content-Encoding", "")
        # As httpx: "identity" and names it does not know ("utf-8", "none" ...) leave the
        # answer as it is.
        codings = [name for name in (part.strip().lower() for part in coding.split(",")) if name in _CODINGS]
        unpack: str | None = None
        if len(codings) == 1 and codings[0] in ("gzip", "x-gzip", "deflate"):
            unpack = codings[0]
        elif codings:
            # br, zstd, two at once: not asked for, and httpx would unpack some of them
            # uncounted. Refused once a body arrives (a redirect or a 204 has none).
            unpack = _REFUSE + coding[:40]
        headers = response.headers.copy()
        if unpack is not None:
            del headers["Content-Encoding"]
            headers.pop("Content-Length", None)
        assert isinstance(response.stream, httpx.AsyncByteStream)
        return httpx.Response(
            response.status_code,
            headers=headers,
            stream=_Capped(response.stream, unpack),
            extensions=response.extensions,
            request=request,
        )

    async def aclose(self) -> None:
        await self._inner.aclose()


#: Encodings httpx knows (br and zstd when their packages are installed), and x-gzip.
_CODINGS = frozenset({"gzip", "x-gzip", "deflate", "br", "zstd"})
_REFUSE = "refuse:"


def _broken() -> ProviderServerError:
    return ProviderServerError("the provider's compressed answer is broken")


def _too_large() -> ProviderServerError:
    return ProviderServerError("the provider's answer is too large to be a tracking result")


class _Capped(httpx.AsyncByteStream):
    def __init__(self, inner: httpx.AsyncByteStream, unpack: str | None) -> None:
        self._inner, self._capped_coding = inner, unpack

    async def __aiter__(self) -> AsyncIterator[bytes]:
        left = MAX_RESPONSE_BYTES
        # What arrives counts too: empty deflate blocks unpack to nothing, endlessly.
        arriving = 2 * MAX_RESPONSE_BYTES
        wbits = 16 + zlib.MAX_WBITS if self._capped_coding in ("gzip", "x-gzip") else zlib.MAX_WBITS
        unpacker = zlib.decompressobj(wbits) if self._capped_coding in ("gzip", "x-gzip", "deflate") else None
        first = True
        async for chunk in self._inner:
            if chunk and self._capped_coding is not None and self._capped_coding.startswith(_REFUSE):
                refused = self._capped_coding.removeprefix(_REFUSE)
                raise ProviderServerError(f"the provider answered in an encoding not asked for ({refused})")
            arriving -= len(chunk)
            if arriving < 0:
                raise _too_large()
            if unpacker is not None and unpacker.eof:
                # Whatever follows the end of the compressed data is dropped, as httpx does,
                # but counted: zlib would keep all of it.
                left -= len(chunk)
                chunk = b""
            elif unpacker is not None:
                # At most one byte over what is left: reaching that is already too large, and
                # short of it all of the chunk has been unpacked.
                try:
                    chunk = unpacker.decompress(chunk, left + 1)
                except zlib.error:
                    if not (first and self._capped_coding == "deflate"):
                        raise _broken() from None
                    # "deflate" without the zlib wrapper, as some servers send it (httpx reads it too).
                    unpacker = zlib.decompressobj(-zlib.MAX_WBITS)
                    try:
                        chunk = unpacker.decompress(chunk, left + 1)
                    except zlib.error:
                        raise _broken() from None
                first = False
                left -= len(unpacker.unused_data)  # what came after the end, in this chunk
            left -= len(chunk)
            if left < 0:
                raise _too_large()
            if chunk:
                yield chunk

    async def aclose(self) -> None:
        await self._inner.aclose()


def retry_after_ms(response: httpx.Response) -> int | None:
    """The provider's ``Retry-After`` header in milliseconds (seconds or an HTTP date)."""
    value = response.headers.get("Retry-After", "").strip()
    if not value:
        return None
    if value.isascii() and value.isdigit():
        # ASCII digits only: "²" is a digit to str.isdigit() but no number to int() (bug fixes 9).
        try:
            return min(int(value), 86_400) * 1000
        except ValueError:
            return None
    try:
        wait = (parsedate_to_datetime(value) - utc_now()).total_seconds()
    except (TypeError, ValueError):
        return None
    return int(max(0.0, min(wait, 86_400.0)) * 1000)


def check_status(response: httpx.Response) -> None:
    """Raises the right adapter error for a response the provider did not answer normally.

    404 is deliberately not handled here: whether it means "shipment unknown" depends on
    the provider, so the adapter decides. A 400, 404 or 410 the parser cannot read is schema
    drift: a courier that moved its page answers 404, and that is what a repair is for (an
    audit fix that made them retried server errors hid such a move; undone after review).
    """
    status = response.status_code
    # A bot-protection page (Phase 9, A19) before any other reading of the status: it is no
    # rate limit or block the courier lifts by itself soon.
    if status != 200 or "text/html" in response.headers.get("content-type", ""):
        try:
            body = response.content
        except httpx.ResponseNotRead:
            body = b""
        vendor = botwall.detect(status, response.headers, body)
        if vendor is not None:
            raise Blocked(f"{botwall.PREFIX}{vendor}")
    if status == 429:
        raise RateLimited("the provider asked us to slow down", retry_after_ms=retry_after_ms(response))
    if status in (401, 407):
        raise AuthInvalid(f"the provider rejected the credential (HTTP {status})")
    if status == 403:
        raise Blocked("the provider refused the request (HTTP 403)")
    if status >= 500:
        raise ProviderServerError(f"the provider answered HTTP {status}")
    if 300 <= status < 400:
        raise Blocked(f"the provider redirected the request (HTTP {status})")
    if len(response.content) > MAX_RESPONSE_BYTES:
        raise ProviderServerError("the provider's answer is too large to be a tracking result")
