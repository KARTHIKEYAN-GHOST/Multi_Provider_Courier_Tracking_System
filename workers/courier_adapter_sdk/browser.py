"""A real browser for adapters whose courier needs one (Review_1 part 3d).

Some couriers build their tracking page with scripts: the answer is not in any one request an
adapter could repeat. Such an adapter says ``uses_browser = True`` and gets a page with
``page = await ctx.browser()``. Only workers of the browser image have one; it is started once
per worker process and every job gets a fresh browser context (no cookies or storage shared
between lookups), closed when the job ends.

**No network of its own.** Chromium runs in a network namespace of its own (bubblewrap
``--unshare-net``): it cannot open a connection to anything, whatever runs in it. Every request
a page makes is handed to the worker (Playwright's ``route``), which sends it with the
adapter's fenced HTTP transport, exactly as ``ctx.http()`` would: the host must be one the
adapter's code names (or its operator-set address), the name is resolved and checked when
connecting; the relay follows redirects (at most 5), every hop checked the same way. A
refused request fails in the page. Pictures, media and fonts are not fetched. WebSockets
and anything else not routed find no network.

**Contained.** Chromium's own sandbox cannot work inside a container, so the browser runs
inside bubblewrap (``contained_chromium``): with an empty environment, the file system
read-only but for a small ``/tmp`` of its own, a PID namespace and ``/proc`` of its own (the
worker's process and its environment, with the broker account, are out of reach), and the
seccomp filter of ``seccomp.py``. Without bubblewrap there is no browser: never an unconfined
one.

**A narrow page.** An adapter gets ``Page``: actions by selector that take and return text,
never Playwright's own objects (from which a browser outside the fence could be started).
"""

from __future__ import annotations

import asyncio
import base64
import contextlib
import glob
import json
import os
import shutil
import signal
import tempfile
from collections import deque
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any
from urllib.parse import urlencode, urljoin, urlsplit, urlunsplit

import httpx

from . import botwall, seccomp
from .contracts import ErrorClass
from .errors import AdapterError, Blocked, ParseError, SchemaDrift
from .fence import AddressRefused, Fence, fenced_transport
from .http import DEFAULT_TIMEOUT, _SizeLimited
from .sessions import MAX_BROWSER_STATE_BYTES
from .transport import StopCondition, running_rung

#: Nothing in the background, no QUIC; shared memory in /tmp (the container's /dev/shm is small).
CHROMIUM_ARGS = (
    "--disable-dev-shm-usage",
    "--disable-quic",
    "--disable-background-networking",
    "--disable-component-update",
    "--disable-domain-reliability",
    "--disable-sync",
    "--no-pings",
)
#: Redirects the relay follows for one request of a page.
_MAX_REDIRECTS = 5
#: What one page (one job's browser context) may have fetched: a page that asks for more is
#: refused the rest. Each answer is held in memory while it is handed to the page.
_MAX_REQUESTS = 200
_AT_ONCE = 6
#: The size of the browser's own /tmp.
_TMP_BYTES = 256 * 1024**2
#: What a page asks for that is not fetched: it changes no text.
_NOT_FETCHED = frozenset({"image", "media", "font"})
#: Request headers the worker's client sets itself.
_REQUEST_DROPPED = frozenset(
    {"host", "content-length", "connection", "keep-alive", "proxy-connection", "proxy-authorization",
     "transfer-encoding", "te", "upgrade", "accept-encoding"}
)  # fmt: skip
#: Answer headers that no longer hold once the worker has read the answer (unpacked).
_ANSWER_DROPPED = frozenset({"content-encoding", "content-length", "transfer-encoding", "connection"})


class BrowserUnavailable(AdapterError):
    """This worker has no browser, or it cannot be started here. Not the courier's fault."""

    error_class = ErrorClass.INTERNAL
    retryable = False


# ---------------------------------------------------------------------------- the relay


class Relay:
    """Sends the requests of one browser context with the fenced transport; see the module."""

    def __init__(self, fence: Fence) -> None:
        # Chromium does not follow a redirect it is handed this way, so the relay follows it,
        # every hop through the fence. The browser keeps the context's cookies and sends them;
        # the client's own jar is emptied after each request.
        self._client = httpx.AsyncClient(
            transport=_SizeLimited(fenced_transport(fence, None)),
            follow_redirects=True,
            max_redirects=_MAX_REDIRECTS,
            timeout=DEFAULT_TIMEOUT,
        )
        #: What was refused, for the logs (the newest 50).
        self.refused: list[str] = []
        self._requests = 0
        self._at_once = asyncio.Semaphore(_AT_ONCE)

    def _refuse(self, url: str, reason: object) -> None:
        self.refused = [*self.refused[-49:], f"{url[:160]} ({reason})"[:300]]

    async def handle(self, route: Any) -> None:
        request = route.request
        if request.resource_type in _NOT_FETCHED:
            await route.abort("blockedbyclient")
            return
        self._requests += 1
        if self._requests > _MAX_REQUESTS:
            self._refuse(request.url, f"more than {_MAX_REQUESTS} requests")
            await route.abort("blockedbyclient")
            return
        async with self._at_once:
            await self._send(route, request)

    async def _send(self, route: Any, request: Any) -> None:
        headers = [
            (name, value)
            for name, value in (await request.all_headers()).items()
            if name.lower() not in _REQUEST_DROPPED and not name.startswith(":")
        ]
        try:
            outgoing = httpx.Request(
                request.method, request.url, headers=headers, content=request.post_data_buffer or b""
            )
            try:
                answer = await self._client.send(outgoing)
            finally:
                self._client.cookies.clear()
        except AddressRefused as error:
            self._refuse(request.url, error)
            await route.abort("blockedbyclient")
            return
        except (httpx.HTTPError, AdapterError, ValueError) as error:
            # Unreachable, too slow, too large: the page sees a failed request.
            self._refuse(request.url, type(error).__name__)
            await route.abort("failed")
            return
        joined: dict[str, list[str]] = {}
        for name, value in answer.headers.multi_items():
            if name.lower() not in _ANSWER_DROPPED:
                joined.setdefault(name.lower(), []).append(value)
        await route.fulfill(
            status=answer.status_code,
            # Playwright splits Set-Cookie at new lines.
            headers={
                name: ("\n" if name == "set-cookie" else ", ").join(values) for name, values in joined.items()
            },
            body=answer.content,
        )

    async def close(self) -> None:
        await self._client.aclose()


# ---------------------------------------------------------------------------- kept state

_SAME_SITE = frozenset({"Strict", "Lax", "None"})


def _under(name: str, hosts: set[str]) -> bool:
    """Whether a cookie's domain or an origin's host belongs to one of ``hosts``: the host
    itself, a name under it, or a parent the browser sends the host's cookies for."""
    name = name.lower().lstrip(".")
    if not name:
        return False
    # A parent is taken only with a dot in it ("example.com", never "com"); Chromium itself
    # refuses cookies for public suffixes such as "co.uk".
    return any(
        name == host or name.endswith("." + host) or ("." in name and host.endswith("." + name))
        for host in hosts
    )


def _cookie(value: Any) -> dict[str, Any] | None:
    if not isinstance(value, dict):
        return None
    text = ("name", "value", "domain", "path")
    if not all(isinstance(value.get(key), str) for key in text):
        return None
    cookie: dict[str, Any] = {key: value[key] for key in text}
    expires = value.get("expires", -1)
    if isinstance(expires, bool) or not isinstance(expires, (int, float)):
        return None
    cookie["expires"] = expires
    for flag in ("httpOnly", "secure"):
        if not isinstance(value.get(flag, False), bool):
            return None
        cookie[flag] = value.get(flag, False)
    same_site = value.get("sameSite", "Lax")
    if same_site not in _SAME_SITE:
        return None
    cookie["sameSite"] = same_site
    return cookie


def _origin(value: Any, hosts: set[str]) -> dict[str, Any] | None:
    if not isinstance(value, dict) or not isinstance(value.get("origin"), str):
        return None
    parts = urlsplit(value["origin"])
    if parts.scheme not in ("http", "https") or not parts.hostname or not _under(parts.hostname, hosts):
        return None
    storage = value.get("localStorage", [])
    if not isinstance(storage, list) or not all(
        isinstance(item, dict) and isinstance(item.get("name"), str) and isinstance(item.get("value"), str)
        for item in storage
    ):
        return None
    return {
        "origin": value["origin"],
        "localStorage": [{"name": i["name"], "value": i["value"]} for i in storage],
    }


def _filtered_state(state: Any, hosts: set[str]) -> dict[str, Any] | None:
    if not isinstance(state, dict) or not isinstance(state.get("cookies", []), list):
        return None
    if not isinstance(state.get("origins", []), list):
        return None
    cookies = [
        c for c in map(_cookie, state.get("cookies", [])) if c is not None and _under(c["domain"], hosts)
    ]
    origins = [o for o in (_origin(v, hosts) for v in state.get("origins", [])) if o is not None]
    return {"cookies": cookies, "origins": origins}


def _fits(kept: dict[str, Any]) -> bool:
    return len(json.dumps(kept, separators=(",", ":")).encode()) <= MAX_BROWSER_STATE_BYTES


def kept_browser_state(state: Any, hosts: set[str]) -> dict[str, Any] | None:
    """What of a browser context's state (Playwright's ``storage_state``) may be kept for a
    resume: the cookies and local storage of the adapter's own hosts only, in the shape
    Playwright takes back. A malformed state gives None; so does one over
    ``MAX_BROWSER_STATE_BYTES`` as JSON. A malformed cookie or origin is left out."""
    kept = _filtered_state(state, hosts)
    return kept if kept is not None and _fits(kept) else None


# ---------------------------------------------------------------------------- the page

#: The most an answer read in the page may have, and how many answers a page remembers.
MAX_IN_PAGE_BYTES = 10 * 1024 * 1024
_REMEMBERED = 50
#: Sent by the page itself: its cookies, its origin, its client. Never to another site.
_FETCH = """
async ([url, method, headers, body, limit]) => {
  const answer = await fetch(url, {method, headers, body: body === null ? undefined : body,
                                   credentials: "same-origin", redirect: "follow"});
  const bytes = new Uint8Array(await answer.arrayBuffer());
  if (bytes.length > limit) throw new Error("the answer is too large");
  let text = "";
  for (let at = 0; at < bytes.length; at += 32768)
    text += String.fromCharCode.apply(null, bytes.subarray(at, at + 32768));
  return [answer.status, answer.headers.get("content-type") || "", btoa(text)];
}
"""


@dataclass(frozen=True)
class InPageAnswer:
    """An answer read in the page (``page.fetch``, ``page.tapped``)."""

    status: int
    content_type: str
    data: bytes

    def text(self) -> str:
        return self.data.decode("utf-8", "replace")

    def json(self) -> Any:
        try:
            return json.loads(self.data)
        except ValueError:
            raise ParseError("the answer read in the page is not JSON") from None


def _in_page_answer(status: int, content_type: str, data: bytes) -> InPageAnswer:
    """The answer, or the stop condition it is: nothing a cheaper way may go on after."""
    if botwall.detect(status, {"content-type": content_type}, data[: botwall.MAX_BYTES]) is not None:
        raise StopCondition("security_notice")
    if status >= 400:
        raise StopCondition("unexpected_status")
    return InPageAnswer(status, content_type, data)


def _by_hand_only() -> None:
    """The page's actions belong to the browser's way of a step: a candidate that clicked would
    send what nobody approved (DAF Phase 16)."""
    if running_rung() is not None:
        raise AddressRefused("a candidate only reads (page.fetch, page.tapped): it does not act on the page")


class Page:
    """The page an adapter gets from ``ctx.browser()``: actions by CSS selector, text in and
    text out. Every action waits at most the context's timeout."""

    def __init__(self, page: Any) -> None:
        self._page = page
        #: The newest answers the page got (``tapped``).
        self._page_answers: deque[Any] = deque(maxlen=_REMEMBERED)
        on = getattr(page, "on", None)
        if on is not None:
            on("response", lambda response: self._page_answers.append(response))

    @property
    def url(self) -> str:
        """The address the page is at now (after redirects)."""
        return str(self._page.url)

    async def goto(self, url: str) -> int | None:
        """Opens ``url`` (http or https only); the HTTP status of the page, if there was an
        answer."""
        _by_hand_only()
        if urlsplit(url).scheme.lower() not in ("http", "https"):
            # file://, data:, javascript: … never reach the relay, so never the fence.
            raise AddressRefused(f"the browser opens only http and https addresses, not {url[:60]!r}")
        response = await self._page.goto(url)
        if response is None:
            return None
        status = int(response.status)
        # A bot-protection page instead of the courier's (Phase 9, A19): not the adapter's to
        # get past.
        headers = getattr(response, "headers", None)
        vendor = botwall.detect(
            status,
            headers if isinstance(headers, dict) else {},
            (await self.content()).encode("utf-8", "replace")[: botwall.MAX_BYTES],
        )
        if vendor is not None:
            raise Blocked(f"{botwall.PREFIX}{vendor}")
        return status

    async def fill(self, selector: str, value: str) -> None:
        _by_hand_only()
        await self._page.fill(selector, value)

    async def click(self, selector: str) -> None:
        _by_hand_only()
        await self._page.click(selector)

    async def press(self, selector: str, key: str) -> None:
        _by_hand_only()
        await self._page.press(selector, key)

    async def select_option(self, selector: str, value: str) -> None:
        _by_hand_only()
        await self._page.select_option(selector, value)

    async def wait_for_selector(self, selector: str) -> bool:
        """Waits until an element matches; False if none did within the timeout."""
        try:
            await self._page.wait_for_selector(selector)
        except Exception as error:
            if type(error).__name__ == "TimeoutError":
                return False
            raise
        return True

    async def wait_for_load_state(self, state: str = "load") -> None:
        if state not in ("load", "domcontentloaded", "networkidle"):
            raise ValueError("state is load, domcontentloaded or networkidle")
        await self._page.wait_for_load_state(state)

    async def text(self, selector: str) -> str | None:
        """The text of the first element that matches, or None if none does (now)."""
        element = await self._page.query_selector(selector)
        return None if element is None else str(await element.inner_text())

    async def tapped(self, path: str) -> InPageAnswer:
        """The newest answer the page already got from ``path`` (``/api/prices``): nothing is sent
        (the rung ``hybrid:tap``, DAF Phase 16). ``SchemaDrift`` when it got none."""
        for response in reversed(self._page_answers):
            if urlsplit(str(response.url)).path == path:
                kind = str((response.headers or {}).get("content-type", ""))
                return _in_page_answer(int(response.status), kind, bytes(await response.body()))
        raise SchemaDrift(f"the page got no answer from {path[:80]}")

    async def fetch(
        self,
        url: str,
        *,
        params: Mapping[str, str] | None = None,
        data: Mapping[str, str] | None = None,
        json_body: Any = None,
    ) -> InPageAnswer:
        """Asks the page's own site from inside the page, with its cookies (the rung
        ``hybrid:inpage``, DAF Phase 16): a GET, or a POST of ``data`` (a form) or ``json_body``.
        Only for what reads, and only as the candidate of a ``Step``. Like every request of the
        page it goes through the adapter's fence."""
        if running_rung() != "hybrid:inpage":
            raise AddressRefused("page.fetch is only for the candidate of a Step with rung hybrid:inpage")
        here = urlsplit(self.url)
        there = urlsplit(urljoin(self.url, url))
        if here.scheme not in ("http", "https") or (there.scheme, there.netloc) != (here.scheme, here.netloc):
            raise AddressRefused("a page asks only its own site: open the page first")
        query = "&".join(part for part in (there.query, urlencode(params or {})) if part)
        headers: dict[str, str] = {}
        body: str | None = None
        if json_body is not None:
            headers["content-type"], body = "application/json", json.dumps(json_body)
        elif data is not None:
            headers["content-type"], body = "application/x-www-form-urlencoded", urlencode(data)
        status, kind, encoded = await self._page.evaluate(
            _FETCH,
            [
                urlunsplit((there.scheme, there.netloc, there.path, query, "")),
                "GET" if body is None else "POST",
                headers,
                body,
                MAX_IN_PAGE_BYTES,
            ],
        )
        if len(str(encoded)) > MAX_IN_PAGE_BYTES * 4 // 3 + 4:  # the page may have changed its own fetch
            raise SchemaDrift("the answer read in the page is too large")
        return _in_page_answer(int(status), str(kind), base64.b64decode(str(encoded)))

    async def content(self) -> str:
        """The page's HTML as it is now: read it with the parser, keep it with ``keep_page``."""
        return str(await self._page.content())


# ---------------------------------------------------------------------------- the browser


def _quoted(part: str) -> str:
    return "'" + part.replace("'", "'\\''") + "'"


def headless_shell() -> Path:
    """Playwright's headless Chromium (what ``launch(headless=True)`` would start)."""
    root = os.environ.get("PLAYWRIGHT_BROWSERS_PATH") or os.path.expanduser("~/.cache/ms-playwright")
    found = sorted(
        glob.glob(f"{root}/chromium_headless_shell-*/chrome-headless-shell-*/chrome-headless-shell")
    )
    if not found:
        raise BrowserUnavailable(
            "the headless browser is not installed (playwright install chromium-headless-shell)"
        )
    return Path(found[-1])


def contained_chromium(work: Path) -> Path:
    """A program that starts the headless Chromium inside bubblewrap; see the module text.

    Playwright speaks with the browser over descriptors 3 and 4, so the seccomp filter goes to
    bubblewrap on descriptor 9. No network: the worker relays every request (``Relay``).
    """
    bwrap = shutil.which("bwrap")
    if bwrap is None:
        raise BrowserUnavailable("bubblewrap (bwrap) is not installed; the browser runs only inside it")
    try:
        program = seccomp.write_program(work)
    except seccomp.SeccompUnavailable as error:
        raise BrowserUnavailable(str(error)) from None
    shell = headless_shell()
    browsers = shell.parents[2]
    home = Path(os.path.expanduser("~"))
    hide_home = ["--tmpfs", str(home)] if home.is_dir() and home != Path("/") else []
    before = [
        bwrap, "--ro-bind", "/", "/", "--dev-bind", "/dev", "/dev",
        "--size", str(_TMP_BYTES), "--tmpfs", "/tmp", *hide_home,
    ]  # fmt: skip
    after = [
        "--ro-bind", str(browsers), str(browsers),
        "--unshare-pid", "--unshare-net", "--proc", "/proc", "--die-with-parent", "--seccomp", "9",
        # Tells this browser from another one of the machine (``_kill_browser``).
        "--setenv", "WORKER_BROWSER", str(work),
        "--", str(shell),
    ]  # fmt: skip
    wrapper = work / "chromium"
    wrapper.write_text(
        "#!/bin/sh\n"
        f"exec 9< {_quoted(str(program))}\n"
        "profile=\n"
        'for argument in "$@"; do\n'
        '    case "$argument" in --user-data-dir=*) profile=${argument#--user-data-dir=} ;; esac\n'
        "done\n"
        '[ -n "$profile" ] && [ -d "$profile" ] || { echo "no browser profile folder" >&2; exit 1; }\n'
        f'exec {" ".join(map(_quoted, before))} --bind "$profile" "$profile" '
        f'{" ".join(map(_quoted, after))} "$@"\n'
    )
    wrapper.chmod(0o700)
    return wrapper


#: How long a browser, and then its driver, may take to end by themselves.
STOP_STEP_S = 4.0


def _kill_browser(work: Path) -> None:
    """Ends the browser of this work folder, which did not end by itself, and its driver: the
    bubblewrap that names the folder, and the process that started it when that is ours."""
    for entry in Path("/proc").iterdir():
        with contextlib.suppress(OSError, ValueError, IndexError):
            if not entry.name.isdigit() or str(work).encode() not in (entry / "cmdline").read_bytes().split(
                b"\0"
            ):
                continue
            driver = _parent_of(int(entry.name))
            os.kill(int(entry.name), signal.SIGKILL)  # all in it go too (--die-with-parent)
            if driver > 1 and _parent_of(driver) == os.getpid():
                os.kill(driver, signal.SIGKILL)


def _parent_of(pid: int) -> int:
    # The name, in brackets, may hold anything; the parent is the second word after it.
    return int(Path(f"/proc/{pid}/stat").read_text().rpartition(")")[2].split()[1])


class ContainedBrowser:
    """The worker process's browser: started at the first lookup that asks for it, started
    again if it went away. Each ``new_page`` is a fresh context of its own."""

    def __init__(self, fence: Fence) -> None:
        self._fence = fence
        self._lock = asyncio.Lock()
        self._playwright: Any = None
        self._browser: Any = None
        self._work: Path | None = None
        #: What the pages asked for and were refused, for the logs (the newest 50).
        self._refused: list[str] = []

    async def _started(self) -> Any:
        async with self._lock:
            if self._browser is not None and self._browser.is_connected():
                return self._browser
            await self._stop()
            try:
                from playwright.async_api import Error, async_playwright
            except ImportError:
                raise BrowserUnavailable(
                    "this worker has no browser (use the browser worker image)"
                ) from None
            try:
                self._work = Path(tempfile.mkdtemp(prefix="worker-browser-"))
                chromium = contained_chromium(self._work)
                self._playwright = await async_playwright().start()
                self._browser = await self._playwright.chromium.launch(
                    headless=True,
                    env={},
                    executable_path=str(chromium),
                    args=list(CHROMIUM_ARGS),
                )
            except BrowserUnavailable:
                await self._stop()
                raise
            except Error as error:
                await self._stop()
                raise BrowserUnavailable(
                    "the browser could not be started: " + str(error).splitlines()[0][:200]
                ) from None
            return self._browser

    def _hosts(self) -> set[str]:
        return set(self._fence.hosts) | set(self._fence.trusted)

    async def new_page(self, timeout_s: float, storage_state: Any = None) -> tuple[Any, Any]:
        """A fresh context and its page, every request of which the worker relays. The caller
        closes the context (which closes its relay too). ``storage_state``: the cookies and
        local storage of a paused lookup (Phase 8.4), restored when well formed and only for
        the adapter's own hosts; anything else starts empty."""
        browser = await self._started()
        options: dict[str, Any] = {"accept_downloads": False, "service_workers": "block"}
        restored = kept_browser_state(storage_state, self._hosts()) if storage_state is not None else None
        if restored and (restored["cookies"] or restored["origins"]):
            options["storage_state"] = restored
        context = await browser.new_context(**options)
        relay = Relay(self._fence)
        try:
            context.set_default_timeout(timeout_s * 1000)
            await context.route("**/*", relay.handle)
            page = await context.new_page()
        except BaseException:
            with contextlib.suppress(Exception):
                await context.close()
            await relay.close()
            raise

        async def closed(_: Any) -> None:
            self._refused = [*self._refused, *relay.refused][-50:]
            await relay.close()

        context.on("close", closed)
        return context, page

    async def storage_state(self, context: Any, log: Any = None) -> dict[str, Any]:
        """The cookies and local storage of ``context`` worth keeping for a resume: the
        adapter's own hosts only, at most ``MAX_BROWSER_STATE_BYTES`` (else nothing: the
        resume then starts with an empty browser, as before Phase 8.4)."""
        kept = _filtered_state(await context.storage_state(), self._hosts())
        if kept is None:
            return {}
        if not _fits(kept):
            if log is not None:
                log.warning("browser_state_not_kept", reason="browser state too large, not kept")
            return {}
        return kept

    @property
    def refused(self) -> list[str]:
        """What pages asked for and were refused (closed contexts; the newest 50)."""
        return list(self._refused)

    async def _stop(self) -> None:
        # Each step has its own time: a browser that does not answer must not keep its driver and
        # its folder alive (DAF Phase 17).
        stopped = True
        for thing, method in ((self._browser, "close"), (self._playwright, "stop")):
            if thing is not None:
                stopped = False
                with contextlib.suppress(Exception):
                    await asyncio.wait_for(getattr(thing, method)(), STOP_STEP_S)
                    stopped = True
        if not stopped and self._work is not None:
            _kill_browser(self._work)
        if self._work is not None:
            shutil.rmtree(self._work, ignore_errors=True)
        self._playwright = self._browser = self._work = None

    async def close(self) -> None:
        async with self._lock:
            await self._stop()
