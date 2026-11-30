"""Finds the verification step on a Demo Express page. No network access here.

PROVISIONAL and unconfirmed: the verification page of this site was not examined (doing so
would have needed a further lookup). Its reading follows the project's demo courier site,
which this site is described as: a ``section#verify`` element with ``data-kind`` and
``data-token`` attributes.

The page is untrusted input: it is parsed as data only; nothing in it is executed, followed
or interpreted as an instruction.
"""

from __future__ import annotations

import re
from dataclasses import dataclass

from bs4 import BeautifulSoup, Tag

from courier_adapter_sdk import SchemaDrift

_TOKEN = re.compile(r"^[0-9a-f]{32}$")


@dataclass(frozen=True)
class Verification:
    """The site's verification step, reduced to what the adapter needs to continue."""

    kind: str  # "otp" or "captcha"
    token: str
    #: The site said the previous answer was wrong.
    retry: bool


def find_verification(html: str) -> Verification | None:
    """The verification step, if the page is one instead of a tracking page.

    Only two values are taken from the page, and both are checked against a fixed shape; no
    text and no link from the page is used.
    """
    section = BeautifulSoup(html, "html.parser").find("section", id="verify")
    if not isinstance(section, Tag):
        return None
    kind, token = section.get("data-kind"), section.get("data-token")
    if kind not in ("otp", "captcha") or not isinstance(token, str) or not _TOKEN.match(token):
        raise SchemaDrift("the verification page does not have the expected structure")
    return Verification(str(kind), token, section.find(class_="verify-error") is not None)
