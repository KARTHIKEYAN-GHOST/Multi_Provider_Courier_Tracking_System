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
import html
import html.entities
import io
import json
import re
import time
import tokenize
import unicodedata
import urllib.parse
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Any, Protocol

import httpx
import structlog

from .. import guard
from ..engine import EngineUnavailable, Question, QuestionRefused
from ..guard import TESTS
from ..scrub import ADDRESS_PLACEHOLDER, PERSON_PLACEHOLDER, PHONE_PLACEHOLDER, scrub_all
from .actions import Action, BadAction
from .browser import PAGE_LINES, Browser, BrowserUnavailable
from .net import Net, NetRefused, checked_transport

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
_READABLE = ("courier-adapters/adapters/", "courier-adapters/tests/", "courier-adapters/courier_adapter_sdk/")
_SENT_HEADERS = frozenset({"accept", "content-type", "x-requested-with", "referer", "origin"})
#: Sent only when the value is made from the stored login's placeholders, never with a key
#: the agent found somewhere (for example in a page's script).
_LOGIN_HEADERS = frozenset({"authorization", "x-api-key", "api-key"})
#: How much of a request the browser's gate looks through for a secret, and how many base64
#: runs in it are read back (a page's request can be large; the gate must stay quick).
_MAX_SECRET_SCAN = 200_000
_MAX_BASE64_RUNS = 200
_BASE64_RUN = re.compile(r"[A-Za-z0-9+/_-]{8,}={0,2}")
#: ``{{login.<field>}}`` (the stored login) and ``{{answer.<name>}}`` (what a person answered).
_PLACEHOLDER = re.compile(r"\{\{(login|answer)\.([A-Za-z0-9_]{1,40})\}\}")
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

#: Asking a person (``ask_person``): at most this many questions per task, each waited for at
#: most this long, the answer looked for this often; a CAPTCHA picture at most this large.
MAX_QUESTIONS = 3
QUESTION_WAIT_S = 15 * 60
QUESTION_POLL_S = 5.0
MAX_PICTURE_BYTES = 100_000
_ASK_KINDS = ("otp", "captcha", "login")
_FIELD_NAME = re.compile(r"[a-z][a-z0-9_]{0,31}")

DESCRIPTION = """\
open_page    {"url": "..."}                      open an approved address in the browser
click        {"selector": "<CSS selector>"}       click a button or link on the open page
type         {"selector": "...", "text": "..."}   fill an input of the open page
select       {"selector": "...", "value": "..."}  choose an option of a select box
look         {}                                   describe the open page again, with new requests
page_html    {"selector": "..."}                  HTML of the open page (selector optional)
http         {"method": "GET|POST", "url": "...", "form": {...}, "json": {...}, "headers": {...}}
                                                  one request without the browser (form/json/headers optional)
save_page    {"name": "result_page", "source": "page|http", "tracking_number": "..."}
                                                  keep the open page, or the last http answer, on this machine
                                                  (never committed); give the consignment number you used
read_local   {"name": "result_page"}              read a kept page again
write_fixture {"name": "delivered", "ext": "html|json|txt|xml", "content": "...", "imitates": "<kept page>",
              "tracking_number": "<invented, default TRACKING0001>"}
                                                  write a test fixture: the same structure as the kept page,
                                                  every value invented; the only fixtures that are committed
list_files   {}                                   the adapter's files, invented fixtures, kept pages
read_file    {"path": "..."}                      a file under courier-adapters/
write_file   {"path": "...", "content": "..."}    create or replace one of the adapter's files (whole file)
run_checks   {}                                   code rules, ruff, mypy and the adapter's tests
ask_person   {"kind": "otp|captcha|login", "prompt": "...", "fields": [{"name": "...", "label": "...",
              "secret": true}], "selector": "..."}
                                                  ask a person for what only a person can give (see the
                                                  note below); waits up to 15 minutes for the answer
finish       {"summary": "<one sentence>", "method": "api|scrape"}
                                                  hand the work in; it is accepted only if the checks pass.
                                                  "method" (new couriers): how your adapter tracks it
hide_personal {"values": ["<a name>", "<an address>", "<a phone>"]}
                                                  real couriers only (see the note): replace each person's
                                                  details you saw with invented ones in every fixture
login_refused {"evidence": "<what the courier said>"}
                                                  stop: the courier refuses the stored login itself (only
                                                  after signing in with it; see the login note)"""

LOGIN_NOTE = """\
A login for this courier is stored, and you may use it to log in while you work: write
{{{{login.<field>}}}} wherever the value belongs: in an http url, header, form or json value, in
open_page, or in the text of type. Fields: {fields}. You never see the values: they are filled
in when the request is sent, and shown as the placeholder in everything you read back. In the
adapter's code, read the login with `secret = await ctx.credentials()` (secret["<field>"]); in
tests and fixtures use made-up values. Also sign in once with a made-up wrong password, to see
what a refused login looks like: the adapter raises AuthInvalid for it (never SchemaDrift), and a
test checks that.
If the courier refuses the stored login itself (its sign-in says the email or password is wrong,
or the account is locked or disabled), the adapter cannot be built or checked with it: use
login_refused with the courier's words, and stop. The user is then asked for a new login, and
the work starts again by itself. Never use it for a wrong one-time code or CAPTCHA, a slow or
broken page, or a login you only typed wrong yourself (check the placeholders first)."""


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
only that element is shown to the person, never the whole page), or a sign-in the stored login
cannot give ("login",
with "fields": 1 to 8 of {"name": "username", "label": "User name", "secret": false}; secret is
true by default). Never use it to get around a block, for anything you could find out yourself,
or to have the person type the stored login. At most 3 questions per task. You never see the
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
    ) -> None:
        self._files, self._key, self._net, self._verify = files, key, net, verify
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
        #: "api" or "scrape", as the agent said when its work was accepted.
        self.method: str | None = None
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
        self._rebuild()
        # The browser's gate asks the net whether what a page sends carries a secret.
        if net.carries_secret is None:
            net.carries_secret = self.carries_secret
        # Connections go only to the address the net checked when connecting (DNS rebinding).
        self._http = httpx.Client(
            timeout=30.0,
            follow_redirects=False,
            transport=transport or checked_transport(net),
            trust_env=False,
        )
        self._last_http: tuple[str, str, str] | None = None  # content type, body, address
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
        try:
            result = handler(action)
        except (NetRefused, BrowserUnavailable) as error:
            return self.hide(f"Refused: {error}"), False
        except BadAction as error:
            raise BadAction(self.hide(str(error))) from None
        if action.name == "finish":
            return self.hide(result), result == ""
        if action.name == "login_refused" and self.login_refused is not None:
            return "", True
        return self.hide(result), False

    # ------------------------------------------------------------------ the login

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
        return found + list(self._answered)

    def _rebuild(self) -> None:
        """Makes the finders of ``hide`` for the values known now, and tells the workspace's
        list of real data (``leaks``) about them."""
        self._hidden = self._variants()
        self._pieces: dict[str, str] = {}
        who = self._who()
        self._files.leaks.add_values((value, shown in who) for shown, value in self._secret_values())
        for value, shown in self._hidden:
            if shown in who:
                # Who signs in (an email, a user name) is hidden whole, but not piece by piece:
                # its pieces are ordinary words. "secure" of ops@demo-secure.example turned the
                # tracking address /secure/track into /{{login.email}}/track, and a login at
                # the courier's own domain would hide the courier's name (2026-12-07).
                continue
            for start in range(len(value) - _PIECE + 1):
                self._pieces.setdefault(value[start : start + _PIECE].lower(), shown)

    def _variants(self) -> list[tuple[str, str]]:
        """Each login value as it may appear in an answer, longest first, with its placeholder.

        ``hide`` finds them all, overlapping ones too, before it replaces anything, so neither
        a value nor a placeholder can take characters the other needs (bug fixes 4b: a
        placeholder matched first kept the value "}abc" in "{{login.pw}}abc"). A value shorter
        than ``_MIN_HIDDEN`` is found only as a whole word, and a number of that size not as
        part of a version such as HTTP/1.1. Longer values are found in any case."""
        found: dict[str, str] = {}
        short: dict[str, str] = {}
        for shown, value in self._secret_values():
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
        return untrusted(self.hide(title), hidden)

    def _page_shown(self, title: str, described: str) -> str:
        """What the browser described, shown: its page's data (``page_data``, a node per
        line) is the real data of it, with its hidden fields' long values."""
        data = getattr(self._browser, "page_text", None)
        if not isinstance(data, str):
            return self._untrusted(title, described, seen="text/plain")
        values = getattr(self._browser, "page_hidden", None)
        machinery = [value for value in values if isinstance(value, str)] if isinstance(values, list) else []
        return self._untrusted(title, described, seen=PAGE_LINES, data=data, machinery=machinery)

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
        """``text`` with each placeholder replaced by the login value (for the trial run)."""
        return self._fill(text)

    def _fill(self, text: str) -> str:
        """``text`` with each placeholder replaced by the login value."""
        return self._fill_report(text)[0]

    def _fill_report(self, text: str) -> tuple[str, bool]:
        """``text`` with each placeholder replaced, and whether any was a login or answer value
        (Phase 4: such a request goes only to the hosts secrets may go to)."""
        filled = False

        def value(match: re.Match[str]) -> str:
            nonlocal filled
            filled = True
            return self._replace_placeholder(match)

        return _PLACEHOLDER.sub(value, text), filled

    def _fill_any_report(self, value: Any) -> tuple[Any, bool]:
        if isinstance(value, str):
            return self._fill_report(value)
        if isinstance(value, dict):
            pairs = {str(k): self._fill_any_report(v) for k, v in value.items()}
            return {k: v for k, (v, _) in pairs.items()}, any(f for _, f in pairs.values())
        if isinstance(value, list):
            items = [self._fill_any_report(v) for v in value]
            return [v for v, _ in items], any(f for _, f in items)
        return value, False

    def carries_secret(self, text: str) -> bool:
        """Whether ``text`` holds a login or answer value, in any of the encodings a page or a
        request may write it in (the browser's gate asks this of what a page sends), base64
        included (``Authorization: Basic`` of "user:password"). Values under four characters
        are too short to tell apart from ordinary text and are left to the placeholders."""
        values = [value for _, value in self._secret_values() if len(value) >= 4]
        if not values or not text:
            return False
        text = text[:_MAX_SECRET_SCAN]
        texts = [text.lower()]
        # Base64 runs, read back (at most a few hundred, of a bounded text).
        for run in _BASE64_RUN.findall(text)[:_MAX_BASE64_RUNS]:
            padded = run + "=" * (-len(run) % 4)
            with contextlib.suppress(binascii.Error, ValueError):
                texts.append(base64.b64decode(padded, altchars=b"-_" if "-" in run or "_" in run else None)
                             .decode("utf-8", "ignore").lower())  # fmt: skip
        forms = {form.lower() for value in values for form in encodings(value)}
        return any(form in candidate for candidate in texts for form in forms)

    def _replace_placeholder(self, match: re.Match[str]) -> str:
        kind, name = match.group(1), match.group(2)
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
        filled, secret = self._fill_report(url)
        if secret and not self._net.allowed(filled, secret=True):
            # A login or answer in the address: only where secrets may go (Phase 4, H1).
            raise NetRefused(self._secret_refusal())
        return self._page_shown("the page", browser.open(filled))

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
        filled, secret = self._fill_report(typed)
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

    def _do_look(self, action: Action) -> str:
        return self._page_shown("the page", self._need_browser().describe())

    def _do_page_html(self, action: Action) -> str:
        selector = action.args.get("selector")
        html = self._need_browser().html(selector if isinstance(selector, str) and selector.strip() else None)
        return self._untrusted("HTML of the page", html, seen="text/html")

    # ------------------------------------------------------------------ plain HTTP

    def _do_http(self, action: Action) -> str:
        method = action.text("method", default="GET", limit=10).upper()
        if method not in ("GET", "POST"):
            raise BadAction("the http action supports GET and POST")
        url = action.text("url")
        form, body, headers = (action.args.get(k) for k in ("form", "json", "headers"))
        if form is not None and not isinstance(form, dict):
            raise BadAction('"form" must be an object of field names and values')
        self._note_sent(url=url, fields=[form, body])
        url, secret = self._fill_report(url)
        sent: dict[str, str] = {}
        for name, value in headers.items() if isinstance(headers, dict) else []:
            if str(name).lower() in _SENT_HEADERS or (
                str(name).lower() in _LOGIN_HEADERS and _PLACEHOLDER.search(str(value))
            ):
                sent[str(name)], filled = self._fill_report(str(value)[:500])
                secret = secret or filled
        (form, form_secret), (body, body_secret) = self._fill_any_report(form), self._fill_any_report(body)
        # A login or answer goes only to the hosts secrets may go to (Phase 4, critique H1);
        # the rest of the courier's domain gets requests without them.
        self._net.spend(url, secret=secret or form_secret or body_secret)
        try:
            response = self._http.request(
                method, url, headers=sent,
                data={str(k): str(v) for k, v in form.items()} if form else None,
                json=body if body is not None and not form else None,
            )  # fmt: skip
        except (httpx.HTTPError, httpx.InvalidURL, ValueError) as error:
            # InvalidURL is no HTTPError, and a header that is not ASCII or JSON with NaN raise
            # ValueError: each ended the whole task (bug fixes 4b).
            return f"The request failed: {type(error).__name__}"
        text = response.text
        self._last_http = (response.headers.get("content-type", ""), text, str(response.request.url))
        lines = [f"HTTP {response.status_code}", f"content-type: {response.headers.get('content-type', '')}"]
        if "location" in response.headers:
            lines.append(f"location: {response.headers['location'][:300]} (redirects are not followed)")
        if "set-cookie" in response.headers:
            lines.append("the answer sets cookies: " + ", ".join(sorted(response.cookies.keys()))[:300])
        shown = text if len(text) <= 15_000 else text[:15_000] + "\n[... cut ...]"
        hidden = self.hide(text)
        self._note_shown(hidden)
        self._files.leaks.add_seen_page(hidden, response.headers.get("content-type", ""))
        return self._untrusted("the server's answer", "\n".join(lines) + "\n\n" + shown)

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
        shown = text if len(text) <= 30_000 else text[:30_000] + "\n[... cut ...]"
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
        if not imitates and self.local:
            return (
                'Not written: say which kept page it imitates ("imitates": one of '
                f"{', '.join(sorted(self.local))})"
            )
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
            raise BadAction("only files under courier-adapters/ (adapters, tests, the SDK) can be read")
        content = self._files.read(path)
        if content is None:
            return f"There is no file {path}."
        return f"=== {path} ===\n" + (
            content if len(content) <= 30_000 else content[:30_000] + "\n[... cut ...]"
        )

    def _do_write_file(self, action: Action) -> str:
        path = action.text("path", limit=300).strip().lstrip("/")
        content = action.text("content", default="", limit=_MAX_FILE_CHARS)
        if guard.kind_of(path, self._key) is None:
            allowed = f"{guard.ADAPTERS}/{self._key}/*.py, " + ", ".join(guard.test_paths(self._key))
            return f"Not written: only these files may be written: {allowed}"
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
            return (
                f"Nobody answered in time{note}. Go on without the answer, or finish (or stop) if "
                "the work cannot be done without it."
            )
        names = self._take(question, answer)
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

    def _do_run_checks(self, action: Action) -> str:
        problem = self._verify(sorted(self.fixtures))
        return "All checks passed. Use finish to hand the work in." if problem is None else problem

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

    def _do_finish(self, action: Action) -> str:
        summary = action.text("summary", default="no summary given", limit=1000)
        method = action.text("method", default="", limit=20).strip().lower()
        if self._ask_method and method not in ("api", "scrape"):
            return (
                'Not finished: also say how your adapter tracks this courier, "method": "api" (it '
                "uses an interface the courier offers for programs, usually with an API key) or "
                '"scrape" (it reads what the courier\'s website shows or loads)'
            )
        if (personal := self._personal_problem()) is not None:
            return personal
        problem = self._verify(sorted(self.fixtures))
        if problem is not None:
            return "Not finished, the checks do not pass yet:\n" + problem
        self.summary = summary.strip()[:300] or "no summary given"
        self.method = method if self._ask_method else None
        return ""
