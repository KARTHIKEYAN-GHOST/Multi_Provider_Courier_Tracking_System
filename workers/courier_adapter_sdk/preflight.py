"""What a worker proves before it takes work (DAF Phase 17, M5; spec 02 §8-§11, 09 §18).

At start the worker checks itself. Nothing here leaves the machine: no site is asked and no
login is used.

- **Quick checks**, every time: the adapter's program, the messages it exchanges with the Engine,
  its fence. They never start a browser.
- **Full checks**, after a change: those, and the browser of an adapter that uses one, started in
  its box and made to draw a page of our own.

What a change is, the Engine decides from the ``Environment``: the digests of the program and of the
installed packages, the Python and the browser. If it has a full pass for the same environment
that is young enough, the quick checks are enough.

Each check has its own time limit. One that fails, hangs or is missing means no work is taken:
the worker tries again by itself, and the Engine tells those who want the task done.

Apart from that, and never a reason to stop: after a change the worker looks at the site's public
start page once, if the adapter names one (``look``).
"""

from __future__ import annotations

import asyncio
import contextlib
import hashlib
import importlib.metadata
import platform
import re
import sys
import time
from collections.abc import Awaitable, Callable
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import TYPE_CHECKING, Any, Literal

import httpx
from bs4 import BeautifulSoup

from . import botwall, fence
from .browser import BrowserUnavailable, ContainedBrowser, Page, headless_shell
from .errors import Blocked
from .fence import AddressRefused
from .http import new_client

if TYPE_CHECKING:
    from .base import Adapter

Mode = Literal["fast", "full"]
QUICK_S = 5.0
BROWSER_S = 60.0
LOOK_S = 30.0
CLEANUP_S = 5.0
#: As much of the start page as is read.
MAX_PAGE = 2_000_000
#: An address no adapter may ever reach: the cloud's metadata service.
_NEVER = "http://169.254.169.254/latest/meta-data/"


# ------------------------------------------------------------------------------ the environment


def _files_digest(files: list[Path], root: Path) -> str:
    digest = hashlib.sha256()
    for file in sorted(files):
        digest.update(f"{file.relative_to(root)}\0".encode())
        digest.update(hashlib.sha256(file.read_bytes()).digest())
    return digest.hexdigest()[:16]


def _packages_digest() -> str:
    found = sorted({f"{d.name}=={d.version}".lower() for d in importlib.metadata.distributions()})
    return hashlib.sha256("\n".join(found).encode()).hexdigest()[:16]


def _browser_version() -> str:
    """The installed headless Chromium (its folder names its build); no browser is started."""
    try:
        return headless_shell().parents[1].name[:64]
    except BrowserUnavailable:
        return "missing"


@dataclass(frozen=True)
class Environment:
    """What the checks ran on. Another value anywhere is a change."""

    adapter_version: str
    source_digest: str
    packages_digest: str
    runtime_binary: str
    runtime_version: str
    browser_version: str | None = None

    @classmethod
    def of(cls, adapter: Adapter, code: str | None) -> Environment:
        sdk = Path(__file__).resolve().parent
        ours = _files_digest([*sdk.rglob("*.py")], sdk)
        return cls(
            # Whatever it is, the Engine can keep it: the check below says what is wrong with it.
            adapter_version=re.sub(r"[^!-~]", "?", str(adapter.version))[:64] or "?",
            source_digest=hashlib.sha256(f"{code}\0{ours}".encode()).hexdigest()[:16],
            packages_digest=_packages_digest(),
            runtime_binary=sys.executable[:200],
            runtime_version=platform.python_version(),
            browser_version=_browser_version() if adapter.uses_browser is True else None,
        )

    def wire(self) -> dict[str, Any]:
        return {k: v for k, v in asdict(self).items() if v is not None}


# ------------------------------------------------------------------------------------ the checks


def _plain(text: str) -> str:
    """On one line and without control characters: the Engine refuses others."""
    return "".join(c if c.isprintable() else " " for c in text)[:200]


@dataclass(frozen=True)
class Suite:
    """One check that was run."""

    name: str
    result: Literal["passed", "failed", "timeout"]
    dur_ms: int
    #: What is wrong, for an administrator: our own words, or the kind of error.
    detail: str | None = None

    def wire(self) -> dict[str, Any]:
        found = {k: v for k, v in asdict(self).items() if v is not None}
        return {**found, "detail": _plain(self.detail)} if self.detail else found


class CheckFailed(Exception):
    """A check's own words for what is wrong."""


@dataclass
class Outcome:
    mode: Mode
    suites: list[Suite] = field(default_factory=list)

    @property
    def passed(self) -> bool:
        return bool(self.suites) and all(s.result == "passed" for s in self.suites)


def _suite_program(adapter: Adapter) -> None:
    if not re.fullmatch(r"[a-z][a-z0-9_]{0,49}", str(adapter.key)):
        raise CheckFailed("the adapter's key is not a plain name")
    if BeautifulSoup("<p id=a>b</p>", "html.parser").select_one("#a") is None:
        raise CheckFailed("the HTML parser does not work")
    try:
        httpx.create_ssl_context()  # as the adapter's requests do
    except OSError:
        raise CheckFailed("the certificate authorities cannot be read: no https site works") from None


def _suite_messages(adapter: Adapter) -> None:
    """A job as the Engine sends it is read, and an answer as the Engine reads it is written."""
    from .contracts import JobResult, JobTrackEnvelope, new_id, utc_now
    from .contracts import Outcome as Said

    job: dict[str, Any] = {
        "message_id": new_id(), "type": "job.track", "schema_version": "1.0",
        "occurred_at": "2026-01-01T00:00:00Z", "correlation_id": new_id(), "causation_id": None,
        "producer": "preflight",
        "payload": {
            "job_id": new_id(), "attempt": 1, "adapter_key": adapter.key, "provider_code": "preflight",
            "tracking_number": "PREFLIGHT", "timeout_ms": 1000, "expires_at": "2026-01-01T00:00:00Z",
            "params": {}, "credential_ref": None,
        },
    }  # fmt: skip
    read = JobTrackEnvelope.model_validate(job)
    if JobTrackEnvelope.model_validate_json(read.model_dump_json()) != read:
        raise CheckFailed("a job message is not the same after it was written and read")
    now = utc_now()
    try:
        JobResult(
            job_id=read.payload.job_id, attempt=1, execution_id=new_id(), delivery_count=0,
            worker_id="preflight", adapter_key=adapter.key, adapter_version=adapter.version,
            started_at=now, finished_at=now, outcome=Said.NOT_FOUND,
        ).model_dump_json()  # fmt: skip
    except ValueError:
        raise CheckFailed("no result can be written: the adapter's version must be like 1.0.0") from None


def _suite_fence(installed: fence.Fence) -> None:
    try:
        installed.check_url(httpx.URL(_NEVER))
    except AddressRefused:
        return
    raise CheckFailed("the fence lets the adapter reach an address inside the machine's network")


async def ended(closing: Awaitable[None], limit_s: float | None = None) -> None:
    """Waits for a clean-up, but not for one that never ends."""
    with contextlib.suppress(Exception):
        await asyncio.wait_for(closing, limit_s or CLEANUP_S)


async def _suite_browser(browser: ContainedBrowser) -> None:
    context, page = await browser.new_page(20)
    try:
        await page.set_content(
            "<p id=a></p><script>document.getElementById('a').textContent = 6 * 7</script>"
        )
        if await page.inner_text("#a") != "42":
            raise CheckFailed("the browser does not run a page's script")
        reached = await page.evaluate(
            "(url) => fetch(url, {mode: 'no-cors'}).then(() => true, () => false)", _NEVER
        )
        if reached:
            raise CheckFailed("the browser reaches an address inside the machine's network")
    finally:
        await ended(context.close())


async def _run_suite(name: str, limit_s: float, check: Callable[[], Awaitable[None]]) -> Suite:
    started = time.monotonic()
    result: Literal["passed", "failed", "timeout"] = "passed"
    detail: str | None = None
    try:
        async with asyncio.timeout(limit_s):
            await check()
    except TimeoutError:
        result, detail = "timeout", f"no answer within {limit_s:.0f} seconds"
    except (CheckFailed, BrowserUnavailable) as error:
        result, detail = "failed", str(error)[:200]
    except Exception as error:  # its text may quote anything: only its kind
        result, detail = "failed", type(error).__name__
    return Suite(name, result, int((time.monotonic() - started) * 1000), detail)


async def check(adapter: Adapter, mode: Mode, browser: ContainedBrowser | None) -> Outcome:
    """Runs the checks of ``mode``, side by side. Only what ran is in the outcome: the Engine
    knows what must be there."""

    def quick(function: Callable[..., None], *args: Any) -> Callable[[], Awaitable[None]]:
        return lambda: asyncio.to_thread(function, *args)

    planned = {
        "program": (QUICK_S, quick(_suite_program, adapter)),
        "messages": (QUICK_S, quick(_suite_messages, adapter)),
    }
    installed = fence.installed()
    if installed is not None:
        planned["fence"] = (QUICK_S, quick(_suite_fence, installed))
    if mode == "full" and browser is not None:
        used = browser
        planned["browser"] = (BROWSER_S, lambda: _suite_browser(used))
    running = {
        name: asyncio.create_task(_run_suite(name, limit_s, function))
        for name, (limit_s, function) in planned.items()
    }
    longest = max(limit_s for limit_s, _ in planned.values())
    try:
        # A check that does not even end when its time is up is left behind, as a failure.
        await asyncio.wait(running.values(), timeout=longest + CLEANUP_S + 5)
        return Outcome(
            mode,
            [
                task.result()
                if task.done()
                else Suite(name, "timeout", int(longest * 1000), "it could not be stopped")
                for name, task in running.items()
            ],
        )
    finally:
        for task in running.values():
            task.cancel()


# ---------------------------------------------------------------------- the look at the site (§18)


@dataclass(frozen=True)
class Look:
    """What the public start page said. ``changed``: what the adapter needs is not on it."""

    result: Literal["as_expected", "changed", "unreachable", "blocked"]
    dur_ms: int
    status: int | None = None
    #: The page's forms and fields: two looks that differ here saw another page.
    structure_digest: str | None = None
    #: The selectors of the adapter that found nothing.
    missing: tuple[str, ...] = ()

    def wire(self) -> dict[str, Any]:
        found = {k: v for k, v in asdict(self).items() if v is not None}
        return {**found, "missing": [_plain(one) for one in self.missing]}


def _structure_of(soup: BeautifulSoup) -> str:
    """A digest of the form elements: their kind, name and type, never a value. Digits in a name
    (a counter, a session) make no difference."""
    seen = {
        "|".join((e.name, re.sub(r"\d+", "0", str(e.get("name", ""))), str(e.get("type", ""))))
        for e in soup.find_all(["form", "input", "select", "textarea", "button"])
    }
    return "sha256:" + hashlib.sha256("\n".join(sorted(seen)).encode()).hexdigest()[:12]


def _wanted(adapter: Adapter) -> tuple[str, ...]:
    has = adapter.start_page_has
    return (has,) if isinstance(has, str) else tuple(str(one)[:200] for one in has)[:20]


def _read_page(html: str, wanted: tuple[str, ...]) -> tuple[str, tuple[str, ...]]:
    soup = BeautifulSoup(html, "html.parser")
    return _structure_of(soup), tuple(one for one in wanted if not _finds(soup, one))


def _finds(soup: BeautifulSoup, selector: str) -> bool:
    try:
        return soup.select_one(selector) is not None
    except Exception:  # not a selector: it finds nothing, and the administrators see which
        return False


async def _start_page_of(adapter: Adapter, browser: ContainedBrowser | None) -> tuple[int | None, str]:
    if browser is None:
        async with new_client(follow_redirects=True, max_redirects=5) as client:
            response = await client.get(adapter.start_page)
            if botwall.detect(response.status_code, dict(response.headers), response.content):
                raise Blocked("a protection page")
            return response.status_code, response.text
    context, raw = await browser.new_page(LOOK_S / 2)
    try:
        page = Page(raw)
        status = await page.goto(adapter.start_page)
        # Scripts may still be drawing it. What is not there after a while is the answer.
        with contextlib.suppress(Exception):
            async with asyncio.timeout(LOOK_S / 3):
                for selector in _wanted(adapter):
                    await page.wait_for_selector(selector)
        return status, await page.content()
    finally:
        await ended(context.close())


async def look(adapter: Adapter, browser: ContainedBrowser | None) -> Look | None:
    """Opens the adapter's public start page once: no login, nothing filled in, nothing sent.
    None when the adapter names no page."""
    if not adapter.start_page:
        return None
    started = time.monotonic()

    def took() -> int:
        return int((time.monotonic() - started) * 1000)

    try:
        # A browser is started for it first.
        async with asyncio.timeout(LOOK_S if browser is None else 2 * LOOK_S):
            status, html = await _start_page_of(adapter, browser)
            if status is not None and status >= 500:
                return Look("unreachable", took(), status)
            if status in (401, 403, 429):
                return Look("blocked", took(), status)
            # Beside the running jobs, never in their way.
            wanted = _wanted(adapter) if len(html) <= MAX_PAGE else ()  # not all of it was read
            digest, missing = await asyncio.to_thread(_read_page, html[:MAX_PAGE], wanted)
        gone = status is not None and status >= 400
        return Look("changed" if missing or gone else "as_expected", took(), status, digest, missing)
    except Blocked:
        return Look("blocked", took())
    except Exception:  # no answer, a refused address, a browser that went away
        return Look("unreachable", took())
