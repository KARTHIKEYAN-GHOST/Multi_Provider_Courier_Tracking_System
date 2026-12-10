"""What must never reach GitHub: the real data a task has seen.

The repository is public. The agent reads real courier answers while it works; those pages
stay on this machine (``Toolbox.keep_local``), and the fixtures that are committed are
invented by the agent (``write_fixture``). This module is the list the one choke point
(``Workspace.commit``) checks everything against before it is committed or proposed: every
file, the commit message, the pull request's title and body, and the branch's name.

What it looks for:

  * the task's tracking numbers: as written, in any case, with spaces, dashes, dots or
    slashes between their characters, their digits alone, reversed, in Base64 or in hex;
  * login values and what people answered (``ask_person``): whole, in every way a page or a
    request may write them, and a 12-character piece of a secret (not of who signs in: the
    pieces of an email address are ordinary words, and its domain is often the courier's);
  * the details of people named with ``hide_personal``;
  * 40 characters in a row of a kept page's data: its text nodes that hold a digit or a
    string the courier returned (not its fixed labels, headings and footer, which an invented
    copy of the same structure keeps: a year or a small count in a label is no data);
  * a kept page's short cells of data (a date, a phone, a pincode, a weight: a table's cells
    and JSON's values are mostly shorter than 40 characters): three of one page in a text,
    or one holding eight digits in a row (a phone, a reference number, with or without spaces,
    dashes, dots, plus signs or brackets between them; not a date) on its own, and that number
    alone out of it ("AWB No: 1234567890"), written with or without them (not a code
    of one word with at most four digits, "STS_101": the adapter's table maps it, and an
    invented copy keeps it; a value the page's records repeat is still one record's data,
    a consignee's phone and address in every piece);
  * the same of every answer the agent was shown (``add_seen_page``: an http answer, a page
    in the browser), whether or not it kept it;
  * the same of a long hidden value that is JSON (a result an ASP.NET page keeps in a hidden
    field): its values are cells as an answer's are;
  * a place, a description or an unmapped status the adapter read from a real answer.

What the repository shows anyway is no leak: a login value, a place or a piece of a secret that
is part of the adapter's key or an approved host (``add_hosts``), which every path names; a run,
a cell or a place the base branch's adapters and tests hold already (``add_public``).

Numbers are also found with everything between their characters removed (two string literals
side by side, a ``+`` between them) and in text with its escapes decoded (``\\x31``, ``\\u0031``,
``&#49;``). Built at run time (``chr(49)``, arithmetic) they are not: that is beyond what a text
search can see, and the pull request's review is the last check.

``find`` says which kind it found, never the value: its answer is shown to the model, and
goes into a task's failure report.
"""

from __future__ import annotations

import array
import base64
import bisect
import html.parser
import json
import re
from collections.abc import Iterable

from .agent.browser import PAGE_LINES
from .agent.tools import _pattern_of, encodings

#: A number with fewer letters and digits than this is matched as a whole word only.
_MIN_NUMBER = 6
#: Pieces of a secret this long are found too (a line cut short leaves one).
_PIECE = 12
#: Values shorter than this are not looked for at all: they are found by chance in any file.
_MIN_VALUE = 4
#: Values shorter than this are looked for as whole words only.
_WORD_VALUE = 8
#: Runs of a kept page's data this long are found.
_WINDOW = 40
#: Strings the courier returned at least this long are found.
_MIN_RESULT = 6
#: A kept page's cells of data at least this long are found (whole), ...
_MIN_CELL = 6
#: ... when this many of one page are in a text, ...
_CELLS = 3
#: ... or on their own, when they hold this many digits in a row, also with spaces, dashes,
#: dots, plus signs or brackets between them ("98765 43210", "+91 (98765) 43210"); not a
#: date's. Such a number is also found alone, out of its cell ("AWB No: 1234567890"), however
#: either side writes it between its digits.
_LONG = 8
_LONG_DIGITS = re.compile(rf"\d{{{_LONG}}}")
_LONG_RUNS = re.compile(rf"\d{{{_LONG},}}")
_PHONE = 10
_DIGIT_JOINS = re.compile(r"(?<=\d)[\s.+()-]+(?=\d)")
#: A cell that is an address (a link, a path): the adapter's code names the courier's
#: addresses, and a number in one is an id it posts, no one's data.
_ADDRESS = re.compile(r"(?:[a-z][a-z0-9+.-]*://|/)\S*")
_DATES = re.compile(r"(?<!\d)\d{1,4}([-./])\d{1,2}\1\d{1,4}(?!\d)")
#: Numbers this long are also found with everything between their characters removed.
_MIN_SQUEEZED = 8
#: Answers the agent was shown (``add_seen_page``): how many are remembered, how much of each.
_MAX_SEEN, _MAX_SEEN_CHARS = 40, 200_000
#: Runs are found through pieces of this many characters taken every ``_STEP`` characters of a
#: page's node: every run of ``_WINDOW`` holds one whole. Only their hashes are stored (a page
#: of 200,000 characters is about 12,000 of them, not 200,000 strings of 40).
_GRAM = 24
_STEP = _WINDOW - _GRAM + 1
#: The base branch's adapters and tests: public already (``add_public``), at most this much.
_MAX_PUBLIC_CHARS = 8_000_000
#: How many pieces' answers of a scan of it are remembered.
_MAX_PUBLIC_CACHE = 50_000
#: Between the characters of a written number: what people and pages put there.
_SEPARATORS = re.compile(r"[\s\-_./]+")
_SPACES = re.compile(r"\s+")
#: What the scrubbing put into a kept page: no data of its own (a label holding one is a label).
_PLACEHOLDERS = re.compile(r"tracking0001|9000000000|person@example\.com")
_DIGITS = re.compile(r"\d+")
_WORDS = re.compile(r"[^\W\d_]{2,}")
_ESCAPES = re.compile(r"\\x([0-9a-fA-F]{2})|\\u([0-9a-fA-F]{4})|\\U([0-9a-fA-F]{8})|\\([0-7]{1,3})")


def _alnum(text: str) -> str:
    return "".join(char for char in text if char.isalnum()).casefold()


def _normal(text: str) -> str:
    """Whitespace collapsed and case folded: how runs of text are compared."""
    return _SPACES.sub(" ", text).strip().casefold()


def _decoded(text: str) -> str:
    """``text`` with Python's and HTML's character escapes decoded: a number written as
    ``\\x31`` or ``&#49;`` reads as itself."""

    def char(match: re.Match[str]) -> str:
        hexadecimal = match.group(1) or match.group(2) or match.group(3)
        code = int(hexadecimal, 16) if hexadecimal else int(match.group(4), 8)
        return chr(code) if code < 0x110000 else match.group(0)

    return html.unescape(_ESCAPES.sub(char, text))


def _is_data(node: str) -> bool:
    """Whether a kept page's (normalised) text node holds data, by its digits: dates, times,
    weights, phones, pincodes. A label's only number, a year or a small count ("© 2025 Demo
    Courier Limited", "Track up to 25 shipments"), is no data: an invented copy keeps it. Nor
    is a code of one word with at most four digits ("STS_101", "DLV-001"): a status code the
    adapter's table maps, which an invented copy keeps too."""
    groups = _DIGITS.findall(_PLACEHOLDERS.sub("", node))
    if not groups:
        return False
    if not _SPACES.search(node) and sum(map(len, groups)) <= 4:
        return False
    if len(groups) == 1 and len(_WORDS.findall(node)) >= 2:
        only = groups[0]
        if len(only) <= 2 or (len(only) == 4 and only[:2] in ("19", "20")):
            return False
    return True


def _holds_long_number(cell: str) -> bool:
    """Whether a cell holds ``_LONG_DIGITS`` (a phone, a reference number), written with
    separators or not. A date's digits are no number ("12-11-2026" is not "12112026")."""
    text = _DATES.sub("|", _PLACEHOLDERS.sub("", cell))
    return bool(_LONG_DIGITS.search(_DIGIT_JOINS.sub("", text)))


def _long_numbers(cell: str) -> list[str]:
    """The runs of ``_LONG`` digits or more a cell holds, with what is between their digits
    removed ("Mobile No: 98765 43210" holds "9876543210"): not a date's, not an address's.
    A longer run's last ``_PHONE`` digits too: a phone copied without its country's code."""
    if _ADDRESS.fullmatch(cell):
        return []
    text = _DATES.sub("|", _PLACEHOLDERS.sub("", cell))
    runs = _LONG_RUNS.findall(_DIGIT_JOINS.sub("", text))
    return runs + [run[-_PHONE:] for run in runs if len(run) > _PHONE]


def _base64_cores(value: str) -> set[str]:
    """The Base64 characters that stand for ``value`` wherever it starts in a longer text:
    at each of the three positions a byte can have in a group of three."""
    data = value.encode()
    cores: set[str] = set()
    for offset in range(3):
        encoded = base64.b64encode(b"\0" * offset + data).decode()
        # Character j holds bits 6j to 6j+5: only those wholly inside the value's bytes.
        first = next(j for j in range(len(encoded)) if (6 * j) // 8 >= offset)
        last = max((j for j in range(len(encoded)) if (6 * j + 5) // 8 <= offset + len(data) - 1), default=-1)
        core = encoded[first : last + 1]
        if len(core) >= _MIN_NUMBER:
            cores |= {core, core.replace("+", "-").replace("/", "_")}
    return cores


#: Fields whose ``value`` a person sees: a read-only textbox showing a result. Not a list's
#: option's (its text is what is shown), nor a box's or a button's value, a hidden field's or
#: a password's: form machinery the adapter posts, like a field's name.
_VALUE_TAGS = frozenset({"input", "textarea"})
_UNSEEN_TYPES = frozenset({"hidden", "password", "checkbox", "radio", "submit", "button", "image", "reset"})
#: A hidden value this long is no id the adapter posts but data: a result as JSON, ASP.NET's
#: ``__VIEWSTATE`` (Base64 of the controls' state, often their texts).
_HIDDEN_DATA = 40
_BASE64 = re.compile(r"[A-Za-z0-9+/]+={0,2}")
_PRINTABLE = re.compile(r"[^\x00-\x1f\x7f-\x9f\ufffd]{4,}")


def hidden_runs(value: str) -> list[str]:
    """What a hidden field's ``value`` holds that is data, for the run check (and, when it is
    JSON, its values as cells: ``_hidden_leaves``; a short value is an id the adapter posts,
    never looked for): nothing when it is shorter than
    ``_HIDDEN_DATA``; else the value, and when it is Base64 that decodes cleanly (a
    ``__VIEWSTATE``), the texts it holds, joined."""
    value = value.strip()
    if len(value) < _HIDDEN_DATA:
        return []
    runs = [value]
    if _BASE64.fullmatch(value):
        try:
            data = base64.b64decode(value, validate=True)
        except ValueError:
            data = b""
        text = " ".join(_PRINTABLE.findall(data.decode("utf-8", errors="replace")))
        if len(text) >= _WINDOW:
            runs.append(text)
    return runs


class _TextNodes(html.parser.HTMLParser):
    """The text of a page, outside its scripts and styles, node by node, and the values of its
    fields (an ASP.NET page shows its results in read-only textboxes); and its hidden fields'
    long values (``hidden_runs``)."""

    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.nodes: list[str] = []
        self.hidden: list[str] = []
        self._skipping = 0

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        if tag in ("script", "style"):
            self._skipping += 1
        elif tag in _VALUE_TAGS and not self._skipping:
            named = dict(attrs)
            value = named.get("value")
            kind = (named.get("type") or "").casefold()
            if not value or not value.strip():
                return
            if kind == "hidden":
                self.hidden += hidden_runs(value)
            elif kind not in _UNSEEN_TYPES:
                self.nodes.append(value)

    def handle_endtag(self, tag: str) -> None:
        if tag in ("script", "style") and self._skipping:
            self._skipping -= 1

    def handle_data(self, data: str) -> None:
        if not self._skipping and data.strip():
            self.nodes.append(data)


def _json_leaves(value: object, keys: bool) -> list[str]:
    found: list[str] = []
    pending = [value]
    while pending:
        item = pending.pop()
        if isinstance(item, str):
            found.append(item)
        elif isinstance(item, (int, float)) and not isinstance(item, bool):
            found.append(str(item))  # a phone or a pincode is often a JSON number
        elif isinstance(item, dict):
            pending.extend(item.values())
            if keys:
                found.extend(str(key) for key in item)
        elif isinstance(item, list):
            pending.extend(item)
    return found


def _hidden_leaves(runs: Iterable[str]) -> list[str]:
    """The leaves of the hidden values (``hidden_runs``) that are JSON, as a JSON answer's
    (its values, not its keys): a value of one is data, copied alone or laid out anew."""
    leaves: list[str] = []
    for run in runs:
        try:
            leaves += _json_leaves(json.loads(run), False)
        except ValueError:
            continue
    return leaves


def text_nodes(body: str, kind: str, *, keys: bool = True) -> list[str]:
    """The pieces of a kept page that hold its data: JSON's strings and numbers (and its keys
    unless ``keys`` is false: an invented copy keeps them), or a page's text nodes."""
    return _read(body, kind, keys)[0]


def _read(body: str, kind: str, keys: bool) -> tuple[list[str], list[str]]:
    """``text_nodes``, and a page's hidden fields' ``hidden_runs``. A browser's page data
    (``PAGE_LINES``) is a node per line: each cell of a table it showed is one."""
    if kind == PAGE_LINES:
        return body.splitlines(), []
    if "json" in kind:
        try:
            return _json_leaves(json.loads(body), keys), []
        except ValueError:
            pass
    if "<" in body[:2000]:
        parser = _TextNodes()
        try:
            parser.feed(body)
            parser.close()
        except (AssertionError, ValueError):  # a page too broken to read: every line instead
            return body.splitlines(), []
        return parser.nodes, parser.hidden
    return body.splitlines(), []


class Leaks:
    """The real data of one task, and where a text holds some of it."""

    def __init__(self) -> None:
        #: (label, letters and digits, digits only) of each known tracking number.
        self._numbers: list[tuple[str, str, str]] = []
        self._short_numbers: list[tuple[str, re.Pattern[str]]] = []
        self._encoded_numbers: list[tuple[str, set[str]]] = []
        #: Each login or answer value: its written forms (case folded); a short one as a word.
        #: (form, the value it is of) pairs, so a value the repository names anyway is dropped.
        self._value_forms: dict[str, str] = {}
        self._value_words: list[tuple[re.Pattern[str], str]] = []
        self._value_pieces: set[str] = set()
        self._seen_values: set[tuple[str, bool]] = set()
        self._hosts: set[str] = set()
        self._personal: dict[str, re.Pattern[str]] = {}
        #: Kept and shown pages: what a find calls them -> their text nodes (normalised).
        self._pages: dict[str, list[str]] = {}
        #: Their hidden fields' long values (``hidden_runs``, normalised): data, digits or not.
        self._hidden: set[str] = set()
        #: Each page's nodes of data (``_indexed``): which, joined (a run is looked for in it),
        #: and the hashes of their ``_GRAM`` pieces -> the pages holding them (bits).
        self._indexed: dict[str, set[int]] = {}
        self._joined: dict[str, str] = {}
        self._grams: dict[int, int] = {}
        self._order: list[str] = []
        #: The base branch's adapters and tests (normalised): a run, a cell or a string the
        #: courier returned that they hold is public already.
        self._public = ""
        #: The hashes of its ``_GRAM`` pieces every ``_STEP`` characters (sorted): a run it
        #: holds holds one of them, so most runs are told apart without a scan of it all.
        self._public_grams: array.array[int] = array.array("q")
        #: What a scan of it found, per piece looked for (at most ``_MAX_PUBLIC_CACHE``).
        self._public_found: dict[str, bool] = {}
        #: Kept pages' short cells of data: their first characters -> (cell, page) pairs.
        self._cells: dict[str, list[tuple[str, str]]] = {}
        #: The long numbers their cells hold (``_long_numbers``): their first ``_LONG``
        #: digits -> (number, page) pairs.
        self._long: dict[str, list[tuple[str, str]]] = {}
        self._seen = 0
        self._results: set[str] = set()

    # ------------------------------------------------------------------ what is known

    def add_numbers(self, numbers: Iterable[str | None]) -> None:
        """Tracking numbers of the task (the trial's, the samples', those the agent used)."""
        for raw in numbers:
            number = str(raw or "").strip()[:100]
            letters = _alnum(number)
            if not letters or any(letters == known for _, known, _ in self._numbers):
                continue
            label = f"trial number {len(self._numbers) + 1}"
            digits = "".join(char for char in letters if char.isdigit())
            self._numbers.append((label, letters, digits))
            if len(letters) < _MIN_NUMBER:
                self._short_numbers.append(
                    (label, re.compile(rf"(?<![^\W_]){re.escape(letters)}(?![^\W_])", re.IGNORECASE))
                )
                continue
            forms = set()
            for written in {number, number.upper(), number.lower()}:
                forms |= _base64_cores(written)
                forms |= {written.encode().hex(), written.encode().hex().upper()}
            if letters != number:
                # Phase 7: a number with spaces or symbols ("IND 67101/A") is also written
                # percent-encoded, with "+" for spaces, HTML-escaped or in NFKC form, where
                # its letters and digits alone no longer stand together.
                forms |= encodings(number)
            self._encoded_numbers.append((label, forms))

    def add_hosts(self, hosts: Iterable[str]) -> None:
        """The approved hosts and the adapter's key: names every path, title or branch of the
        task holds anyway. A login value, a piece of a secret or a place that is part of one is
        no leak (a client id that is the courier's code, a place in the courier's name)."""
        self._hosts |= {host.casefold() for host in hosts if host}
        self._value_pieces = {piece for piece in self._value_pieces if not self._in_host(piece)}
        self._value_forms = {
            form: value for form, value in self._value_forms.items() if not self._in_host(value)
        }
        self._value_words = [
            (pattern, value) for pattern, value in self._value_words if not self._in_host(value)
        ]
        results = {result for result in self._results if not self._in_host(result)}
        if results != self._results:
            self._results = results
            self._reindex()

    def _in_host(self, piece: str) -> bool:
        return any(piece in host for host in self._hosts)

    def add_values(self, values: Iterable[tuple[str, bool]]) -> None:
        """Login values and what people answered: (value, whether it says who signs in)."""
        for value, identifier in values:
            if len(value) < _MIN_VALUE or (value, identifier) in self._seen_values:
                continue
            self._seen_values.add((value, identifier))
            folded = value.casefold()
            forms = {form.casefold() for form in encodings(value)}
            if self._in_host(folded):
                pass  # the repository names it anyway
            elif len(value) < _WORD_VALUE:
                self._value_words += [
                    (re.compile(rf"(?<![^\W_]){re.escape(form)}(?![^\W_])", re.IGNORECASE), folded)
                    for form in forms
                ]
            else:
                self._value_forms.update(dict.fromkeys(forms, folded))
            if not identifier and len(value) >= _PIECE:
                self._value_pieces |= {
                    piece
                    for start in range(len(folded) - _PIECE + 1)
                    if not self._in_host(piece := folded[start : start + _PIECE])
                }

    def add_personal(self, values: Iterable[str]) -> None:
        """The details of people the agent named with ``hide_personal``."""
        for value in values:
            if value not in self._personal:
                self._personal[value] = _pattern_of(value)

    def add_real_page(self, name: str, body: str, kind: str) -> None:
        """A page kept on this machine: runs of its data, and its cells of data, are never
        committed."""
        label = f"kept page {name}"
        again = label in self._pages
        nodes, hidden = _read(body, kind, True)
        self._pages[label] = [node for node in map(_normal, [*nodes, *self._hiding(hidden)]) if node]
        self._add_cells(label, [*text_nodes(body, kind, keys=False), *_hidden_leaves(hidden)], first=True)
        if again:  # a page kept again under its name: its old runs go
            self._reindex()
        else:
            self._index(label)

    def add_seen_page(self, body: str, kind: str, hidden: Iterable[str] = ()) -> None:
        """An answer the agent was shown (an http answer, a page in the browser), kept or not:
        its data is real all the same. Its addresses are left out: the adapter's code names
        the courier's addresses, and they are no one's data. At most ``_MAX_SEEN`` answers.
        ``hidden``: the browser's page's hidden fields' values (``hidden_runs``)."""
        if self._seen >= _MAX_SEEN or not body.strip():
            return
        self._seen += 1
        read, runs = _read(body[:_MAX_SEEN_CHARS], kind, False)
        nodes = [text for text in read if "://" not in text]
        size, values = 0, []
        for value in hidden:
            if size >= _MAX_SEEN_CHARS:
                break
            values += hidden_runs(value[: _MAX_SEEN_CHARS - size])
            size += len(value)
        label = f"answer {self._seen} you were shown"
        runs = self._hiding([*runs, *values])
        self._pages[label] = [node for node in map(_normal, [*nodes, *runs]) if node]
        self._add_cells(label, [*nodes, *_hidden_leaves(runs)])
        self._index(label)

    def _hiding(self, runs: list[str]) -> list[str]:
        self._hidden |= {_normal(run) for run in runs}
        return runs

    def _add_cells(self, label: str, nodes: Iterable[str], *, first: bool = False) -> None:
        """``first``: a kept page's, named before an answer shown that holds the same. A value
        its records repeat is no exception: a consignee's phone and address are in every piece
        and every event of a multi-piece answer. What a page's vocabulary is (a status code, a
        hub's name with a small number) ``_is_data`` leaves out already."""
        for cell in (_normal(node) for node in nodes):
            if len(cell) >= _MIN_CELL and _is_data(cell):
                pairs = self._cells.setdefault(cell[:_MIN_CELL], [])
                if (cell, label) not in pairs:
                    pairs.insert(0 if first else len(pairs), (cell, label))
            for number in _long_numbers(cell):
                pairs = self._long.setdefault(number[:_LONG], [])
                if (number, label) not in pairs:
                    pairs.insert(0 if first else len(pairs), (number, label))

    def add_result_strings(self, strings: Iterable[str]) -> None:
        """Places, descriptions and unmapped statuses the adapter read from real answers."""
        for text in strings:
            normal = _normal(str(text))
            if len(normal) >= _MIN_RESULT and not self._in_host(normal):
                self._results.add(normal)
        for label in self._pages:  # a node holding a new one is a node of data now
            self._index(label)

    def add_public(self, texts: Iterable[str]) -> None:
        """The base branch's adapters and tests: what they hold is public already, so a run,
        a cell or a string the courier returned that they hold is no leak (code moved or
        written anew, a form field's name the adapter posts). A tracking number, a login value
        or a named person's detail still is."""
        parts = [self._public] if self._public else []
        size = len(self._public)
        grams = list(self._public_grams)
        for text in texts:
            normal = _normal(text)
            if size + len(normal) > _MAX_PUBLIC_CHARS:
                break
            parts.append(normal)
            size += len(normal) + 1
            grams += (
                hash(normal[start : start + _GRAM]) for start in range(0, len(normal) - _GRAM + 1, _STEP)
            )
        self._public = "\n".join(parts)
        self._public_grams = array.array("q", sorted(set(grams)))
        self._public_found = {}

    def _public_has(self, piece: str) -> bool:
        """Whether the base branch holds ``piece``. A piece of ``_WINDOW`` characters or more
        holds one of its stepped pieces whole if it does (``_index``): looked up first."""
        if not self._public:
            return False
        found = self._public_found.get(piece)
        if found is None:
            if len(piece) >= _WINDOW and not any(
                self._in_public_grams(hash(piece[start : start + _GRAM])) for start in range(_STEP)
            ):
                found = False
            else:
                found = piece in self._public
            if len(self._public_found) < _MAX_PUBLIC_CACHE:
                self._public_found[piece] = found
        return found

    def _in_public_grams(self, key: int) -> bool:
        at = bisect.bisect_left(self._public_grams, key)
        return at < len(self._public_grams) and self._public_grams[at] == key

    # ------------------------------------------------------------------ the runs' index

    def _of_data(self, node: str) -> bool:
        return len(node) >= _WINDOW and (
            node in self._hidden or _is_data(node) or any(result in node for result in self._results)
        )

    def _index(self, label: str) -> None:
        """Adds the page's nodes of data not indexed yet: only those (a new string the
        courier returned makes more of them), never the whole list again."""
        if label not in self._indexed:
            self._indexed[label] = set()
            self._joined[label] = ""
            self._order.append(label)
            # Kept pages first: a find names the page the agent can read again.
            self._order.sort(key=lambda name: not name.startswith("kept page"))
        bit = 1 << list(self._pages).index(label)
        done = self._indexed[label]
        added: list[str] = []
        for at, node in enumerate(self._pages[label]):
            if at in done or not self._of_data(node):
                continue
            done.add(at)
            added.append(node)
            for start in range(0, len(node) - _GRAM + 1, _STEP):
                key = hash(node[start : start + _GRAM])
                self._grams[key] = self._grams.get(key, 0) | bit
        if added:
            self._joined[label] = "\x00".join([self._joined[label], *added])

    def _reindex(self) -> None:
        self._indexed, self._joined, self._grams, self._order = {}, {}, {}, []
        for label in self._pages:
            self._index(label)

    def _run_of(self, normal: str) -> str | None:
        """The page ``_WINDOW`` characters in a row of whose data ``normal`` holds, or
        ``None``. Each piece of ``normal`` is looked up by its hash; a match is then checked
        on the page's own text."""
        if not self._grams or len(normal) < _WINDOW:
            return None
        position = {label: at for at, label in enumerate(self._pages)}
        checked: set[tuple[int, str]] = set()
        for start in range(len(normal) - _GRAM + 1):
            bits = self._grams.get(hash(normal[start : start + _GRAM]))
            if not bits:
                continue
            pages = [label for label in self._order if bits >> position[label] & 1]
            for first in range(max(0, start - _STEP + 1), min(start, len(normal) - _WINDOW) + 1):
                run = normal[first : first + _WINDOW]
                for label in pages:
                    if (first, label) in checked:
                        continue
                    checked.add((first, label))
                    if run in self._joined[label] and not self._public_has(run):
                        return label
        return None

    # ------------------------------------------------------------------ looking

    def _cells_in(self, normal: str) -> str | None:
        """The kept page ``_CELLS`` of whose cells of data ``normal`` holds, or one holding
        eight digits in a row (``_holds_long_number``), or one of the long numbers its cells
        hold (``_long_numbers``), with what is between their digits removed on both sides."""
        if self._long:
            for run in _LONG_RUNS.findall(_DIGIT_JOINS.sub("", normal)):
                for start in range(len(run) - _LONG + 1):
                    for number, page in self._long.get(run[start : start + _LONG], ()):
                        if run.startswith(number, start) and not self._public_has(number):
                            return page
        found: dict[str, set[str]] = {}
        for start in range(len(normal) - _MIN_CELL + 1):
            for cell, page in self._cells.get(normal[start : start + _MIN_CELL], ()):
                if not normal.startswith(cell, start) or self._public_has(cell):
                    continue
                if _holds_long_number(cell):
                    return page
                found.setdefault(page, set()).add(cell)
                if len(found[page]) >= _CELLS:
                    return page
        return None

    def find(self, text: str) -> str | None:
        """What kind of real data ``text`` holds ("trial number 2", "a login or answer value",
        ...), or ``None``. Never the value itself. Text with escapes is looked at decoded too."""
        if not text:
            return None
        found = self._find(text)
        if found is None and ("\\" in text or "&" in text):
            decoded = _decoded(text)
            if decoded != text:
                found = self._find(decoded)
        return found

    def _find(self, text: str) -> str | None:
        folded = text.casefold()
        joined = _SEPARATORS.sub("", folded)
        squeezed = (
            _alnum(folded) if any(len(letters) >= _MIN_SQUEEZED for _, letters, _ in self._numbers) else ""
        )
        for label, letters, digits in self._numbers:
            if len(letters) < _MIN_NUMBER:
                continue
            if letters in joined or letters[::-1] in joined:
                return label
            if len(digits) >= _MIN_NUMBER and (digits in joined or digits[::-1] in joined):
                return label
            # Split into pieces that are put together again ("98765" "43210", "98765" + "43210").
            if len(letters) >= _MIN_SQUEEZED and (letters in squeezed or letters[::-1] in squeezed):
                return label
        for label, pattern in self._short_numbers:
            if pattern.search(text):
                return label
        for label, forms in self._encoded_numbers:
            if any(form in text for form in forms):
                return label
        if any(form in folded for form in self._value_forms) or any(
            pattern.search(text) for pattern, _ in self._value_words
        ):
            return "a login or answer value"
        if self._value_pieces and any(
            folded[start : start + _PIECE] in self._value_pieces for start in range(len(folded) - _PIECE + 1)
        ):
            return "a piece of a login or answer value"
        for pattern in self._personal.values():
            if pattern.search(text):
                return "a detail named in hide_personal"
        normal = _normal(text) if self._grams or self._results or self._cells or self._long else ""
        if (page := self._run_of(normal)) is not None:
            return f"text of {page}"
        if (self._cells or self._long) and (page := self._cells_in(normal)) is not None:
            return f"data of {page}"
        if any(result in normal and not self._public_has(result) for result in self._results):
            return "a place or status the courier returned"
        return None

    def mask(self, text: str) -> str:
        """``text`` with each known number, as written or with separators, replaced by
        TRACKING0001 (the model's summary). What it cannot mask, ``find`` still refuses."""
        for _, letters, _ in sorted(self._numbers, key=lambda known: -len(known[1])):
            if len(letters) < 4:
                continue
            gap = r"[\s\-_./]*"
            for written in (letters, letters[::-1]):
                pattern = gap.join(re.escape(char) for char in written)
                text = re.sub(rf"(?<![^\W_]){pattern}(?![^\W_])", "TRACKING0001", text, flags=re.IGNORECASE)
        return text
