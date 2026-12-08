"""Removes what identifies a person from a provider answer before it leaves the system.

A stored answer goes to the AI model (an outside service) and, as a test fixture, into the
Git repository. This removes what can be recognized mechanically: the tracking number,
e-mail addresses and phone numbers, and names and street addresses where the answer labels
them (bug fixes 7c): a JSON field named for a person or an address ("consignee_name",
"delivery_address", or any name or address under "receiver"), and in a page the value after
such a label ("Received by: ...", "<td>Consignee</td><td>...</td>"). A name the page does not
label is not recognized; a table whose header row names a person ("Receiver", "POD Name") has
that column blanked in every row (Phase 9, A15; at most 200 rows of a table).

A JSON number is checked too (bug fixes 9): one that is the tracking number becomes the text
placeholder, one that is a phone number the number 9000000000. Not recognized: a number that
holds the tracking number only as a part, and a phone number written without any separator
after a landline's STD code ("02212345678"). A number from outside India is recognised when it
is written with its "+" country code (Phase 9).
"""

from __future__ import annotations

import functools
import html
import re
import urllib.parse
from collections.abc import Iterable
from typing import Any

TRACKING_PLACEHOLDER = "TRACKING0001"
# An address starts where a run of its characters starts, and every part is bounded: a long
# run without "@" is passed over once, never once per character (bug fixes 7c).
_EMAIL = re.compile(
    r"(?<![A-Za-z0-9._%+-])[A-Za-z0-9._%+-]{1,64}@[A-Za-z0-9-]{1,63}(\.[A-Za-z0-9-]{1,63}){1,8}"
)
# Indian phone numbers (bug fixes 9, L43). Mobile numbers, with or without the country code
# or a leading 0, as 5-5, 3-3-4, 4-3-3 or 2-2-2-2-2 digits ("98765 43210", "987-654-3210",
# "98 76 54 32 10"); landlines with their STD code, which must be marked by a leading 0 or
# the country code and followed by a space or "-" ("022-12345678", "011 2345 6789",
# "0422-2345678", "+91 22 1234 5678"). Every part is a fixed run of digits with at most one
# separator between parts, so a match is tried in constant time at each place: linear.
_MOBILE = (
    r"(?:\+?91[\s-]?|0)?[6-9]"
    r"(?:\d{4}[\s-]?\d{5}|\d{2}[\s-]?\d{3}[\s-]?\d{4}|\d{3}[\s-]?\d{3}[\s-]?\d{3}|\d(?:[\s-]?\d{2}){4}"
    r"|\d[\s-]?\d{3}[\s-]?\d{5})"
)
_LANDLINE = (
    r"(?:\+?91[\s-]?|0[\s-]?)"
    r"(?:[1-9]\d[\s-]\d{4}[\s-]?\d{4}|[1-9]\d{2}[\s-]\d{3}[\s-]?\d{4}|[1-9]\d{3}[\s-]\d{3}[\s-]?\d{3})"
)
# Any country's number written with its "+" code (Phase 9, A15): "+44 20 7946 0958",
# "+1 415 555 0100". Bounded: at most 14 digits after the code, one separator between them.
_INTERNATIONAL = r"\+\d{1,3}[\s-]?(?:\d[\s-]?){6,13}\d"
_PHONE = re.compile(rf"(?<![\dA-Za-z])(?:{_MOBILE}|{_LANDLINE}|{_INTERNATIONAL})(?![\dA-Za-z])")
PHONE_PLACEHOLDER = "9000000000"


PERSON_PLACEHOLDER = "Person Name"
ADDRESS_PLACEHOLDER = "1 Example Street"

# Fields that hold a person, by their name without case, spaces, "-" or "_".
_PERSON_FIELDS = {
    "consignee", "consigneename", "receiver", "receivername", "recipient", "recipientname",
    "shipper", "shippername", "sender", "sendername", "customer", "customername",
    "contactname", "contactperson", "deliveredto", "receivedby", "signedby", "signatory",
    "podname", "attention", "fullname", "firstname", "lastname",
}  # fmt: skip
# Fields that hold a person's street address wherever they are ("delivery_address")...
_ADDRESS_FIELDS = re.compile(
    r"^(consignee|receiver|recipient|shipper|sender|customer|delivery|pickup|billing|shipping"
    r"|residential|home|destination)(address(line)?\d*|street)$"
)
# ...and those that do at the top of the answer or under a person only: in an event, a bare
# "address" is the hub's.
_BARE_ADDRESS_FIELDS = re.compile(r"^(address(line)?\d*|street|streetaddress|landmark)$")
# Under one of these, a "name" or an "address" is a person's.
_PERSON_GROUPS = {"consignee", "receiver", "recipient", "shipper", "sender", "customer", "contact"}

# The same as labels in a page, longest first so "Consignee Name" wins over "Consignee".
_PERSON_LABELS = sorted(
    ["consignee name", "consignee", "receiver name", "receiver", "recipient name", "recipient",
     "shipper name", "shipper", "sender name", "sender", "customer name", "contact person",
     "contact name", "received by", "delivered to", "signed by", "signatory", "pod name"],
    key=len, reverse=True,
)  # fmt: skip
_ADDRESS_LABELS = sorted(
    ["delivery address", "pickup address", "consignee address", "receiver address",
     "recipient address", "shipper address", "sender address", "address", "street address"],
    key=len, reverse=True,
)  # fmt: skip
_LABELS = set(_PERSON_LABELS + _ADDRESS_LABELS)
_CLOSE = r"</(?:td|th|dt|span|b|strong|label|div|p|a)>"
_OPEN = r"<(?:td|dd|span|b|strong|div|p|a)\b[^<>]{0,200}>"  # attributes bounded: no rescans
# The value follows its label after a colon or a spaced dash (also behind closing tags), or
# in the next cell; never in a header cell (<th>).
_LABELLED = re.compile(
    # A label begins its cell or its line: never a word inside a sentence ("delivered to consignee").
    r"(?:(?<=>)|(?<=\n)|^)(?P<indent>[ \t]*)(?P<label>"
    + "|".join(re.escape(label) for label in _ADDRESS_LABELS + _PERSON_LABELS)
    + r")"
    rf"(?P<between>[ \t]*(?:{_CLOSE}[ \t]*)*(?::|[ \t]-[ \t])\s*(?:{_CLOSE}\s*)*(?:{_OPEN}\s*)*"
    rf"|\s*(?:{_CLOSE}\s*)+(?:{_OPEN}\s*)+)"
    # The value ends in a visible character: the check for its end runs once per word.
    r"(?P<value>[^<>\n]{0,199}?[^<>\s])(?=[ \t]*(?:<|\n|$))",
    re.IGNORECASE | re.MULTILINE,
)
#: Values that hide nothing.
_NOTHING = {"na", "n/a", "nil", "none", "not available", "-", "--"}
#: Column headers that follow a label in a header row of cells: not a person or an address.
_HEADERS = {
    "date", "time", "date & time", "date and time", "pincode", "pin code", "pin", "origin",
    "destination", "status", "remarks", "remark", "location", "city", "state", "phone",
    "mobile", "contact", "contact no", "weight", "pieces", "signature", "place", "activity",
    "details", "description", "branch", "hub", "event", "scan", "awb", "reference",
}  # fmt: skip


def _field(key: object) -> str:
    return re.sub(r"[\s_-]", "", str(key)).lower()


def _hide_labelled(found: re.Match[str]) -> str:
    value = found.group("value").strip()
    # Another label (a row of labels), or nothing to hide ("-", "NA").
    word = value.lower().rstrip(":").strip()
    if (
        word in _LABELS
        or word in _HEADERS
        or value == TRACKING_PLACEHOLDER
        or word in _NOTHING
        or not any(c.isalpha() for c in value)
    ):
        return found.group(0)
    label = found.group("label").lower()
    placeholder = ADDRESS_PLACEHOLDER if label in _ADDRESS_LABELS else PERSON_PLACEHOLDER
    return found.group("indent") + found.group("label") + found.group("between") + placeholder


def _hide_fields(body: Any, group: bool = False, top: bool = True) -> Any:
    """``body`` with the values of person and address fields replaced (strings only).
    ``group``: under a person ("receiver"); ``top``: the answer's own fields."""
    if isinstance(body, list):
        return [_hide_fields(item, group, top=False) for item in body]
    if not isinstance(body, dict):
        return body
    hidden: dict[Any, Any] = {}
    for key, value in body.items():
        field = _field(key)
        if isinstance(value, str) and value.strip():
            if field in _PERSON_FIELDS or (group and field == "name"):
                value = PERSON_PLACEHOLDER
            elif _ADDRESS_FIELDS.match(field) or ((group or top) and _BARE_ADDRESS_FIELDS.match(field)):
                value = ADDRESS_PLACEHOLDER
        else:
            person = group or field in _PERSON_GROUPS or field in _PERSON_FIELDS
            value = _hide_fields(value, person, top=False)
        hidden[key] = value
    return hidden


def _numbers(tracking_numbers: Iterable[str | None]) -> tuple[str, ...]:
    """The tracking numbers worth replacing, the longest first so one that holds another is
    replaced whole."""
    return tuple(
        sorted({n.strip() for n in tracking_numbers if n and len(n.strip()) >= 4}, key=lambda n: (-len(n), n))
    )


@functools.lru_cache(maxsize=256)
def _number_pattern(number: str) -> re.Pattern[str]:
    """Where a tracking number stands in a sample. A number of letters and digits only is
    matched as written (any case), as before. One with spaces or symbols ("IND 67101/A",
    Phase 7) is also matched percent-encoded, with "+" for spaces, HTML-escaped, and with
    other separators between its letter-and-digit parts ("IND-67101-A")."""
    forms = {number}
    parts = re.findall(r"[^\W_]+", number)
    if parts and "".join(parts) != number:
        forms |= {
            urllib.parse.quote(number, safe=""),
            urllib.parse.quote_plus(number),
            html.escape(number),
            html.escape(number, quote=False),
            number.replace(" ", "%20"),
        }
    alternatives = [re.escape(form) for form in sorted(forms, key=lambda f: (-len(f), f))]
    # Its letters and digits alone too, as a page shows them: "12345678" for "#12345678" or
    # "(AB1234567)" (review of Phase 7.3: a single part was only matched with its symbols, and
    # the bare number reached the model's prompt). Four characters at least, so a short part
    # does not hide ordinary words.
    if parts and "".join(parts) != number and len("".join(parts)) >= 4:
        gapped = r"[\W_]{0,3}".join(re.escape(part) for part in parts)
        alternatives.append(rf"(?<![^\W_]){gapped}(?![^\W_])")
    return re.compile("|".join(alternatives), re.IGNORECASE)


def scrub_text(text: str, tracking_number: str | None = None) -> str:
    return _scrub_text(text, _numbers([tracking_number]))


def _scrub_text(text: str, numbers: tuple[str, ...]) -> str:
    # Every tracking number first, before the phone rule could take one that looks like a
    # phone number (review of bug fixes 9: a 10-digit AWB became 9000000000).
    for number in numbers:
        text = _number_pattern(number).sub(TRACKING_PLACEHOLDER, text)
    text = _EMAIL.sub("person@example.com", text)
    text = _PHONE.sub(PHONE_PLACEHOLDER, text)
    text = _hide_person_columns(text) if "<t" in text.lower() else text
    return _LABELLED.sub(_hide_labelled, text)


# A table whose header row names a person ("Receiver", "POD Name") holds a person in that
# column of every row (Phase 9, A15): the label rule above sees only a value next to its label.
_TABLE = re.compile(r"(<table\b[^<>]{0,200}>)(.*?)(</table\s{0,5}>)", re.IGNORECASE | re.DOTALL)
_ROW_START = re.compile(r"<tr\b[^<>]{0,200}>", re.IGNORECASE)
_CELL = re.compile(r"(<(t[hd])\b[^<>]{0,200}>)(.*?)(</t[hd]\s{0,5}>)", re.IGNORECASE | re.DOTALL)
_TAG = re.compile(r"<[^<>]{0,200}>")
#: Rows of one table looked at, at most: a page is bounded, but its tables need not be.
MAX_TABLE_ROWS = 200


def _hide_person_columns(text: str) -> str:
    return _TABLE.sub(_hide_table_columns, text)


def _hide_table_columns(table: re.Match[str]) -> str:
    rows = _ROW_START.split(table.group(2))
    starts = _ROW_START.findall(table.group(2))
    columns: set[int] = set()
    out = [rows[0]]
    for index, (start, row) in enumerate(zip(starts, rows[1:], strict=True)):
        cells = list(_CELL.finditer(row))
        if not columns and index < MAX_TABLE_ROWS:
            words = [_TAG.sub("", c.group(3)).strip().lower().rstrip(":").strip() for c in cells]
            columns = {i for i, word in enumerate(words) if word in _PERSON_LABELS}
            out.append(start + row)
            continue
        if not columns or index >= MAX_TABLE_ROWS:
            out.append(start + row)
            continue
        pieces, last = [], 0
        for i, cell in enumerate(cells):
            value = _TAG.sub("", cell.group(3)).strip()
            if i in columns and cell.group(2).lower() == "td" and any(ch.isalpha() for ch in value):
                pieces.append(row[last : cell.start(3)] + PERSON_PLACEHOLDER)
                last = cell.end(3)
        pieces.append(row[last:])
        out.append(start + "".join(pieces))
    return table.group(1) + "".join(out) + table.group(3)


def scrub(body: Any, tracking_number: str | None = None) -> Any:
    """The same answer without the tracking number, e-mail addresses, phone numbers, and the
    names and addresses it labels."""
    return scrub_all(body, [tracking_number])


def scrub_all(body: Any, tracking_numbers: Iterable[str | None]) -> Any:
    """``scrub`` for every tracking number at once: all of them are replaced before any other
    rule runs, so a number shaped like a phone number still becomes ``TRACKING0001``."""
    numbers = _numbers(tracking_numbers)
    if isinstance(body, str):
        return _scrub_text(body, numbers)
    return _scrub_leaves(_hide_fields(body), numbers)


def _scrub_leaves(body: Any, tracking_number: tuple[str, ...]) -> Any:
    """Each text of a JSON document scrubbed on its own: a pattern run over the document's
    text could reach across its quotes and commas (bug fixes 7c)."""
    if isinstance(body, str):
        return _scrub_text(body, tracking_number)
    if isinstance(body, (int, float)) and not isinstance(body, bool):
        return _scrub_number(body, tracking_number)
    if isinstance(body, list):
        return [_scrub_leaves(item, tracking_number) for item in body]
    if isinstance(body, dict):
        return {
            (_scrub_text(key, tracking_number) if isinstance(key, str) else key): _scrub_leaves(
                value, tracking_number
            )
            for key, value in body.items()
        }
    return body


def _scrub_number(value: float, tracking_numbers: tuple[str, ...]) -> Any:
    """A JSON number that is the tracking number or a phone number (bug fixes 9, M12): an
    answer may send either without quotes, and the text rules never saw it.

    The tracking number becomes the text ``TRACKING0001``, the placeholder every fixture's
    test looks the courier up with, so an adapter that compares the two still matches. A
    phone number stays a number of the same type (``9000000000`` or ``9000000000.0``): the
    fixture still parses, and an adapter that reads the field as a number still can. Other
    numbers (a pin code, a weight, a time stamp) are left as they are."""
    if isinstance(value, float):
        if not value.is_integer() or not abs(value) < 1e16:
            return value
        digits = str(int(value))
    else:
        digits = str(value)
    if digits.startswith("-"):
        return value
    for number in tracking_numbers:
        # A number has no leading zeros, a tracking number may: "0012345678" arrives as
        # 12345678. What is left must still be a long number: "0009" is no weight of 9.
        stripped = number.lstrip("0")
        if number.isdigit() and stripped == digits and (stripped == number or len(stripped) >= 6):
            return TRACKING_PLACEHOLDER
    if _PHONE.fullmatch(digits):
        return type(value)(PHONE_PLACEHOLDER)
    return value
