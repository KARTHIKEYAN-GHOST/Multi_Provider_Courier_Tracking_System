"""The trial run: before an adapter is published, it looks up real tracking numbers once.

The checks (code rules, ruff, mypy, the adapter's tests) prove the code reads the pages that
were saved. The trial proves it works against the courier as it is today: the adapter, as
written, runs in the sandbox (``trial_harness``) and looks up

  * for a repair: shipments the adapter read in the last days (they must still be found)
    and the shipments it failed on (it must now understand the answer);
  * for a new adapter: shipments users are waiting for, and the numbers the agent tried.

Its requests come out of the sandbox as messages. Only the approved addresses are reached,
the stored login is filled in here (the sandbox holds placeholders), and the answers go back
without cookies or login values: session cookies are kept on this side. So the adapter's
code never holds a secret, and the trial cannot reach anything the agent could not.

A courier that is slow, down or rate-limiting makes a trial inconclusive, not failed: that is
not the adapter's fault, and the work is published with a note. Only if the courier really
answered so: the requests pass through here, and an adapter that says "blocked" or "rate
limited" while every answer it got was an ordinary one fails the trial (bug fixes 4b).
A crash, an unreadable answer,
"not found" for a shipment that was found before, or an address outside the approved ones
fail it: the agent is told why and must fix its work first.
"""

from __future__ import annotations

import base64
import binascii
import json
import random
import re
import secrets
import time
import urllib.parse
from collections.abc import Callable
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import httpx

from .agent.net import ONLY_READING, Net, NetRefused, checked_transport, header_refused
from .agent.tools import NOBODY_ASKED, untrusted
from .sandbox import BROWSER_ADDRESS_SPACE_BYTES, Sandbox, browser_roots

HARNESS = Path(__file__).with_name("trial_harness.py")

#: Error classes that say the courier could not be asked properly right now.
INCONCLUSIVE = frozenset(
    {"NetworkTimeout", "NetworkConnectError", "ProviderServerError", "RateLimited", "Blocked", "Timeout"}
)
#: What an adapter raises when it cannot read an answer: for a number a repair's sample failed
#: on, the same failure again (Phase 8.5).
STILL_UNREADABLE = frozenset({"ParseError", "SchemaDrift"})
#: Response headers not passed back into the sandbox.
_HELD_BACK = frozenset(
    {"set-cookie", "content-encoding", "content-length", "transfer-encoding", "connection"}
)
#: An answer that took longer than this makes a lookup's timeout believable.
_SLOW_S = 10.0
#: Answers that make "the courier could not be asked" believable.
#: A redirect too: the SDK's check_status calls one "blocked" (a login or block page).
_TROUBLED_STATUS = frozenset({403, 408, 425, 429}) | frozenset(range(300, 400)) | frozenset(range(500, 600))
#: An HTTP method or header name (RFC 9110 "token"): anything else is the adapter's mistake.
_TOKEN = re.compile(r"[!#$%&'*+\-.^_`|~0-9A-Za-z]+\Z")
_UNREACHABLE = "the courier could not be reached"
#: A page follows redirects by itself: one is no sign of trouble there.
_REDIRECTS = frozenset(range(300, 400))
_TEXT = ("text/", "json", "xml", "javascript", "x-www-form-urlencoded")
_MAX_BODY = 2_000_000
#: The fields a result's shape may name (trial_harness.shape), and its status codes.
SHAPE_FIELDS = frozenset(
    {"raw_description", "location", "location.city", "location.state", "location.country",
     "location.postal_code", "location.raw", "shipment.eta", "shipment.weight", "shipment.origin",
     "shipment.origin.city", "shipment.origin.state", "shipment.origin.country",
     "shipment.origin.postal_code", "shipment.origin.raw", "shipment.destination",
     "shipment.destination.city", "shipment.destination.state", "shipment.destination.country",
     "shipment.destination.postal_code", "shipment.destination.raw"}
)  # fmt: skip
STATUS_CODES = frozenset(
    {"in-transit", "undelivered", "out-for-delivery", "delivered", "picked-up", "booked", "returned", "other"}
)
_OUTCOMES = frozenset({"events", "not_found", "person", "error", "crash"})
#: Strings the courier returned, as the shape gives them: how short and long, how many.
_MIN_STRING, _MAX_STRING, _MAX_STRINGS = 6, 200, 500
#: What the courier answered for the made-up number, shown to the agent when the adapter read
#: it as tracking data: this much of the answer, at most.
_CONTROL_EXCERPT = 600


@dataclass(frozen=True)
class Case:
    """One tracking number to look up. ``expect``: "found" (the adapter read it before),
    "failed" (a repair's sample failed on it: it must now be read, or answered not found,
    Phase 8.5), "agent" (the agent looked it up while working), "any" (a user waits for it),
    "requester" (a user waits for it, at a site the system chose: its events prove the site
    and are shown to the user at once, Phase 9) or "absent" (a made-up number the site must
    answer "not found": the negative control, Phase 4)."""

    number: str
    expect: str = "any"
    events: int = 0
    #: The kind the user said it is ("LR", "AWB" ...): the adapter gets it as
    #: ``request.number_type``, as in a worker (2026-12-10).
    number_type: str | None = None


@dataclass(frozen=True)
class Shape:
    """What the adapter made of one answer, without its values: the outcome, the error's
    class, the number of events, the fields filled and the status codes. ``strings``: the
    places, descriptions and unmapped statuses it read (real data: never committed, never
    shown)."""

    outcome: str
    error: str = ""
    count: int = 0
    fields: frozenset[str] = frozenset()
    statuses: frozenset[str] = frozenset()
    strings: frozenset[str] = frozenset()
    #: For a crash: the adapter's own error and trace, or why the run could not give a result
    #: (2026-12-09: a replay that crashed said only "crash (?)"). For the agent only.
    detail: str = ""


def shape_of(outcome: Any) -> Shape:
    """The shape of one lookup's outcome from inside the sandbox, whatever it sent: only the
    known fields and codes, only strings of a sensible length, at most ``_MAX_STRINGS``."""
    if not isinstance(outcome, dict):
        return Shape("crash", "?")
    kind = outcome.get("outcome") if outcome.get("outcome") in _OUTCOMES else "crash"
    error = _word(outcome.get("class", "")) if kind in ("error", "crash") else ""
    if kind != "events":
        detail = ""
        if kind == "crash":
            message, trace = str(outcome.get("message", ""))[:300], str(outcome.get("trace", ""))[-1500:]
            detail = f"{error}: {message}\n{trace}"
        return Shape(str(kind), error, detail=detail.strip())
    found = outcome.get("shape")
    found = found if isinstance(found, dict) else {}
    listed = {name: found.get(name) for name in ("fields", "statuses", "strings")}
    items = {name: value[:2000] if isinstance(value, list) else [] for name, value in listed.items()}
    strings = [
        text for text in items["strings"] if isinstance(text, str) and _MIN_STRING <= len(text) <= _MAX_STRING
    ][:_MAX_STRINGS]
    return Shape(
        "events", "", _count(outcome.get("events", 0)),
        frozenset(name for name in items["fields"] if isinstance(name, str) and name in SHAPE_FIELDS),
        frozenset(
            code if isinstance(code, str) and code in STATUS_CODES else "other" for code in items["statuses"]
        ),
        frozenset(strings),
    )  # fmt: skip


@dataclass(frozen=True)
class Replayed:
    """A page kept on this machine, to be read by the adapter as if the courier sent it."""

    body: str
    content_type: str
    #: The number the adapter looks up (the page's own, as it stands in the page).
    number: str
    #: Only a request for this address path gets the page (a page kept from the browser), with
    #: TRACKING0001 where the number was; any request gets it when None (a task's sample).
    url_path: str | None = None


#: What stands for the looked-up number in a kept page's address path (scrub.TRACKING_PLACEHOLDER).
_REPLAY_NUMBER = "TRACKING0001"


def _carries(request: dict[str, Any], number: str) -> bool:
    """Whether a request from inside the sandbox sends ``number`` (in its address or its
    body): it is the lookup itself, whatever path it goes to."""
    if not number:
        return False
    wanted = number.casefold()
    url = urllib.parse.unquote_plus(str(request.get("url", ""))).casefold()
    if wanted in url:
        return True
    try:
        body = base64.b64decode(str(request.get("body", "")), validate=False)
    except (binascii.Error, ValueError):
        return False
    return wanted in urllib.parse.unquote_plus(body.decode("utf-8", errors="replace")).casefold()


def replay_answer(pages: list[Replayed], request: dict[str, Any]) -> dict[str, Any]:
    """A replay's answer to one request from inside the sandbox (``Trial.replay``): the page
    of the lookup it is for, when it is the page's request; otherwise an empty answer."""
    case = request.get("case")
    if not isinstance(case, int) or not 0 <= case <= len(pages) or not pages:
        return {"refused": "not reached"}
    # A request the adapter makes before its first lookup (in ``startup``, case 0) is answered
    # like one of the first page's (2026-12-09: it was refused, and the replay said only
    # "crash"): the page where it asks for it, an empty answer of its type otherwise.
    page = pages[max(case, 1) - 1]
    try:
        path = urllib.parse.urlsplit(str(request.get("url", ""))).path
    except ValueError:
        path = ""
    given = (
        page.url_path is None
        or _replay_path(path, page.number) == _replay_path(page.url_path, "")
        or _carries(request, page.number)
    )
    body = page.body.encode() if given else b""
    return {
        "status": 200,
        "headers": [["content-type", page.content_type]],
        "body": base64.b64encode(body).decode(),
    }


def _replay_path(path: str, number: str) -> str:
    """An address path as the kept page's is recorded: the looked-up number (the invented
    copy's own) written as TRACKING0001, no trailing slash."""
    path = urllib.parse.unquote(path)
    if number:
        path = re.sub(re.escape(number), _REPLAY_NUMBER, path, flags=re.IGNORECASE)
    return path.rstrip("/")


#: Lines of a run's error output that are the log of the SDK or of the browser, not the
#: adapter's failure (2026-12-09: the agent was shown structlog lines instead of the error).
_NOISE = re.compile(
    r"^\s*(?:\d{4}-\d\d-\d\d[ T]\d\d:\d\d:\d\d\S*\s+\[\s*(?:debug|info|warning|warn)\s*\]"
    r"|\{\s*\"event\"\s*:|\[\d+/\d+\.\d+:(?:INFO|WARNING|VERBOSE\d*):|\[\s*(?:debug|info|warning)\s*\]"
    r"|Fontconfig |DevTools listening)",
    re.IGNORECASE,
)
#: Each lookup may take this long inside the run (trial_harness.LOOKUP_TIMEOUT_S); the run as a
#: whole this long besides (starting the adapter, a browser), at most ``_MAX_RUN_S``.
LOOKUP_S, _STARTUP_S, _BROWSER_STARTUP_S, _MAX_RUN_S = 60.0, 60.0, 120.0, 1800.0
#: The error class the harness gives when the browser itself could not be started: the
#: machine's trouble, not the adapter's (2026-12-09).
BROWSER_UNAVAILABLE = "TrialBrowserUnavailable"


def errors_only(output: str, limit: int = 1500) -> str:
    """The end of a run's error output without the lines of the SDK's and the browser's own log:
    from the last Python traceback when there is one."""
    lines = [line for line in output.splitlines() if not _NOISE.match(line)]
    text = "\n".join(lines)
    at = text.rfind("Traceback (most recent call last)")
    if at >= 0:
        text = text[at:]
    return text[-limit:].strip()


def run_failure(run: Any, outcomes: Any, done: int, total: int, timeout_s: float) -> tuple[str, bool]:
    """Why a run gave no result for every number, for the agent, and whether it is the machine's
    trouble (time, memory, the browser) rather than a bug of the adapter: (text, environment).
    ``done``: how many lookups had ended (the harness reports each)."""
    if isinstance(outcomes, dict) and outcomes.get("crash"):
        crash = str(outcomes.get("crash"))
        trace = str(outcomes.get("trace", ""))
        if crash.startswith("MemoryError"):
            return "the run ran out of memory (the adapter, or the page it loads, uses too much)", True
        where = "before its first lookup (import, __init__ or startup)" if done == 0 else "after its lookups"
        return f"the adapter crashed {where}: {crash}\n{trace}".strip(), False
    output = str(getattr(run, "output", "") or "")
    first = output.split("\n", 1)[0]
    looking = f" while it looked up trial number {done + 1}" if done < total else ""
    if first.startswith("the run did not finish within"):
        return (
            f"the run was stopped after {int(timeout_s)} s{looking} ({done} of {total} lookups had "
            f"ended): each lookup may take at most {int(LOOKUP_S)} s. Make fewer or faster requests "
            "(no waiting for 'networkidle' or fixed sleeps; wait for the element that holds the "
            "answer)",
            True,
        )
    if "MemoryError" in output or "Cannot allocate memory" in output:
        return f"the run ran out of memory{looking}", True
    detail = errors_only(output)
    why = first if first.startswith("the run ") else "it ended without a result"
    return f"{why}{looking}" + (f":\n{detail}" if detail and detail != first else ""), False


@dataclass
class Report:
    problems: list[str] = field(default_factory=list)
    lines: list[str] = field(default_factory=list)
    inconclusive: bool = False
    #: Events per number that gave events. Real numbers: never put into lines or problems.
    counts: dict[str, int] = field(default_factory=dict)
    #: Places, descriptions and unmapped statuses the courier returned (real data: never
    #: put into lines or problems; the service never lets them be committed).
    strings: set[str] = field(default_factory=set)
    #: The negative control failed: the site answered a made-up number with data, or the
    #: number could not be checked (Phase 4). The site itself is in doubt, not the adapter.
    site_unverified: bool = False
    #: A challenge of a real number reached no person in this run (2026-12-09): such a
    #: failure is not the adapter's, and is not counted as the same failure again.
    unasked: bool = False
    #: How many asks of the made-up number were answered "not found" (the proof of a site).
    controls_passed: int = 0
    #: The site answered the made-up number with data, first or last ask (Phase 9: the site
    #: answers anything; the next candidate is tried).
    control_data: bool = False
    #: How each requester's number ended ("events", "not_found", "person", "error", "crash"),
    #: and the trial's own result for each that gave events (Phase 9, 0b: shown to the user at
    #: once). Real data: never put into lines or problems, never shown to the model.
    requester_outcomes: dict[str, str] = field(default_factory=dict)
    first_results: dict[str, dict[str, Any]] = field(default_factory=dict)
    #: DAF Phase 4 (M9): what the candidate fix read for a repair's "failed" numbers (among
    #: them the courier's stopped lookups): the agent finishes those lookups with it. Real
    #: data, kept as ``first_results`` is.
    finished_results: dict[str, dict[str, Any]] = field(default_factory=dict)
    #: The numbers users wait for that were looked up, and those of them that met a
    #: bot-protection page (Phase 9, A19: the SDK's ``Blocked("bot_wall: ...")``).
    waiting_numbers: list[str] = field(default_factory=list)
    bot_walls: set[str] = field(default_factory=set)
    #: (expect, events) of each looked-up case (Phase 6): what ``found_for_requester`` reads.
    found: list[tuple[str, int]] = field(default_factory=list)
    #: The run met the machine's own trouble (time, memory, the browser would not start), not
    #: an answer of the courier's or a bug of the adapter's (2026-12-09).
    environment: bool = False
    #: How many lookups the adapter read right: a number that gave events, and, once one did,
    #: each ask of the made-up number answered "not found" (an adapter that answers "not found"
    #: to everything reads nothing). A later trial that reads more is progress (the agent then
    #: gets more steps).
    read: int = 0

    @property
    def behind_bot_wall(self) -> bool:
        """Every number users wait for met a bot-protection page: nothing to fix or prove."""
        return bool(self.waiting_numbers) and all(n in self.bot_walls for n in self.waiting_numbers)

    @property
    def found_for_requester(self) -> bool:
        """Whether a number a user is waiting for gave tracking events (Phase 6). Without such
        a number (a courier an admin added), one the agent saw found. "Not found", or a person
        being asked, is no data."""
        waiting = ("any", "requester")
        if any(expect in waiting for expect, _ in self.found):
            return any(expect in waiting and count >= 1 for expect, count in self.found)
        return any(expect == "agent" and count >= 1 for expect, count in self.found)

    @property
    def ok(self) -> bool:
        return not self.problems

    def note(self) -> str:
        """One line for the commit message."""
        if not self.lines:
            return "not tried (no tracking number to try)"
        return "; ".join(self.lines)


def _fingerprint(outcome: dict[str, Any]) -> str:
    """What identifies a lookup's events (from inside the sandbox, a digest of their times,
    statuses and places), or "" when there is none."""
    value = outcome.get("print")
    return value if isinstance(value, str) and re.fullmatch(r"[0-9a-f]{16,64}", value) else ""


def _same_page(
    a: tuple[Any, str, str] | None, a_number: str, b: tuple[Any, str, str] | None, b_number: str
) -> bool:
    """Whether two answers are the same page but for the number each was asked for."""
    if a is None or b is None or not a[2] or not b[2]:
        return False

    def plain(text: str, number: str) -> str:
        return " ".join(re.sub(re.escape(number), "{n}", text, flags=re.IGNORECASE).split())

    return plain(a[2], a_number) == plain(b[2], b_number)


def _echoes(
    i: int,
    outcome: dict[str, Any],
    answer: tuple[Any, str, str] | None,
    cases: list[Case],
    outcomes: list[Any],
    real_answers: dict[int, tuple[Any, str, str]],
) -> bool:
    """Whether the data the made-up number (case ``i``) got is a real number's own data again:
    the same events (``_fingerprint``), or the same page but for the number. Different data
    is another shipment (2026-12-09): only an echo shows a site that answers anything. Without
    a fingerprint or a page to compare, it counts as an echo, as before."""
    mine = _fingerprint(outcome)
    compared = False
    for j, (case, other) in enumerate(zip(cases, outcomes, strict=False), 1):
        if not isinstance(other, dict) or other.get("outcome") != "events":
            continue
        if case.expect == "absent":
            # Two different made-up numbers given the very same events: an echo (review of
            # 2026-12-10: a site that answers every number with the same invented history).
            if case.number != cases[i - 1].number and mine and mine == _fingerprint(other):
                return True
            continue
        theirs = _fingerprint(other)
        if mine and theirs:
            compared = True
            if mine == theirs:
                return True
        if j in real_answers and answer is not None:
            compared = True
            if _same_page(answer, cases[i - 1].number, real_answers[j], case.number):
                return True
    return not compared


#: The problem a new courier's trial reports when no user's number gave data (Phase 6); the
#: service ends such a build with ``TaskFailed(NO_DATA_FOR_NUMBER)``.
NO_DATA_FOR_NUMBER = "no_data_for_number"


def credential_mode_of(*, login_ok: bool, bare_ok: bool, login_stored: bool) -> str | None:
    """What the two trial runs prove (Phase 6): data without a login → "none" (no login
    stored) or "optional"; only with the login → "required"; neither → None. With no login
    stored the first run already ran without one, so its data proves "none"."""
    if bare_ok or (login_ok and not login_stored):
        return "optional" if login_stored else "none"
    if login_ok:
        return "required"
    return None


class Trial:
    def __init__(
        self,
        sandbox: Sandbox,
        python: str,
        net: Callable[[], Net],
        *,
        fill: Callable[[str], str] = lambda text: text,
        hide: Callable[[str], str] = lambda text: text,
        holds: Callable[[str], bool],
        timeout_s: float = 300.0,
        transport: httpx.BaseTransport | None = None,
        env: dict[str, str] | None = None,
        browser: bool = False,
        ask: Callable[[dict[str, Any]], Any] | None = None,
        why_not_asked: Callable[[], str] | None = None,
    ) -> None:
        self._sandbox, self._python, self._new_net = sandbox, python, net
        #: Why the last challenge was put to nobody (the task's questions used up, nobody to
        #: ask, no answer in time): told to the agent (2026-12-09).
        self._why_not_asked = why_not_asked or (lambda: "nobody can be asked here")
        #: The challenges of the current run that reached no person: (case, why).
        self._unasked: list[tuple[int, str]] = []
        self._hide, self._timeout_s, self._transport = hide, timeout_s, transport

        def filled(text: str) -> str:
            if not self._filling:
                # A run without a login (Phase 6's bare run) fills nothing: an adapter that
                # wrote a placeholder itself sends the placeholder, never the stored value.
                return text
            out = fill(text)
            if out != text and "{{login." in text:  # a one-time code is not the login
                self._filled_now = True
            if out != text:  # a login or an answer: only to the hosts secrets may go to
                self._secret_now = True
            return out

        #: Fills placeholders, noting that it did, for the login check of ``run``.
        self._fill = filled
        #: Whether this run fills placeholders at all: only one given login fields.
        self._filling = True
        self._filled_now = False
        #: Whether the request being forwarded carries a login or answer value (Phase 4).
        self._secret_now = False
        # Whether an answer that is not text holds a login (Toolbox.holds_login): required, so
        # a trial without it cannot pass such answers on unchecked (bug fixes 6a).
        self._holds = holds
        #: Set inside the sandbox: the courier's address where the workers use another one.
        self._env = env or {}
        #: The adapter reads its courier in a browser (Review_1 part 3d): the harness starts
        #: one in the sandbox, whose every request comes here like the adapter's own.
        self._browser = browser
        #: Whether a request of the current run carried a login placeholder.
        self._login_sent = False
        #: Puts a challenge the adapter raised to a person (Phase 6; the agent's own question
        #: flow, ``Toolbox.ask_for_trial``): the answer, or None. Never stored or logged here.
        self._ask = ask
        if browser:
            roots = browser_roots()
            if roots:
                self._env = {**self._env, "PLAYWRIGHT_BROWSERS_PATH": str(roots[0])}

    def run(
        self,
        repo: Path,
        key: str,
        cases: list[Case],
        fields: list[str],
        *,
        new: bool,
        login_needed: bool = False,
    ) -> Report:
        """Looks each case up once with the adapter in ``repo``. ``new``: a new adapter.
        ``login_needed``: the courier needs its stored login, so an adapter that never sends it
        fails (2026-12-07: one built for a site behind a sign-in read a public page instead)."""
        report = Report()
        if not cases:
            return report
        self._login_sent = False
        self._filling = bool(fields)
        net = self._new_net()
        refused: list[str] = []
        #: Numbers (1, 2 …) whose requests went wrong, as seen here (not as the adapter says).
        troubled: set[int] = set()
        #: The made-up number's lookups (by their place, 1, 2 …), and what the courier last
        #: answered a request that sent it: (status, content type, text). Shown to the agent
        #: when the adapter reads that answer as tracking data.
        controls = {i: case.number for i, case in enumerate(cases, 1) if case.expect == "absent"}
        control_answers: dict[int, tuple[Any, str, str]] = {}
        #: The last answer to a request that sent a real case's own number (only in memory):
        #: a made-up number answered with the very same page is an echo (2026-12-09).
        real_answers: dict[int, tuple[Any, str, str]] = {}
        self._unasked = []
        #: What each ended lookup gave, as the harness reports it (``progress``): a run stopped
        #: half-way still says which number it was at. And the time spent waiting for people.
        progress: list[Any] = []
        waited = [0.0]
        # Every connection goes to the address the net checked when connecting (DNS rebinding).
        transport = self._transport or checked_transport(net)
        with httpx.Client(
            timeout=30.0, follow_redirects=False, trust_env=False, transport=transport
        ) as client:

            def answer(request: dict[str, Any]) -> dict[str, Any]:
                if "progress" in request:
                    progress.append(request.get("progress"))
                    return {}
                if "ask" in request:
                    if request.get("case") in controls:
                        # Never a person's time for a made-up number (2026-12-09: the control
                        # runs for every new courier; a portal texted the requester a code for it).
                        return {}
                    began = time.monotonic()
                    try:
                        put = self._put_to_person(request.get("ask"))
                        if not put and isinstance(request.get("case"), int):
                            self._unasked.append((request["case"], self._why_not_asked()))
                        return put
                    finally:
                        # Waiting for a person is no time of the run's (2026-12-09).
                        waited[0] += time.monotonic() - began
                began = time.monotonic()
                # What a page asks for by itself (a counter, an advert on another host) is
                # refused as in the worker, but is no mistake of the adapter's.
                from_page = request.get("browser") is True
                answered = self._forward(client, net, request, [] if from_page else refused)
                status = answered.get("status")
                # Refused here (an address not approved, the allowance spent) is no trouble of
                # the courier's: only its own answers, a failed connection or slowness count.
                unreachable = str(answered.get("refused", "")).startswith(_UNREACHABLE)
                slow = time.monotonic() - began > _SLOW_S  # several slow answers time a lookup out
                troubling = _TROUBLED_STATUS - (_REDIRECTS if from_page else frozenset())
                case = request.get("case")
                if unreachable or (status is not None and int(status) in troubling) or slow:
                    troubled.add(case if isinstance(case, int) else 0)
                if isinstance(case, int) and case in controls and _carries(request, controls[case]):
                    control_answers[case] = _answer_text(answered)
                elif (
                    isinstance(case, int)
                    and 0 < case <= len(cases)
                    and _carries(request, cases[case - 1].number)
                ):
                    real_answers[case] = _answer_text(answered)
                return answered

            config = json.dumps(
                {
                    "numbers": [case.number for case in cases],
                    "fields": fields,
                    "ask": self._ask is not None,
                    # Only a requester's own number brings its result back (Phase 9, 0b): never
                    # the made-up one, nor one the agent found. A repair's "failed" numbers too
                    # (DAF Phase 4): they finish the courier's stopped lookups.
                    "results_for": [case.number for case in cases if case.expect in ("requester", "failed")],
                    "kinds": {case.number: case.number_type for case in cases if case.number_type},
                }
            )
            timeout_s = self._run_timeout(len(cases))
            run, outcomes = self._sandbox.converse(
                [self._python, "-c", HARNESS.read_text(), key, config],
                repo=repo, cwd=repo / "workers", answer=answer, env=self._env,
                timeout_s=timeout_s,
                address_space=BROWSER_ADDRESS_SPACE_BYTES if self._browser else None,
                paused=lambda: waited[0],
            )  # fmt: skip
        names = {case.number: f"trial number {i}" for i, case in enumerate(cases, 1)}

        def shown(text: str) -> str:
            for number, name in names.items():
                text = text.replace(number, name)
            return self._hide(text)

        if refused:
            report.problems.append(
                "the adapter asked for an address that is not approved: "
                + shown(", ".join(sorted(set(refused))))[:300]
            )
        if not isinstance(outcomes, list) or len(outcomes) != len(cases):
            done = len(progress)
            why, environment = run_failure(run, outcomes, done, len(cases), timeout_s)
            report.environment = environment
            if environment:
                report.problems.append("the trial could not finish here (" + shown(why)[:1500] + ")")
            else:
                report.problems.append("the adapter could not be run: " + shown(why)[:2500])
            report.lines.append(
                "the trial could not finish here" if environment else "the adapter could not be run"
            )
            return report
        seen_data = False
        control_right = 0
        for i, (case, outcome) in enumerate(zip(cases, outcomes, strict=True), 1):
            if not isinstance(outcome, dict):
                outcome = {"outcome": "crash", "class": "?"}
            # Only numbers and names (_word) from inside the sandbox: the line goes into the
            # commit message and the pull request.
            line, problem, inconclusive = _judge(case, outcome)
            asks = outcome.get("outcome") == "person"
            if (
                case.expect == "absent"
                and problem is not None
                and (asks or (control_right and outcome.get("outcome") == "error"
                              and outcome.get("class") in INCONCLUSIVE))
            ):  # fmt: skip
                # The made-up number met a one-time code or a CAPTCHA (never put to a person:
                # see ``answer``), or a slow courier after a first "not found": no data, so no
                # sign of a site that answers anything; but no proof either (``controls_passed``
                # counts only "not found"). 2026-12-09: the control runs for every new courier,
                # also one whose sign-in asks a person on every new session.
                line = "not checked (" + ("asks a person" if asks else "inconclusive") + ")"
                report.inconclusive = True
                report.lines.append(f"trial number {i}: {line}")
                continue
            if (
                case.expect == "absent"
                and outcome.get("outcome") == "events"
                and not _echoes(i, outcome, control_answers.get(i), cases, outcomes, real_answers)
            ):
                # Data for the made-up number, but not the same as a real number's: at a courier
                # with short numbers in sequence it is someone else's real parcel (2026-12-09,
                # six-digit dockets). No sign of a site that answers anything, and no proof
                # either (``controls_passed``).
                report.inconclusive = True
                report.lines.append(f"trial number {i}: data of another shipment (made-up number)")
                continue
            if case.expect == "absent":
                # Never the agent's to fix (Phase 4): reported; the site itself is in doubt.
                report.lines.append(f"trial number {i}: {line}")
                control_right += problem is None
                report.controls_passed += problem is None
                if problem:
                    report.site_unverified = True
                    data = outcome.get("outcome") == "events"
                    report.control_data |= data
                    shown_answer = _control_note(control_answers.get(i), shown) if data else ""
                    report.problems.append(f"trial number {i} (a made-up number): {problem}{shown_answer}")
                continue
            if case.expect in ("any", "requester"):
                report.waiting_numbers.append(case.number)
                if (
                    outcome.get("outcome") == "error"
                    and outcome.get("class") == "Blocked"
                    and str(outcome.get("message", "")).startswith("bot_wall: ")
                ):
                    report.bot_walls.add(case.number)
            if case.expect == "failed" and outcome.get("outcome") == "events":
                read = outcome.get("result")
                if isinstance(read, dict) and read.get("events"):
                    report.finished_results[case.number] = read
            if case.expect == "requester":
                report.requester_outcomes[case.number] = str(outcome.get("outcome"))
                result = outcome.get("result")
                if outcome.get("outcome") == "events" and isinstance(result, dict):
                    report.first_results[case.number] = result
            if outcome.get("outcome") == "events":
                found = shape_of(outcome)
                report.counts[case.number] = found.count
                report.strings |= found.strings
            report.found.append(
                (case.expect, report.counts.get(case.number, 0) if outcome.get("outcome") == "events" else 0)
            )
            # A person being asked is no data (Phase 6): only events, after an answer too.
            seen_data |= outcome.get("outcome") == "events"
            report.read += outcome.get("outcome") == "events" and problem is None
            report.lines.append(f"trial number {i}: {line}")
            report.inconclusive |= inconclusive
            if outcome.get("outcome") == "crash" and outcome.get("class") == BROWSER_UNAVAILABLE:
                report.environment = True
                problem = (
                    "the browser could not be started for the trial (the machine's trouble, not the "
                    f"adapter's): {str(outcome.get('message', ''))[:300]}. If the data can be fetched "
                    "without a browser (the page's own data request with ctx.http()), do that"
                )
            elif inconclusive and i not in troubled and outcome.get("class") == "Timeout":
                problem = (
                    f"the lookup took longer than {int(LOOKUP_S)} s and was stopped, though the courier "
                    "answered every request in time: make fewer or faster requests (no waiting for "
                    "'networkidle' or fixed sleeps)"
                )
            elif inconclusive and i not in troubled:
                problem = (
                    f"the adapter reported {outcome.get('class')}, but every answer the courier gave "
                    "for this number was an ordinary one (no redirect, 403, 429, 5xx, timeout or "
                    "failed connection): read the answer instead of reporting the courier as unavailable"
                )
            if problem:
                report.problems.append(shown(f"trial number {i} ({_expected(case)}): {problem}"))
        if report.read:
            report.read += control_right
        if login_needed and fields and not self._login_sent:
            report.problems.append(
                "the courier needs its stored login, but the adapter never sent it: sign in with "
                "`await ctx.credentials()` on every lookup, at the address the courier was added with"
            )
        for i, why in self._unasked:
            if i in controls:
                continue
            report.unasked = True
            report.problems.append(
                f"trial number {i}: the adapter asked a person, but {NOBODY_ASKED} ({why}); its "
                "lookup could not go on"
            )
        if new and not report.found_for_requester:
            report.problems.append(
                f"{NO_DATA_FOR_NUMBER}: no number a user is waiting for gave tracking events (not "
                "found, or a person was asked, is not enough)"
            )
        elif new and not seen_data and any(case.expect in ("found", "agent") for case in cases):
            report.problems.append(
                "no trial number gave events, although numbers you saw found were among them"
            )
        return report

    def _put_to_person(self, asked: Any) -> dict[str, Any]:
        """A challenge from inside the sandbox, put to a person (Phase 6). Only its kind, a
        short prompt, a picture and a login's field names are passed on; the answer goes back
        into the sandbox and nowhere else."""
        if self._ask is None or not isinstance(asked, dict):
            return {}
        kind = asked.get("kind")
        if kind not in ("otp", "captcha", "login"):
            return {}
        prompt = "".join(c for c in str(asked.get("prompt", ""))[:500] if c == "\n" or c >= " ").strip()
        question: dict[str, Any] = {
            "kind": kind,
            "prompt": self._hide(prompt) or f"the courier asks for a {kind}",
        }
        picture = asked.get("picture")
        if kind == "captcha" and isinstance(picture, dict):
            question["image"] = {"content_type": str(picture.get("content_type", ""))[:40],
                                 "data": str(picture.get("data", ""))[:140_000]}  # fmt: skip
        if kind == "login":
            fields = asked.get("fields")
            if not isinstance(fields, list) or not fields:
                return {}
            question["fields"] = [
                {"name": str(f.get("name", ""))[:32], "label": str(f.get("label", ""))[:80],
                 "secret": f.get("secret", True) is not False}
                for f in fields[:8] if isinstance(f, dict)
            ]  # fmt: skip
        try:
            answer = self._ask(question)
        except Exception:
            return {}
        return {} if answer is None else {"answer": answer}

    def replay(self, repo: Path, key: str, pages: list[Replayed], fields: list[str]) -> list[Shape]:
        """What the adapter in ``repo`` makes of each kept page, without the network: every
        request it makes is answered here from the page (``Replayed.url_path``: only a request
        for that address path, with the looked-up number in place of TRACKING0001, or one that
        sends the looked-up number; any other request gets an empty answer of the same type).
        The login is given as placeholders and never filled in. One sandbox run for all pages."""
        if not pages:
            return []

        progress: list[Any] = []

        def answer(request: dict[str, Any]) -> dict[str, Any]:
            if "progress" in request:
                progress.append(request.get("progress"))
                return {}
            return replay_answer(pages, request)

        config = json.dumps({"numbers": [page.number for page in pages], "fields": fields, "replay": True})
        timeout_s = self._run_timeout(len(pages))
        run, outcomes = self._sandbox.converse(
            [self._python, "-c", HARNESS.read_text(), key, config],
            repo=repo, cwd=repo / "workers", answer=answer, env=self._env,
            timeout_s=timeout_s,
            address_space=BROWSER_ADDRESS_SPACE_BYTES if self._browser else None,
        )  # fmt: skip
        if isinstance(outcomes, list) and len(outcomes) == len(pages):
            return [shape_of(outcome) for outcome in outcomes]
        # The whole run failed: what each page that was read gave, and for the rest why (the
        # adapter's crash and trace, or the run's own trouble), never "?" alone (2026-12-09).
        why, _ = run_failure(run, outcomes, len(progress), len(pages), timeout_s)
        name = "?"
        if isinstance(outcomes, dict) and outcomes.get("crash"):
            name = _word(str(outcomes.get("crash")).split(":", 1)[0])
        elif why.startswith("the run was stopped"):
            name = "RunTimeout"
        read = [shape_of(outcome) for outcome in progress[: len(pages)]]
        return read + [Shape("crash", name, detail=why[:3000]) for _ in pages[len(read) :]]

    def _run_timeout(self, lookups: int) -> float:
        """How long one run may take: each lookup its own time and the start (a browser's
        longer), never less than the sandbox's time for a check (2026-12-09: 300 s for five
        browser lookups stopped runs that were still working)."""
        startup = _BROWSER_STARTUP_S if self._browser else _STARTUP_S
        return min(max(self._timeout_s, (LOOKUP_S + 15.0) * lookups + startup), _MAX_RUN_S)

    # ------------------------------------------------------------------ one request

    def _forward(
        self, client: httpx.Client, net: Net, request: dict[str, Any], refused: list[str]
    ) -> dict[str, Any]:
        self._filled_now = self._secret_now = False
        try:
            url = self._fill_url(str(request["url"]))
        except Exception:
            return {"refused": "not reached"}
        headers: list[tuple[str, str]] = []
        kind = ""
        # From inside the sandbox: whatever its shape, a malformed request is refused, never an
        # error that ends the run without stopping the sandbox (bug fixes 4b).
        given = request.get("headers", [])
        if not isinstance(given, list) or not all(
            isinstance(pair, list) and len(pair) == 2 for pair in given
        ):
            return {"refused": "not reached"}
        if not _TOKEN.match(str(request.get("method", ""))):
            return {"refused": "not reached"}
        if not net.method_allowed(str(request["method"])):
            return {"refused": ONLY_READING}
        for name, value in given:
            name, value = str(name), str(value)
            if not _TOKEN.match(name):
                return {"refused": "not reached"}
            # A control character would fail the connection, which counts as the courier's
            # trouble: refused here instead, as the adapter's fault (bug fixes 4b).
            if any((ord(char) < 0x20 and char != "\t") or ord(char) == 0x7F for char in name + value):
                return {"refused": "not reached"}
            # The same names the agent may never set (cookies are kept on this side; a host,
            # proxy, forwarded address or method override would change where or what is sent).
            if header_refused(name):
                continue
            if name.lower() == "content-type":
                kind = value.lower()
            headers.append((name, self._fill_header(value)))
        try:
            body = self._fill_body(base64.b64decode(str(request.get("body", ""))), kind)
        except (binascii.Error, ValueError):
            return {"refused": "not reached"}
        # Filled first, then checked: a request that carries a login or answer goes only to the
        # hosts secrets may go to; the rest of the courier's domain gets the others (Phase 4).
        try:
            net.spend(url, secret=self._secret_now)
        except NetRefused as error:
            if "allowance" not in str(error):
                refused.append(urllib.parse.urlsplit(str(request.get("url", "")))._replace(query="").geturl())
            return {"refused": "not reached"}
        except Exception:
            return {"refused": "not reached"}
        try:
            response = client.request(str(request["method"]), url, headers=headers, content=body or None)
            # The courier got the login only if a placeholder was filled into what was sent.
            self._login_sent = self._login_sent or self._filled_now
        except NetRefused:
            # The name led inside when the connection was made, though not when it was asked.
            refused.append(urllib.parse.urlsplit(url)._replace(query="").geturl())
            return {"refused": "not reached"}
        except httpx.LocalProtocolError:
            # A header name or method that is no token: the adapter's request, not the courier.
            return {"refused": "not reached"}
        except httpx.HTTPError as error:
            return {"refused": f"{_UNREACHABLE} ({type(error).__name__})"}
        except (httpx.InvalidURL, ValueError, TypeError):
            # A bad address or header (control characters): the adapter's fault, not the courier's.
            return {"refused": "not reached"}
        content = response.content[:_MAX_BODY]
        kind = response.headers.get("content-type", "").lower()
        if any(part in kind for part in _TEXT):
            content = self._hide(content.decode(response.encoding or "utf-8", errors="replace")).encode()
        elif self._echoes_login(content):
            # Not text, so a login the courier echoes in it cannot be hidden without breaking
            # the answer: it is not passed on at all (bug fixes 6a). Passed on, the adapter had
            # the login itself, and could hand it back in a form no hiding finds (hex).
            content = b""
        return {
            "status": response.status_code,
            "headers": [
                [k, self._hide(v)] for k, v in response.headers.multi_items() if k.lower() not in _HELD_BACK
            ],
            "body": base64.b64encode(content).decode(),
        }

    def _echoes_login(self, content: bytes) -> bool:
        """Whether an answer that is not text holds a login value, read as any text it may be."""
        return any(
            self._holds(content.decode(codec, errors="replace"))
            for codec in ("latin-1", "utf-8", "utf-16-le", "utf-16-be")
        )

    def _fill_url(self, url: str) -> str:
        if "{{login." not in urllib.parse.unquote(url):
            return url
        parts = urllib.parse.urlsplit(url)
        path = urllib.parse.quote(self._fill(urllib.parse.unquote(parts.path)), safe="/")
        pairs = urllib.parse.parse_qsl(parts.query, keep_blank_values=True)
        query = urllib.parse.urlencode([(k, self._fill(v)) for k, v in pairs])
        return parts._replace(path=path, query=query).geturl()

    def _fill_header(self, value: str) -> str:
        scheme, _, encoded = value.partition(" ")
        if scheme.lower() == "basic" and encoded:
            try:
                plain = base64.b64decode(encoded).decode()
            except (binascii.Error, UnicodeDecodeError):
                return self._fill(value)
            if "{{login." in plain:
                return "Basic " + base64.b64encode(self._fill(plain).encode()).decode()
        return self._fill(value)

    def _fill_body(self, body: bytes, kind: str) -> bytes:
        if b"login." not in body:
            return body
        text = body.decode("utf-8", errors="replace")
        if "x-www-form-urlencoded" in kind:
            pairs = urllib.parse.parse_qsl(text, keep_blank_values=True)
            return urllib.parse.urlencode([(k, self._fill(v)) for k, v in pairs]).encode()
        if "json" in kind:
            try:
                return json.dumps(_fill_json(json.loads(text), self._fill)).encode()
            except ValueError:
                pass
        return self._fill(text).encode()


def _fill_json(value: Any, fill: Callable[[str], str]) -> Any:
    if isinstance(value, str):
        return fill(value)
    if isinstance(value, dict):
        return {k: _fill_json(v, fill) for k, v in value.items()}
    if isinstance(value, list):
        return [_fill_json(v, fill) for v in value]
    return value


def _far_digit(digits: list[int]) -> int | None:
    """Where ``invented_like`` changes a higher digit of a number with seven digits or more:
    the seventh from the end (a million's place), or the third when there are fewer than nine,
    so the first two digits stay (a courier's prefix, a year's "20") and with them the shape.
    None with fewer than seven digits: then only the last four change."""
    if len(digits) < 7:
        return None
    return digits[max(2, len(digits) - 7)]


def invented_like(number: str, known: list[str], seed: str | None = None) -> str:
    """A made-up tracking number of the same shape as ``number`` (Phase 4, the negative
    control): the same length, letters and separators, its last four digits (all of them when
    it has fewer) drawn at random, and with seven digits or more one higher digit unlike every
    known number's (``_far_digit``); without digits, its last four letters. Never one of the
    ``known`` numbers. With ``seed`` the same number comes out every time (2026-12-09: one task's
    trials use the same made-up number, so their verdicts do not flip from one to the next)."""
    rng: random.Random = random.Random(seed) if seed is not None else secrets.SystemRandom()
    known_folded = {n.casefold() for n in known} | {number.casefold()}
    digits = [i for i, c in enumerate(number) if c.isdigit()]
    letters = [i for i, c in enumerate(number) if c.isascii() and c.isalpha()]
    places = digits[-4:] if digits else letters[-4:]
    if not places:
        raise ValueError("the number has neither digits nor letters to vary")
    # Couriers hand out numbers in sequence, often in blocks per branch: a number near a real
    # shipment is likely real too (someone else's parcel), and the site rightly answers it with
    # data. 10,000 away was not enough (2026-12-09, SkyKing: five of six such 9-digit numbers
    # were real parcels; numbers with another third digit were all unknown). So a higher digit
    # differs from every known number's there too (by two or more when it can).
    far = _far_digit(digits)
    taken = {other[far] for other in [number, *known] if far is not None and len(other) == len(number)}
    taken_digits = [int(d) for d in taken if d.isdigit()]
    # Two apart from each, so the numbers differ by more than that digit's place value (a
    # million for nine digits or more), whatever the digits after it are.
    spare = [d for d in "0123456789" if all(abs(int(d) - t) >= 2 for t in taken_digits)] or [
        d for d in "0123456789" if d not in taken
    ]
    if far is None:
        spare = []
    for _ in range(1000):
        chars = list(number)
        if far is not None and spare:
            chars[far] = rng.choice(spare)
        for i in places:
            if chars[i].isdigit():
                chars[i] = rng.choice("0123456789")
            else:
                letter = rng.choice("ABCDEFGHIJKLMNOPQRSTUVWXYZ")
                chars[i] = letter if chars[i].isupper() else letter.lower()
        made = "".join(chars)
        if made.casefold() not in known_folded:
            return made
    raise ValueError("no made-up number differs from every known one")


def _answer_text(answered: dict[str, Any]) -> tuple[Any, str, str]:
    """(status, content type, text) of an answer passed back into the sandbox; an answer that
    is not text is described by its size only."""
    kind = ""
    for header in answered.get("headers") or []:
        if isinstance(header, list) and len(header) == 2 and str(header[0]).lower() == "content-type":
            kind = str(header[1])[:100]
    if "status" not in answered:
        return None, kind, f"(no answer: {str(answered.get('refused', 'not reached'))[:100]})"
    try:
        body = base64.b64decode(str(answered.get("body", "")))
    except (binascii.Error, ValueError):
        body = b""
    if not any(part in kind.lower() for part in _TEXT) and body:
        return answered.get("status"), kind, f"({len(body)} bytes that are not text)"
    return answered.get("status"), kind, body[: _CONTROL_EXCERPT * 4].decode("utf-8", errors="replace")


def _control_note(seen: tuple[Any, str, str] | None, shown: Callable[[str], str]) -> str:
    """What the courier answered for the made-up number, for the agent: the adapter read it as
    tracking data, so most likely it is the courier's "not found". ``shown`` hides logins and
    names the numbers (trial number 1 ...). The answer is the courier's: an untrusted block."""
    if seen is None:
        return (
            ". No request of the adapter sent the made-up number: the adapter must ask the courier "
            "about the number it is given"
        )
    status, kind, text = seen
    text = shown(text)
    cut = text[:_CONTROL_EXCERPT] + (" [...]" if len(text) > _CONTROL_EXCERPT else "")
    return (
        f". The courier answered the request that sent it with HTTP {status} ({shown(kind) or 'no type'}):\n"
        + untrusted("the courier's answer for the made-up number", cut)
        + "\nThat is most likely how the courier answers a number it does not know: make the adapter "
        "raise ShipmentNotFound for exactly this answer (not an empty result, not an event), and test "
        "it with an invented copy of it. Only if it plainly is a real shipment (its own places, dates "
        "and scans), the made-up number happened to be someone's parcel: change nothing for it and "
        "copy none of it; the next trial uses another made-up number"
    )


def with_negative_control(tried: list[Case], invented: str, implausible: str | None = None) -> list[Case]:
    """The trial's cases with the made-up number asked for twice: first, before any real
    number, and last, after them (review of Phase 4). A spoof site that answers "not found"
    only the first time it sees a number (the real numbers reach it several times, from the
    agent and then the trial) answers the second ask with data and fails the control.
    ``implausible`` (``implausible_like``), asked before the last: at a courier whose short
    numbers run in sequence, a made-up number of the same shape is often a real parcel; a
    number of zeros is not, and only a "not found" proves the site (review of 2026-12-10)."""
    control = Case(invented, "absent")
    extra = [Case(implausible, "absent")] if implausible else []
    return [control, *tried[:3], *extra, control]


def implausible_like(number: str, known: list[str]) -> str | None:
    """A number of ``number``'s shape no courier hands out: its letters and separators kept,
    its digits zeros but the last, a 1 (a 2 if that is taken): "SK482913" -> "SK000001".
    Deterministic. None for a number without digits."""
    digits = [i for i, c in enumerate(number) if c.isdigit()]
    if not digits:
        return None
    folded = {n.casefold() for n in [number, *known]}
    for last in "123456789":
        chars = list(number)
        for i in digits:
            chars[i] = "0"
        chars[digits[-1]] = last
        made = "".join(chars)
        if made.casefold() not in folded:
            return made
    return None


def _expected(case: Case) -> str:
    if case.expect == "absent":
        return "a made-up number that must not be found"
    if case.expect == "found":
        return f"read before, {case.events} events stored"
    if case.expect == "agent":
        return "a number you looked up yourself"
    if case.expect == "failed":
        return "a shipment the adapter failed on"
    if case.expect == "requester":
        return "a number a user is waiting for"
    return "a number to look up"


def _word(value: Any) -> str:
    """A name from inside the sandbox (an exception's class, a challenge's kind), as a name or
    "?" (bug fixes 6a: it went as it came into the commit message and the pull request)."""
    text = str(value)
    return text if re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]{0,59}", text) else "?"


def _count(value: Any) -> int:
    """A number of events from inside the sandbox; a malformed one ended the trial run."""
    return value if isinstance(value, int) and not isinstance(value, bool) and 0 <= value < 10**6 else 0


def _judge(case: Case, outcome: dict[str, Any]) -> tuple[str, str | None, bool]:
    """(what happened, the problem if it failed, whether it was inconclusive)."""
    kind = outcome.get("outcome")
    if case.expect == "absent":
        # The negative control (Phase 4): only "not found" proves the site looks numbers up.
        if kind == "not_found":
            return "not found (made-up number)", None, False
        if kind == "events":
            return (
                "data for a made-up number",
                "the site answered a made-up tracking number with tracking data",
                False,
            )
        if kind == "crash":
            return (
                f"crash ({_word(outcome.get('class', '?'))})",
                "the made-up number could not be checked",
                False,
            )
        return "not checked", "the made-up number could not be checked", False
    if kind == "events":
        count = _count(outcome.get("events", 0))
        if case.expect == "found" and count == 0:
            return "no events", "the adapter returned no events for a shipment it read before", False
        if case.expect == "found" and count * 2 < case.events:
            return (
                f"{count} events",
                f"the adapter read only {count} events; {case.events} were stored before",
                False,
            )
        return f"{count} events", None, False
    if kind == "not_found":
        if case.expect == "found":
            return "not found", "the adapter says not found for a shipment it read before", False
        return "not found", None, False
    if kind == "person":
        return f"asks a person ({_word(outcome.get('kind', 'challenge'))})", None, False
    name, message = _word(outcome.get("class", "?")), str(outcome.get("message", ""))
    if case.expect == "failed" and (kind == "crash" or (kind == "error" and name in STILL_UNREADABLE)):
        # Events or "not found" are fine for it (above); failing the same way is not.
        return (
            f"crash ({name})" if kind == "crash" else name,
            f"the adapter still cannot read a shipment it failed on ({name}: {message})",
            False,
        )
    if kind == "error" and name in INCONCLUSIVE:
        return f"inconclusive ({name})", None, True
    if kind == "error" and name == "AuthInvalid":
        return (
            "login refused",
            f"AuthInvalid: {message}. If the stored login itself is refused by the courier, use "
            "login_refused; otherwise the adapter's sign-in is wrong",
            False,
        )
    if kind == "error":
        return name, f"{name}: {message}", False
    trace = str(outcome.get("trace", ""))
    where = " in resume, after the person answered" if outcome.get("answered") else ""
    return f"crash ({name})", f"the adapter crashed{where}: {name}: {message}\n{trace}", False
