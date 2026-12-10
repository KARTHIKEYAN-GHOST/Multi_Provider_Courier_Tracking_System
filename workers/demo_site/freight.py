"""Demo Freight: a demo courier that tracks each kind of number apart and shows its full
history only after the customer's mobile number and a code sent to it (2026-12-10, the owner's
live test of Delhivery: an LRN is not tracked where an AWB is, and the detailed history needs
the mobile number given at booking, then a code texted to it).

- ``GET /freight/track?number=&kind=awb|lrn``: the basic tracking, for anyone. FR-AWB-n is
  known only as an AWB, FR-LRN-n only as an LRN; asked as the other kind the page says "Please
  enter a valid waybill number" (or LRN), as Delhivery does. Anything else: "not found".
  The basic page has two scans and a form for the full history.
- ``POST /freight/details`` (number, kind, mobile): the mobile number given at booking
  (``BOOKING_MOBILE`` for every demo number) "texts" a 6-digit code to that number's pretend
  phone (``/freight/inbox?mobile=``) and answers the code form; a wrong number says so. The
  code does not exist before this step.
- ``POST /freight/verify`` (token, code): the full history (five scans, the delivery's
  details); a wrong code gets the form again, three tries per code.

Every code is random: nothing can be worked out from this file.
"""

from __future__ import annotations

import hmac
import re
import secrets
import threading
import time
from dataclasses import dataclass
from html import escape

from .pages import IST, Page, _history

BOOKING_MOBILE = "9000000001"
CODE_LIFETIME_S = 10 * 60
CODE_TRIES = 3
_MAX_OPEN = 10_000
_INBOX_SIZE = 10
_KINDS = {"awb": "waybill number", "lrn": "LRN"}
_MOBILE = re.compile(r"\+?[0-9 ]{10,15}")

_lock = threading.Lock()


@dataclass
class _Pending:
    number: str
    code: str
    until: float
    tries: int


_pending: dict[str, _Pending] = {}
#: The pretend phones: mobile -> [(when, code)], newest last.
_inbox: dict[str, list[tuple[float, str]]] = {}


def _layout(title: str, content: str) -> str:
    return (
        '<!doctype html>\n<html lang="en">\n<head><meta charset="utf-8">'
        f"<title>{escape(title)} | Demo Freight</title></head>\n<body>\n"
        '<header class="bar"><b>Demo Freight</b></header>\n'
        f'<main class="content">\n{content}\n</main>\n'
        '<footer class="foot">For testing.</footer>\n</body>\n</html>\n'
    )


def _kind_of(number: str) -> str | None:
    """The kind a demo number is known as: FR-AWB-n an AWB, FR-LRN-n an LRN."""
    parts = number.upper().split("-")
    if len(parts) >= 3 and parts[0] == "FR" and parts[1] in ("AWB", "LRN"):
        return parts[1].lower()
    return None


def _scans(number: str, steps: int) -> str:
    return "\n".join(
        f'    <tr><td class="at">{when.astimezone(IST):%d/%m/%Y %H:%M}</td>'
        f'<td class="what">{escape(status)}</td><td class="where">{escape(place.split(",")[0])}</td></tr>'
        for when, status, place, _ in reversed(_history(number, steps))
    )


def _form(kind: str, number: str = "", error: str = "") -> str:
    options = "".join(
        f'<option value="{k}"{" selected" if k == kind else ""}>{"AWB" if k == "awb" else "LRN"}</option>'
        for k in _KINDS
    )
    message = f'\n  <p class="track-error">{escape(error)}</p>' if error else ""
    return (
        f'<form method="get" action="/freight/track" id="track-form">{message}\n'
        f'  <select name="kind">{options}</select>\n'
        f'  <input name="number" value="{escape(number)}">\n'
        "  <button>Track</button>\n</form>"
    )


def track(number: str, kind: str) -> Page:
    kind = kind.lower() if kind.lower() in _KINDS else "awb"
    known_as = _kind_of(number)
    if known_as is None:
        return Page(
            200, _layout("Track", _form(kind, number) + '\n<p class="no-record">No consignment found.</p>')
        )
    if known_as != kind:
        # As Delhivery answers an LRN asked as an AWB: the number is refused, not "not found".
        return Page(200, _layout("Track", _form(kind, number, f"Please enter a valid {_KINDS[kind]}.")))
    content = (
        f'<section class="consignment" data-number="{escape(number)}">\n'
        f"  <h2>Consignment {escape(number)}</h2>\n"
        "  <p>Times are India Standard Time, newest first.</p>\n"
        f'  <table class="scans">\n{_scans(number, 2)}\n  </table>\n'
        '  <section class="more">\n'
        "    <p>For the full history, verify the mobile number given at booking.</p>\n"
        '    <form method="post" action="/freight/details">\n'
        f'      <input type="hidden" name="number" value="{escape(number)}">\n'
        f'      <input type="hidden" name="kind" value="{kind}">\n'
        '      <input name="mobile" inputmode="tel" maxlength="15">\n'
        "      <button>Send code</button>\n    </form>\n  </section>\n</section>"
    )
    return Page(200, _layout(f"Consignment {number}", content))


def _code_form(token: str, error: str = "") -> Page:
    message = f'\n  <p class="otp-error">{escape(error)}</p>' if error else ""
    return Page(
        200,
        _layout(
            "Verify",
            f'<section class="otp">\n  <h2>Enter your code</h2>{message}\n'
            "  <p>We sent a 6-digit code to the mobile number you gave.</p>\n"
            '  <form method="post" action="/freight/verify">\n'
            f'    <input type="hidden" name="token" value="{escape(token)}">\n'
            '    <input name="code" inputmode="numeric" maxlength="6" autocomplete="one-time-code">\n'
            "    <button>Verify</button>\n  </form>\n</section>",
        ),
    )


def send_code(form: dict[str, list[str]]) -> Page:
    number = form.get("number", [""])[0]
    kind = form.get("kind", [""])[0]
    mobile = form.get("mobile", [""])[0].strip()
    if _kind_of(number) is None or _kind_of(number) != kind:
        return Page(400, _layout("Track", '<p class="no-record">No consignment found.</p>'))
    digits = re.sub(r"[^0-9]", "", mobile)[-10:]
    if not _MOBILE.fullmatch(mobile) or digits != BOOKING_MOBILE:
        return Page(
            200,
            _layout(
                "Track",
                '<p class="mobile-error">This mobile number is not registered for this consignment.</p>',
            ),
        )
    token, code = secrets.token_hex(16), f"{secrets.randbelow(10**6):06d}"
    with _lock:
        if len(_pending) > _MAX_OPEN:
            _pending.clear()
        _pending[token] = _Pending(number, code, time.monotonic() + CODE_LIFETIME_S, CODE_TRIES)
        _inbox.setdefault(digits, []).append((time.time(), code))
        del _inbox[digits][:-_INBOX_SIZE]
    return _code_form(token)


def verify(form: dict[str, list[str]]) -> Page:
    token = form.get("token", [""])[0]
    typed = form.get("code", [""])[0].strip()
    with _lock:
        pending = _pending.get(token)
        if pending is None or pending.until < time.monotonic():
            _pending.pop(token, None)
            right = None
        else:
            right = hmac.compare_digest(typed.encode(), pending.code.encode())
            pending.tries -= 1
            if right or pending.tries <= 0:
                del _pending[token]
    if right is None or pending is None:
        return Page(
            400, _layout("Expired", '<p class="otp-expired">The code has expired. Ask for a new one.</p>')
        )
    if not right:
        return _code_form(token, "The code is not right.")
    number = pending.number
    content = (
        f'<section class="consignment full" data-number="{escape(number)}">\n'
        f"  <h2>Consignment {escape(number)}: full history</h2>\n"
        "  <p>Times are India Standard Time, newest first.</p>\n"
        f'  <table class="scans">\n{_scans(number, 5)}\n  </table>\n'
        '  <p class="weight">Weight: 12.5 kg</p>\n</section>'
    )
    return Page(200, _layout(f"Consignment {number}", content))


def inbox(mobile: str) -> Page:
    """The pretend phone of a mobile number: the codes sent to it, newest first."""
    digits = re.sub(r"[^0-9]", "", mobile)[-10:]
    with _lock:
        codes = list(reversed(_inbox.get(digits, [])))
    items = "\n".join(
        f'  <li>Demo Freight: your code is <strong class="otp">{code}</strong></li>' for _, code in codes
    )
    return Page(200, _layout("Phone inbox", f'<ul id="inbox">\n{items}\n</ul>'))
