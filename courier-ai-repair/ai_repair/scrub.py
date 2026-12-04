"""Removes what identifies a person from a provider answer before it leaves the system.

A stored answer goes to the AI model (an outside service) and, as a test fixture, into the
Git repository. This removes what can be recognized mechanically: the tracking number,
e-mail addresses and phone numbers, and names and street addresses where the answer labels
them (bug fixes 7c): a JSON field named for a person or an address ("consignee_name",
"delivery_address", or any name or address under "receiver"), and in a page the value after
such a label ("Received by: ...", "<td>Consignee</td><td>...</td>"). A name the page does not
label, or a table whose header row holds the labels, is not recognized; see docs/phase-9.md.
"""

from __future__ import annotations

import re
from typing import Any

TRACKING_PLACEHOLDER = "TRACKING0001"
# An address starts where a run of its characters starts, and every part is bounded: a long
# run without "@" is passed over once, never once per character (bug fixes 7c).
_EMAIL = re.compile(
    r"(?<![A-Za-z0-9._%+-])[A-Za-z0-9._%+-]{1,64}@[A-Za-z0-9-]{1,63}(\.[A-Za-z0-9-]{1,63}){1,8}"
)
# Indian mobile numbers, with or without the country code.
_PHONE = re.compile(r"(?<![\dA-Za-z])(?:\+?91[\s-]?|0)?[6-9]\d{4}[\s-]?\d{5}(?![\dA-Za-z])")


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
     "contact name", "received by", "delivered to", "signed by", "signatory"],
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


def scrub_text(text: str, tracking_number: str | None = None) -> str:
    if tracking_number and len(tracking_number) >= 4:
        text = re.sub(re.escape(tracking_number), TRACKING_PLACEHOLDER, text, flags=re.IGNORECASE)
    text = _EMAIL.sub("person@example.com", text)
    text = _PHONE.sub("9000000000", text)
    return _LABELLED.sub(_hide_labelled, text)


def scrub(body: Any, tracking_number: str | None = None) -> Any:
    """The same answer without the tracking number, e-mail addresses, phone numbers, and the
    names and addresses it labels."""
    if isinstance(body, str):
        return scrub_text(body, tracking_number)
    return _scrub_leaves(_hide_fields(body), tracking_number)


def _scrub_leaves(body: Any, tracking_number: str | None) -> Any:
    """Each text of a JSON document scrubbed on its own: a pattern run over the document's
    text could reach across its quotes and commas (bug fixes 7c)."""
    if isinstance(body, str):
        return scrub_text(body, tracking_number)
    if isinstance(body, list):
        return [_scrub_leaves(item, tracking_number) for item in body]
    if isinstance(body, dict):
        return {
            (scrub_text(key, tracking_number) if isinstance(key, str) else key): _scrub_leaves(
                value, tracking_number
            )
            for key, value in body.items()
        }
    return body
