"""Per-job context handed to an adapter."""

from __future__ import annotations

import asyncio
import contextlib
import csv
import io
import json
import math
import time
import traceback
from collections import OrderedDict
from collections.abc import Awaitable, Callable, Iterable, Sequence
from contextlib import AbstractAsyncContextManager, AsyncExitStack
from dataclasses import dataclass, field
from typing import TYPE_CHECKING, Any

import httpx
import pydantic
import structlog

from .contracts import RawResponse, ShipmentDetails, TrackingEvent
from .credentials import CredentialDenied, CredentialResolver, CredentialServiceUnavailable, Secret
from .errors import NotPossible, SchemaDrift
from .evidence import CLEANUP_RESULTS, NetworkJournal
from .fence import AddressRefused
from .hiding import WITHHELD, LoginHider
from .http import new_client
from .journal_v2 import JournalV2
from .saved_logins import LoginStore, SavedLogin, login_digest
from .transport import DEFAULT_BUDGET_MS, Ambiguous, Attempt, Plan, Step, run_step, running_rung

if TYPE_CHECKING:
    from .browser import Page

#: How long a resumed lookup waits for its login, to hide it (see ``learn_login``).
LEARN_LOGIN_TIMEOUT_S = 10.0
#: The pauses between the tries to hand a file to the Engine (DAF Phase 15).
HAND_OVER_WAITS_S = (1.0, 5.0, 15.0)


#: A provider answer kept as evidence is cut to this many bytes, measured as it travels (JSON
#: encoded): a page full of characters JSON escapes (``"``, ``<`` in some encoders, control
#: characters, non-ASCII) is several times longer on the wire than in characters, and used to
#: push the result over the message size limit (bug fixes 2, item 6).
MAX_EVIDENCE_BYTES = 100_000


def _encoded_size(body: Any) -> int:
    return len(json.dumps(body, ensure_ascii=False).encode(errors="replace"))


#: Deeper than this a JSON document cannot be sent: it is kept as text instead (bug fixes 3).
#: The Engine's JSON reader refuses a message nested deeper than 128 levels in all, and the
#: result message puts the body about 3 levels down (bug fixes 9: 200 let a result through
#: that the Engine then refused).
MAX_EVIDENCE_DEPTH = 100


def _deeper_than(body: Any, limit: int) -> bool:
    level: list[Any] = [body]
    for _ in range(limit + 1):
        level = [
            child
            for node in level
            for child in (node.values() if isinstance(node, dict) else node if isinstance(node, list) else ())
        ]
        if not level:
            return False
    return True


def _without_lone_surrogates(body: Any) -> Any:
    """The JSON document with every lone surrogate ("\\ud83d" without its pair) replaced by
    "?": valid JSON, but no UTF-8 text, so it could neither be measured nor sent (bug
    fixes 3)."""
    text = json.dumps(body, ensure_ascii=False)
    try:
        text.encode()
    except UnicodeEncodeError:
        return json.loads(text.encode(errors="replace").decode())
    return body


def cut_to_encoded_bytes(text: str, limit: int = MAX_EVIDENCE_BYTES) -> str:
    """The longest start of ``text`` whose JSON encoding is at most ``limit`` bytes."""
    if _encoded_size(text) <= limit:
        return text
    low, high = 0, min(len(text), limit)
    while low < high:
        middle = (low + high + 1) // 2
        if _encoded_size(text[:middle]) <= limit:
            low = middle
        else:
            high = middle - 1
    return text[:low]


def _sendable(raw: RawResponse) -> RawResponse:
    """A raw answer whose document is nested too deep to be sent is kept as cut text, as
    ``keep_evidence`` keeps such an answer (bug fixes 9: a successful lookup's own answer was
    sent as it was, and the Engine refused the whole result). A lone surrogate ("\\ud83d"
    without its pair) becomes "?" as in ``keep_evidence``: it is no UTF-8 and the Engine
    refused the result too (review of bug fixes 9)."""
    if isinstance(raw.body, str):
        clean = raw.body.encode(errors="replace").decode()
        return raw if clean == raw.body else raw.model_copy(update={"body": clean})
    if not _deeper_than(raw.body, MAX_EVIDENCE_DEPTH):
        try:
            clean = _without_lone_surrogates(raw.body)
        except (ValueError, TypeError, RecursionError):
            return raw
        return raw if clean is raw.body else raw.model_copy(update={"body": clean})
    try:
        text = json.dumps(raw.body, ensure_ascii=False, default=str)
    except (ValueError, TypeError, RecursionError):
        text = "the provider's answer is nested too deep to be kept"
    return raw.model_copy(update={"body": cut_to_encoded_bytes(text)})


#: The longest one browser action (a page load, a click) may take before it fails.
BROWSER_ACTION_TIMEOUT_S = 30.0


@dataclass(frozen=True)
class TaskFile:
    """A file a person gave a run (DAF Phase 15)."""

    name: str
    data: bytes = field(repr=False)

    def text(self) -> str:
        try:
            return self.data.decode("utf-8-sig")
        except UnicodeDecodeError:
            raise NotPossible("The file is not a text file in UTF-8.") from None

    def rows(self) -> list[dict[str, str]]:
        """A CSV file: one dict for each line, by the names in its first line."""
        text = self.text()
        first = text.partition("\n")[0]
        separator = max(",;\t", key=first.count)
        try:
            found = csv.DictReader(io.StringIO(text, newline=""), delimiter=separator)
            # A line with too few cells has empty ones; cells beyond the last name are dropped.
            return [{k: v or "" for k, v in row.items() if isinstance(k, str)} for row in found]
        except csv.Error:
            raise NotPossible("The file is not a CSV file.") from None


def csv_file(columns: Sequence[str], rows: Iterable[Sequence[object]]) -> bytes:
    """A CSV file to give back (``ctx.give_file``)."""
    out = io.StringIO()
    writer = csv.writer(out, lineterminator="\n")
    writer.writerow(columns)
    writer.writerows(rows)
    return out.getvalue().encode()


async def _not_from_the_page(request: httpx.Request) -> None:
    """What was approved as reading in the page is no approval for requests of the worker's."""
    if running_rung() in ("hybrid:tap", "hybrid:inpage"):
        raise AddressRefused("ctx.http() is only for a candidate with rung direct")


def _budget_ms(value: Any) -> int:
    fits = isinstance(value, int) and not isinstance(value, bool) and 0 < value <= 60_000
    return value if fits else DEFAULT_BUDGET_MS


@dataclass
class JobContext:
    """Everything an adapter may know about the execution it is running.

    Resources an adapter opens for a job (HTTP clients, later browser contexts) must be
    registered here. The SDK closes them when the job ends — on success, error, timeout and
    shutdown alike — so a failed or cancelled job cannot leak them.
    """

    job_id: str
    attempt: int
    execution_id: str
    #: Broker redelivery count: 0 on the first delivery of this message.
    delivery_count: int
    correlation_id: str
    log: structlog.stdlib.BoundLogger
    #: Opaque reference from the job message; exchanged for the secret by ``credentials()``.
    credential_ref: str | None = None
    _resolver: CredentialResolver | None = field(default=None, repr=False)
    _stack: AsyncExitStack = field(default_factory=AsyncExitStack, repr=False)
    #: The provider answer the adapter is about to read (see ``keep_evidence``).
    evidence: RawResponse | None = field(default=None, repr=False)
    #: Whether the evidence's text was cut short (to hide a login cut there, bug fixes 6b).
    evidence_cut: bool = field(default=False, repr=False)
    #: What the job reports from the courier's pages is cleared of the login (see hiding.py).
    _login_hider: LoginHider = field(default_factory=LoginHider, repr=False)
    _login_known: bool = field(default=False, repr=False)
    _login_unknown: bool = field(default=False, repr=False)
    #: Set by the worker when it calls the adapter: before that nothing comes from a page.
    adapter_started: bool = field(default=False, repr=False)
    #: For a resumed lookup, the login its saved session signed in with (set by the worker).
    signed_in_ref: str | None = field(default=None, repr=False)
    #: The login the Engine handed out for this job, as it named it.
    resolved_id: str | None = field(default=None, repr=False)
    #: Where saved logins are kept, and the key their names are made with (set by the worker).
    _logins: LoginStore | None = field(default=None, repr=False)
    _login_key: bytes | None = field(default=None, repr=False)
    #: SHA-256 of the resolved login's values (never the values themselves).
    _login_digest: str | None = field(default=None, repr=False)
    #: The worker's browser, for an adapter that uses one (set by the worker; Review_1 3d).
    _browser: Any = field(default=None, repr=False)
    #: Phase 8.4: the cookies and local storage a paused lookup left (set by the worker on
    #: resume), restored in the first ``browser()``; and the contexts this job opened, the
    #: newest of which is kept when the lookup pauses for a person.
    _browser_state_in: Any = field(default=None, repr=False)
    _browser_contexts: list[Any] = field(default_factory=list, repr=False)
    #: A signed-in state kept across lookups with the same login (see saved_logins.py).
    saved_login: SavedLogin = field(init=False, repr=False)
    #: Phase 6: the last answer's status, and whether it said the courier's address moved (a
    #: redirect to another host or path, 404, 410). A block or server error after it is sent
    #: with a note of the move, which counts toward a repair (``moved_evidence``).
    last_status: int | None = field(default=None, repr=False)
    last_url_changed: bool = field(default=False, repr=False)
    _moved_note: str | None = field(default=None, repr=False)
    #: DAF Phase 3 (M7): where the job's requests went, sanitised (evidence.py); sent with a
    #: failure only.
    _network_journal: NetworkJournal = field(default_factory=NetworkJournal, repr=False)
    #: DAF Phase 7 (M14): the values-free journal v2 of every request and answer (journal_v2.py),
    #: sent with every result for the miner; and (M15) what each transport step did.
    _journal_v2: JournalV2 = field(default_factory=JournalV2, repr=False)
    _transport_attempts: list[dict[str, Any]] = field(default_factory=list, repr=False)
    #: The answers of the page that are being read for the journal.
    _reading_answers: set[asyncio.Future[None]] = field(default_factory=set, repr=False)
    #: DAF Phase 3 (M6): the adapter's sign-out (``Adapter.logout``, bound by the worker), run
    #: at most once per job, also on shutdown; not when the courier session is kept for a
    #: person's answer (``_keep_session``). ``_cleanup_result`` is how the cleanup ended.
    _logout_hook: Callable[[], Awaitable[Any]] | None = field(default=None, repr=False)
    _keep_session: bool = field(default=False, repr=False)
    _cleanup_result: str | None = field(default=None, repr=False)
    _sign_out_done: bool = field(default=False, repr=False)
    #: Whether this job may do what cannot be taken back: the worker begins such a run once and
    #: never repeats it (``point_of_no_return``). Set by the worker from the job.
    acts_once: bool = field(default=True, repr=False)
    #: ``point_of_no_return`` was passed.
    _past_return: bool = field(default=False, repr=False)
    #: When the worker stops the run (``time.monotonic``), and what tells one state of the
    #: adapter's code from another (DAF Phase 16; both set by the worker).
    _ends_at: float = field(default=math.inf, repr=False)
    _adapter_code: str | None = field(default=None, repr=False)
    #: DAF Phase 18, for a general task's sign-in (``login_required``): the adapter fetched the
    #: stored login itself; the names of its values the worker gave for the adapter; a person
    #: signed in to this run. The last two go on with a paused run.
    _adapter_has_login: bool = field(default=False, repr=False)
    _login_given: set[str] = field(default_factory=set, repr=False)
    _person_signed_in: bool = field(default=False, repr=False)
    #: DAF Phase 15: the files this run gives back, by their name in the task.
    _given: dict[str, tuple[str, bytes, bool]] = field(default_factory=dict, repr=False)

    def __post_init__(self) -> None:
        self.saved_login = SavedLogin(
            self._logins, self._login_key, self.credential_ref, self._resolved_digest, self.log
        )

    async def _resolved_digest(self) -> str | None:
        if self._login_digest is None and self.credential_ref is not None:
            await self._fetch_login()
        return self._login_digest

    def keep_evidence(self, response: httpx.Response) -> None:
        """Remember the provider's answer before trying to read it.

        If reading it then fails (``ParseError``, ``SchemaDrift``), the worker sends this
        answer to the Engine with the failure, so that the adapter can be repaired against
        what the provider really sent. Call it for the tracking answer only, never for an
        answer that carries a secret (a login or token answer).
        """
        content_type = response.headers.get("content-type", "").split(";")[0].strip().lower()
        body: Any = None
        if "json" in content_type:
            try:
                body = _without_lone_surrogates(json.loads(response.text))
            except (ValueError, RecursionError):
                # Not JSON, or nested too deep to be read: kept as cut text below.
                body = None
            if body is not None and _deeper_than(body, MAX_EVIDENCE_DEPTH):
                body = None  # cannot be sent as a document: kept as text below
            if body is not None and _encoded_size(body) > MAX_EVIDENCE_BYTES:
                body = None  # too large as a document: kept as cut text below
        cut = False
        if body is None:
            body = cut_to_encoded_bytes(response.text)
            cut = len(body) < len(response.text)
        self.evidence = RawResponse(content_type=content_type[:200] or "text/plain", body=body)
        self.evidence_cut = cut

    async def credentials(self) -> Secret:
        """The provider credential for this job, fetched from the Engine.

        Call it when the secret is needed and keep it in a local variable. Do not log it,
        store it on the adapter, or put it into the result.
        """
        self._adapter_has_login = True
        return await self._fetch_login()

    async def _fetch_login(self) -> Secret:
        if self.credential_ref is None:
            raise CredentialDenied("the job carries no credential reference; none is stored for the provider")
        if self._resolver is None:
            raise CredentialDenied("this worker is not configured to resolve credentials")
        secret = await self._resolver.resolve(self.credential_ref, self.job_id, self.attempt)
        self._login_hider.add(secret)
        self._login_digest = login_digest(secret)
        self._login_known = True
        # An Engine from before bug fixes 6b does not say which login it handed out.
        self.resolved_id = secret.credential_id or self.credential_ref
        # The Engine hands out the login in use now: replaced since the session signed in, it
        # is not the one the page shows.
        if self.signed_in_ref is not None and self.resolved_id != self.signed_in_ref:
            self.login_unknown("the session signed in with another login")
        return secret

    async def learn_login(self) -> None:
        """For a resumed lookup whose saved session signed in: fetches the login, if the
        adapter did not, so that it can be hidden (the session need not sign in again, yet its
        pages show who is signed in). If it cannot be fetched within
        ``LEARN_LOGIN_TIMEOUT_S``, what the job reports from the page is withheld."""
        if (
            not self.adapter_started
            or self.signed_in_ref is None
            or self._login_known
            or self._login_unknown
            or self.credential_ref is None
            or self._resolver is None
        ):
            return
        try:
            async with asyncio.timeout(LEARN_LOGIN_TIMEOUT_S):
                await self._fetch_login()
        except Exception as error:
            self.login_unknown(type(error).__name__)

    def login_unknown(self, reason: str) -> None:
        """What this job reports from the page is withheld: its login is not known."""
        self._login_unknown = True
        self.log.warning("login_not_known_for_hiding", reason=reason)

    def without_login(self, raw: Any) -> Any:
        """``raw`` with the login replaced by ``[login]``, or withheld if it is not known. An
        adapter may give it as a document; one that is no raw answer is left to fail the
        contract, as before, and nothing of it is sent."""
        if self._login_unknown:
            return RawResponse(content_type="text/plain", body=WITHHELD)
        try:
            raw = RawResponse.model_validate(raw)
        except pydantic.ValidationError:
            return raw
        return self._login_hider.raw(_sendable(raw))

    def evidence_without_login(self) -> RawResponse | None:
        """The evidence kept, without the login; none if the login is not known (a withheld
        page is no sample to repair an adapter against)."""
        if self.evidence is None or self._login_unknown:
            return None
        return self._login_hider.raw(self.evidence, cut=self.evidence_cut)

    def hide_login(self, text: str, withheld: str, limit: int | None = None) -> str:
        """``text`` (an error message, a challenge's prompt, a traceback) with the login
        replaced, or ``withheld`` if it is not known. Text at its ``limit`` may have been cut
        there, inside a value. Text from before the adapter ran holds nothing from a page and is
        kept."""
        if not self.adapter_started:
            return text
        if self._login_unknown:
            return withheld
        return self._login_hider.text(text, cut=limit is not None and len(text) >= limit)

    def without_login_in_events(self, events: Any) -> Any:
        """The events with the login replaced in their text ("Booked by ..."). Kept as they are
        if the login is not known: they are the lookup's result. Given as documents, they are
        read as events; ones that are not are left to fail the contract, as before."""
        try:
            events = [TrackingEvent.model_validate(event) for event in events]
        except (pydantic.ValidationError, TypeError):
            return events
        return self._login_hider.events(events)

    def without_login_in_shipment(self, details: Any) -> Any:
        """The shipment's details (Review_1 part 3c) with the login replaced in their text.
        Ones that are not details are left to fail the contract."""
        if details is None:
            return None
        try:
            details = ShipmentDetails.model_validate(details)
        except (pydantic.ValidationError, TypeError):
            return details
        return self._login_hider.shipment(details)

    def without_login_in_result(self, result: Any) -> Any:
        """A general task's result (DAF Phase 13) with the login replaced in its text, as in
        events. Kept as it is if the login is not known: it is what the person asked for."""
        return None if result is None else self._login_hider.body(result, top=False)

    async def browser(self) -> Page:
        """A page of a real browser, for a courier whose page is built by scripts (Review_1
        part 3d). Only for an adapter with ``uses_browser = True``, in a worker of the browser
        image. Its requests are fenced like ``http()``'s; its context is fresh and closed when
        the job ends. Read the tracking page with ``await page.content()`` and keep it with
        ``keep_page`` before reading it."""
        from .browser import BrowserUnavailable, Page

        if self._browser is None:
            raise BrowserUnavailable("this worker has no browser (uses_browser, the browser worker image)")
        state, self._browser_state_in = self._browser_state_in, None
        if state:
            context, page = await self._browser.new_page(BROWSER_ACTION_TIMEOUT_S, storage_state=state)
        else:
            context, page = await self._browser.new_page(BROWSER_ACTION_TIMEOUT_S)
        self._browser_contexts.append(context)
        self._journal_browser(page)

        async def close() -> None:
            with contextlib.suppress(Exception):
                await context.close()

        self._stack.push_async_callback(close)
        return Page(page)

    def _journal_browser(self, page: Any) -> None:
        """Notes the browser's requests in the network journal (never fails the lookup)."""
        on = getattr(page, "on", None)
        if on is None:
            return

        #: Where the run was when the page sent each request: an answer may come after it.
        sent_in: OrderedDict[int, tuple[Any, tuple[str, str]]] = OrderedDict()

        def asked(request: Any) -> None:
            # The request is kept with it, so that its id is not given to another one.
            sent_in[id(request)] = (request, (self._journal_v2.stage, self._journal_v2.step))
            if len(sent_in) > 500:
                sent_in.popitem(last=False)

        def answered(response: Any) -> None:
            with contextlib.suppress(Exception):
                self._network_journal.note(response.request.method, response.url, int(response.status))
            with contextlib.suppress(Exception):
                request = response.request
                body = request.post_data_buffer if request.method != "GET" else None
                headers = getattr(request, "headers", None) or {}
                rid = self._journal_v2.request(
                    request.method,
                    request.url,
                    content_type=headers.get("content-type", ""),
                    body=body,
                    initiator={
                        "document": "document",
                        "xhr": "xhr",
                        "fetch": "fetch",
                        "script": "script",
                    }.get(getattr(request, "resource_type", ""), "other"),
                    at=sent_in.get(id(request), (None, None))[1],
                )
                answer_headers = response.headers or {}
                timing = getattr(request, "timing", None) or {}
                start, end = timing.get("requestStart", -1), timing.get("responseEnd", -1)
                if not isinstance(end, (int, float)) or end < 0:
                    end = timing.get("responseStart", -1)
                length = str(answer_headers.get("content-length", ""))
                self._journal_v2.response(
                    rid,
                    int(response.status),
                    content_type=answer_headers.get("content-type", ""),
                    download="attachment" in str(answer_headers.get("content-disposition", "")).lower(),
                    dur_ms=end - start
                    if isinstance(start, (int, float)) and isinstance(end, (int, float)) and 0 <= start <= end
                    else None,
                    resp_bytes=int(length) if length.isdigit() else None,
                )
                told = str(answer_headers.get("content-type", "")).lower()
                small = not length.isdigit() or int(length) <= 1_000_000
                if (
                    rid is not None
                    and small
                    and ("json" in told or "html" in told)
                    and request.resource_type in ("document", "xhr", "fetch")
                ):
                    # What it carried (a hidden input, a JSON key) explains what the page sends
                    # next (DAF Phase 16). Read on the side: the page waits for nothing.
                    reading = asyncio.ensure_future(carried(rid, response))
                    self._reading_answers.add(reading)
                    reading.add_done_callback(self._reading_answers.discard)

        async def carried(rid: int, response: Any) -> None:
            with contextlib.suppress(Exception):
                kind = (response.headers or {}).get("content-type", "")
                self._journal_v2.response_body(rid, kind, await response.body())

        def failed(request: Any) -> None:
            with contextlib.suppress(Exception):
                self._network_journal.note(request.method, request.url, None)

        with contextlib.suppress(Exception):
            on("request", asked)
            on("response", answered)
            on("requestfailed", failed)

    async def _browser_state_for_pause(self) -> dict[str, Any] | None:
        """The state of the newest browser context of this job, to keep with a paused lookup
        (Phase 8.4); None when the adapter opened none, or the state cannot be read. Read
        before the job's contexts are closed."""
        if not self._browser_contexts:
            # A resume that paused again before it opened the browser: what it was given goes on.
            return self._browser_state_in if isinstance(self._browser_state_in, dict) else None
        keep = getattr(self._browser, "storage_state", None)
        if keep is None:
            return None
        try:
            state = await keep(self._browser_contexts[-1], self.log)
        except Exception as error:  # a closed or crashed context: the resume starts empty
            self.log.warning("browser_state_not_kept", error_type=type(error).__name__)
            return None
        return state if isinstance(state, dict) and (state.get("cookies") or state.get("origins")) else None

    def keep_page(self, html: str, content_type: str = "text/html") -> None:
        """``keep_evidence`` for a page read in the browser."""
        self.keep_evidence(httpx.Response(200, headers={"content-type": content_type}, text=html))

    def _observe(self, request: httpx.Request, response: httpx.Response) -> None:
        """Notes each answer's status, and whether the courier's address moved. Only scheme,
        host and path are kept: a query can hold the number or a key."""
        status = response.status_code
        self.last_status = status
        self._network_journal.note(request.method, str(request.url), status)
        try:
            body: bytes | None = request.content if request.method != "GET" else None
        except httpx.RequestNotRead:
            body = None
        request.extensions["daf_req_id"] = self._journal_v2.request(
            request.method, str(request.url), content_type=request.headers.get("content-type", ""), body=body
        )
        moved = status in (404, 410)
        location = response.headers.get("location", "")
        target = ""
        if 300 <= status < 400 and location:
            try:
                there = request.url.join(location)
                target = f"{there.scheme}://{there.host}{there.path}"
                moved = there.host != request.url.host or there.path != request.url.path
            except (httpx.InvalidURL, ValueError, TypeError):
                moved, target = True, "(an address that cannot be read)"
        self.last_url_changed = moved
        here = f"{request.url.scheme}://{request.url.host}{request.url.path}"
        self._moved_note = f"HTTP {status} at {here}" + (f" -> {target}" if target else "") if moved else None

    def moved_evidence(self) -> RawResponse | None:
        """The note of a moved address, without the login; none when the last answer did not
        move or the login is not known."""
        if self._moved_note is None or self._login_unknown:
            return None
        return self._login_hider.raw(RawResponse(content_type="text/plain", body=self._moved_note))

    def http(self, **options: Any) -> httpx.AsyncClient:
        """An HTTP client for this job. It is closed when the job ends, however it ends."""
        client = new_client(observe=self._observe, **options)
        client.event_hooks.setdefault("request", []).insert(0, _not_from_the_page)
        client.event_hooks.setdefault("response", []).append(self._journal_answer)
        self._stack.push_async_callback(client.aclose)
        return client

    async def _journal_answer(self, response: httpx.Response) -> None:
        """Journal v2: the answer's JSON keys and hidden inputs, fingerprinted (never values).
        Only a JSON or HTML answer is read (it is read anyway); never fails the lookup."""
        try:
            kind = response.headers.get("content-type", "").lower()
            body: bytes | None = None
            length = response.headers.get("content-length", "")
            # Only a body of a declared, small size is read here (it is read anyway); a chunked
            # or large one is left to the adapter (its keys are then not journalled).
            if ("json" in kind or "html" in kind) and length.isdigit() and int(length) <= 1_000_000:
                body = await response.aread()
            try:
                took: float | None = response.elapsed.total_seconds() * 1000
            except RuntimeError:  # not known before the answer is closed
                took = None
            self._journal_v2.response(
                response.request.extensions.get("daf_req_id"),
                response.status_code,
                content_type=kind,
                body=body,
                download="attachment" in response.headers.get("content-disposition", "").lower(),
                dur_ms=took,
                resp_bytes=int(length) if length.isdigit() else (len(body) if body is not None else None),
            )
        except Exception:
            return

    async def step[R](self, stage: str, step: str, implementations: Step[R]) -> R:
        """DAF Phase 7 (M15): runs one step of the lookup on the transport the Engine chose
        (the browser unless the owner approved a cheaper rung for it, see transport.py), and
        reports what it did with the result."""
        plan = Plan.browser(stage, step)
        ask = getattr(self._resolver, "transport_plan", None)
        # After the first thing that cannot be taken back nothing is tried or compared.
        if ask is not None and implementations.candidate is not None and not self._past_return:
            try:
                answer = await ask(self.job_id, self.attempt, stage, step, self._adapter_code)
                if isinstance(answer, dict):
                    plan = Plan(
                        stage,
                        step,
                        mode=answer.get("mode", "browser"),
                        transport=answer.get("transport", "browser"),
                        endpoint_id=answer.get("endpointId"),
                        budget_id=answer.get("budgetId"),
                        read_only=bool(answer.get("readOnly", True)),
                        sequence_neutral=bool(answer.get("sequenceNeutral", False)),
                        budget_ms=_budget_ms(answer.get("budgetMs")),
                    )
            except Exception as error:  # no plan: the browser, as always
                self.log.warning("transport_plan_unavailable", error_type=type(error).__name__)
        for name, value in implementations.constants.items():
            self._journal_v2.constant(name, value)
        self._journal_v2.stage, self._journal_v2.step = stage, step
        try:
            result, attempt = await run_step(
                plan,
                implementations,
                past_return=lambda: self._past_return,
                time_left=lambda: self._ends_at - time.monotonic(),
                lost=self._note_attempt,
            )
        except Ambiguous as failed:
            # A stop condition or an unsafe failure is reported too: the Engine trips the
            # switch or demotes the step on it.
            if failed.attempt is not None:
                self._note_attempt(failed.attempt)
            raise
        finally:
            self._journal_v2.stage, self._journal_v2.step = "lookup", "main"
        self._note_attempt(attempt)
        return result

    def _telemetry(self) -> dict[str, Any]:
        """The journal v2, run parameters and transport attempts for the result, each line
        checked against the contract on its own: a line that does not fit is dropped, so the
        telemetry can never fail the lookup. The journal is kept under 64 KB."""
        from .contracts.result import JournalLine, TransportAttempt

        def fits(model: Any, item: Any) -> bool:
            try:
                model.model_validate(item)
            except Exception:
                return False
            return True

        lines: list[dict[str, Any]] = []
        size = 0
        for line in reversed(self._journal_v2.lines()):
            if not fits(JournalLine, line):
                continue
            size += len(json.dumps(line))
            if size > 64_000:
                break
            lines.append(line)
        lines.reverse()
        attempts = [a for a in self._transport_attempts if fits(TransportAttempt, a)]
        return {
            "journal": lines or None,
            "run_params": self._journal_v2.run_params() or None,
            "transport": attempts or None,
        }

    def _note_attempt(self, attempt: Attempt) -> None:
        """Keeps five: what went wrong goes last, a step the browser simply did goes first."""

        def worth(a: dict[str, Any]) -> int:
            if a["mode"] in ("browser", "keepalive_browser"):
                return 0
            return 1 if a["outcome"] in ("ok", "equal") and a["mode"] != "fallback" else 2

        kept = self._transport_attempts
        kept.append(attempt.wire())
        if len(kept) > 5:
            kept.remove(min(kept, key=worth))

    async def read_file(self, file: str) -> TaskFile:
        """A file the person gave this run (DAF Phase 15): ``await
        ctx.read_file(request.inputs["orders"])``. Its bytes are what somebody uploaded: of the
        kind the task asks for, and nothing more is known of them."""
        fetch = getattr(self._resolver, "read_file", None)
        if fetch is None:
            raise CredentialDenied("this worker is not configured to read files")
        name, data = await fetch(self.job_id, self.attempt, file)
        return TaskFile(name, data)

    def give_file(self, file: str, name: str, data: bytes, *, generated: bool = False) -> None:
        """A file this run gives back (DAF Phase 15): ``file`` is its name in the task
        (``files`` in service.json), ``name`` the one the person sees. It goes to the Engine
        with the result, so give it after the last question to the person. The Engine checks it;
        one that is not what the task promises fails the run. ``generated``: the adapter made it
        itself because the site had none; the person is told so."""
        if not isinstance(data, bytes):
            raise SchemaDrift("a file's content is bytes")
        self._given[file] = (name, data, generated)

    async def _hand_over(self) -> None:
        """Gives the files to the Engine, before the result is reported."""
        if not self._given:
            return
        give = getattr(self._resolver, "give_file", None)
        if give is None:
            raise CredentialDenied("this worker is not configured to hand over files")
        for file, (name, data, generated) in self._given.items():
            for wait_s in (*HAND_OVER_WAITS_S, None):
                try:
                    problem = await give(
                        self.job_id, self.attempt, self.execution_id, file, name, data, generated
                    )
                    break
                except CredentialServiceUnavailable:
                    # What the run did may be impossible to take back or do again: its file is
                    # worth another try. The same file twice is one file to the Engine.
                    if wait_s is None:
                        raise
                    await asyncio.sleep(wait_s)
            if problem:
                raise SchemaDrift(f"file {file}: {problem}")

    def point_of_no_return(self) -> None:
        """Call this right before the first thing that cannot be taken back (an order placed, a
        form sent, a message posted), in a general task's adapter (DAF Phase 14). Everything
        before it only reads.

        While the adapter is being built, the run stops here, so that nothing is done for real
        with the example. In a worker it does nothing, except for a request that was approved
        as one that may be repeated: there it refuses, before anything could be done twice."""
        if not self.acts_once:
            raise SchemaDrift("this request may be repeated, so it must do nothing that cannot be taken back")
        if running_rung() is not None:
            raise SchemaDrift("a step's candidate must do nothing that cannot be taken back")
        self._past_return = True

    async def enter[T](self, resource: AbstractAsyncContextManager[T]) -> T:
        """Enter an async context manager; it is exited when the job ends."""
        return await self._stack.enter_async_context(resource)

    def on_cleanup(self, callback: Callable[..., Awaitable[Any]], *args: Any) -> None:
        """Register an async callback to run when the job ends (last registered runs first)."""
        self._stack.push_async_callback(callback, *args)

    async def _sign_out_once(self, timeout_s: float) -> str | None:
        """The adapter's sign-out, at most once per job and never for a kept session: what it
        said (``logout_verified``, ``external_expiry``), ``unknown`` if it failed, ran out of
        time or said something else, None if it signed nothing out."""
        if self._sign_out_done or self._logout_hook is None or self._keep_session or not self.adapter_started:
            # Also not for a lookup whose adapter never ran (it opened no courier session).
            return None
        self._sign_out_done = True
        try:
            said = await asyncio.wait_for(self._logout_hook(), timeout_s)
        except TimeoutError:
            self.log.warning("logout_timed_out", timeout_s=timeout_s)
            return "unknown"
        except asyncio.CancelledError:
            raise
        except Exception as error:
            self.log.warning("logout_failed", error_type=type(error).__name__)
            return "unknown"
        if said is None:
            return None
        if said in CLEANUP_RESULTS - {"resource_closed", "unknown"}:
            return str(said)
        self.log.warning("logout_result_not_understood")
        return "unknown"

    async def _cleanup_before_result(self, timeout_s: float) -> str:
        """Cleanup before the result is reported (DAF Phase 3, M6): the sign-out, then the
        job's resources; how it ended, for the result."""
        said = await self._sign_out_once(timeout_s)
        closed = await self._close(timeout_s)
        if self._cleanup_result is None:
            self._cleanup_result = said or ("resource_closed" if closed else "unknown")
        return self._cleanup_result

    async def _cleanup_at_end(self, timeout_s: float) -> None:
        """The job's last cleanup, however it ended (also cancelled on SIGTERM): the sign-out
        if it has not run, then the resources. Each is bounded."""
        try:
            await self._sign_out_once(timeout_s)
        finally:
            await self._close(timeout_s)

    async def _close(self, timeout_s: float) -> bool:
        """Run all cleanup. Shielded: a cancelled job still releases what it opened. True if
        everything closed in time."""
        closing = asyncio.ensure_future(self._stack.aclose())
        try:
            await asyncio.wait_for(asyncio.shield(closing), timeout_s)
            return True
        except TimeoutError:
            closing.cancel()
            self.log.error("cleanup_timed_out", timeout_s=timeout_s)
        except asyncio.CancelledError:
            # Cancelled while cleaning up: give the cleanup its bounded time anyway.
            try:
                await asyncio.wait_for(closing, timeout_s)
            except Exception:
                self._cleanup_failed()
            raise
        except Exception:
            self._cleanup_failed()
        return False

    def _cleanup_failed(self) -> None:
        """Logs the failure of a cleanup the adapter registered; its text may quote a page."""
        trace = self.hide_login(
            traceback.format_exc(), "[withheld: the login could not be fetched to hide it]"
        )
        self.log.error("cleanup_failed", traceback=trace)
