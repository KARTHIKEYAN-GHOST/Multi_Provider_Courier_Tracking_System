"""A headless browser the agent drives, fenced in by ``Net``.

Every request a page makes passes ``_gate``: documents, form posts and scripted calls only
to approved addresses, static parts (scripts, styles, pictures) also from public hosts.
The gate does not see the hops of a redirect, nor WebSockets, so every connection the
browser makes also goes through ``FenceProxy``: nothing inside this machine or a private
network is reached, whatever a page redirects to, and names are checked when connecting.
Requests to approved addresses are noted down, because what the agent is after is exactly
that: which request, with which fields, brings the tracking answer. The adapter it writes
repeats that request without a browser.

The browser process is started with an empty environment and a fresh profile, so no
secret of the service and nothing from an earlier task is within its reach.

Chromium's own sandbox cannot be used here (it needs user namespaces the way neither this
host's AppArmor nor a container allows them), so Playwright starts it with --no-sandbox.
Instead the whole browser runs inside bubblewrap (``contained_chromium``): under the seccomp
filter of ``ai_repair/seccomp.py``, with the file system read-only except ``/tmp`` and
``/dev``, the home folder hidden, and a PID namespace and ``/proc`` of its own, so that a page
that took over the browser could neither see the service's processes (nor their
environment, which holds its tokens) nor call into the kernel beyond what a browser needs.
"""

from __future__ import annotations

import contextlib
import glob
import os
import shutil
import tempfile
import time
from dataclasses import dataclass
from dataclasses import field as dataclass_field
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

import httpx

from .. import seccomp
from .net import FenceProxy, Net, NetRefused, checked_transport

_DESCRIBE = """() => {
  const cut = (s, n) => (s || '').replace(/\\s+/g, ' ').trim().slice(0, n);
  const field = (e) => ({
    tag: e.tagName.toLowerCase(), type: e.getAttribute('type') || '', name: e.getAttribute('name') || '',
    id: e.id || '', placeholder: cut(e.getAttribute('placeholder'), 40),
    // A password field never shows what is in it, typed by the agent or filled by the site.
    value: e.type === 'password' ? (e.value ? '(filled in)' : '') : cut(e.value, 60),
    text: cut(e.innerText, 40),
    // A hidden field's whole value, for the list of real data only (a result as JSON, a
    // __VIEWSTATE): never shown to the agent.
    hidden: e.type === 'hidden' ? (e.value || '').slice(0, 50000) : '',
  });
  const forms = [...document.forms].slice(0, 8).map((f) => ({
    action: f.getAttribute('action') || '', method: (f.getAttribute('method') || 'get').toLowerCase(),
    id: f.id || '', fields: [...f.querySelectorAll('input,select,textarea,button')].slice(0, 40).map(field),
  }));
  const loose = [...document.querySelectorAll('input,select,textarea,button')]
    .filter((e) => !e.form).slice(0, 20).map(field);
  const links = [...document.querySelectorAll('a[href]')].slice(0, 40)
    .map((a) => ({ text: cut(a.innerText, 40), href: a.getAttribute('href') }))
    .filter((a) => a.text);
  const pictures = [...document.querySelectorAll('img')].slice(0, 10)
    .map((i) => ({ alt: cut(i.alt, 40), src: cut(i.getAttribute('src'), 120), id: i.id || '' }));
  const body = document.body ? document.body.innerText : '';
  // raw: the text uncollapsed, for the list of real data only: a table's cells on lines and
  // between tabs of their own (more of it than of text, which its whitespace makes longer).
  return { title: document.title, text: cut(body, 3000), raw: body.slice(0, 12000),
           forms, loose, links, pictures };
}"""


_SCRIPTS = """() => [...document.scripts].slice(0, 200).map((s) => ({
  src: s.src || '', chars: s.src ? 0 : (s.text || '').length,
}))"""
_SCRIPT_TEXT = """(n) => {
  const s = document.scripts[n];
  return s ? { src: s.src || '', text: s.src ? '' : (s.text || '').slice(0, 2000000) } : null;
}"""


def window(text: str, offset: int, limit: int) -> str:
    """``limit`` characters of ``text`` from ``offset`` (kept within it), headed by where."""
    total = len(text)
    start = min(max(offset, 0), total)
    end = min(start + limit, total)
    more = f"\n[... more: offset {end} ...]" if end < total else ""
    return f"chars {start}-{end} of {total}\n{text[start:end]}{more}"


#: The largest element a CAPTCHA picture may be taken of, in CSS pixels.
MAX_PICTURE_WIDTH = 600
MAX_PICTURE_HEIGHT = 300


#: The kind of ``page_data`` for the list of real data (``leaks``): a node per line.
PAGE_LINES = "text/x-page-lines"
#: A field's ``value`` that is form machinery the adapter posts, like a field's name: a
#: hidden field's, a password's, a box's, a button's. A list's option's too (only its text
#: is shown).
_MACHINERY_TYPES = frozenset(
    {"hidden", "password", "checkbox", "radio", "submit", "button", "image", "reset"}
)


#: The page's own requests kept for ``requests`` and ``capture`` (Phase 5): how many, how long
#: an address, how much of an answer is read at all, kept, and shown in the list.
MAX_PAGE_REQUESTS = 50
_MAX_REQUEST_URL = 2_000
MAX_READ_BYTES = 2_000_000
MAX_KEPT_BODY = 65_536
SHOWN_BODY = 2_000
#: Answers read for the agent: data, never a page (a page is read with page_html).
_READ_KINDS = ("json", "text/plain", "xml", "javascript")
#: Request headers never kept: this side's cookies and whatever names a login outright.
_DROPPED_HEADERS = frozenset({"cookie", "authorization", "x-api-key"})

#: How an answer starts when the browser clicked nothing at all.
NOT_CLICKED = "The browser reports that nothing was clicked"


@dataclass
class PageRequest:
    """One data request the open page made itself (xhr, fetch, a document), as the agent sees
    it: request headers without cookies or logins, a filled value shown as ``[filled]``."""

    n: int
    method: str
    url: str
    status: int
    frame_host: str
    request_headers: dict[str, str] = dataclass_field(default_factory=dict)
    content_type: str = ""
    #: The answer, at most ``MAX_KEPT_BODY`` characters; None when it was not read.
    body: str | None = None
    body_note: str = ""


def kept_headers(headers: dict[str, str], carries: Any) -> dict[str, str]:
    """A request's headers as the agent may see them (M5): no cookie, authorization, proxy or
    API-key header at all, and a header carrying a login or answer value as ``[filled]``."""
    kept: dict[str, str] = {}
    for name, value in headers.items():
        lower = str(name).lower()
        if lower in _DROPPED_HEADERS or lower.startswith("proxy-"):
            continue
        text = str(value)
        kept[lower] = "[filled]" if carries is not None and text and carries(text) else text[:500]
    return kept


def _readable(kind: str) -> bool:
    kind = kind.lower()
    return "html" not in kind and any(part in kind for part in _READ_KINDS)


class BrowserUnavailable(Exception):
    """The browser cannot be started on this machine. The text says how to install it."""


def _field_line(field: dict[str, str]) -> str:
    parts = [field["tag"]]
    for name in ("type", "name", "id", "value", "placeholder", "text"):
        if field.get(name):
            parts.append(f'{name}="{field[name]}"')
    return "    " + " ".join(parts)


def _fields(seen: dict[str, Any]) -> list[dict[str, Any]]:
    fields = [field for form in seen.get("forms") or () for field in form.get("fields") or ()]
    return [*fields, *(seen.get("loose") or ())]


def page_data(seen: dict[str, Any]) -> str:
    """The data a described page showed (``Browser.page_text``, read as ``PAGE_LINES``): its
    title and text, the text again split at its lines and tabs (each cell of a table on a line
    of its own), and each field's value and option or button text on lines of their own (a
    read-only textbox showing the consignee's name and phone). Not the fields' names, ids and
    types, which the adapter must name, nor the values that are form machinery
    (``_MACHINERY_TYPES``, a list's)."""
    lines = [str(seen.get("title") or ""), str(seen.get("text") or "")]
    lines += str(seen.get("raw") or "").replace("\t", "\n").splitlines()
    for field in _fields(seen):
        kind = str(field.get("type") or "").casefold()
        if field.get("tag") not in ("select", "button") and kind not in _MACHINERY_TYPES:
            lines.append(str(field.get("value") or ""))
        lines.append(str(field.get("text") or ""))
    return "\n".join(line.strip() for line in lines if line.strip())


def page_hidden(seen: dict[str, Any]) -> list[str]:
    """The described page's hidden fields' whole values (``Browser.page_hidden``): the list
    of real data takes those long enough to be data (``leaks.hidden_runs``)."""
    return [str(field.get("hidden") or "") for field in _fields(seen) if field.get("hidden")]


def _headless_shell() -> Path:
    """Playwright's headless Chromium (the program ``launch(headless=True)`` would start)."""
    root = os.environ.get("PLAYWRIGHT_BROWSERS_PATH") or os.path.expanduser("~/.cache/ms-playwright")
    found = sorted(
        glob.glob(f"{root}/chromium_headless_shell-*/chrome-headless-shell-*/chrome-headless-shell")
    )
    if not found:
        raise BrowserUnavailable(
            "the headless browser is not installed (run: uv run playwright install chromium-headless-shell)"
        )
    return Path(found[-1])


def contained_chromium(work: Path) -> Path:
    """A program that starts the headless Chromium inside bubblewrap; see the module text.

    Playwright speaks with the browser over file descriptors 3 and 4, so the filter is handed
    to bubblewrap on descriptor 9. The network is shared: every connection still goes through
    ``FenceProxy``.
    """
    bwrap = shutil.which("bwrap")
    if bwrap is None:
        raise BrowserUnavailable("bubblewrap (bwrap) is not installed; the browser runs only inside it")
    try:
        program = seccomp.write_program(work)
    except seccomp.SeccompUnavailable as error:
        raise BrowserUnavailable(str(error)) from None
    shell = _headless_shell()
    browsers = shell.parents[2]
    home = Path(os.path.expanduser("~"))
    hide_home = ["--tmpfs", str(home)] if home.is_dir() and home != Path("/") else []
    # /tmp is the browser's own, small and empty: the host's /tmp holds the task's clone and the
    # home git reads its settings from, which a browser taken over by a page could have changed
    # to send the push, and its token, elsewhere (5a). Only its profile folder, which
    # Playwright makes in the host's /tmp and names with --user-data-dir, is bound into it.
    before = [
        bwrap, "--ro-bind", "/", "/", "--dev-bind", "/dev", "/dev",
        "--size", str(_TMP_BYTES), "--tmpfs", "/tmp", *hide_home,
    ]  # fmt: skip
    after = [
        "--ro-bind", str(browsers), str(browsers),
        "--unshare-pid", "--proc", "/proc", "--die-with-parent", "--seccomp", "9", "--", str(shell),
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


#: The size of the browser's own /tmp.
_TMP_BYTES = 256 * 1024**2


def _quoted(part: str) -> str:
    return "'" + part.replace("'", "'\\''") + "'"


#: WebRTC sends UDP straight from the browser, never through the proxy: a page reached a local
#: UDP port that way (verified). Chromium then sends no UDP that is not proxied, and QUIC is off
#: (bug fixes 4b).
NO_UDP = (
    "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
    "--webrtc-ip-handling-policy=disable_non_proxied_udp",
    "--disable-quic",
)


#: While only reading is allowed (DAF Phase 14): a page's background workers send requests and
#: WebSockets that the page gate never sees, so there are none. A page that looks for them
#: finds a browser without them.
NO_SHARED_WORKERS = ("--disable-shared-workers",)
NO_WORKERS = """(() => {
  for (const name of ["Worker", "SharedWorker", "WebSocketStream", "WebTransport"]) {
    try { delete globalThis[name]; } catch (error) {}
    try {
      Object.defineProperty(globalThis, name, { value: undefined, writable: false, configurable: false });
    } catch (error) {}
  }
})();"""


def gate_decision(
    net: Net, url: str, kind: str, post_data: str | None, headers: dict[str, str], frame_url: str
) -> str:
    """What the page gate does with one request of a page: "allowed", "learned" (allowed, and
    its host may now receive secrets) or "refused".

    A request that carries a login or answer value (``Net.carries_secret``, in any encoding, in
    the address, the body or a header) goes only to a host secrets may go to, or to a host under
    the courier's domain that the courier's own page sends it to: the requesting frame's
    document is on a host secrets may go to (critique H1). That host is learned. A page on
    another subdomain (a blog, a taken-over host) cannot teach one. Other requests follow
    ``Net.static_allowed``, which reaches the whole domain."""
    carries = net.carries_secret
    texts = [url, post_data or "", *(str(value) for value in headers.values())]
    if carries is None or not any(carries(text) for text in texts if text):
        return "allowed" if net.static_allowed(url, kind) else "refused"
    try:
        host = (urlsplit(url).hostname or "").lower()
        page_host = (urlsplit(frame_url).hostname or "").lower()
    except ValueError:
        return "refused"
    if net.allowed(url, secret=True):
        return "allowed"
    if net.allowed(url) and net.in_domain(host) and page_host in net.secret_hosts:
        net.learn_secret_host(host)
        return "learned"
    return "refused"


def read_answer(kind: str, length: str | None, body: Any) -> tuple[str | None, str]:
    """The answer of a page's request as the agent may read it, and a note on why not:
    only data (JSON, plain text, XML, script), never past ``MAX_READ_BYTES`` (an answer
    saying it is larger is not read at all, one that is once read is dropped)."""
    if not _readable(kind):
        return None, "not read: a page or a picture (use page_html for the page)"
    if length is not None:
        try:
            if int(length) > MAX_READ_BYTES:
                return None, "not read: larger than 2 MB"
        except ValueError:
            pass
    try:
        data: bytes = body()
    except Exception:
        return None, "not read: the browser kept no answer"
    if len(data) > MAX_READ_BYTES:
        return None, "not read: larger than 2 MB"
    return data.decode("utf-8", "replace")[:MAX_KEPT_BODY], ""


@dataclass(frozen=True)
class Download:
    """A download the page started: where it is, and what the page's session sends for it
    (never shown to the model)."""

    url: str
    name: str
    cookies: str
    user_agent: str


class Browser:
    def __init__(self, net: Net, *, timeout_s: float = 30.0) -> None:
        self._net, self._timeout_ms = net, int(timeout_s * 1000)
        self._playwright: Any = None
        self._browser: Any = None
        self._page: Any = None
        self._requests: list[str] = []
        self._refused: list[str] = []
        #: The page's own data requests (``PageRequest``), at most ``MAX_PAGE_REQUESTS``.
        self._page_requests: list[PageRequest] = []
        #: Scripts fetched for ``script_text``, by address.
        self._script_cache: dict[str, str] = {}
        #: What the page showed as the last ``describe`` read it (``page_data``): its text and
        #: its fields' values, without their names and ids or the requests (the page's data,
        #: ``leaks``; an adapter must name its fields and buttons).
        self.page_text = ""
        #: Its hidden fields' whole values (``page_hidden``), never shown.
        self.page_hidden: list[str] = []
        self._proxy: FenceProxy | None = None
        self._work: Path | None = None

    # ------------------------------------------------------------------ start and stop

    def _start(self) -> Any:
        if self._page is not None:
            return self._page
        try:
            from playwright.sync_api import Error, sync_playwright
        except ImportError:
            raise BrowserUnavailable("the playwright package is not installed (run: uv sync)") from None
        try:
            self._work = Path(tempfile.mkdtemp(prefix="agent-browser-"))
            chromium = contained_chromium(self._work)
            self._proxy = FenceProxy(self._net)
            self._playwright = sync_playwright().start()
            # Playwright also sends this machine's own addresses through the proxy
            # (it adds <-loopback> to the bypass rules), so nothing goes around it.
            self._browser = self._playwright.chromium.launch(
                headless=True,
                env={},
                proxy={"server": self._proxy.url},
                executable_path=str(chromium),
                args=[*NO_UDP, *(NO_SHARED_WORKERS if self._net.read_only else ())],
            )
        except BrowserUnavailable:
            self.close()
            raise
        except Error as error:
            self.close()
            raise BrowserUnavailable(
                "the browser could not be started (run: uv run playwright install chromium-headless-shell): "
                + str(error).splitlines()[0][:200]
            ) from None
        context = self._browser.new_context(accept_downloads=False, service_workers="block")
        context.set_default_timeout(self._timeout_ms)
        context.route("**/*", self._gate)
        if self._net.read_only:
            # A page could send what it was asked to do over a WebSocket, past the gate.
            context.route_web_socket("**/*", lambda socket: socket.close())
            context.add_init_script(NO_WORKERS)
        context.on("response", self._note)
        self._page = context.new_page()
        return self._page

    def close(self) -> None:
        for thing, method in ((self._browser, "close"), (self._playwright, "stop"), (self._proxy, "close")):
            if thing is not None:
                with contextlib.suppress(Exception):
                    getattr(thing, method)()
        self._playwright = self._browser = self._page = self._proxy = None
        if self._work is not None:
            shutil.rmtree(self._work, ignore_errors=True)
            self._work = None

    # ------------------------------------------------------------------ the fence

    def _gate(self, route: Any) -> None:
        request = route.request
        try:
            frame_url = str(request.frame.url)
        except Exception:  # a request of no frame (a worker's): no page vouches for it
            frame_url = ""
        try:
            headers = dict(request.headers)
        except Exception:
            headers = {}
        decision = "refused"
        if self._net.method_allowed(str(request.method)):
            decision = gate_decision(
                self._net, request.url, request.resource_type, request.post_data, headers, frame_url
            )
        if decision == "learned":
            host = (urlsplit(request.url).hostname or "").lower()
            if len(self._requests) < 200:
                self._requests.append(f"secret host learned: {host}")
        if decision != "refused":
            route.continue_()
        else:
            if len(self._refused) < 20:
                self._refused.append(f"{request.method} {request.url[:160]}")
            route.abort()

    def _note(self, response: Any) -> None:
        request = response.request
        if request.resource_type not in ("document", "xhr", "fetch") or not self._net.allowed(request.url):
            return
        line = f"{request.method} {request.url[:300]} -> {response.status}"
        body = request.post_data
        if body:
            line += f"\n      sent: {body[:1500]}"
        if len(self._requests) < 200:
            self._requests.append(line)
        try:
            frame_host = (urlsplit(str(request.frame.url)).hostname or "").lower()
        except Exception:  # a worker's request: no page vouches for it
            frame_host = ""
        host = (urlsplit(request.url).hostname or "").lower()
        if request.resource_type in ("xhr", "fetch"):
            # The courier's own page called it: a key it answers with may be captured (M2).
            self._net.learn_page_host(host, frame_host)
        if len(self._page_requests) >= MAX_PAGE_REQUESTS:
            return
        try:
            sent = dict(request.headers)
        except Exception:
            sent = {}
        try:
            answer_headers = {str(k).lower(): str(v) for k, v in dict(response.headers).items()}
        except Exception:
            answer_headers = {}
        kind = answer_headers.get("content-type", "")
        entry = PageRequest(
            n=len(self._page_requests) + 1,
            method=str(request.method),
            url=str(request.url)[:_MAX_REQUEST_URL],
            status=int(response.status),
            frame_host=frame_host,
            request_headers=kept_headers(sent, self._net.carries_secret),
            content_type=kind[:200],
        )
        entry.body, entry.body_note = read_answer(kind, answer_headers.get("content-length"), response.body)
        self._page_requests.append(entry)

    # ------------------------------------------------------------------ what the agent can do

    def _act(self, what: Any, *, slow_ok: bool = False) -> str:
        """Does ``what`` and describes the page. ``slow_ok``: a page that loads slowly is shown
        as far as it came; a click that timed out did not happen as asked, and says so."""
        from playwright.sync_api import Error

        try:
            what()
        except Error as error:
            first = str(error).splitlines()[0][:300]
            if not slow_ok or "Timeout" not in first:
                return f"The browser reports: {first}\n\n{self.describe()}"
        try:
            self._page.wait_for_load_state("networkidle", timeout=min(self._timeout_ms, 8000))
        except Error as error:
            first = str(error).splitlines()[0][:300]
            if "networkidle" not in first and "Timeout" not in first:
                return f"The browser reports: {first}\n\n{self.describe()}"
        return self.describe()

    def open(self, url: str) -> str:
        self._net.spend(url)
        page = self._start()
        return self._act(lambda: page.goto(url, wait_until="domcontentloaded"), slow_ok=True)

    def _cannot_click(self, selector: str) -> str | None:
        """Why ``selector`` cannot be clicked (not there, hidden, covered), or None. Nothing is
        clicked: a wrong selector is told apart from a click that may have reached the site."""
        from playwright.sync_api import Error

        try:
            self._require_page().click(selector, trial=True)
        except Error as error:
            return f"{NOT_CLICKED}: {str(error).splitlines()[0][:300]}"
        return None

    def click(self, selector: str) -> str:
        page = self._require_page()
        self._net.spend(page.url)
        if (why := self._cannot_click(selector)) is not None:
            return f"{why}\n\n{self.describe()}"
        return self._act(lambda: page.click(selector))

    def type(self, selector: str, text: str) -> str:
        page = self._require_page()
        from playwright.sync_api import Error

        try:
            page.fill(selector, text)
        except Error as error:
            return f"The browser reports: {str(error).splitlines()[0][:300]}"
        return f"typed into {selector}"

    def wait_for(self, selector: str, budget_ms: int) -> str:
        """Waits until an element is visible, at most ``budget_ms``."""
        page = self._require_page()
        from playwright.sync_api import Error

        started = time.monotonic()
        try:
            page.locator(selector).first.wait_for(state="visible", timeout=budget_ms)
        except Error as error:
            return f"The browser reports: {str(error).splitlines()[0][:300]}"
        return f"{selector} is there after {int((time.monotonic() - started) * 1000)} ms\n\n{self.describe()}"

    def download(self, selector: str) -> Download | str:
        """Clicks what starts a download. The browser is never given a place to write a file:
        it refuses the file and names its address, which the toolbox fetches itself."""
        page = self._require_page()
        self._net.spend(page.url)
        if (why := self._cannot_click(selector)) is not None:
            return why
        from playwright.sync_api import Error

        try:
            with page.expect_download(timeout=min(self._timeout_ms, 15_000)) as started:
                page.click(selector)
            found = started.value
            url, name = str(found.url), str(found.suggested_filename)
            if urlsplit(url).scheme not in ("http", "https"):
                return "The browser reports: the page made the file itself; read it from the page instead"
            cookies = "; ".join(f"{c['name']}={c['value']}" for c in page.context.cookies([url]))
            agent = str(page.evaluate("() => navigator.userAgent"))
        except Error as error:
            return f"The browser reports: {str(error).splitlines()[0][:300]}"
        return Download(url, name, cookies, agent)

    def select(self, selector: str, value: str) -> str:
        page = self._require_page()
        from playwright.sync_api import Error

        try:
            page.select_option(selector, value)
        except Error as error:
            return f"The browser reports: {str(error).splitlines()[0][:300]}"
        return f"selected {value} in {selector}"

    def _require_page(self) -> Any:
        if self._page is None:
            raise NetRefused("no page is open yet: use open_page first")
        return self._page

    def html(self, selector: str | None = None, offset: int = 0, limit: int = 20_000) -> str:
        """The page's HTML as it is now, or of one element: ``limit`` characters from
        ``offset``, with where they are (``chars a-b of N``)."""
        page = self._require_page()
        from playwright.sync_api import Error

        try:
            text: str = (
                page.locator(selector).first.evaluate("e => e.outerHTML") if selector else page.content()
            )
        except Error as error:
            return f"The browser reports: {str(error).splitlines()[0][:300]}"
        return window(text, offset, limit)

    def page_requests(self) -> list[PageRequest]:
        """The page's own data requests so far (a copy)."""
        return list(self._page_requests)

    def scripts(self) -> list[dict[str, Any]]:
        """The open page's scripts: number, address (only the host of one outside the approved
        addresses, marked so) and the size of an inline one."""
        page = self._require_page()
        from playwright.sync_api import Error

        try:
            found: list[dict[str, Any]] = page.evaluate(_SCRIPTS)
        except Error as error:
            raise NetRefused(f"the scripts could not be read: {str(error).splitlines()[0][:200]}") from None
        listed = []
        for n, script in enumerate(found[:200], 1):
            src = script.get("src") or None
            if src and not self._net.allowed(str(src)):
                src = f"{(urlsplit(str(src)).hostname or '?')} (not approved)"
            listed.append({"n": n, "src": src, "inline_chars": int(script.get("chars") or 0)})
        return listed

    def script_text(self, n: int) -> str:
        """The text of script ``n``: an inline one as the page has it, an external one fetched
        once without cookies or secrets, only from an approved address, at most 2 MB."""
        page = self._require_page()
        from playwright.sync_api import Error

        if n < 1:
            raise NetRefused(f"there is no script {n}")
        try:
            script: dict[str, Any] | None = page.evaluate(_SCRIPT_TEXT, n - 1)
        except Error as error:
            raise NetRefused(f"the script could not be read: {str(error).splitlines()[0][:200]}") from None
        if script is None:
            raise NetRefused(f"there is no script {n}")
        src = script.get("src")
        if not src:
            return str(script.get("text") or "")
        return self._fetch_script(str(src))

    def _fetch_script(self, src: str) -> str:
        if src in self._script_cache:
            return self._script_cache[src]
        if not self._net.allowed(src):
            raise NetRefused("that script is not on an approved address")
        self._net.spend(src)
        # The agent's own checked connection (``connect_address``): no cookie, no header of
        # the page, nothing filled in. A script is the courier's code, never a secret's place.
        with httpx.Client(
            timeout=30.0, follow_redirects=False, transport=checked_transport(self._net), trust_env=False
        ) as client:
            try:
                with client.stream("GET", src) as answer:
                    data = b""
                    for chunk in answer.iter_bytes():
                        data += chunk
                        if len(data) > MAX_READ_BYTES:
                            raise NetRefused("the script is larger than 2 MB")
            except httpx.HTTPError as error:
                raise NetRefused(f"the script could not be fetched ({type(error).__name__})") from None
        text = data.decode("utf-8", "replace")
        self._script_cache[src] = text
        return text

    def screenshot(self, selector: str | None = None, *, limit: int = 100_000) -> tuple[str, bytes] | None:
        """A picture of the visible page, or of one element, for a person to read a CAPTCHA
        from: PNG, or JPEG if that is too large. None if none fits in ``limit`` bytes or the
        browser cannot make one."""
        page = self._require_page()
        from playwright.sync_api import Error

        if selector is None or selector.strip().lower() in {"html", "body", ":root", "*"}:
            # Never the whole page: it could show a login typed into it.
            return None
        target = page.locator(selector).first
        try:
            box = target.bounding_box(timeout=min(self._timeout_ms, 10_000))
        except Error:
            return None
        if box is None or box["width"] > MAX_PICTURE_WIDTH or box["height"] > MAX_PICTURE_HEIGHT:
            # A CAPTCHA is small; a large element is most of the page.
            return None
        try:
            # Never an element with something typed into it (a login form).
            filled = target.evaluate(
                "e => [e, ...e.querySelectorAll('input, textarea')].some("
                "x => (x.tagName === 'INPUT' || x.tagName === 'TEXTAREA') && x.type !== 'hidden' && x.value)"
            )
        except Error:
            return None
        if filled:
            return None
        for kind, quality in (("png", None), ("jpeg", 70), ("jpeg", 40)):
            try:
                options: dict[str, Any] = {"type": kind, "timeout": min(self._timeout_ms, 10_000)}
                if quality is not None:
                    options["quality"] = quality
                shot: bytes = target.screenshot(**options)
            except Error:
                return None
            if 0 < len(shot) <= limit:
                return f"image/{kind}", shot
        return None

    def content(self) -> str:
        """The whole page, uncut (for keeping it on this machine: ``save_page``)."""
        return str(self._require_page().content())

    def address(self) -> str:
        """The open page's address (a kept page's replay answers only requests for its path)."""
        return str(self._require_page().url)

    def describe(self) -> str:
        """What a person would see and could use on the page, and the requests made so far."""
        page = self._require_page()
        from playwright.sync_api import Error

        try:
            seen: dict[str, Any] = page.evaluate(_DESCRIBE)
        except Error as error:
            self.page_text, self.page_hidden = "", []
            return f"The page could not be read: {str(error).splitlines()[0][:300]}"
        self.page_text, self.page_hidden = page_data(seen), page_hidden(seen)
        lines = [f"URL: {page.url}", f"Title: {seen['title']}", "", "Text on the page:", seen["text"], ""]
        for number, form in enumerate(seen["forms"], 1):
            lines.append(
                f'Form {number}: method={form["method"]} action="{form["action"]}" id="{form["id"]}"'
            )
            lines += [_field_line(field) for field in form["fields"]]
        if seen["loose"]:
            lines.append("Inputs and buttons outside a form:")
            lines += [_field_line(field) for field in seen["loose"]]
        if seen["pictures"]:
            lines.append("Pictures: " + "; ".join(f'{p["src"]} (alt="{p["alt"]}")' for p in seen["pictures"]))
        if seen["links"]:
            lines.append("Links: " + "; ".join(f"{a['text']} -> {a['href']}" for a in seen["links"]))
        if self._requests:
            lines += ["", "Requests the browser made to the approved addresses since the last look:"]
            lines += ["  " + line for line in self._requests[-25:]]
            self._requests.clear()
        if self._proxy is not None:
            self._refused += self._proxy.refused()
        if self._refused:
            lines += ["", "Refused (not approved addresses): " + "; ".join(self._refused[:8])]
            self._refused.clear()
        return "\n".join(lines)
