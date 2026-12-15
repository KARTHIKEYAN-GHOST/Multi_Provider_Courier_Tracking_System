"""The actions the agent can take, and nothing else.

Each action returns a text the model reads next. Everything that came from a web page or a
server is returned inside a marked block: it is material, not instructions. What the agent
can change is one adapter's files in a throwaway clone; whether that work is acceptable is
decided afterwards by ``verify`` (the guard and the sandboxed checks), not by the agent.
"""

from __future__ import annotations

import ast
import base64
import binascii
import contextlib
import hashlib
import html
import html.entities
import html.parser
import io
import json
import re
import time
import tokenize
import unicodedata
import urllib.parse
import xml.sax.saxutils
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Any, Protocol

import httpx
import structlog

from .. import guard, psl
from ..engine import EngineUnavailable, Question, QuestionRefused
from ..guard import TESTS
from ..recording import DRIVER_ACTIONS, SYNTHESIS_ACTIONS, Recorder, RecordingRefused, url_template
from ..scrub import ADDRESS_PLACEHOLDER, PERSON_PLACEHOLDER, PHONE_PLACEHOLDER, scrub_all
from .actions import Action, BadAction
from .browser import NOT_CLICKED, PAGE_LINES, Browser, BrowserUnavailable, window
from .net import ONLY_READING, Net, NetRefused, checked_transport, header_refused

if TYPE_CHECKING:
    from ..leaks import Leaks

_FIXTURE_NAME = re.compile(r"[a-z0-9][a-z0-9_]{0,39}")
_MAX_FILE_CHARS = 60_000
#: Kinds of fixture file (the deploy gate allows the same: deploy_gate._FIXTURE).
_LOCAL_EXTS = ("html", "json", "txt", "xml")
#: Real pages kept on this machine (``save_page``): how many, and how large each.
_MAX_LOCAL, _MAX_LOCAL_CHARS = 10, 400_000
#: Invented fixtures (``write_fixture``), the only ones committed: how many, and how large each.
_MAX_INVENTED, _MAX_INVENTED_CHARS = 5, 60_000
#: The number an invented fixture is about, unless the agent invents another one.
INVENTED_NUMBER = "TRACKING0001"
#: What may be a consignment number in a request the agent sends (what it types, the value of
#: a field or parameter named like one, an address's last part): a run of letters, digits and
#: dashes with at least six digits.
_SENT_TOKEN = re.compile(r"(?<![A-Za-z0-9-])[A-Za-z0-9][A-Za-z0-9-]{6,38}[A-Za-z0-9](?![A-Za-z0-9-])")
_MIN_SENT_DIGITS = 6
#: How many such numbers of one task are remembered.
_MAX_SENT = 40
#: How many such runs of the courier's answers are remembered (``_shown_tokens``).
_MAX_SHOWN_TOKENS = 20_000
#: A date or time as tracking answers write them (2026-12-07, 07/12/2026, 07-Dec-2026,
#: Dec 07, 2026, /Date(1733...)/): an answer about a requester's number with two of them is
#: taken as that parcel's tracking data (``_note_data``, Phase 10, B1).
_DATE_LIKE = re.compile(
    r"(?<![0-9])(?:\d{4}[-/.]\d{1,2}[-/.]\d{1,2}"
    r"|\d{1,2}[-/.]\d{1,2}[-/.]\d{2,4}"
    r"|\d{1,2}[- ](?:jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)[a-z]*[- ,]+\d{2,4}"
    r"|(?:jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)[a-z]* \d{1,2},? \d{4}"
    r"|/Date\(\d{10,13})",
    re.IGNORECASE,
)
#: The words of a field's or parameter's name ("txtConsignmentNo": txt, Consignment, No).
_NAME_PART = re.compile(r"[A-Z]+(?![a-z])|[A-Z]?[a-z]+|\d+")
#: A name holding a word that starts so is a consignment number's: its value is one. Not
#: generic words ("number", "ref", "search", "query"): a "refId" or a "searchType" is as often
#: one of the courier's constants (an api-version, a company id, a page size).
_NUMBER_NAME_STEMS = (
    "track", "trk", "consign", "awb", "cnote", "docket", "waybill", "shipment", "parcel", "airway",
    "hawb", "barcode",
)  # fmt: skip
#: ... or that is one of these, unless another word names a constant ("clientNo", "versionNo").
_NUMBER_NAME_WORDS = frozenset({"no", "nos", "num", "nr", "lr", "lrno", "cn", "cnno", "q"})
_CONSTANT_NAME_WORDS = frozenset({"id", "ids", "version", "ver", "company", "client"})
_READABLE = ("workers/adapters/", "workers/tests/", "workers/courier_adapter_sdk/")
#: Request headers the agent may send with any value it writes.
_SENT_HEADERS = frozenset({
    "accept", "content-type", "x-requested-with", "referer", "origin", "accept-language",
    "user-agent", "cache-control", "soapaction",
})  # fmt: skip
#: Any other header (Phase 5, M3) is sent only when its whole value is one placeholder,
#: optionally after "Bearer " or "Token ", or "Basic {{login.a}}:{{login.b}}" (encoded here): a
#: courier's custom key header (SkyKing's KeyValue) works, a key the agent found somewhere and
#: typed in does not.
_HEADER_NAME = re.compile(r"[A-Za-z0-9!#$%&'*+.^_`|~-]{1,64}")
_ONE_PLACEHOLDER = re.compile(
    r"((?:Bearer|Token|Basic) )?(\{\{(?:login|answer|captured)\.[A-Za-z0-9_]{1,40}\}\})"
)
_BASIC = re.compile(
    r"Basic (\{\{(?:login|answer)\.[A-Za-z0-9_]{1,40}\}\}):(\{\{(?:login|answer)\.[A-Za-z0-9_]{1,40}\}\})"
)
_MAX_HEADERS, _MAX_HEADER_VALUE = 20, 2_000
_BREAKS = ("\r", "\n", "\x00")
#: A request body the agent writes, at most.
_MAX_BODY_CHARS = 100_000
#: Redirects the http action follows by hand, at most (M4).
_MAX_REDIRECTS = 3
_REDIRECTS = frozenset({301, 302, 303, 307, 308})
#: Untrusted text (a courier's answers, pages) one step shows the model, at most (M5). Every
#: step sends the conversation again, so this is kept small: the rest is read with an offset or
#: ``find`` (token use, 2026-12-09).
_MAX_STEP_UNTRUSTED = 12_000
_CUT = "\n[... cut: use offset/find ...]"
#: An answer shown per step, and the ``find`` action's bounds.
_SHOWN_ANSWER = 10_000
#: page_html: characters of the page's HTML per step; read_local: of a kept page.
_PAGE_HTML = 11_000
_LOCAL_PART = 11_000
#: The list of the page's own requests: the start of each answer, shown once (afterwards the
#: answer is named only: ``requests`` with n shows it again).
_LISTED_ANSWER = 800
_MAX_FIND_INPUT, _MAX_FIND_HITS, _MAX_AROUND = 5_000_000, 20, 250
#: Captured values (``capture``, M2): a name, how many per task, how long a value is.
_CAPTURE_NAME = re.compile(r"[a-z][a-z0-9_]{0,31}")
_MAX_CAPTURES = 10
_MIN_CAPTURED, _MAX_CAPTURED = 8, 512
_JSON_PATH = re.compile(r"(?:[^.\[\]]+|\[\d+\])(?:\.[^.\[\]]+|\[\d+\])*")
_JSON_STEP = re.compile(r"[^.\[\]]+|\[\d+\]")
#: How much of a request the browser's gate looks through for a secret, and how many base64
#: runs in it are read back (a page's request can be large; the gate must stay quick).
_MAX_SECRET_SCAN = 200_000
_MAX_BASE64_RUNS = 200
_BASE64_RUN = re.compile(r"[A-Za-z0-9+/_-]{8,}={0,2}")
#: ``{{login.<field>}}`` (the stored login), ``{{answer.<name>}}`` (what a person answered) and
#: ``{{captured.<name>}}`` (a value the courier gave, ``capture``).
_PLACEHOLDER = re.compile(r"\{\{(login|answer|captured|link)\.([A-Za-z0-9_]{1,40})\}\}")
#: The user's whole link (Phase 6): only ever a whole address of open_page, http or read_doc.
LINK_PLACEHOLDER = "{{link.full}}"
#: What a courier gives its customers, as the intake names it (Phase 6). The Engine's
#: ``repairs::CANONICAL_KINDS`` is the same list.
CANONICAL_KINDS = ("api_key", "token", "username", "password", "client_id", "client_secret", "account_code")
_CREDENTIAL_MODES = ("none", "optional", "required")
#: read_doc: how much of a page is shown.
_MAX_DOC_CHARS = 15_000
#: Values shorter than this are hidden only as whole words ("ops" in "password=ops&", not in
#: "stops"): everywhere, they would blot out ordinary text (bug fixes 4b).
_MIN_HIDDEN = 4
#: Pieces of a login value at least this long are hidden too: a line shortened for the model
#: (a form field to 60 characters, an address to 300) can cut a value, and the cut-off part
#: no longer matches the whole value.
_PIECE = 6
_IDENTIFIER_VALUE = re.compile(r"[^@\s]{1,64}@[A-Za-z0-9.-]{1,253}|[0-9+()\s.-]{4,32}")
#: Where the browser cuts what it shows of a page (browser._DESCRIBE): a form field's value at
#: 60 characters, a link's or a label's text at 40. Who signs in is hidden whole, not piece by
#: piece, so its beginning up to each cut is hidden too: an email address longer than that,
#: typed into a field, reached the model cut short and not hidden (review of c982ff9).
_SHOWN_CUTS = (40, 60)
#: Login fields that say who signs in, not a secret: hidden whole, never piece by piece, when
#: the value looks like one too (an email address, a phone or account number); a field named
#: "user" that holds an API key keeps being hidden piece by piece.
_IDENTIFIER = re.compile(
    r"\{\{login\.(?:e_?mail|mail|user|user_?name|user_?id|login|login_?id|account|account_?(?:id|number)"
    r"|customer_?(?:id|number)|client_?id|phone|mobile)\}\}",
    re.IGNORECASE,
)
#: Where a short value may begin: not inside a word, but after a %-escape (%3Dab is "=ab").
_WORD_START = r"(?:(?<!\w)|(?<=%[0-9A-Fa-f]{2}))"

log = structlog.get_logger()

#: How the checks' report begins when ruff or mypy failed (``Repairer._checks``).
LINT_FAILURES = ("ruff check failed", "ruff format failed", "mypy failed")

#: The same failure this many checks in a row (run_checks, or a finish the checks refused)
#: ends the build (2026-12-09: a build ran its trial 18 times into "the adapter could not be
#: run", 1.1M tokens, with nothing changing).
SAME_FAILURE_LIMIT = 3
#: "Nothing was written yet" is a misunderstanding answered plainly, not a failing approach:
#: it stalls the build only after this many in a row (2026-12-09: a build stopped at step 3).
NOTHING_WRITTEN_LIMIT = 6
#: Said in a trial problem when a challenge reached no person (``trial.Trial``): the repeat
#: detector does not count such a failure.
NOBODY_ASKED = "no answer came from a person"
#: A trial whose challenge reached no person is not the adapter's failure, but it is no
#: progress either: the build stops ("person") after this many in a row (2026-12-10: 35 trials
#: asked nobody, 80 steps, 1.4M tokens). A version that passed before is then handed in.
UNASKED_LIMIT = 4


def nothing_written(key: str) -> str:
    """The answer to checks (or a finish) before the adapter exists."""
    return (
        f"Nothing was written yet: write workers/adapters/{key}/adapter.py first (the "
        f'adapter class with key = "{key}"), then run_checks. finish hands in work that exists. '
        "If the adapter cannot be built, say why with needs_login, login_refused, needs_host or "
        "no_online_tracking instead."
    )


def stalled_kind(last_check: str | None) -> str | None:
    """How a build whose steps ran out (or that stalled) without a passing trial last failed
    its checks, as a word the Engine knows (2026-12-09): ``no_checks`` (never run),
    ``nothing_written``, ``rules`` (the code rules, the leak check), ``tests`` (the tests of
    an adapter people wrote) or ``trial`` (the trial run, also when it could not be run).
    None when the checks passed last, or for a report not recognised (no back-off is taken on
    a guess)."""
    if last_check is None:
        return "no_checks"
    if last_check == "passed":
        return None
    text = last_check.removeprefix("Not finished, the checks do not pass yet:\n")
    for start, kind in (
        ("Nothing was written yet", "nothing_written"),
        ("ruff check failed", "lint"),
        ("ruff format failed", "lint"),
        ("mypy failed", "lint"),
        ("pytest failed", "tests"),
        ("rejected by the code rules", "rules"),
        ("Refused:", "rules"),
        ("Write an invented copy", "rules"),
        ("The checks pass, but", "trial"),
    ):
        if text.startswith(start):
            return kind
    return None


def failure_signature(text: str) -> str:
    """What makes two failed checks "the same failure": the report's first line and the start
    of each listed problem (up to the error's class), with every number as "#". The rest (a
    trace, the courier's answer, the log of a run) may differ while the failure stays."""
    text = text.removeprefix("Not finished, the checks do not pass yet:\n")
    lines = [line.strip() for line in text.splitlines() if line.strip()]
    if not lines:
        return ""

    def head(line: str) -> str:
        parts = re.sub(r"\d+", "#", line).split(": ")
        return ": ".join(part[:80] for part in parts[:3])

    problems = sorted({head(line[2:]) for line in lines[1:] if line.startswith("- ")})
    return "|".join([head(lines[0]), *problems])


#: Asking a person (``ask_person``): at most this many questions per task, each waited for at
#: most this long, the answer looked for this often; a CAPTCHA picture at most this large.
MAX_QUESTIONS = 3
#: The trial's own questions (a CAPTCHA or a code the adapter raised for a user's number), per
#: task: apart from the agent's, which used up a shared three before the trial could ask
#: (2026-12-09, a portal behind a picture check: stalled in a minute).
MAX_TRIAL_QUESTIONS = 6
QUESTION_WAIT_S = 15 * 60
QUESTION_POLL_S = 5.0
MAX_PICTURE_BYTES = 100_000
_ASK_KINDS = ("otp", "captcha", "login")
_FIELD_NAME = re.compile(r"[a-z][a-z0-9_]{0,31}")
#: What ``plan_burst`` may do, and how much; ``wait_for``'s longest wait; the largest download.
BURST_ACTIONS = frozenset({"click", "type", "select", "wait_for"})
MAX_BURST = 6
MAX_WAIT_MS = 30_000
MAX_DOWNLOAD_BYTES = 2_000_000

DESCRIPTION = """\
Every open_page/click/type/select/look/http/wait_for/download needs "why" (and may give "expect": [...],
"irreversible": true); type only {{...}} references or the task's numbers.
procedure    {"section": "Steps", "text": "..."} your procedure, as you go (fixed sections)
note         {"text": "..."}                     a note for the recording (never a value)
open_page    {"url": "..."}                      open an approved address in the browser
click        {"selector": "<CSS selector>"}       click a button or link on the open page
type         {"selector": "...", "text": "..."}   fill an input of the open page
select       {"selector": "...", "value": "..."}  choose an option of a select box
wait_for     {"selector": "...", "budget_ms": 5000}  wait until it shows
download     {"selector": "..."}                  click a file's link and read the file
plan_burst   {"actions": [{"action": "type", ...}, ...]}  2-6 type/click/select/wait_for at once, for a
              code that soon expires
look         {}                                   describe the open page again, with new requests
page_html    {"selector": "...", "offset": 0}     HTML of the open page, 11,000 characters from offset
find         {"in": "page|http|script:<n>|request:<n>", "text": "...", "around": 120}
              where a plain text occurs (at most 20 places, each with
              up to 250 characters around it)
scripts      {}                                   the open page's scripts (address or inline size)
requests     {"n": <number, optional>}            the page's own data requests (method, address, status,
              request headers, type, start of the answer);
              with n: that answer, up to 10,000 characters
http_part    {"offset": 10000}                    more of the last http answer
capture      {"name": "k", "from": "http|request:<n>", "json_path": "a.b[0].c"}  or
             {"name": "k", "from": "...", "after": "...", "before": "..."}
              keep a value the courier gave (a short-lived key) as
              {{captured.k}}; you never see it again
http         {"method": "GET|POST|PUT", "url": "...", "form": {...} | "json": {...} | "text": "..." |
              "xml": "...", "headers": {...}, "follow": true}
              one request without the browser (body and headers optional;
              redirects are followed, at most 3)
save_page    {"name": "result_page", "source": "page|http", "tracking_number": "..."}
              keep the open page, or the last http answer, on this machine
              (never committed); give the consignment number you used
read_local   {"name": "result_page", "offset": 0} read a kept page again (a long one in parts)
write_fixture {"name": "delivered", "ext": "html|json|txt|xml", "content": "...", "imitates": "<kept page>",
              "tracking_number": "<invented, default TRACKING0001>"}
              optional, for a test of your own: a fixture with every value
              invented ("imitates" optional); the only fixtures committed
list_files   {}                                   the adapter's files, invented fixtures, kept pages
read_file    {"path": "..."}                      a file under workers/
write_file   {"path": "...", "content": "..."}    create or replace one of the adapter's files (whole file)
edit_file    {"path": "...", "old": "...", "new": "..."}
              change one of the adapter's files: "old" (a part that occurs
              exactly once) becomes "new"; cheaper than writing it whole
run_checks   {}                                   the security rules, then the trial run against the courier
ask_person   {"kind": "otp|captcha|login", "prompt": "...", "fields": [{"name": "...", "label": "...",
              "secret": true}], "selector": "..."}
              ask a person for what only a person can give (see the
              note below); waits up to 15 minutes for the answer
finish       {"summary": "<one sentence>", "method": "api|scrape|browser",
              "credential": "none|optional|required", "credential_kinds": ["api_key"],
              "keep_passed": true, "root_cause": {...}}
              hand the work in; it is accepted when run_checks passes.
              method and credential are optional (the code and the
              trial show them); keep_passed: hand in the version
              whose trial passed earlier, as it was. root_cause: a
              repair only (its prompt says how)
query        {"preset": "brief", "handoff": "<key>"}
              a repair only: the Engine's records (its prompt says how)
needs_login  {"kinds": ["api_key"], "why": "<one sentence>"}
              stop: the courier answers only with a login, and none is
              stored; kinds: api_key, token, username, password,
              client_id, client_secret, account_code
needs_host   {"host": "api.other.com", "why": "<one sentence>"}
              stop: the courier is reached on a host outside its domain;
              a platform admin decides
read_doc     {"url": "https://<read-only host>/..." | "{{link.full}}"}
              read a page of a host approved for reading (or the user's
              link) once, as plain text; no login, no headers
hide_personal {"values": ["<a name>", "<an address>", "<a phone>"]}
              real couriers only (see the note): replace each person's
              details you saw with invented ones in every fixture
login_refused {"evidence": "<what the courier said>"}
              stop: the courier refuses the stored login itself (only
              after signing in with it; see the login note)
no_online_tracking {"reason": "<one sentence>"}
              stop: the courier's own site offers no way to track a
              consignment online; only for a new courier, only after
              you looked at its site"""

#: How an adapter keeps a sign-in across lookups (Phase 8.3): signing in on every lookup is
#: slow and, at some couriers, sends the person a new one-time code each time.
SAVED_LOGIN_NOTE = (
    "Sign in once and keep what it gives with `await ctx.saved_login.save({...}, ttl_s=...)`; at "
    "the start of each lookup try `await ctx.saved_login.load()`; when the courier says the "
    "session ended, `await ctx.saved_login.forget()` and sign in again; if signing in needs a "
    "person each time, set `relogin_fields = (Field(...),)` and raise `AuthExpired` so the "
    "worker asks for it."
)

LOGIN_NOTE = (
    """\
A login for this courier is stored, and you may use it to log in while you work: write
{{{{login.<field>}}}} wherever the value belongs: in an http url, header, form or json value, in
open_page, or in the text of type. Fields stored: {fields}. They are named after what the courier
gave: api_key, token, username, password, client_id, client_secret, account_code (and link.full
when the user gave a link). You never see the values: they are filled
in when the request is sent, and shown as the placeholder in everything you read back. In the
adapter's code, read the login with `secret = await ctx.credentials()` (secret["<field>"]); in
tests and fixtures use made-up values. """
    + SAVED_LOGIN_NOTE.replace("{", "{{").replace("}", "}}")
    + """ Also sign in once with a made-up wrong password, to see
what a refused login looks like: the adapter raises AuthInvalid for it (never SchemaDrift).
If the courier refuses the stored login itself (its sign-in says the email or password is wrong,
or the account is locked or disabled), the adapter cannot be built or checked with it: use
login_refused with the courier's words, and stop. The user is then asked for a new login, and
the work starts again by itself. Never use it for a wrong one-time code or CAPTCHA, a slow or
broken page, or a login you only typed wrong yourself (check the placeholders first)."""
)


REAL_COURIER_NOTE = """\
This is a real courier, and the repository your work goes into is public: whatever its answers
show of a real person (the receiver's or sender's name, their address, a phone number, a
signature name) must not be in it. The pages you keep (save_page) never leave this machine; the
fixtures that are committed are the ones you invent (write_fixture). Before finishing, use
hide_personal with every such detail you saw in the kept pages (an empty list if there was
none): each is replaced by an invented value (a name by "Person Name", an address by "1 Example
Street", a phone by "9000000000") in your fixtures, and in everything you write after, and the
work is refused while any file or your summary holds one. Write your tests against invented
values. finish is refused until hide_personal was used, and while a detail you named is still
in one of your files."""


ASK_NOTE = """\
ask_person is for what only a person can give while you look at the courier's site: a one-time
code it sent ("otp"), a CAPTCHA ("captcha"; give "selector", the CAPTCHA picture's element:
only that element is shown to the person, never the whole page), a sign-in the stored login
cannot give, or the customer's own details a courier wants before it shows more, such as the
mobile number or e-mail given at booking (ask for it alone; once the courier has it and says it
sent a code, ask for the code as its own "otp" question) ("login",
with "fields": 1 to 8 of {"name": "username", "label": "User name", "secret": false}; secret is
true by default). Never use it to get around a block, for anything you could find out yourself,
or to have the person type the stored login. At most 3 questions per task (the trial run asks
the person by itself, from its own allowance). You never see the
answer: write {{answer.code}} (otp, captcha) or {{answer.<name>}} (login) where it belongs, as
with the login placeholders. If nobody answers in time, go on without it or finish/fail."""


class Asker(Protocol):
    """The Engine, for this task's questions (``engine.TaskQuestions``)."""

    def ask(self, question: dict[str, Any]) -> Question: ...
    def answer(self, question_id: str) -> dict[str, Any]: ...


class Files(Protocol):
    """The part of the workspace the tools use."""

    repo: Path
    #: Beside the clone, never committed: the real pages the agent keeps.
    scratch: Path
    #: The task's real data, which nothing committed may hold.
    leaks: Leaks

    def read(self, path: str) -> str | None: ...
    def write(self, path: str, content: str) -> None: ...


def _percent(value: str, safe: str, space: str = "%20", lower: bool = False, encoding: str = "utf-8") -> str:
    out = []
    for byte in value.encode(encoding):
        char = chr(byte)
        if char.isascii() and (char.isalnum() or char in safe):
            out.append(char)
        elif char == " ":
            out.append(space)
        else:
            out.append(f"%{byte:02x}" if lower else f"%{byte:02X}")
    return "".join(out)


def encodings(value: str) -> set[str]:
    """``value`` as a page, a form or a request may write it. Browsers encode forms other than
    Python does: Chrome keeps "*" and writes "~" as %7E, so a password with those leaked in
    pieces (bug fixes 4b)."""
    forms: set[str] = set()
    written = {value, value.upper(), value.lower()}  # "Straße" is "STRASSE" in upper case
    written |= {unicodedata.normalize(form, text) for text in set(written) for form in ("NFC", "NFD", "NFKC")}
    for text in written:
        forms |= _encodings(text)
    if len(value) >= 4:
        # In base64, standard and URL-safe, with and without padding (M5): a page or header
        # that encodes the value (a token in a cookie-less header, a JSON field) shows it so.
        raw = value.encode("utf-8")
        for coded in (base64.b64encode(raw), base64.urlsafe_b64encode(raw)):
            forms |= {coded.decode(), coded.decode().rstrip("=")}
    # As an untrusted block shows it, should one be hidden after it was made.
    forms |= {_inert(form) for form in forms}
    return forms - {""}


def _encodings(value: str) -> set[str]:
    forms = {value, html.escape(value), html.escape(value, quote=False), value.replace("'", "\\'")}
    # As a browser shows an address (only spaces encoded), and with character references:
    # decimal (Go writes &#34; and &#43;), hexadecimal and named (PHP's htmlentities).
    forms |= {value.replace(" ", "%20"), value.replace(" ", "+")}
    special = [char for char in value if not char.isascii() or not char.isalnum()]
    for reference in ("&#{0};", "&#x{0:x};", "&#x{0:X};", "named"):
        text = value
        for char in special:
            if reference == "named":
                name = html.entities.codepoint2name.get(ord(char))
                written = f"&{name};" if name else char
            else:
                written = reference.format(ord(char))
            text = text.replace(char, written)
        forms.add(text)
    # The apostrophe as PHP (&#039;), XML (&apos;) and others write it.
    forms |= {form.replace("&#x27;", quote) for form in forms for quote in ("&#39;", "&#039;", "&apos;")}
    for written in (json.dumps(value)[1:-1], json.dumps(value, ensure_ascii=False)[1:-1]):
        # PHP escapes "/" too; some write \u00E9 where Python writes \u00e9; Go writes <>& as \u003c.
        upper = re.sub(r"\\u[0-9a-f]{4}", lambda m: "\\u" + m.group()[2:].upper(), written)
        go = written.replace("<", "\\u003c").replace(">", "\\u003e").replace("&", "\\u0026")
        forms |= {written, written.replace("/", "\\/"), upper, go}
    if not value.isascii() and all(ord(char) < 256 for char in value):
        # An old page's form, sent in Latin-1 (%E7 for ç).
        for lower in (False, True):
            forms.add(_percent(value, "*-._", "+", lower=lower, encoding="latin-1"))
            forms.add(_percent(value, "-._~", lower=lower, encoding="latin-1"))
    for lower in (False, True):
        quoted = {
            _percent(value, "-._~", lower=lower),  # urllib.parse.quote(safe="")
            _percent(value, "-._~", "+", lower=lower),  # quote_plus
            _percent(value, "*-._", "+", lower=lower),  # an HTML form (Chrome, Firefox)
            _percent(value, "-_.!~*'()", lower=lower),  # JavaScript's encodeURIComponent
            _percent(value, "-_.!~*'();/?:@&=+$,#", lower=lower),  # JavaScript's encodeURI
        }
        # Encoded twice, as in a return address (next=...%2540...).
        forms |= quoted | {_percent(form, "-._~", lower=lower) for form in quoted}
    return forms


def _by_placeholder(forms: dict[str, str]) -> dict[str, list[str]]:
    grouped: dict[str, list[str]] = {}
    for form, shown in forms.items():
        grouped.setdefault(shown, []).append(form)
    return grouped


def _inert(part: str) -> str:
    return part.replace("<<<", "\u2039\u2039\u2039").replace(">>>", "\u203a\u203a\u203a")


def untrusted(title: str, text: str) -> str:
    """A block of what a courier's server sent. Its own text cannot close the block: the
    markers' brackets are replaced inside it (bug fixes 4b)."""
    return f"<<<UNTRUSTED DATA: {_inert(title)}>>>\n{_inert(text)}\n<<<END OF UNTRUSTED DATA>>>"


_MAX_PERSONAL = 50
_FAKES = (PERSON_PLACEHOLDER, ADDRESS_PLACEHOLDER, PHONE_PLACEHOLDER)
#: Between the words of a detail: spaces as a page writes them too (review: "&nbsp;").
# Possessive, and no alternative matching a character another one does (\s takes U+00A0): a
# page padding a name with spaces made the old pattern backtrack for hours (second review).
_ENTITIES = "&nbsp;|&#160;|&#xa0;"
_GAP = rf"(?:\s|{_ENTITIES})++"
#: Between the digits of a phone: any separator ("98765 43210" is "+91-98765-43210" too).
_DIGIT_GAP = rf"(?:[\s().+-]|{_ENTITIES})*+"


def _pattern_of(value: str) -> re.Pattern[str]:
    """Where ``value`` stands in a text, in any case and spacing; a phone by its digits."""
    digits = re.sub(r"[\s()+.-]", "", value)
    if digits.isdigit():
        # "+91 98765 43210" is also written "098765 43210": its last ten digits (second review).
        digits = digits[-10:]
        prefix = rf"(?:(?:\+?91|0){_DIGIT_GAP})?+"  # India's code or a trunk 0, replaced too
        return re.compile(r"(?<![\d+])" + prefix + _DIGIT_GAP.join(digits) + r"(?!\d)")
    words = [re.escape(word) for word in value.split()]
    return re.compile(r"(?<!\w)" + _GAP.join(words) + r"(?!\w)", re.IGNORECASE)


def _names_a_number(name: str) -> bool:
    """Whether a field's or parameter's name says its value is a consignment number
    ("txtConsignmentNo", "awb", "tracking_id", "q"), not a constant of the courier's."""
    words = [word.casefold() for word in _NAME_PART.findall(name)]
    if any(word.startswith(_NUMBER_NAME_STEMS) for word in words):
        return True
    return any(word in _NUMBER_NAME_WORDS for word in words) and not any(
        word in _CONSTANT_NAME_WORDS for word in words
    )


@dataclass
class LocalPage:
    """A real page or answer kept on this machine (``save_page``, or a task's sample). It is
    never committed: the agent writes an invented copy of it (``write_fixture``)."""

    name: str
    file: Path
    #: Its content type ("text/html", "application/json" ...).
    kind: str
    #: The real number it is about (only in memory: on disk it is TRACKING0001), or None.
    number: str | None
    #: The address path it came from, for a replay that answers only that request.
    url_path: str | None
    #: A sample of the task (the answer a repair starts from, a new courier's example).
    sample: bool


def _kind_of_ext(ext: str) -> str:
    return {"json": "application/json", "html": "text/html", "xml": "application/xml"}.get(ext, "text/plain")


class NotRewritten(Exception):
    """A Python file whose strings could not be rewritten safely."""


def _in_strings(source: str, change: Callable[[str], str]) -> str:
    """``source`` (Python) with ``change`` applied to its string literals and comments only: a
    detail named "SELF" must not turn ``self`` into "Person Name" (review). Raises
    ``NotRewritten`` when the file cannot be read as Python or would not be Python after."""
    try:
        tokens = list(tokenize.generate_tokens(io.StringIO(source).readline))
    except (tokenize.TokenError, SyntaxError):
        raise NotRewritten("it is not valid Python") from None
    kinds = {tokenize.STRING, tokenize.COMMENT, getattr(tokenize, "FSTRING_MIDDLE", tokenize.STRING)}
    # The lines as tokenize read them: split at "\n" only, not at a form feed or U+2028 as
    # str.splitlines does (second review: the offsets went wrong and text was doubled).
    lines = io.StringIO(source).readlines()
    starts = [0]
    for line in lines:
        starts.append(starts[-1] + len(line))
    pieces, at = [], 0
    for token in tokens:
        if token.type not in kinds:
            continue
        begin = starts[token.start[0] - 1] + token.start[1]
        end = starts[token.end[0] - 1] + token.end[1]
        if begin < at or end < begin:
            raise NotRewritten("its strings could not be found")
        pieces += [source[at:begin], change(source[begin:end])]
        at = end
    result = "".join(pieces) + source[at:]
    if result != source:
        try:
            ast.parse(result)
        except SyntaxError:
            raise NotRewritten("it would not be valid Python after") from None
    return result


def _invented_for(value: str) -> str:
    """The fixed fake value that replaces ``value``: a phone, an address or a name."""
    digits = re.sub(r"[\s()+.-]", "", value)
    if digits.isdigit():
        return PHONE_PLACEHOLDER
    if any(c.isdigit() for c in value) or "," in value or len(value.split()) >= 4:
        return ADDRESS_PLACEHOLDER
    return PERSON_PLACEHOLDER


def _personal_value(raw: object) -> str | None:
    """A detail the model named, if it can be replaced safely: at least three characters, and a
    phone at least seven digits (a short word would be replaced all over the fixtures)."""
    if not isinstance(raw, str):
        return None
    value = " ".join(raw.split())[:200]
    # One found inside an invented value would be found again after it was replaced (review:
    # "Name" -> "Person Name"), and finishing refused for good.
    if len(value) < 3 or any(value.casefold() in fake.casefold() for fake in _FAKES):
        return None
    if not any(c.isalpha() for c in value) and sum(c.isdigit() for c in value) < 7:
        return None
    return value


def _offset(action: Action) -> int:
    offset = action.args.get("offset", 0)
    if type(offset) is not int or offset < 0:
        raise BadAction('"offset" is a whole number, 0 or more')
    return offset


def _captured_value(action: Action, body: str) -> str:
    """The value ``capture`` takes from an answer: at a JSON path, between two markers, or
    the whole answer (a bare key, or a JSON string)."""
    path = action.args.get("json_path")
    after, before = action.args.get("after"), action.args.get("before")
    if path is not None:
        if not isinstance(path, str) or len(path) > 200 or not _JSON_PATH.fullmatch(path):
            raise BadAction('"json_path" is keys and [index]es, as in a.b[0].c')
        try:
            value: Any = json.loads(body)
        except ValueError:
            raise BadAction("the answer is not JSON") from None
        for step in _JSON_STEP.findall(path):
            if step.startswith("["):
                index = int(step[1:-1])
                if not isinstance(value, list) or index >= len(value):
                    raise BadAction(f"{path}: no item {index} there")
                value = value[index]
            else:
                if not isinstance(value, dict) or step not in value:
                    raise BadAction(f"{path}: no key {step!r} there")
                value = value[step]
        if isinstance(value, bool) or not isinstance(value, (str, int)):
            raise BadAction(f"{path} is not a text or a whole number")
        return str(value)
    if after is not None or before is not None:
        if not all(isinstance(m, str) and 1 <= len(m) <= 200 for m in (after, before)):
            raise BadAction('"after" and "before" are each 1 to 200 characters')
        assert isinstance(after, str)
        assert isinstance(before, str)
        start = body.find(after)
        end = body.find(before, start + len(after)) if start >= 0 else -1
        if start < 0 or end < 0:
            raise BadAction("the markers were not found in the answer")
        return body[start + len(after) : end]
    text = body.strip()
    with contextlib.suppress(ValueError):
        parsed = json.loads(text)
        if isinstance(parsed, str):
            return parsed
    return text


def _origin(url: str) -> tuple[str, str, int | None]:
    """(scheme, host, port) of an address, the port filled in for http and https. Raises
    ValueError for an address that cannot be read."""
    parts = urllib.parse.urlsplit(url)
    scheme = parts.scheme.lower()
    port = parts.port or {"http": 80, "https": 443}.get(scheme)
    return scheme, (parts.hostname or "").lower(), port


#: 13 record 9: what a root cause may be, and why it may be unproven.
ROOT_CAUSE_CATEGORIES = frozenset(
    {"selector_drift", "timing", "external_render", "classification", "env", "config",
     "platform_drift", "logic", "validation", "delivery", "unknown"}
)  # fmt: skip
UNPROVEN_BECAUSE = frozenset(
    {"no_dom_snapshot", "no_network_detail", "not_reproducible", "external", "no_time"}
)


class Toolbox:
    def __init__(
        self,
        files: Files,
        key: str,
        net: Net,
        verify: Callable[[list[str]], str | None],
        *,
        browser: Browser | None = None,
        transport: httpx.BaseTransport | None = None,
        login: dict[str, str] | None = None,
        ask_method: bool = False,
        known_numbers: Sequence[str] = (),
        asker: Asker | None = None,
        deadline: float | None = None,
        sleep: Callable[[float], None] = time.sleep,
        clock: Callable[[], float] = time.monotonic,
        real: bool = False,
        link: str | None = None,
        new_courier: bool = False,
        requester_numbers: Sequence[str] = (),
        proven: Callable[[], bool] | None = None,
        probe: str | None = None,
        on_data: Callable[[str, str, str], None] | None = None,
        advice: Callable[[], list[str]] | None = None,
        public: Sequence[str] = (),
        recorder: Recorder | None = None,
        synthesis: bool = False,
        querier: Callable[[str, dict[str, Any]], dict[str, Any]] | None = None,
        task_mode: bool = False,
    ) -> None:
        self._files, self._key, self._net, self._verify = files, key, net, verify
        #: DAF Phase 14: the work is a general task, not a courier.
        self._task_mode = task_mode
        #: DAF Phase 6 (M13): the recording driver of this run (every browser action is
        #: recorded before and after it is done), and whether this is a script-writer's session
        #: without live access (§5.1: no browser, no network, no person).
        self.recorder = recorder
        self._synthesis = synthesis
        #: DAF Phase 10 (03 §9.2): the read-only query capability of a repair, and the root
        #: cause the agent gave when it finished (13 record 9).
        self._querier = querier
        self.root_cause: dict[str, str] | None = None
        self._requests_seen = 0
        #: The step's browser action was reported as failed by the browser (it may or may not
        #: have reached the courier), and the file it downloaded.
        self._browser_failed = False
        self._not_clicked = False
        self._downloaded: dict[str, Any] | None = None
        #: The task's own public text (the key, the adapter's paths, the courier's name, hosts,
        #: domain and tracking address), lowercase: a piece of a secret found in it is not
        #: hidden piece by piece (2026-12-10: the password "Portal-..." turned the key
        #: "demoportal" into "demo{{login.password}}" everywhere, and the agent rightly refused
        #: to write a file under a path holding the password). Whole values are always hidden.
        self._public = "\n".join([key, f"workers/adapters/{key}", f"test_{key}_adapter.py", *public]).lower()
        #: What the checks that are not required found when the work last passed (2026-12-09),
        #: shown with "passed"; never a reason to refuse.
        self._advice = advice or (lambda: [])
        #: The last failed check's signature and how often in a row it came (``_checked``), and
        #: the word the build stalled with (``stalled_kind``), once it came too often.
        self._same_failure: tuple[str, int] = ("", 0)
        self.stalled: str | None = None
        #: 2026-12-09: told (number, answer, content type) when an answer of the courier's own
        #: hosts names a requester's number, so its scans can reach the user at once (an early
        #: first result). Never what the model reads; failures there never reach the agent.
        self._on_data = on_data
        #: A new courier's invented number of the users' numbers' shape (2026-12-09): the agent
        #: looks it up to see the courier's "not found" answer; whether it was sent yet.
        self._probe = probe.strip() if isinstance(probe, str) and probe.strip() else None
        self._probed = False
        #: Phase 10 (B1): the requester's own numbers, and whether a trial already proved the
        #: site with one of them. An answer of the courier that held one of these numbers' data
        #: without anyone's login (``data_seen_at``) shows a login is not needed: the values the
        #: site itself sends for every visitor (a fixed key, a shared e-mail) are part of its
        #: public request, not an account.
        self._requester_numbers = [str(n).strip() for n in requester_numbers if len(str(n).strip()) >= 4]
        self._proven = proven or (lambda: False)
        self.data_seen_at: str | None = None
        #: Phase 7.1: a new courier (not a repair) may be found to have no online tracking, and
        #: only after a page of its own approved site answered (``_site_pages``).
        self._new_courier = new_courier
        self._site_pages = 0
        #: Set when the agent reports that the courier has no online tracking.
        self.no_tracking: str | None = None
        #: A real courier (the owner's choice, 2026-12-06: the repository stays public until
        #: the project is approved): the details of people its answers show are invented
        #: (``hide_personal``) before the work may be finished.
        self._real = real
        self._personal: dict[str, str] = {}
        self._declared = False
        #: The task's own consignment numbers (trial numbers, the samples' numbers): removed
        #: from every fixture even when the model does not name the one it used (bug fixes 9).
        self._known_numbers = [str(n).strip()[:60] for n in known_numbers if str(n).strip()]
        files.leaks.add_numbers(self._known_numbers)
        #: A new courier: finish must say whether the adapter uses an API or the website.
        self._ask_method = ask_method
        #: "api", "scrape" or "browser", as the agent said when its work was accepted, and
        #: whether the courier answers without a login (Phase 6; the trial checks the claim).
        self.method: str | None = None
        self.credential: str | None = None
        self.credential_kinds: list[str] = []
        #: The credential mode the agent's pending ``finish`` claims, while its checks run (the
        #: trial compares it with what it proves); None otherwise.
        self.claimed_credential: str | None = None
        #: The agent stopped: the courier needs a login nobody stored (the kinds it asks for),
        #: or a host outside its domain (Phase 6).
        self.needs_login: list[str] | None = None
        self.needs_host: str | None = None
        #: The user's whole link (or an admin's address with its hidden query): filled into
        #: ``{{link.full}}`` as a whole address only, hidden like a login (Phase 6).
        self._link = link.strip() if isinstance(link, str) and link.strip() else None
        self._docs_read: set[str] = set()
        self._browser = browser
        #: The courier's login, filled into placeholders. Never part of what the model reads.
        self._login = {str(k): str(v) for k, v in (login or {}).items() if isinstance(v, (str, int))}
        #: What people answered (``ask_person``), by name: filled into ``{{answer.<name>}}``.
        #: Never part of what the model reads. Every answer ever given stays hidden, also one a
        #: later answer of the same name replaced.
        self._answers: dict[str, str] = {}
        self._answered: list[tuple[str, str]] = []
        #: Asking a person: the Engine, when to give up for the task, and the waiting.
        self._asker, self._deadline, self._sleep, self._clock = asker, deadline, sleep, clock
        self._asked = 0
        #: The trial's questions so far (``MAX_TRIAL_QUESTIONS``), and why the last challenge
        #: of the trial reached nobody (``why_not_asked``).
        self._trial_asked = 0
        self._not_asked = "nobody can be asked here"
        #: Failed checks in a row whose trial challenge reached no person (``UNASKED_LIMIT``).
        self._unasked_times = 0
        #: Set by the service after a trial passed: shown with the passing checks (2026-12-10).
        self.after_pass: str | None = None
        #: finish {"keep_passed": true}: hand in the version whose trial passed (the service
        #: restores it before its checks).
        self.keep_passed = False
        #: Values the courier gave that the agent captured (``capture``): name -> (value, the
        #: host whose answer held it). Filled into ``{{captured.<name>}}``, hidden like a login,
        #: never part of anything committed (M2).
        self._captured: dict[str, tuple[str, str]] = {}
        #: Untrusted text this step may still show (``_MAX_STEP_UNTRUSTED``).
        self._step_left = _MAX_STEP_UNTRUSTED
        self._rebuild()
        # The browser's gate asks the net whether what a page sends carries a secret.
        if net.carries_secret is None:
            net.carries_secret = self.carries_secret
        #: The tests' stand-in for the network, if any (read_doc makes its own client).
        self._transport = transport
        # Connections go only to the address the net checked when connecting (DNS rebinding).
        self._http = httpx.Client(
            timeout=30.0,
            follow_redirects=False,
            transport=transport or checked_transport(net),
            trust_env=False,
        )
        self._last_http: tuple[str, str, str] | None = None  # content type, body, address
        #: Answers of the page's own requests already added to the list of real data.
        self._seen_requests: set[int] = set()
        #: Answers the list of requests showed already (number, method, address, length).
        self._listed_requests: set[tuple[int, str, str, int]] = set()
        #: Numbers the agent sent to the courier (``_sent``): real or not, nothing committed
        #: may hold them, and the last one is what a page kept without a number is about.
        self._sent: list[str] = []
        #: Runs that look like numbers in the courier's answers shown so far (``_note_shown``).
        self._shown_tokens: set[str] = set()
        #: Invented fixtures the agent wrote (``write_fixture``): file name -> path. They are
        #: part of the work; nothing else of a fixture is.
        self.fixtures: dict[str, str] = {}
        #: Each invented fixture's kept page (file name -> page name), and the invented number
        #: it is about.
        self.imitates: dict[str, str] = {}
        self.invented_numbers: dict[str, str] = {}
        #: Real pages kept on this machine, by name: never committed.
        self.local: dict[str, LocalPage] = {}
        self.summary = ""
        #: Consignment numbers the agent used for its fixtures: tried again in the trial run.
        self.numbers: list[str] = []
        #: Set when the agent reports that the courier refuses the stored login.
        self.login_refused: str | None = None
        #: Whether a request was sent with the stored login filled in.
        self._login_sent = False
        #: What the checks said the last time they ran (run_checks, or a finish they refused);
        #: None before they ran. ``"passed"`` when they passed (2026-12-09).
        self.last_check: str | None = None

    def close(self) -> None:
        self._http.close()
        if self._browser is not None:
            self._browser.close()

    # ------------------------------------------------------------------ dispatch

    def run(self, action: Action) -> tuple[str, bool]:
        """Does one action. Returns what the model reads next, and whether the work is done."""
        handler = getattr(self, f"_do_{action.name}", None)
        if handler is None:
            raise BadAction(f'there is no action "{action.name}"')
        self._step_left = _MAX_STEP_UNTRUSTED
        self._browser_failed, self._not_clicked, self._downloaded = False, False, None
        if self._synthesis and action.name not in SYNTHESIS_ACTIONS:
            return (
                "Refused: this session writes the script from the recording only; it has no "
                "browser, network or person (the courier is reached again only by the replay "
                "and the supervised runs)",
                False,
            )
        seq: int | None = None
        if self.recorder is not None and action.name in DRIVER_ACTIONS:
            try:
                seq = self._record_intent(action)
            except RecordingRefused as error:
                return self.hide(f"Refused: {error}"), False
        try:
            result = handler(action)
        except (NetRefused, BrowserUnavailable) as error:
            self._record_effect(seq, "refused")
            return self.hide(f"Refused: {error}"), False
        except BadAction as error:
            self._record_effect(seq, "error")
            raise BadAction(self.hide(str(error))) from None
        except Exception:
            self._record_effect(seq, "error")
            raise
        failed = self._browser_failed or result.startswith("The browser reports")
        # What the browser reports as failed may have reached the courier all the same, unless
        # it clicked nothing.
        self._record_effect(seq, "error" if failed else "ok", not_done=not failed or self._not_clicked)
        if action.name == "finish":
            return self.hide(result), result == ""
        if action.name == "login_refused" and self.login_refused is not None:
            return "", True
        if action.name in ("needs_login", "needs_host") and result == "":
            return "", True
        if action.name == "no_online_tracking" and self.no_tracking is not None:
            return "", True
        return self.hide(result), False

    # ------------------------------------------------------------------ the recording

    @property
    def people_asked(self) -> bool:
        """Whether a person was asked anything in this task (by the agent or its trials)."""
        return self._asked > 0 or self._trial_asked > 0

    def deny_values(self) -> list[str]:
        """What a recording must never hold: the login, every answer, captured values, the
        task's numbers and the invented one."""
        values = [*self._login.values(), *(v for _, v in self._answered), *self._answers.values(),
                  *(v for v, _ in self._captured.values()), *self._known_numbers, *self._personal,
                  *self.numbers, *self._sent]  # fmt: skip
        if self._probe:
            values.append(self._probe)
        if self._link:
            values.append(self._link)
        return [v for v in values if isinstance(v, str) and len(v) >= 4]

    def _record_intent(self, action: Action) -> int:
        recorder = self.recorder
        assert recorder is not None
        recorder.deny = self.deny_values()
        # Numbers the task gave, found or sent: typed by reference (param:tracking_number).
        recorder.numbers = [*self._known_numbers, *([self._probe] if self._probe else []), *self.numbers,
                            *self._sent]  # fmt: skip
        recorder.answer_instance = len(self._answered)
        args = action.args
        why = args.get("why")
        expect = args.get("expect")
        if isinstance(expect, str):
            expect = [expect]
        by_selector = ("click", "type", "select", "wait_for", "download")
        target = args.get("selector") if action.name in by_selector else None
        if action.name in ("open_page", "http") and isinstance(args.get("url"), str):
            # The address as written (placeholders, never what they stand for), values masked.
            target = url_template(args["url"])
        typed = args.get("text", "") if action.name == "type" else None
        if self._browser is not None and self._browser_open():
            self._requests_seen = len(self._browser.page_requests())
        submits = None
        if action.name in ("http", "open_page"):
            found = re.search(r"\{\{answer\.([A-Za-z0-9_]{1,40})\}\}", json.dumps(args))
            submits = found.group(1) if found else None
        return recorder.intent(
            action.name,
            why=why if isinstance(why, str) else "",
            expect=[str(e) for e in expect] if isinstance(expect, list) else (),
            target=target if isinstance(target, str) else None,
            typed=typed if isinstance(typed, str) else None,
            irreversible=args.get("irreversible") is True,
            submits_answer=submits,
        )

    def stopped_short(self) -> bool:
        """The agent stopped for a login, a host, no online tracking or a refused login."""
        return any(
            v is not None for v in (self.needs_login, self.needs_host, self.no_tracking, self.login_refused)
        )

    def _browser_open(self) -> bool:
        try:
            self._browser.address() if self._browser is not None else None
        except NetRefused:
            return False
        return self._browser is not None

    def _record_effect(self, seq: int | None, outcome: str, *, not_done: bool = True) -> None:
        recorder = self.recorder
        if recorder is None or seq is None:
            return
        html = url = None
        requests: list[tuple[str, str, int | None]] = []
        if self._browser is not None and self._browser_open():
            try:
                html, url = self._browser.content(), self._browser.address()
                seen = self._browser.page_requests()
                requests = [(r.method, r.url, r.status) for r in seen[self._requests_seen :]]
                self._requests_seen = len(seen)
            except Exception:  # a page that cannot be read now is recorded without one
                html = url = None
        with contextlib.suppress(RecordingRefused):
            recorder.effect(
                seq, outcome=outcome, html=html, url=url, requests=requests, not_done=not_done,
                download=self._downloaded,
            )  # fmt: skip

    def _do_procedure(self, action: Action) -> str:
        if self.recorder is None:
            return "Nothing is recorded in this task."
        try:
            self.recorder.write_procedure(action.text("section", limit=60), action.text("text", limit=4000))
        except RecordingRefused as error:
            raise BadAction(str(error)) from None
        return "Added to the procedure."

    def _do_note(self, action: Action) -> str:
        if self.recorder is None:
            return "Nothing is recorded in this task."
        try:
            self.recorder.note(action.text("text", limit=500))
        except RecordingRefused as error:
            raise BadAction(str(error)) from None
        return "Noted."

    # ------------------------------------------------------------------ the login

    @property
    def probed(self) -> bool | None:
        """Whether the invented number (``probe``) was sent to the courier yet; None without one."""
        return None if self._probe is None else self._probed

    @property
    def login_fields(self) -> list[str]:
        return sorted(self._login)

    def _who(self) -> set[str]:
        """Placeholders of fields that say who signs in, judged by name and by the stored value
        itself (its encoded forms would not look like one)."""
        return {
            placeholder
            for name, stored in self._login.items()
            if _IDENTIFIER.fullmatch(placeholder := f"{{{{login.{name}}}}}")
            and _IDENTIFIER_VALUE.fullmatch(stored)
        }

    def _secret_values(self) -> list[tuple[str, str]]:
        """Each value to hide, with the placeholder shown instead. Who signs in also as its
        beginning up to each place the browser cuts what it shows (``_SHOWN_CUTS``)."""
        found = [(f"{{{{login.{name}}}}}", value) for name, value in self._login.items()]
        who = self._who()
        found += [
            (shown, value[:cut]) for shown, value in list(found) if shown in who for cut in _SHOWN_CUTS
            if len(value) > cut
        ]  # fmt: skip
        # Two fields joined as an Authorization: Basic header joins them, in base64 (M5).
        for first, one in self._login.items():
            for second, other in self._login.items():
                if first == second or not one or not other:
                    continue
                raw = f"{one}:{other}".encode()
                shown = f"{{{{login.{first}}}}}:{{{{login.{second}}}}}"
                for coded in {base64.b64encode(raw).decode(), base64.urlsafe_b64encode(raw).decode()}:
                    found += [(shown, coded), (shown, coded.rstrip("="))]
        if self._link is not None:
            found.append((LINK_PLACEHOLDER, self._link))
            rest = self._link_rest()
            if rest is not None:
                found.append((LINK_PLACEHOLDER, rest))
        return found + list(self._answered)

    def _link_rest(self) -> str | None:
        """The part of the link after its path (query and fragment), when long enough to tell
        apart: that is where a key sits."""
        if self._link is None:
            return None
        cut = min((i for i in (self._link.find("?"), self._link.find("#")) if i >= 0), default=-1)
        rest = self._link[cut + 1 :] if cut >= 0 else ""
        return rest if len(rest) >= 8 else None

    def _link_host(self) -> str | None:
        if self._link is None:
            return None
        try:
            return (urllib.parse.urlsplit(self._link).hostname or "").lower() or None
        except ValueError:
            return None

    def _hidden_values(self) -> list[tuple[str, str]]:
        """``_secret_values`` and the captured values: all are hidden. Captured values are no
        secret of the user's (``carries_secret`` leaves them out): the page gate must not
        learn a host a secret may go to because the courier's own page sends its key there."""
        return self._secret_values() + [
            (f"{{{{captured.{name}}}}}", value) for name, (value, _) in self._captured.items()
        ]

    def _rebuild(self) -> None:
        """Makes the finders of ``hide`` for the values known now, and tells the workspace's
        list of real data (``leaks``) about them."""
        self._hidden = self._variants()
        # Made once here, not at every request the page gate asks about: a login of several
        # fields has a Basic pair for each two of them (Phase 5).
        self._secret_forms = {
            form.lower() for _, value in self._secret_values() if len(value) >= 4 for form in encodings(value)
        }
        self._pieces: dict[str, str] = {}
        who = self._who()
        self._files.leaks.add_values((value, shown in who) for shown, value in self._hidden_values())
        for value, shown in self._hidden:
            if shown in who or shown == LINK_PLACEHOLDER:
                # The link (Phase 6) is hidden whole and by its query, never piece by piece:
                # its pieces are "https:" and the courier's own host.
                # Who signs in (an email, a user name) is hidden whole, but not piece by piece:
                # its pieces are ordinary words. "secure" of ops@demo-secure.example turned the
                # tracking address /secure/track into /{{login.email}}/track, and a login at
                # the courier's own domain would hide the courier's name (2026-12-07).
                continue
            for start in range(len(value) - _PIECE + 1):
                piece = value[start : start + _PIECE].lower()
                if piece not in self._public:
                    self._pieces.setdefault(piece, shown)

    def _variants(self) -> list[tuple[str, str]]:
        """Each login value as it may appear in an answer, longest first, with its placeholder.

        ``hide`` finds them all, overlapping ones too, before it replaces anything, so neither
        a value nor a placeholder can take characters the other needs (bug fixes 4b: a
        placeholder matched first kept the value "}abc" in "{{login.pw}}abc"). A value shorter
        than ``_MIN_HIDDEN`` is found only as a whole word, and a number of that size not as
        part of a version such as HTTP/1.1. Longer values are found in any case."""
        found: dict[str, str] = {}
        short: dict[str, str] = {}
        for shown, value in self._hidden_values():
            if not value:
                continue
            for form in encodings(value):
                (short if len(value) < _MIN_HIDDEN else found).setdefault(form, shown)
        self._shown = {form.lower(): shown for form, shown in short.items()}
        self._shown |= {form.lower(): shown for form, shown in found.items()}
        parts: list[str] = []
        for form in sorted({**short, **found}, key=len, reverse=True):
            if form in found:
                parts.append(f"(?i:{re.escape(form)})")
            elif form.isdigit():
                parts.append(rf"{_WORD_START}(?<!\d\.){re.escape(form)}(?!\w)(?!\.\d)")
            else:
                parts.append(rf"{_WORD_START}{re.escape(form)}(?!\w)")
        # One pattern per field, for the rare match str.lower() does not find (_placeholder_of).
        self._fields = [
            (re.compile("|".join(f"(?i:{re.escape(form)})" for form in forms)), shown)
            for shown, forms in _by_placeholder({**short, **found}).items()
        ]
        # Looked for at every position: overlapping values are all found.
        self._finder = re.compile("(?=(" + "|".join(parts) + "))") if parts else None
        long = sorted(found, key=len, reverse=True)
        self._long = re.compile("|".join(f"(?i:{re.escape(form)})" for form in long)) if long else None
        names = [f"{{{{login.{name}}}}}" for name in self._login]
        names += [f"{{{{answer.{name}}}}}" for name in self._answers]
        names += [f"{{{{captured.{name}}}}}" for name in self._captured]
        names.sort(key=len, reverse=True)
        self._placeholders = re.compile("|".join(map(re.escape, names))) if names else None
        return sorted(found.items(), key=lambda item: -len(item[0]))

    def hide(self, text: str) -> str:
        """``text`` with every login value replaced by its placeholder, and every piece of one
        (``_PIECE`` characters or more) that a shortened line left over.

        A match that lies wholly inside a placeholder of a real field is left alone (a field
        named like a value); any other match is hidden, also where it overlaps a placeholder."""
        if self._finder is None:
            return text
        span = [0] * len(text)
        if self._placeholders is not None:
            for number, own in enumerate(self._placeholders.finditer(text), 1):
                span[own.start() : own.end()] = [number] * (own.end() - own.start())
        covered: list[str | None] = [None] * len(text)

        def cover(start: int, end: int, shown: str) -> None:
            if span[start] and span[start] == span[end - 1]:
                return
            for at in range(start, end):
                covered[at] = covered[at] or shown

        known: dict[str, str] = {}
        for match in self._finder.finditer(text):
            matched = match.group(1)
            if matched not in known:
                known[matched] = self._placeholder_of(matched)
            cover(match.start(1), match.end(1), known[matched])
        for start in range(len(text) - _PIECE + 1):
            piece = self._pieces.get(text[start : start + _PIECE].lower())
            if piece is not None:
                cover(start, start + _PIECE, piece)
        if not any(covered):
            return text
        out: list[str] = []
        at = 0
        while at < len(text):
            mark = covered[at]
            if mark is None:
                out.append(text[at])
                at += 1
                continue
            out.append(mark)
            while at < len(text) and covered[at] is not None:
                at += 1
        return "".join(out)

    def holds_login(self, text: str) -> bool:
        """Whether ``text`` holds a login value of ``_MIN_HIDDEN`` characters or more, or a
        piece of one. For answers that are not text (bug fixes 6a): a shorter value, matched
        as a word, is found by chance in most images."""
        if self._long is not None and self._long.search(text):
            return True
        lowered = text.lower()
        return any(
            lowered[start : start + _PIECE] in self._pieces for start in range(len(lowered) - _PIECE + 1)
        )

    def _placeholder_of(self, matched: str) -> str:
        """The placeholder of what the finder matched. The matcher ignores case differently
        from str.lower() (the long s, U+017F, matches "s"): those are looked for one by one (bug fixes 4b)."""
        shown = self._shown.get(matched.lower())
        if shown is not None:
            return shown
        for field, placeholder in self._fields:
            if field.fullmatch(matched):
                return placeholder
        return next(iter(self._shown.values()))

    def _untrusted(
        self,
        title: str,
        text: str,
        *,
        seen: str | None = None,
        data: str | None = None,
        machinery: Sequence[str] = (),
    ) -> str:
        """``untrusted`` of the hidden text: hidden first, as the markers' brackets are
        replaced inside the block, which could change a value next to them (bug fixes 4b).
        ``seen``: the content type of a courier's answer shown in it, which the list of real
        data then holds (``leaks``), kept or not: ``data`` of it when given (a page's text,
        not its fields' names and ids, which the adapter must name), and the long ones of
        ``machinery``, its hidden fields' values."""
        hidden = self.hide(text)
        if seen is not None:
            self._note_shown(hidden)
            self._files.leaks.add_seen_page(
                hidden if data is None else self.hide(data), seen, [self.hide(value) for value in machinery]
            )
        # One step shows at most so much of what strangers wrote (M5): the rest is read with an
        # offset or ``find``, so a huge page cannot fill the model's context with its text.
        if len(hidden) > self._step_left:
            hidden = hidden[: max(self._step_left, 0)] + _CUT
        self._step_left -= len(hidden)
        return untrusted(self.hide(title), hidden)

    def _page_shown(self, title: str, described: str) -> str:
        """What the browser described, shown: its page's data (``page_data``, a node per
        line) is the real data of it, with its hidden fields' long values."""
        if described.startswith("The browser reports"):
            self._browser_failed = True
            self._not_clicked = described.startswith(NOT_CLICKED)
        data = getattr(self._browser, "page_text", None)
        if not isinstance(data, str):
            return self._untrusted(title, described, seen="text/plain")
        values = getattr(self._browser, "page_hidden", None)
        machinery = [value for value in values if isinstance(value, str)] if isinstance(values, list) else []
        if not self._login_sent:
            # What the page shows after the agent typed a requester's number (Phase 10, B1).
            with contextlib.suppress(Exception):
                address = str(self._browser.address()) if self._browser is not None else ""
                self._note_data(data, address, sent=address)
        return self._untrusted(title, described, seen=PAGE_LINES, data=data, machinery=machinery)

    def _note_data(self, text: str, url: str, *, sent: str = "") -> None:
        """Remembers where the courier answered with a requester's parcel data without anyone's
        login (Phase 10, B1): an answer that names one of the requester's numbers (or a request
        that sent it) and holds at least two dates."""
        if self.data_seen_at is not None or not self._requester_numbers or self._login_sent:
            return
        folded = text[:400_000].casefold()
        asked = sent.casefold()
        if not any(n.casefold() in folded or n.casefold() in asked for n in self._requester_numbers):
            return
        if len(_DATE_LIKE.findall(text[:400_000])) < 2:
            return
        with contextlib.suppress(ValueError):
            self.data_seen_at = (urllib.parse.urlsplit(url).hostname or "")[:253] or None

    def _note_early(self, text: str, url: str, content_type: str, *, sent: str = "") -> None:
        """Hands an answer that names a requester's number to ``on_data`` (an early first
        result, 2026-12-09). Only an answer of a host the fence lets the agent reach (the
        courier's own domain or a host an admin approved: never a search page or a stranger's
        host), never one sent with anyone's login."""
        if self._on_data is None or not self._requester_numbers or self._login_sent:
            return
        try:
            if not self._net.allowed(url):
                return
        except ValueError:
            return
        head = text[:600_000]
        folded, asked = head.casefold(), sent.casefold()
        for number in self._requester_numbers:
            if number.casefold() in folded or number.casefold() in asked:
                # The user's early result never stops the agent's work.
                with contextlib.suppress(Exception):
                    self._on_data(number, head, content_type)
                return

    def _note_shown(self, text: str) -> None:
        """Remembers the runs a courier's answer held that look like numbers: one the agent
        sends after it was shown one is the courier's constant (an id, a date), not a
        consignment number it looks up."""
        for token in _SENT_TOKEN.findall(text):
            if len(self._shown_tokens) >= _MAX_SHOWN_TOKENS:
                return
            if sum(char.isdigit() for char in token) >= _MIN_SENT_DIGITS:
                self._shown_tokens.add(token.casefold())

    def _note_sent(self, *, url: str | None = None, fields: Any = None, typed: str | None = None) -> None:
        """Remembers what may be a consignment number in what the agent sends to the courier
        (before the login is filled in): a number it looked up is real data whether or not it
        keeps the answer, and the courier's answer echoes it. Only what it types, the values of
        fields, parameters and address parts named like a number's (``_names_a_number``), and
        an address's last part: the rest of a request (an api-version, a company id) is the
        courier's, written in the adapter. All of them whether or not the courier showed them
        before (a child or return AWB the result listed is looked up next), except the last
        part, which is only a guess: not what the courier's answers showed (``_note_shown``)."""
        texts: list[str] = []
        self._note_probe(url, typed, fields)
        if typed:
            self._remember_sent(typed, guess=False)
        if url:
            with contextlib.suppress(ValueError):
                parts = urllib.parse.urlsplit(url[:2000])
                segments = [urllib.parse.unquote(part) for part in parts.path.split("/") if part]
                for at, segment in enumerate(segments):
                    if at and _names_a_number(segments[at - 1]):
                        texts.append(segment)
                    elif at == len(segments) - 1:
                        self._remember_sent(segment, guess=True)
                for query in (parts.query, parts.fragment):
                    pairs = urllib.parse.parse_qsl(query, keep_blank_values=False)
                    texts += [value for name, value in pairs if _names_a_number(name)]
        pending: list[tuple[Any, bool]] = [(fields, False)]
        while pending:
            value, named = pending.pop()
            if isinstance(value, dict):
                pending += [(item, named or _names_a_number(str(key))) for key, item in value.items()]
            elif isinstance(value, list):
                pending += [(item, named) for item in value]
            elif isinstance(value, str) and not named and "=" in value:
                pending.append((dict(urllib.parse.parse_qsl(value[:2000])), False))
            elif named and isinstance(value, (str, int)) and not isinstance(value, bool):
                texts.append(str(value)[:2000])
        for text in texts:
            self._remember_sent(text, guess=False)

    def _note_probe(self, *parts: Any) -> None:
        """Notes whether what the agent sends carries the invented number (``probe``)."""
        if self._probe is None or self._probed:
            return
        sent = " ".join(part if isinstance(part, str) else repr(part) for part in parts if part)[:400_000]
        self._probed = self._probe.casefold() in urllib.parse.unquote_plus(sent).casefold()

    def _remember_sent(self, text: str, *, guess: bool) -> None:
        """``guess``: an address's last part, named by nothing; not a run the courier's answers
        showed before (an id, a date of the courier's in a path)."""
        for token in _SENT_TOKEN.findall(text):
            if sum(char.isdigit() for char in token) < _MIN_SENT_DIGITS or len(self._sent) >= _MAX_SENT:
                continue
            if token in self._sent:
                self._sent.remove(token)
            elif guess and token.casefold() in self._shown_tokens:
                continue
            self._sent.append(token)
            self._files.leaks.add_numbers([token])

    def fill(self, text: str) -> str:
        """``text`` with each login and answer placeholder replaced (for the trial run). A
        captured value is never filled there: the adapter fetches its own key on every lookup,
        and one that merely wrote ``{{captured.k}}`` must not pass the trial with the agent's."""
        return self._fill_report(text, captured=False)[0]

    def _fill(self, text: str) -> str:
        """``text`` with each placeholder replaced by its value."""
        return self._fill_report(text)[0]

    def _fill_report(
        self, text: str, *, captured: bool = True, escape: Callable[[str], str] | None = None
    ) -> tuple[str, set[str], set[str]]:
        """``text`` with each placeholder replaced (``escape``d, for an address or XML), the
        kinds filled in (login, answer, captured) and the hosts the captured ones came from.
        A login or answer goes only to the hosts secrets may go to (Phase 4); a captured value
        only back to its own host (M2): see ``_check_reach``."""
        kinds: set[str] = set()
        origins: set[str] = set()

        def value(match: re.Match[str]) -> str:
            if match.group(1) == "captured" and not captured:
                return match.group(0)
            if match.group(1) == "link":
                # Only ever a whole address (``_fill_url``): anywhere else it stays as written.
                return match.group(0)
            kinds.add(match.group(1))
            if match.group(1) == "captured" and match.group(2) in self._captured:
                origins.add(self._captured[match.group(2)][1])
            filled = self._replace_placeholder(match)
            return escape(filled) if escape is not None else filled

        return _PLACEHOLDER.sub(value, text), kinds, origins

    def _fill_any_report(self, value: Any) -> tuple[Any, set[str], set[str]]:
        if isinstance(value, str):
            return self._fill_report(value)
        kinds: set[str] = set()
        origins: set[str] = set()
        if isinstance(value, dict):
            filled: dict[str, Any] = {}
            for key, item in value.items():
                filled[str(key)], more, came = self._fill_any_report(item)
                kinds |= more
                origins |= came
            return filled, kinds, origins
        if isinstance(value, list):
            items = []
            for item in value:
                done, more, came = self._fill_any_report(item)
                items.append(done)
                kinds |= more
                origins |= came
            return items, kinds, origins
        return value, kinds, origins

    def _fill_url(self, url: str) -> tuple[str, set[str], set[str]]:
        """An address with its placeholders filled, each percent-encoded where it stands: a
        value holding "&", "#" or a space stays one value of its part. None in the host."""
        if url.strip() == LINK_PLACEHOLDER:
            if self._link is None:
                raise BadAction("there is no link: the user gave none for this courier")
            # Treated as a secret: it goes only where a login may (Phase 6).
            return self._link, {"link"}, set()
        if LINK_PLACEHOLDER in url:
            raise BadAction(f"{LINK_PLACEHOLDER} stands only as a whole address")
        try:
            parts = urllib.parse.urlsplit(url)
        except ValueError:
            raise BadAction("the address cannot be read") from None
        if _PLACEHOLDER.search(parts.scheme + parts.netloc):
            raise BadAction("a placeholder may stand in an address's path or query, not in its host")
        kinds: set[str] = set()
        origins: set[str] = set()
        filled = []
        for part in (parts.path, parts.query, parts.fragment):
            text, more, came = self._fill_report(part, escape=lambda v: urllib.parse.quote(v, safe=""))
            filled.append(text)
            kinds |= more
            origins |= came
        rebuilt = urllib.parse.urlunsplit((parts.scheme, parts.netloc, *filled))
        return rebuilt, kinds, origins

    def _check_reach(self, url: str, kinds: set[str], origins: set[str]) -> None:
        """Raises ``NetRefused`` unless what was filled in may go to ``url``: a login or answer
        only to the hosts secrets may go to, a captured value only back to its own host or
        those (M2)."""
        if kinds & {"login", "answer", "link"} and not self._net.allowed(url, secret=True):
            raise NetRefused(self._secret_refusal())
        for origin in sorted(origins):
            if not self._net.allowed_for_captured(url, origin):
                hosts = ", ".join(sorted({origin, *self._net.secret_hosts}))
                raise NetRefused(f"a captured value goes only back to {origin} (or {hosts})")

    def _captured_in(self, text: str) -> set[str]:
        """The hosts whose captured values ``text`` holds, as written or percent-encoded (a
        redirect's address may echo one)."""
        folded = text.casefold()
        return {
            origin
            for value, origin in self._captured.values()
            if value.casefold() in folded or urllib.parse.quote(value, safe="").casefold() in folded
        }

    def carries_secret(self, text: str) -> bool:
        """Whether ``text`` holds a login or answer value, in any of the encodings a page or a
        request may write it in (the browser's gate asks this of what a page sends), base64
        included (``Authorization: Basic`` of "user:password"). Values under four characters
        are too short to tell apart from ordinary text and are left to the placeholders."""
        forms = self._secret_forms
        if not forms or not text:
            return False
        text = text[:_MAX_SECRET_SCAN]
        texts = [text.lower()]
        # Base64 runs, read back (at most a few hundred, of a bounded text).
        for run in _BASE64_RUN.findall(text)[:_MAX_BASE64_RUNS]:
            padded = run + "=" * (-len(run) % 4)
            with contextlib.suppress(binascii.Error, ValueError):
                texts.append(base64.b64decode(padded, altchars=b"-_" if "-" in run or "_" in run else None)
                             .decode("utf-8", "ignore").lower())  # fmt: skip
        return any(form in candidate for candidate in texts for form in forms)

    def _replace_placeholder(self, match: re.Match[str]) -> str:
        kind, name = match.group(1), match.group(2)
        if kind == "captured":
            if name not in self._captured:
                known = ", ".join(sorted(self._captured)) or "none yet: use capture first"
                raise BadAction(f"there is no captured value {name!r} (captured: {known})")
            return self._captured[name][0]
        if kind == "answer":
            if name not in self._answers:
                known = ", ".join(sorted(self._answers)) or "none yet: ask_person first"
                raise BadAction(f"there is no answer {name!r} (answers: {known})")
            return self._answers[name]
        if name not in self._login:
            known = ", ".join(self.login_fields) or "none: no login is stored for this courier"
            raise BadAction(f"there is no login field {name!r} (fields: {known})")
        self._login_sent = True
        return self._login[name]

    # ------------------------------------------------------------------ browser

    def _need_browser(self) -> Browser:
        if self._browser is None:
            raise BrowserUnavailable("this task runs without a browser; use the http action")
        return self._browser

    def _do_open_page(self, action: Action) -> str:
        url = action.text("url")
        self._note_sent(url=url)
        browser = self._need_browser()
        filled, kinds, origins = self._fill_url(url)
        # A login or answer in the address: only where secrets may go (Phase 4, H1); a
        # captured value only back to its own host (M2).
        self._check_reach(filled, kinds, origins)
        described = browser.open(filled)
        if not described.startswith("The browser reports"):
            # A page of an approved host opened: the agent has looked at the courier's site.
            self._site_pages += 1
        return self._page_shown("the page", described)

    def _secret_refusal(self) -> str:
        hosts = ", ".join(sorted(self._net.secret_hosts)) or "none"
        return (
            f"secrets go only to {hosts}; this host is in the domain but never received them from "
            "the courier's own page"
        )

    def _do_click(self, action: Action) -> str:
        return self._page_shown(
            "the page after the click", self._need_browser().click(action.text("selector", limit=300))
        )

    def _do_type(self, action: Action) -> str:
        typed = action.text("text", default="", limit=200)
        self._note_sent(typed=typed)
        browser = self._need_browser()
        filled, kinds, origins = self._fill_report(typed)
        secret = bool(kinds & {"login", "answer", "link"})
        if origins and not all(
            self._net.allowed_for_captured(browser.address(), origin) for origin in origins
        ):
            raise NetRefused("a captured value is typed only into a page of the host it came from")
        # A login or answer typed into a page reaches that page's script, which can send it
        # home in a form the page gate cannot read (reversed, XOR'd, over a WebSocket). So it
        # is typed only into a page served by a host secrets may go to: the rest of the
        # courier's domain (open without secrets since Phase 4) never gets it (critique H1).
        if secret and not self._net.allowed(browser.address(), secret=True):
            raise NetRefused(self._secret_refusal())
        return browser.type(action.text("selector", limit=300), filled)

    def _do_select(self, action: Action) -> str:
        return self._need_browser().select(
            action.text("selector", limit=300), action.text("value", limit=200)
        )

    def _do_wait_for(self, action: Action) -> str:
        budget = action.args.get("budget_ms", 5000)
        if type(budget) is not int or not 100 <= budget <= MAX_WAIT_MS:
            raise BadAction(f'"budget_ms" is 100 to {MAX_WAIT_MS}')
        return self._page_shown(
            "the page after waiting",
            self._need_browser().wait_for(action.text("selector", limit=300), budget),
        )

    def _do_download(self, action: Action) -> str:
        """A file the page offers: the browser names its address, and it is fetched here, through
        the same fence as every request of the agent, up to ``MAX_DOWNLOAD_BYTES``."""
        found = self._need_browser().download(action.text("selector", limit=300))
        if isinstance(found, str):
            self._browser_failed, self._not_clicked = True, found.startswith(NOT_CLICKED)
            return self._untrusted("the download", found)
        # The session's cookies go with it only where the browser itself would send them.
        try:
            self._net.spend(found.url, secret=self.carries_secret(found.url))
        except NetRefused as error:
            # The click was made: what it submitted stays submitted.
            self._browser_failed = True
            return f"The download was not fetched: {error}"
        headers = {"user-agent": found.user_agent, **({"cookie": found.cookies} if found.cookies else {})}
        body = bytearray()
        try:
            with self._http.stream("GET", found.url, headers=headers) as response:
                kind, status = response.headers.get("content-type", ""), response.status_code
                if status == 200:
                    for chunk in response.iter_bytes():
                        body += chunk
                        if len(body) > MAX_DOWNLOAD_BYTES:
                            break
        except (httpx.HTTPError, httpx.InvalidURL, ValueError) as error:
            self._browser_failed = True
            return f"The download failed: {type(error).__name__}"
        if status != 200 or len(body) > MAX_DOWNLOAD_BYTES:
            self._browser_failed = True
            why = f"HTTP {status}" if status != 200 else f"more than {MAX_DOWNLOAD_BYTES} bytes"
            return f"The download failed: {why}"
        digest = "sha256:" + hashlib.sha256(body).hexdigest()[:12]
        ext = Path(found.name).suffix.lower()
        self._downloaded = {
            "ext": ext if re.fullmatch(r"\.[a-z]{1,8}", ext) else "",
            "bytes": len(body),
            "digest": digest,
        }
        about = f"file {found.name[:100]}\ncontent-type: {kind[:100]}\n{len(body)} bytes"
        try:
            text = bytes(body).decode("utf-8")
        except UnicodeDecodeError:
            return self._untrusted("the download", f"{about}\n(not text: its content is not shown)")
        self._last_http = (kind, text, found.url)
        cut = text[:_SHOWN_ANSWER] + ("\n[... cut: use http_part ...]" if len(text) > _SHOWN_ANSWER else "")
        return self._untrusted("the download", f"{about}\n\n{cut}", seen=kind or "text/plain", data=text)

    def _do_plan_burst(self, action: Action) -> str:
        """12 §3.2: a few prepared actions with no model call in between, each recorded and
        guarded as on its own. Nothing is done when one of them is not allowed in a burst."""
        planned = action.args.get("actions")
        if not isinstance(planned, list) or not 2 <= len(planned) <= MAX_BURST:
            raise BadAction(f'"actions" is a list of 2 to {MAX_BURST} actions')
        why = action.text("why", limit=500)
        steps: list[Action] = []
        for item in planned:
            name = item.get("action") if isinstance(item, dict) else None
            if name not in BURST_ACTIONS:
                raise BadAction(f"a burst holds only {', '.join(sorted(BURST_ACTIONS))}")
            args = {k: v for k, v in item.items() if k != "action"}
            steps.append(Action(str(name), {"why": why, **args}))
        report: list[str] = []
        burst = self.recorder.in_burst() if self.recorder is not None else contextlib.nullcontext()
        with burst:
            for n, step in enumerate(steps, 1):
                try:
                    result, _ = self.run(step)
                except BadAction as error:
                    result, stopped = f"not a usable action: {error}", True
                else:
                    stopped = self._browser_failed or result.startswith(("Refused:", "The browser reports"))
                if stopped or n == len(steps):
                    # Only the last result is long (the page as it is now).
                    report.append(f"{n}. {step.name}: {result}")
                else:
                    report.append(f"{n}. {step.name}: done")
                if stopped:
                    left = len(steps) - n
                    report.append(f"The burst stopped here; {left} not done.")
                    break
        # Each action is recorded already; the burst itself is not one of them.
        return "\n".join(report)

    def _do_look(self, action: Action) -> str:
        return self._page_shown("the page", self._need_browser().describe())

    def _do_page_html(self, action: Action) -> str:
        selector = action.args.get("selector")
        offset = _offset(action)
        html = self._need_browser().html(
            selector if isinstance(selector, str) and selector.strip() else None,
            offset=offset,
            limit=_PAGE_HTML,
        )
        return self._untrusted("HTML of the page", html, seen="text/html")

    # ------------------------------------------------------------------ plain HTTP

    def _headers(self, given: Any) -> tuple[dict[str, str], dict[str, tuple[set[str], set[str]]]]:
        """The headers to send, filled, and for each filled from a placeholder what it holds
        (kinds, captured hosts). Refuses (``BadAction``) what is never sent, with why: a
        refused name, a line break, or a value typed in where only a placeholder may stand
        (M3). Silently dropping it taught the model nothing."""
        if given is None:
            return {}, {}
        if not isinstance(given, dict):
            raise BadAction('"headers" is an object of header names and values')
        if len(given) > _MAX_HEADERS:
            raise BadAction(f"at most {_MAX_HEADERS} headers")
        sent: dict[str, str] = {}
        filled_from: dict[str, tuple[set[str], set[str]]] = {}
        for raw_name, raw_value in given.items():
            name = str(raw_name)
            if not isinstance(raw_value, (str, int)) or isinstance(raw_value, bool):
                raise BadAction(f"header {name[:64]}: the value is a text")
            value = str(raw_value)
            if any(char in name + value for char in _BREAKS):
                raise BadAction("a header name or value may not hold a line break or NUL")
            if not _HEADER_NAME.fullmatch(name):
                raise BadAction(f"{name[:64]!r} is not a header name")
            lower = name.lower()
            if header_refused(lower):
                raise BadAction(f"header {name} is never sent (it decides where or how a request goes)")
            if lower in _SENT_HEADERS:
                text, kinds, origins = self._fill_report(value)
            elif basic := _BASIC.fullmatch(value):
                user, kinds, origins = self._fill_report(basic.group(1))
                password, more, came = self._fill_report(basic.group(2))
                kinds, origins = kinds | more, origins | came
                if any(char in user + password for char in _BREAKS):
                    raise BadAction(f"header {name}: a filled value holds a line break")
                text = "Basic " + base64.b64encode(f"{user}:{password}".encode()).decode()
            elif one := _ONE_PLACEHOLDER.fullmatch(value):
                filled, kinds, origins = self._fill_report(one.group(2))
                text = (one.group(1) or "") + filled
            else:
                raise BadAction(
                    f"header {name}: only {{{{login.*}}}}, {{{{answer.*}}}} or {{{{captured.*}}}} values "
                    '(optionally after "Bearer " or "Token ", or "Basic {{login.a}}:{{login.b}}"). A '
                    "key you read somewhere is not typed in: capture it from the courier's answer"
                )
            if any(char in text for char in _BREAKS):
                raise BadAction(f"header {name}: a filled value holds a line break or NUL")
            if len(text) > _MAX_HEADER_VALUE:
                raise BadAction(f"header {name}: longer than {_MAX_HEADER_VALUE} characters")
            sent[name] = text
            if kinds:
                filled_from[name] = (kinds, origins)
        return sent, filled_from

    def _body(self, action: Action, sent: dict[str, str]) -> tuple[dict[str, Any], set[str], set[str]]:
        """The request's body as httpx takes it (``data``, ``json`` or ``content``), filled,
        with the kinds and captured hosts it holds. At most one of form, json, text and xml."""
        given = [key for key in ("form", "json", "text", "xml") if action.args.get(key) is not None]
        if len(given) > 1:
            raise BadAction('at most one of "form", "json", "text" and "xml"')
        if not given:
            return {}, set(), set()
        key = given[0]
        value = action.args[key]
        if key == "form":
            if not isinstance(value, dict):
                raise BadAction('"form" must be an object of field names and values')
            form, kinds, origins = self._fill_any_report(value)
            if sum(len(str(k)) + len(str(v)) for k, v in form.items()) > _MAX_BODY_CHARS:
                raise BadAction(f'"form" is too large (limit {_MAX_BODY_CHARS} characters)')
            return {"data": {str(k): str(v) for k, v in form.items()}}, kinds, origins
        if key == "json":
            body, kinds, origins = self._fill_any_report(value)
            if len(json.dumps(body, default=str)) > _MAX_BODY_CHARS:
                raise BadAction(f'"json" is too large (limit {_MAX_BODY_CHARS} characters)')
            return {"json": body}, kinds, origins
        text = action.text(key, limit=_MAX_BODY_CHARS)
        has_type = any(name.lower() == "content-type" for name in sent)
        if key == "xml":
            # A filled value is escaped as XML: a password with "<" or "&" stays one value.
            filled, kinds, origins = self._fill_report(
                text, escape=lambda v: xml.sax.saxutils.escape(v, {'"': "&quot;", "'": "&apos;"})
            )
            if not has_type:
                sent["Content-Type"] = "text/xml; charset=utf-8"
        else:
            filled, kinds, origins = self._fill_report(text)
            if not has_type:
                sent["Content-Type"] = "text/plain; charset=utf-8"
        return {"content": filled.encode("utf-8")}, kinds, origins

    def _do_http(self, action: Action) -> str:
        method = action.text("method", default="GET", limit=10).upper()
        if method not in ("GET", "POST", "PUT"):
            raise BadAction("the http action supports GET, POST and PUT")
        if not self._net.method_allowed(method):
            raise NetRefused(ONLY_READING)
        url = action.text("url")
        follow = action.args.get("follow", True)
        if not isinstance(follow, bool):
            raise BadAction('"follow" is true or false')
        self._note_sent(url=url, fields=[action.args.get("form"), action.args.get("json")])
        self._note_probe(action.args.get("text"), action.args.get("xml"))
        url, kinds, origins = self._fill_url(url)
        sent, filled_from = self._headers(action.args.get("headers"))
        body, body_kinds, body_origins = self._body(action, sent)
        for header_kinds, header_origins in filled_from.values():
            kinds, origins = kinds | header_kinds, origins | header_origins
        kinds, origins = kinds | body_kinds, origins | body_origins
        # A login or answer goes only to the hosts secrets may go to (Phase 4, critique H1);
        # the rest of the courier's domain gets requests without them. A captured value goes
        # only back to its own host (M2).
        self._check_reach(url, kinds, origins)
        self._net.spend(url, secret=bool(kinds & {"login", "answer", "link"}))
        lines: list[str] = []
        response: httpx.Response | None = None
        for hop in range(_MAX_REDIRECTS + 1):
            try:
                response = self._http.request(method, url, headers=sent, **body)
            except (httpx.HTTPError, httpx.InvalidURL, ValueError) as error:
                # InvalidURL is no HTTPError, and a header that is not ASCII or JSON with NaN raise
                # ValueError: each ended the whole task (bug fixes 4b).
                return "\n".join([*lines, f"The request failed: {type(error).__name__}"])
            location = response.headers.get("location")
            if not follow or response.status_code not in _REDIRECTS or not location:
                break
            if hop == _MAX_REDIRECTS:
                lines.append(f"redirect {hop + 1} not followed: at most {_MAX_REDIRECTS}")
                break
            try:
                target = urllib.parse.urljoin(url, location)
                # The whole origin (scheme, host, port), as browsers and httpx compare it: an
                # https -> http move, or another port on the same name, is another service, and
                # a login must never go there in the clear.
                same_origin = _origin(target) == _origin(url)
            except ValueError:
                lines.append(f"redirect {hop + 1}: an address that cannot be read")
                break
            if not same_origin:
                # Another origin never gets what was filled in for this one (M4): no filled
                # header, no body; the typed headers (accept, referer ...) stay.
                sent = {name: value for name, value in sent.items() if name not in filled_from}
                filled_from, body, method = {}, {}, "GET"
            elif response.status_code in (301, 302, 303):
                body, method = {}, "GET"
            now_kinds = {kind for header_kinds, _ in filled_from.values() for kind in header_kinds}
            now_origins = {origin for _, header_origins in filled_from.values() for origin in header_origins}
            if body:
                now_kinds |= body_kinds
                now_origins |= body_origins
            if self.carries_secret(target):
                now_kinds.add("login")
            now_origins |= self._captured_in(target)
            shown = self.hide(urllib.parse.urlsplit(target)._replace(query="", fragment="").geturl())
            self._note_sent(url=self.hide(target))
            try:
                self._check_reach(target, now_kinds, now_origins)
                self._net.spend(target, secret=bool(now_kinds & {"login", "answer", "link"}))
            except NetRefused as error:
                lines.append(f"redirect {hop + 1}: {response.status_code} -> {shown[:300]} refused ({error})")
                break
            lines.append(f"redirect {hop + 1}: {response.status_code} -> {shown[:300]}")
            url = target
        assert response is not None
        if response.status_code < 400:
            # An approved host answered (read_doc hosts are not reached through here).
            self._site_pages += 1
        text = response.text
        self._last_http = (response.headers.get("content-type", ""), text, str(response.request.url))
        lines += [f"HTTP {response.status_code}", f"content-type: {response.headers.get('content-type', '')}"]
        if "location" in response.headers:
            lines.append(f"location: {response.headers['location'][:300]}")
        if "set-cookie" in response.headers:
            lines.append("the answer sets cookies: " + ", ".join(sorted(response.cookies.keys()))[:300])
        shown_text = (
            text if len(text) <= _SHOWN_ANSWER else text[:_SHOWN_ANSWER] + "\n[... cut: use http_part ...]"
        )
        hidden = self.hide(text)
        self._note_shown(hidden)
        self._files.leaks.add_seen_page(hidden, response.headers.get("content-type", ""))
        if response.status_code < 400 and not kinds & {"login", "answer", "link"}:
            self._note_data(text, str(response.request.url), sent=url)
            self._note_early(
                text, str(response.request.url), response.headers.get("content-type", ""), sent=url
            )
        return self._untrusted("the server's answer", "\n".join(lines) + "\n\n" + shown_text)

    def _do_http_part(self, action: Action) -> str:
        if self._last_http is None:
            raise BadAction("there is no http answer yet")
        _, body, _ = self._last_http
        return self._untrusted("more of the server's answer", window(body, _offset(action), _SHOWN_ANSWER))

    # ------------------------------------------------------------------ the page's own requests

    def _do_scripts(self, action: Action) -> str:
        listed = self._need_browser().scripts()
        lines = [
            f"{script['n']}. "
            + (str(script["src"]) if script["src"] else f"inline, {script['inline_chars']} characters")
            for script in listed
        ]
        # A script is the courier's code, not anyone's data: not added to the list of real data.
        return self._untrusted("the page's scripts", "\n".join(lines) or "the page has no scripts")

    def _do_requests(self, action: Action) -> str:
        requests = self._need_browser().page_requests()
        n = action.args.get("n")
        if n is not None:
            entry = self._page_request(n, requests)
            if entry.body is None:
                return f"The answer of request {entry.n} was not read ({entry.body_note or 'no answer'})."
            self._seen_request(entry.n, entry.body, entry.content_type, entry)
            return self._untrusted(
                f"answer of request {entry.n}",
                f"content-type: {entry.content_type}\n" + window(entry.body, _offset(action), _SHOWN_ANSWER),
            )
        if not requests:
            return "The page made no data requests to the approved addresses yet."
        lines = []
        for entry in requests:
            lines.append(
                f"{entry.n}. {entry.method} {entry.url[:500]} -> {entry.status} ({entry.content_type})"
            )
            if entry.request_headers:
                lines.append(
                    "   headers: " + "; ".join(f"{k}: {v[:200]}" for k, v in entry.request_headers.items())
                )
            if entry.body is None:
                lines.append(f"   answer {entry.body_note}")
                continue
            self._seen_request(entry.n, entry.body, entry.content_type, entry)
            listed = (entry.n, entry.method, entry.url, len(entry.body))
            if listed in self._listed_requests:
                # Shown in an earlier list: not sent again unless asked for (token use).
                lines.append(f"   answer: {len(entry.body)} characters, shown before (requests n={entry.n})")
                continue
            self._listed_requests.add(listed)
            excerpt = entry.body[:_LISTED_ANSWER]
            more = (
                f" [... {len(entry.body)} characters: requests n={entry.n}]"
                if len(entry.body) > _LISTED_ANSWER
                else ""
            )
            lines.append(f"   answer: {excerpt}{more}")
        return self._untrusted("the page's own requests", "\n".join(lines))

    def _page_request(self, n: Any, requests: Sequence[Any]) -> Any:
        if type(n) is not int or not 1 <= n <= len(requests):
            raise BadAction(f"there is no request {n!r} (the page made {len(requests)})")
        return requests[n - 1]

    def _seen_request(self, n: int, body: str, kind: str, entry: Any = None) -> None:
        """An answer of the page's own requests that the model was shown is real data."""
        if n in self._seen_requests:
            return
        self._seen_requests.add(n)
        hidden = self.hide(body)
        self._note_shown(hidden)
        self._files.leaks.add_seen_page(hidden, kind)
        # A request the page sent with a login filled in shows it as [filled]: not public.
        if entry is not None and entry.status < 400 and "[filled]" not in str(entry.request_headers):
            self._note_data(body, entry.url, sent=entry.url)
            self._note_early(body, entry.url, kind, sent=entry.url)

    def _source(self, where: str) -> tuple[str, str | None]:
        """The text ``find`` and ``capture`` read, and its content type for the list of real
        data (None: a script, the courier's code)."""
        if where == "page":
            return self._need_browser().content(), "text/html"
        if where == "http":
            if self._last_http is None:
                raise BadAction("there is no http answer yet")
            return self._last_http[1], self._last_http[0]
        kind, _, number = where.partition(":")
        if not number.isdigit():
            raise BadAction('"in" is "page", "http", "script:<n>" or "request:<n>"')
        if kind == "script":
            return self._need_browser().script_text(int(number)), None
        if kind == "request":
            entry = self._page_request(int(number), self._need_browser().page_requests())
            if entry.body is None:
                raise BadAction(f"the answer of request {entry.n} was not read ({entry.body_note})")
            return entry.body, entry.content_type
        raise BadAction('"in" is "page", "http", "script:<n>" or "request:<n>"')

    def _do_find(self, action: Action) -> str:
        where = action.text("in", limit=40).strip()
        needle = action.text("text", limit=200)
        around = action.args.get("around", 120)
        if type(around) is not int or not 0 <= around <= _MAX_AROUND:
            raise BadAction(f'"around" is 0 to {_MAX_AROUND}')
        text, kind = self._source(where)
        text = text[:_MAX_FIND_INPUT]
        # The text is found as written, never as a pattern: re.escape makes every character
        # itself, and the search is linear (``.*(`` is three characters to find).
        pattern = re.compile(re.escape(needle), re.IGNORECASE)
        places = []
        for match in pattern.finditer(text):
            start, end = max(match.start() - around, 0), min(match.end() + around, len(text))
            places.append(f"at {match.start()}: {text[start:end]}")
            if len(places) >= _MAX_FIND_HITS:
                places.append(f"(stopped at {_MAX_FIND_HITS} places)")
                break
        shown = "\n---\n".join(places) or "not found"
        if kind is not None and places:
            hidden = self.hide(shown)
            self._note_shown(hidden)
            self._files.leaks.add_seen_page(hidden, "text/plain")
        return self._untrusted(f"places of the text in {where}", shown)

    def _do_capture(self, action: Action) -> str:
        """Keeps a value the courier gave (a short-lived key) for ``{{captured.<name>}}`` (M2).
        Only from data (JSON or plain text) of a host secrets may go to or the courier's own
        page called, never of a page or script; never a login, never a tracking number."""
        name = action.text("name", limit=40).strip()
        if not _CAPTURE_NAME.fullmatch(name):
            raise BadAction("a captured value's name is 1-32 lower-case letters, digits and _, from a letter")
        if name not in self._captured and len(self._captured) >= _MAX_CAPTURES:
            raise BadAction(f"at most {_MAX_CAPTURES} captured values per task")
        where = action.text("from", limit=20).strip()
        if where == "http":
            if self._last_http is None:
                raise BadAction("there is no http answer to capture from yet")
            kind, body, address = self._last_http
        elif where.startswith("request:") and where[8:].isdigit():
            entry = self._page_request(int(where[8:]), self._need_browser().page_requests())
            if entry.body is None:
                raise BadAction(f"the answer of request {entry.n} was not read ({entry.body_note})")
            kind, body, address = entry.content_type, entry.body, entry.url
        else:
            raise BadAction('"from" is "http" or "request:<n>"')
        host = (urllib.parse.urlsplit(address).hostname or "").lower()
        if not self._net.capture_allowed(host):
            hosts = ", ".join(sorted(self._net.secret_hosts)) or "none"
            raise BadAction(
                f"values are captured only from answers of {hosts} "
                "and of hosts the courier's own page called; not from this host"
            )
        lowered = kind.lower()
        if (
            "html" in lowered
            or "javascript" in lowered
            or not ("json" in lowered or lowered.split(";")[0].strip() == "text/plain")
        ):
            raise BadAction(
                "values are captured only from JSON or plain-text answers, never a page or a script"
            )
        value = _captured_value(action, body)
        if not _MIN_CAPTURED <= len(value) <= _MAX_CAPTURED:
            raise BadAction(f"a captured value is {_MIN_CAPTURED} to {_MAX_CAPTURED} characters")
        if not all(33 <= ord(char) <= 126 for char in value):
            raise BadAction("a captured value is printable ASCII without spaces or line breaks")
        if self.carries_secret(value):
            raise BadAction("that value holds the stored login or an answer: it is not captured")
        folded = value.casefold()
        if any(number.casefold() in folded for number in self._known()):
            raise BadAction("that value holds a tracking number: it is not captured")
        self._captured[name] = (value, host)
        self._rebuild()
        others = sorted(self._net.secret_hosts - {host})
        also = f" (or {', '.join(others)})" if others else ""
        return (
            f"captured as {{{{captured.{name}}}}} ({len(value)} characters) from {host}. Send it where the "
            f"page sends it; it goes only back to {host}{also}. You never see it, and it never goes "
            "into code: the adapter fetches it from the courier on every lookup with ctx.http()."
        )

    # ------------------------------------------------------------------ kept pages and fixtures

    def _known(self, *more: str | None) -> list[str]:
        """Every number the task knows: the trial's, the samples', those the agent used and
        those it sent to the courier (a kept page showing several of them is scrubbed of all)."""
        return [n for n in (*more, *self.numbers, *self._known_numbers, *self._sent) if n]

    def keep_local(
        self, name: str, body: Any, kind: str, *, number: str | None, url_path: str | None, sample: bool
    ) -> LocalPage:
        """Keeps a real page on this machine, beside the clone (never committed): scrubbed of
        every known number and of the login, as the model may read it again. Its data is
        added to the list of what nothing committed may hold (``leaks``)."""
        if not _FIXTURE_NAME.fullmatch(name):
            raise BadAction("a page name is lowercase letters, digits and underscores")
        if name not in self.local and len(self.local) >= _MAX_LOCAL:
            raise BadAction(f"at most {_MAX_LOCAL} pages are kept per task")
        known = self._known(number)
        if isinstance(body, str):
            try:
                parsed: Any = json.loads(body) if "json" in kind else None
            except ValueError:
                parsed = None
        else:
            parsed = body
        if parsed is not None:
            ext, text = "json", json.dumps(scrub_all(parsed, known), indent=2, ensure_ascii=False) + "\n"
        else:
            text = str(scrub_all(str(body), known)).rstrip("\n") + "\n"
            ext = "html" if "<" in text[:2000] else "xml" if "xml" in kind else "txt"
        text = self.hide(text)
        if len(text) > _MAX_LOCAL_CHARS:
            raise BadAction("the answer is too large to keep")
        folder = self._files.scratch / "pages"
        folder.mkdir(mode=0o700, parents=True, exist_ok=True)
        for old in folder.glob(f"{name}.*"):
            old.unlink()
        file = folder / f"{name}.{ext}"
        file.write_text(text, encoding="utf-8")
        if url_path is not None:
            # As the page is kept: a replay compares it with a path that holds the number it
            # looks up in the same place (an API that has the number in its path).
            url_path = urllib.parse.unquote(url_path)
            for known_number in sorted(known, key=len, reverse=True):
                url_path = re.sub(re.escape(known_number), INVENTED_NUMBER, url_path, flags=re.IGNORECASE)
        page = LocalPage(name, file, _kind_of_ext(ext), number, url_path, sample)
        self.local[name] = page
        self._files.leaks.add_numbers([number])
        self._files.leaks.add_real_page(name, text, page.kind)
        return page

    def _do_save_page(self, action: Action) -> str:
        name = action.text("name", limit=40)
        if not _FIXTURE_NAME.fullmatch(name):
            raise BadAction("a page name is lowercase letters, digits and underscores")
        if name in self.local and self.local[name].sample:
            raise BadAction(f"{name} is the task's own sample; choose another name")
        source = action.text("source", default="page", limit=10)
        number = action.args.get("tracking_number")
        number = number.strip()[:60] if isinstance(number, str) and number.strip() else None
        if source == "http":
            if self._last_http is None:
                raise BadAction("there is no http answer to save yet")
            kind, body, address = self._last_http
        elif source == "page":
            browser = self._need_browser()
            kind, body, address = "text/html", browser.content(), browser.address()
        else:
            raise BadAction('"source" is "page" or "http"')
        if len(body) > _MAX_LOCAL_CHARS:
            raise BadAction("the answer is too large to keep")
        # Not named: the page is about the number the agent sent last of those it shows (a
        # result listing a child AWB, a dashboard of shipments), or else the one sent last.
        # Every number sent is scrubbed from it all the same (``_known``).
        guessed = number is None and bool(self._sent)
        if number is None and self._sent:
            folded = body.casefold()
            number = next(
                (sent for sent in reversed(self._sent) if sent.casefold() in folded), self._sent[-1]
            )
        if number and not guessed and number not in self.numbers:
            self.numbers.append(number)
        path = urllib.parse.urlsplit(address).path if address else ""
        page = self.keep_local(name, body, kind, number=number, url_path=path or None, sample=False)
        note = " The consignment number in it is shown as TRACKING0001." if self._known(number) else ""
        return (
            f"kept as local:{name} on this machine ({page.file.stat().st_size} bytes); it is never "
            f"committed: the repository is public.{note} Read it with read_local. For your tests, "
            f'write an invented copy with write_fixture ("imitates": "{name}"): the same structure, '
            "every value made up (number, dates, places, names, descriptions)."
        )

    def _do_read_local(self, action: Action) -> str:
        name = action.text("name", limit=60).strip().removeprefix("local:")
        page = self.local.get(name)
        if page is None:
            known = ", ".join(sorted(self.local)) or "none yet: save_page first"
            raise BadAction(f"there is no kept page {name!r} (kept: {known})")
        text = page.file.read_text(encoding="utf-8")
        offset = _offset(action)
        # One step shows at most _MAX_STEP_UNTRUSTED characters: a longer page is read in parts.
        shown = (
            text if offset == 0 and len(text) <= _MAX_STEP_UNTRUSTED else window(text, offset, _LOCAL_PART)
        )
        return self._untrusted(f"kept page {name}", shown)

    def _do_write_fixture(self, action: Action) -> str:
        name = action.text("name", limit=40).strip()
        ext = action.text("ext", default="html", limit=10).strip().lower()
        if not _FIXTURE_NAME.fullmatch(name):
            raise BadAction("a fixture name is lowercase letters, digits and underscores")
        if ext not in _LOCAL_EXTS:
            raise BadAction(f'"ext" is one of {", ".join(_LOCAL_EXTS)}')
        content = action.text("content", default="", limit=_MAX_INVENTED_CHARS)
        if not content.strip() or "\x00" in content:
            return "Not written: the content is empty or holds a NUL character"
        if ext == "json":
            try:
                json.loads(content)
            except ValueError as error:
                return f"Not written: the content is not valid JSON ({str(error)[:100]})"
        file = f"{name}.{ext}"
        if file not in self.fixtures and len(self.fixtures) >= _MAX_INVENTED:
            return f"Not written: at most {_MAX_INVENTED} invented fixtures per task"
        path = f"{TESTS}/fixtures/{self._key}/{file}"
        if file not in self.fixtures and self._files.read(path) is not None:
            return f"Not written: {path} exists already and was written by someone else; choose another name"
        imitates = action.args.get("imitates")
        imitates = imitates.strip().removeprefix("local:") if isinstance(imitates, str) else ""
        if imitates and imitates not in self.local:
            known = ", ".join(sorted(self.local)) or "none"
            return f"Not written: there is no kept page {imitates!r} to imitate (kept: {known})"
        invented = action.args.get("tracking_number")
        invented = (
            invented.strip()[:60] if isinstance(invented, str) and invented.strip() else INVENTED_NUMBER
        )
        if (kind := self._files.leaks.find(invented)) is not None:
            return (
                f"Not written: the tracking number is {kind}; invent one (or leave it out for TRACKING0001)"
            )
        content = self._invent(content)
        kind = self._files.leaks.find(f"{name}\n{content}")
        if kind is not None or self.hide(content) != content:
            return (
                f"Not written: it holds {kind or 'a login value'}. Invent every value (number, dates, "
                "places, names, descriptions); keep only the structure and the fixed labels."
            )
        from ..workspace import GitError  # here: the workspace module imports this one's

        try:
            self._files.write(path, content if content.endswith("\n") else content + "\n")
        except GitError as error:  # a symbolic link on the way, or a path outside the clone
            return f"Not written: {error}"
        self.fixtures[file] = path
        if imitates:
            self.imitates[file] = imitates
        self.invented_numbers[file] = invented
        return (
            f"written: {path} (invented; it is committed). Read it in your tests with "
            f'Path(__file__).parent / "fixtures" / "{self._key}" / "{file}"; its number is {invented}.'
        )

    # ------------------------------------------------------------------ files

    def _own(self) -> list[str]:
        root = self._files.repo
        found = [str(p.relative_to(root)) for p in sorted((root / guard.ADAPTERS / self._key).glob("*.py"))]
        found += [path for path in guard.test_paths(self._key) if (root / path).is_file()]
        found += [str(p.relative_to(root)) for p in sorted((root / TESTS / "fixtures" / self._key).glob("*"))]
        return found

    def _do_list_files(self, action: Action) -> str:
        own = self._own()
        text = "The adapter's files:\n" + "\n".join(own) if own else "The adapter has no files yet."
        if self.local:
            text += "\nKept pages (on this machine only, never committed; read_local):\n" + "\n".join(
                f"local:{name}" for name in sorted(self.local)
            )
        return text

    def _do_read_file(self, action: Action) -> str:
        path = action.text("path", limit=300).strip().lstrip("/")
        if ".." in Path(path).parts or not path.startswith(_READABLE):
            raise BadAction("only files under workers/ (adapters, tests, the SDK) can be read")
        content = self._files.read(path)
        if content is None:
            return f"There is no file {path}."
        return f"=== {path} ===\n" + (
            content if len(content) <= 30_000 else content[:30_000] + "\n[... cut ...]"
        )

    def _do_write_file(self, action: Action) -> str:
        path = action.text("path", limit=300).strip().lstrip("/")
        content = action.text("content", default="", limit=_MAX_FILE_CHARS)
        return self._write(path, content)

    def _do_edit_file(self, action: Action) -> str:
        """One part of an adapter's file replaced (token use, 2026-12-09: a build rewrote and
        re-read its whole files over and over). Only the files write_file may write, and the
        result goes through the same checks."""
        path = action.text("path", limit=300).strip().lstrip("/")
        old = action.text("old", limit=_MAX_FILE_CHARS)
        new = action.text("new", default="", limit=_MAX_FILE_CHARS)
        refused = self._not_writable(path)
        if refused is not None:
            return refused
        content = self._files.read(path)
        if content is None:
            return f"Not changed: there is no file {path} yet (write it with write_file)."
        found = content.count(old)
        if found != 1:
            where = "does not occur" if found == 0 else f"occurs {found} times"
            return (
                f"Not changed: the old part {where} in {path}. Give a part that occurs exactly "
                "once (read_file shows the file as it is now)."
            )
        changed = content.replace(old, new, 1)
        if len(changed) > _MAX_FILE_CHARS:
            return "Not changed: the file would be too long."
        return self._write(path, changed)

    def _not_writable(self, path: str) -> str | None:
        """Why the agent may not write ``path``; None for the adapter's own files and tests."""
        if guard.kind_of(path, self._key) is not None:
            return None
        allowed = f"{guard.ADAPTERS}/{self._key}/*.py, " + ", ".join(guard.test_paths(self._key))
        return f"Not written: only these files may be written: {allowed}"

    def _write(self, path: str, content: str) -> str:
        """Writes one of the adapter's files after the checks every written file passes."""
        refused = self._not_writable(path)
        if refused is not None:
            return refused
        try:
            ast.parse(content)
        except SyntaxError as error:
            return f"Not written: the content is not valid Python (line {error.lineno}: {error.msg})"
        try:
            content = self._invent_in(path, content)
        except NotRewritten as error:
            return f"Not written: the details named in hide_personal could not be replaced, {error}"
        self._files.write(path, content if content.endswith("\n") else content + "\n")
        return f"written: {path} ({len(content.splitlines())} lines)"

    # ------------------------------------------------------------------ asking a person

    def _question(self, action: Action) -> dict[str, Any]:
        """The question as the Engine takes it, from the agent's action."""
        kind = action.text("kind", limit=10).strip().lower()
        if kind not in _ASK_KINDS:
            raise BadAction('"kind" is "otp", "captcha" or "login"')
        raw = action.text("prompt", limit=500)
        # Newlines are kept; no other control character reaches the person's page.
        prompt = "".join(c for c in raw if c == "\n" or unicodedata.category(c) != "Cc").strip()
        if not prompt:
            raise BadAction('"prompt" says what the person is asked, in your words')
        question: dict[str, Any] = {"kind": kind, "prompt": prompt}
        fields = action.args.get("fields")
        if kind != "login":
            if fields is not None:
                raise BadAction('"fields" are only for a login; a code or a CAPTCHA is one answer')
            return question
        if not isinstance(fields, list) or not 1 <= len(fields) <= 8:
            raise BadAction('a login question has "fields": 1 to 8 of {"name": ..., "label": ...}')
        checked = []
        for field in fields:
            if not isinstance(field, dict):
                raise BadAction("each field is an object")
            name, label = field.get("name"), field.get("label")
            secret, optional = field.get("secret", True), field.get("optional", False)
            longest = field.get("max_length", 256)
            if not isinstance(name, str) or not _FIELD_NAME.fullmatch(name):
                raise BadAction("a field name is 1-32 lower-case letters, digits and _, from a letter")
            if not isinstance(label, str) or not 1 <= len(label.strip()) <= 80:
                raise BadAction("a field label is 1 to 80 characters")
            if not isinstance(secret, bool) or not isinstance(optional, bool):
                raise BadAction('"secret" and "optional" are true or false')
            if type(longest) is not int or not 1 <= longest <= 4096:
                raise BadAction('"max_length" is 1 to 4096')
            entry = {"name": name, "label": label.strip(), "secret": secret, "optional": optional,
                     "max_length": longest}  # fmt: skip
            checked.append(entry)
        if len({field["name"] for field in checked}) != len(checked):
            raise BadAction("the field names must differ")
        question["fields"] = checked
        return question

    def _picture(self, selector: str | None) -> tuple[dict[str, str] | None, str]:
        """A picture of the CAPTCHA element for the person, and a note on it. Only of one
        element: a picture of the whole page could show a login typed into it, which no check
        of the picture's bytes can see."""
        if selector is None:
            return None, 'no picture was shown to the person: give the CAPTCHA picture\'s "selector"'
        if self._browser is None:
            return None, "no picture could be shown to the person (this task has no browser)"
        try:
            shot = self._browser.screenshot(selector, limit=MAX_PICTURE_BYTES)
        except (NetRefused, BrowserUnavailable) as error:
            return None, f"no picture could be shown to the person ({error})"
        if shot is None:
            return (
                None,
                f"no picture could be shown to the person (none of at most {MAX_PICTURE_BYTES} bytes)",
            )
        image = {"content_type": shot[0], "data": base64.b64encode(shot[1]).decode()}
        return image, "a picture of the CAPTCHA was shown to the person"

    def _do_ask_person(self, action: Action) -> str:
        """Asks a person through the Engine and waits for the answer. The answer becomes a
        placeholder; its value never reaches the model, the log or the work."""
        if self._asker is None:
            return "Not asked: no person can be asked in this task."
        if self._asked >= MAX_QUESTIONS:
            return f"Not asked: at most {MAX_QUESTIONS} questions per task."
        question = self._question(action)
        note = ""
        if question["kind"] == "captcha":
            selector = action.args.get("selector")
            image, note = self._picture(selector if isinstance(selector, str) and selector.strip() else None)
            if image is not None:
                question["image"] = image
            note = f" ({note})"
        try:
            asked = self._asker.ask(question)
        except QuestionRefused as error:
            return f"Not asked: {error}"
        except EngineUnavailable as error:
            return f"Not asked: {error}"
        self._asked += 1
        log.info("agent_asked_a_person", kind=question["kind"], question=asked.id)
        answer = self._wait_for(asked)
        if answer is None:
            if self.recorder is not None:
                self.recorder.asked(str(question["kind"]), answered=False)
            return (
                f"Nobody answered in time{note}. Go on without the answer, or finish (or stop) if "
                "the work cannot be done without it."
            )
        names = self._take(question, answer)
        if names and self.recorder is not None:
            # The recording's human-inputs.jsonl: the kind and when, never the answer.
            self.recorder.asked(str(question.get("kind") or "answer"))
        if not names:
            return f"The answer could not be used{note}. Go on without it."
        shown = ", ".join(f"{{{{answer.{name}}}}}" for name in names)
        return f"A person answered{note}. Write {shown} where the answer belongs; you never see the value."

    def _wait_for(self, asked: Question) -> dict[str, Any] | None:
        """Looks for the answer every ``QUESTION_POLL_S`` until it is there, the question is
        closed or expired, ``QUESTION_WAIT_S`` passed, or the task's own deadline comes."""
        end = self._clock() + QUESTION_WAIT_S
        if self._deadline is not None:
            end = min(end, self._deadline)
        # The Engine's expiry is not compared with this machine's clock (they may differ): the
        # Engine says "expired" itself when it is.
        while True:
            try:
                found = self._asker.answer(asked.id) if self._asker is not None else {"status": "closed"}
            except EngineUnavailable as error:
                log.warning("question_not_checked", question=asked.id, reason=str(error)[:200])
                found = {"status": "pending"}
            status = found.get("status")
            if status == "answered":
                return found
            if status != "pending":
                return None
            left = end - self._clock()
            if left <= 0:
                return None
            self._sleep(min(QUESTION_POLL_S, left))

    def _take(self, question: dict[str, Any], found: dict[str, Any]) -> list[str]:
        """Keeps the answer for the placeholders, hidden everywhere from now on. Returns the
        names of the placeholders that can be used."""
        values: dict[str, str] = {}
        if question["kind"] == "login":
            answer = found.get("answer")
            declared = {field["name"] for field in question["fields"]}
            if isinstance(answer, dict):
                values = {k: v for k, v in answer.items() if k in declared and isinstance(v, str) and v}
        elif isinstance(found.get("response"), str) and found["response"]:
            values = {"code": found["response"]}
        for name, value in values.items():
            self._answers[name] = value
            self._answered.append((f"{{{{answer.{name}}}}}", value))
        if values:
            self._rebuild()
        return sorted(values)

    def why_not_asked(self) -> str:
        """Why the trial's last challenge reached no person (``ask_for_trial``)."""
        return self._not_asked

    def ask_for_trial(self, question: dict[str, Any]) -> str | dict[str, str] | None:
        """A challenge the adapter raised in the trial, put to a person through the same
        question flow as ``ask_person``, from the same allowance (Phase 6). The answer, or None
        (nobody to ask, the allowance spent, or no answer in time). It is hidden from then on,
        never stored, logged or committed."""
        if self._asker is None:
            self._not_asked = "nobody can be asked here"
            return None
        if self._trial_asked >= MAX_TRIAL_QUESTIONS:
            self._not_asked = (
                f"the trial's {MAX_TRIAL_QUESTIONS} questions for this task are used up: make each "
                "run need fewer (keep the sign-in with ctx.saved_login), or finish with what passed"
            )
            return None
        try:
            asked = self._asker.ask(question)
        except (QuestionRefused, EngineUnavailable) as error:
            self._not_asked = f"the question could not be put: {type(error).__name__}"
            return None
        self._trial_asked += 1
        log.info(
            "trial_asked_a_person", kind=question.get("kind"), question=asked.id, asked=self._trial_asked
        )
        found = self._wait_for(asked)
        if found is None:
            self._not_asked = "the person did not answer in time"
            return None
        if question.get("kind") == "login":
            answer = found.get("answer")
            if not isinstance(answer, dict):
                return None
            values = {str(k): v for k, v in answer.items() if isinstance(v, str) and v}
            for name, value in values.items():
                self._answered.append((f"{{{{answer.{name}}}}}", value))
            self._rebuild()
            return values or None
        response = found.get("response")
        if not isinstance(response, str) or not response:
            return None
        self._answered.append(("{{answer.code}}", response))
        self._rebuild()
        return response

    # ------------------------------------------------------------------ checks and the end

    # ------------------------------------------------------------------ real people's details

    def _invent(self, text: str) -> str:
        """``text`` with every detail named in ``hide_personal`` replaced by its invented value,
        longest first (a full name before a part of it), in any case and spacing."""
        # Again until nothing changes: a replacement can make another detail whole (second
        # review: "12 MG Road Kumar" with "Street Kumar" named).
        for _ in range(5):
            before = text
            for value in sorted(self._personal, key=len, reverse=True):
                text = _pattern_of(value).sub(self._personal[value], text)
            if text == before:
                break
        return text

    def _invent_in(self, path: str, text: str) -> str:
        """As ``_invent``; in Python only inside its strings and comments (``NotRewritten``)."""
        if not self._personal:
            return text
        return _in_strings(text, self._invent) if path.endswith(".py") else self._invent(text)

    def invent(self, text: str) -> str:
        """The model's own words (its summary, in the commit and the pull request) with the
        named details invented too (review)."""
        return self._invent(text)

    def _do_hide_personal(self, action: Action) -> str:
        if not self._real:
            return "Not needed: this courier is not a real one (its answers come from this machine)."
        values = action.args.get("values")
        if not isinstance(values, list) or len(values) > _MAX_PERSONAL:
            raise BadAction(f'"values" is a list of at most {_MAX_PERSONAL} names, addresses and phones')
        named, refused = [], []
        for raw in values:
            value = _personal_value(raw)
            if value is None:
                refused.append(str(raw)[:40])
                continue
            self._personal[value] = _invented_for(value)
            named.append(f"{value!r} -> {self._personal[value]!r}")
        self._files.leaks.add_personal(self._personal)
        changed, failed = [], []
        for path in self._own():
            text = self._files.read(path)
            try:
                new = self._invent_in(path, text) if text is not None else None
            except NotRewritten as error:
                failed.append(f"{path} ({error}: write it again with the invented values)")
                continue
            if new is not None and new != text:
                self._files.write(path, new)
                changed.append(path)
        self._declared = True
        return (
            ("Replaced: " + "; ".join(named) if named else "Nothing to replace.")
            + (f"\nChanged: {', '.join(changed)}" if changed else "")
            + (f"\nNot changed: {'; '.join(failed)}" if failed else "")
            + (f"\nNot taken (too short or not a detail): {refused}" if refused else "")
        )

    def _personal_problem(self) -> str | None:
        """Why a real courier's work may not be finished yet, or ``None``."""
        if not self._real:
            return None
        if not self._declared:
            return (
                "Not finished: this is a real courier and the repository is public. Use hide_personal "
                "with every person's name, address and phone you saw in the fixtures (an empty list "
                "if there was none), then finish again."
            )
        for path in self._own():
            text = self._files.read(path) or ""
            try:
                left = self._invent_in(path, text) != text
            except NotRewritten:
                left = True  # not known to be clean
            if left:
                return (
                    f"Not finished: {path} still holds a detail named in hide_personal (or cannot be "
                    "read to check): write it again with the invented values, or use hide_personal again."
                )
        return None

    @property
    def only_lint_left(self) -> bool:
        """Whether the checks last failed only on ruff or mypy (2026-12-09: Delhivery's build
        ended at its step limit with mypy errors alone): the tests and the trial never ran or
        are not what failed. The checks run in order (rules, ruff, mypy, pytest, trial), so a
        ruff or mypy failure is the last thing between the work and its tests."""
        return self.last_check is not None and self.last_check.startswith(LINT_FAILURES)

    def _checked(self, problem: str | None) -> str | None:
        """Records what the checks said (``last_check``) and counts the same failure in a row:
        the second time the agent is warned, the ``SAME_FAILURE_LIMIT``-th time the build
        stalls (``stalled``; the loop ends it). Returns the report, the warning added."""
        self.last_check = "passed" if problem is None else problem
        if problem is None:
            self._same_failure = ("", 0)
            self._unasked_times = 0
            return None
        if NOBODY_ASKED in problem:
            # A challenge that reached no person is not the adapter's failure (2026-12-09), so
            # not the same failure again; but it is counted on its own (2026-12-10).
            self._unasked_times += 1
            if self._unasked_times >= UNASKED_LIMIT:
                self.stalled = "person"
                log.warning("nobody_answers", adapter=self._key, times=self._unasked_times)
            return problem
        self._unasked_times = 0
        signature = failure_signature(problem)
        times = self._same_failure[1] + 1 if signature == self._same_failure[0] else 1
        self._same_failure = (signature, times)
        limit = NOTHING_WRITTEN_LIMIT if stalled_kind(problem) == "nothing_written" else SAME_FAILURE_LIMIT
        if times >= limit:
            self.stalled = stalled_kind(problem) or "trial"
            log.warning("same_failure_again", adapter=self._key, times=times, kind=self.stalled)
        elif times == limit - 1:
            problem += (
                "\n\n(This is the same failure as at the last check. If the next check fails the "
                "same way, the build stops: change the approach, not a detail.)"
            )
        return problem

    def method_from_code(self, said: str = "") -> str:
        """How the adapter tracks the courier: "browser" when its code uses one, otherwise what
        was said ("api" or "scrape"), "scrape" by default."""
        if guard.uses_browser(self._files.read(f"workers/adapters/{self._key}/adapter.py") or ""):
            return "browser"
        return said if said in ("api", "scrape") else "scrape"

    def verify_now(self) -> str | None:
        """The checks, as finish runs them, outside a step (the service, handing in a version
        whose trial passed)."""
        return self._verify(sorted(self.fixtures))

    def _passed_text(self, text: str) -> str:
        if self.after_pass:
            text = f"{text}\n\n{self.after_pass}"
        notes = self._advice()
        if not notes:
            return text
        shown = "\n- ".join(note[:1500] for note in notes[:8])
        return f"{text}\n\nNotes (none of these is required; fix them only if it is quick):\n- {shown}"

    def _do_run_checks(self, action: Action) -> str:
        problem = self._checked(self._verify(sorted(self.fixtures)))
        result = (
            self._passed_text("All required checks passed. Use finish to hand the work in.")
            if problem is None
            else problem
        )
        if self._probe is not None and not self._probed:
            result += (
                f"\n\nNote: the invented number {self._probe} was not looked up yet. Ask the "
                "courier about it with the same request the adapter makes, and make the adapter raise "
                "ShipmentNotFound for that answer: the trial looks up a made-up number too."
            )
        return result

    def _do_login_refused(self, action: Action) -> str:
        """The courier refuses the stored login: the work stops and the user is asked for a new
        one. Accepted only when there is a login and it was really sent to the courier."""
        if not self._login:
            raise BadAction("no login is stored for this courier, so it cannot have been refused")
        if not self._login_sent:
            raise BadAction(
                "the stored login was not used yet: sign in with the {{login.<field>}} placeholders "
                "first, and use login_refused only if the courier refuses it"
            )
        evidence = action.text("evidence", default="", limit=500)
        self.login_refused = self.hide(" ".join(evidence.split()))[:300] or "no details given"
        return ""

    def _do_no_online_tracking(self, action: Action) -> str:
        """The courier's own site offers no way to track a consignment (Phase 7.1): the work
        stops, the Engine marks the courier and tells its users plainly, and looks again after
        weeks. Refused for a repair (a live courier never loses its tracking by the model's
        word), before any page of its site answered, and while a stored login was not used (the
        tracking may be behind it)."""
        if not self._new_courier:
            raise BadAction("no_online_tracking is only for a new courier; this adapter is being repaired")
        if self._site_pages < 1:
            raise BadAction(
                "look at the courier's site first: open_page or http on an approved address, and "
                "use no_online_tracking only when it offers no tracking"
            )
        if self._login and not self._login_sent:
            raise BadAction(
                "a login is stored: sign in with the {{login.<field>}} placeholders first; the "
                "tracking may be behind the login"
            )
        reason = action.text("reason", default="", limit=500)
        self.no_tracking = self.hide(" ".join(reason.split()))[:300] or "no details given"
        return ""

    def _do_needs_login(self, action: Action) -> str:
        """The courier answers only with a login and none is stored (Phase 6): the build waits
        for one, and the user is asked for exactly these kinds. Refused (Phase 10, B1) once the
        courier already gave a requester's parcel data without anyone's login: values its own
        page or script sends for every visitor are part of its public request."""
        if self._task_mode:
            raise BadAction(
                "no login is stored for a task: the adapter asks the person for what only they have, with "
                "login_required(...) and run_resumed"
            )
        if self._login:
            raise BadAction("a login is stored: if the courier refuses it, use login_refused")
        if self._proven() or self.data_seen_at is not None:
            where = "the trial" if self._proven() else f"an answer from {self.data_seen_at}"
            raise BadAction(
                f"no login is needed: {where} already gave the tracking data of the requester's "
                "number without any login of the user's. Values the courier's own page or script "
                "sends for every visitor (a fixed key, a shared e-mail or account name, a token "
                "it fetches first) are part of its public request, not the user's account: write "
                "them into the adapter, or fetch them on each lookup as the page does, and finish "
                'with "credential": "none"'
            )
        kinds = action.args.get("kinds")
        if not isinstance(kinds, list) or not kinds or len(kinds) > len(CANONICAL_KINDS):
            raise BadAction('"kinds": a list of ' + ", ".join(CANONICAL_KINDS))
        unknown = [str(k)[:40] for k in kinds if k not in CANONICAL_KINDS]
        if unknown:
            raise BadAction(f"unknown kinds {unknown}: use {', '.join(CANONICAL_KINDS)}")
        action.text("why", default="", limit=500)
        self.needs_login = sorted({str(k) for k in kinds})
        return ""

    def _do_needs_host(self, action: Action) -> str:
        """The courier is reached on a host outside its domain (Phase 6): a platform admin
        decides. Never a host the Engine could not approve, nor one already reachable."""
        host = action.text("host", limit=253).strip().lower()
        if self._task_mode:
            raise BadAction(
                "the person approved these sites and no other. If the task cannot be done without that "
                "host, say so with no_online_tracking and name it in the reason"
            )
        action.text("why", default="", limit=500)
        if (
            not psl.public_host(host)
            or not psl.acceptable_domain(psl.registrable(host) or "")
            or psl.paste_or_file_host(host)
        ):
            raise BadAction(
                "not a host that can be approved: a public name under a company's own domain "
                "(no address, internal name, punycode, public suffix, shared hosting, paste or "
                "file-sharing site)"
            )
        if host in self._net.hosts or psl.under(host, self._net.domain):
            raise BadAction(f"{host} is already reachable: use it")
        self.needs_host = host
        return ""

    def _do_read_doc(self, action: Action) -> str:
        """One GET of a page on a host approved for reading (or the user's own link), as plain
        text (Phase 6, M6): no cookies, no login, no custom header, each address once."""
        url = action.text("url", limit=2000).strip()
        link_host = None
        if url == LINK_PLACEHOLDER:
            if self._link is None:
                raise BadAction("there is no link: the user gave none for this courier")
            url, link_host = self._link, self._link_host()
        elif _PLACEHOLDER.search(url):
            raise BadAction(f"read_doc fills nothing in but a whole {LINK_PLACEHOLDER}")
        if url in self._docs_read:
            raise BadAction("this address was read already")
        self._net.spend_doc(url, link_host=link_host)
        self._docs_read.add(url)
        # A client of its own: no cookie of the http action's, no header but Accept.
        transport = self._transport or checked_transport(self._net)
        with httpx.Client(
            timeout=30.0, follow_redirects=False, transport=transport, trust_env=False
        ) as client:
            try:
                response = client.get(url, headers={"accept": "text/html, text/plain, application/json"})
            except (httpx.HTTPError, httpx.InvalidURL, ValueError) as error:
                return f"The request failed: {type(error).__name__}"
        kind = response.headers.get("content-type", "")
        text = response.text
        if "html" in kind or text.lstrip()[:1] == "<":
            text = _plain_text(text)
        text = " ".join(text.split()) if len(text) > _MAX_DOC_CHARS else text
        if len(text) > _MAX_DOC_CHARS:
            text = text[:_MAX_DOC_CHARS] + "\n[... cut ...]"
        hidden = self.hide(text)
        self._note_shown(hidden)
        return self._untrusted("a page approved for reading", f"HTTP {response.status_code}\n\n{text}")

    def _root_cause(self, raw: Any) -> dict[str, str] | None:
        """The agent's root cause (13 record 9), checked; None when it gave none or a malformed
        one. The statement is hidden like everything the agent writes and cut to 200 chars."""
        if not isinstance(raw, dict):
            return None
        category, confidence = raw.get("category"), raw.get("confidence")
        because = raw.get("unproven_because")
        statement = raw.get("statement")
        if category not in ROOT_CAUSE_CATEGORIES or confidence not in ("proven", "probable", "unproven"):
            return None
        if not isinstance(statement, str) or not statement.strip():
            return None
        said = " ".join(self.hide(statement).split())[:200]
        if self._files.leaks.find(said) is not None:
            said = "[withheld]"
        cause = {"category": category, "statement": said, "confidence": confidence}
        if confidence == "unproven":
            cause["unprovenBecause"] = because if because in UNPROVEN_BECAUSE else "no_time"
        return cause

    def _do_query(self, action: Action) -> str:
        """DAF Phase 10 (03 §9.2, 13 §8): one bounded, logged read of the Engine's records about
        this courier. Engine data, shown as untrusted (endpoint paths come from the courier)."""
        if self._querier is None:
            return "Refused: query is available in a repair only."
        preset = action.text("preset", default="", limit=20)
        args = {
            str(k)[:20]: v
            for k, v in list(action.args.items())[:8]
            if k not in ("preset", "why") and isinstance(v, (str, int)) and not isinstance(v, bool)
        }
        answer = self._querier(preset, args)
        text = json.dumps(answer, ensure_ascii=False)[:_MAX_DOC_CHARS]
        return self._untrusted(f"the Engine's records ({preset})", text)

    def _do_finish(self, action: Action) -> str:
        """Hands the work in. How the adapter tracks the courier is read from its code (a
        browser adapter is "browser"), what it said otherwise taken as given; whether the
        courier answers without a login is what the trial proves, not the claim (2026-12-09:
        neither is a reason to refuse the work any more)."""
        summary = action.text("summary", default="no summary given", limit=1000)
        # The version whose trial passed, as it was (2026-12-10): restored by the checks.
        self.keep_passed = action.args.get("keep_passed") is True
        method = action.text("method", default="", limit=20).strip().lower()
        credential = action.text("credential", default="", limit=20).strip().lower()
        raw_kinds = action.args.get("credential_kinds", [])
        kinds = [str(k) for k in raw_kinds if k in CANONICAL_KINDS] if isinstance(raw_kinds, list) else []
        if self._ask_method:
            method = self.method_from_code(method)
        if (personal := self._personal_problem()) is not None:
            return personal
        self.claimed_credential = credential if self._ask_method and credential in _CREDENTIAL_MODES else None
        try:
            problem = self._checked(self._verify(sorted(self.fixtures)))
        finally:
            self.claimed_credential = None
            self.keep_passed = False
        if problem is not None:
            # What the model meant by finishing, in the log (2026-12-09: a build finished three
            # times at steps 1-3 without writing anything, and nothing said why): cut, with
            # every login, answer, personal detail and known number hidden.
            said = self.hide(self._invent(summary))
            for number in sorted(set(self._known()), key=len, reverse=True):
                said = re.sub(re.escape(number), "[number]", said, flags=re.IGNORECASE)
            said = " ".join(said.split())[:300]
            if self._files.leaks.find(said) is not None:
                # Real data of the courier's (the same check as for what is committed): not
                # logged (review of 2026-12-10).
                said = "[withheld]"
            log.info(
                "finish_refused", adapter=self._key, summary=said,
                problem=problem.splitlines()[0][:120] if problem else "",
            )  # fmt: skip
            return "Not finished, the checks do not pass yet:\n" + problem
        self.summary = summary.strip()[:300] or "no summary given"
        self.root_cause = self._root_cause(action.args.get("root_cause"))
        self.method = method if self._ask_method else None
        if self._ask_method:
            self.credential = credential if credential in _CREDENTIAL_MODES else None
            self.credential_kinds = sorted(set(kinds))
        return ""


class _TextOnly(html.parser.HTMLParser):
    """The text of a page, without its scripts and styles."""

    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.parts: list[str] = []
        self._skip = 0

    def handle_starttag(self, tag: str, attrs: Any) -> None:
        if tag in ("script", "style", "noscript", "template"):
            self._skip += 1

    def handle_endtag(self, tag: str) -> None:
        if tag in ("script", "style", "noscript", "template") and self._skip:
            self._skip -= 1

    def handle_data(self, data: str) -> None:
        if not self._skip:
            self.parts.append(data)


def _plain_text(page: str) -> str:
    parser = _TextOnly()
    with contextlib.suppress(Exception):
        parser.feed(page)
        parser.close()
    return "\n".join(line.strip() for line in "".join(parser.parts).splitlines() if line.strip())
