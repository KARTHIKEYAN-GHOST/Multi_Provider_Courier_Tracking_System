"""Demo Portal: a demo courier whose tracking sits behind an e-mail and password sign-in AND a
one-time code (2026-12-09, the owner: a new courier may need "otp, captcha or email password
login" before an adapter can be built).

It exists to prove, end to end, that the AI building a courier's FIRST adapter asks the
requester for what only they have: their login (the build pauses until `courier login-for`),
the code the courier texts them (`courier answer`), and a picture check.

- ``GET /portal/login``: the sign-in form (email, password).
- ``POST /portal/login``: right: a one-time code is "texted" (shown in the pretend phone,
  ``/portal/inbox``), a short-lived cookie remembers the half-done sign-in, and the browser is
  sent to ``/portal/otp``; wrong: the form again with an error.
- ``GET /portal/otp`` / ``POST /portal/otp`` (code, and the half-done sign-in's token from the
  form's hidden field or the cookie): right: the session cookie, and on to the tracking page;
  wrong: the form again ("The code is not right."), three tries per code.
- ``GET /portal/track?number=``: with a session, the tracking page (PORTAL-OK-n: five scans,
  PORTAL-TRANSIT-n: three, PORTAL-BOOKED-n: one, anything else: "not found"). Without one, a
  redirect to the sign-in, except for PORTAL-CAPTCHA-n: anyone may look those up after a
  picture check (``POST /portal/verify``; a wrong answer gets a new picture).
- ``GET /portal/inbox?key=``: the account owner's pretend phone, with the codes sent. It needs
  DEMO_SITE_PORTAL_INBOX_KEY: the agent, which can read this repository and reach the site,
  must not be able to read the code itself; a person reads it.

The account is read from DEMO_SITE_PORTAL_EMAIL and DEMO_SITE_PORTAL_PASSWORD at every sign-in,
never from the code. Every code and picture is random: nothing can be worked out from this
file. Without a password the pages answer 503.
"""

from __future__ import annotations

import hmac
import os
import re
import secrets
import threading
import time
from dataclasses import dataclass
from html import escape
from typing import Any
from urllib.parse import quote

from .challenges import captcha_png
from .pages import IST, Page, _history

PENDING_COOKIE = "demo_portal_pending"
SESSION_COOKIE = "demo_portal_session"
SESSION_LIFETIME_S = 30 * 60
CODE_LIFETIME_S = 10 * 60
CAPTCHA_LIFETIME_S = 10 * 60
CODE_TRIES = 3
NOT_FOUND = "No consignment with this number."
_MAX_OPEN = 10_000
_INBOX_SIZE = 10

_lock = threading.Lock()


@dataclass
class _Pending:
    """A sign-in waiting for its code."""

    code: str
    until: float
    tries: int


_pending: dict[str, _Pending] = {}
_sessions: dict[str, float] = {}
#: Open picture checks: token -> (digits, number, expiry).
_captchas: dict[str, tuple[str, str, float]] = {}
#: The pretend phone: (when, code), newest last.
_inbox: list[tuple[float, str]] = []


def _account() -> tuple[str, str] | None:
    password = os.environ.get("DEMO_SITE_PORTAL_PASSWORD", "")
    if not password:
        return None
    return os.environ.get("DEMO_SITE_PORTAL_EMAIL", "ops@demo-portal.example"), password


def _trim(store: dict[str, Any]) -> None:
    if len(store) > _MAX_OPEN:
        store.clear()


def _layout(title: str, content: str, signed_in: bool = False) -> str:
    who = '<span class="account">Signed in</span>' if signed_in else '<a href="/portal/login">Sign in</a>'
    return (
        '<!doctype html>\n<html lang="en">\n<head><meta charset="utf-8">'
        f"<title>{escape(title)} | Demo Portal Couriers</title></head>\n<body>\n"
        f'<header class="bar"><b>Demo Portal Couriers</b> {who}</header>\n'
        f'<main class="content">\n{content}\n</main>\n'
        '<footer class="foot">Account holders only. For testing.</footer>\n</body>\n</html>\n'
    )


def _not_configured() -> Page:
    return Page(503, _layout("Unavailable", "<p>Sign-in is not available.</p>"))


# The characters a page address of this portal may hold. Nothing else, so a carriage return or
# a line feed can never reach a Location header (where it would start a header of its own).
_NEXT_CHARACTERS = re.compile(r"[A-Za-z0-9/?=&%._~+-]*")


def _safe_next(path: str) -> str:
    """Only this portal's tracking page, written in plain address characters; anything else
    goes to it plainly."""
    if path.startswith("/portal/track") and "//" not in path and _NEXT_CHARACTERS.fullmatch(path):
        return path
    return "/portal/track"


def _cookie(header: str, name: str) -> str:
    for part in header.split(";"):
        key, _, value = part.strip().partition("=")
        if key == name:
            return value
    return ""


def signed_in(cookie_header: str) -> bool:
    token = _cookie(cookie_header, SESSION_COOKIE)
    with _lock:
        until = _sessions.get(token)
    return until is not None and until >= time.monotonic()


# ----------------------------------------------------------------------------- sign-in


def login_page(next_path: str = "/portal/track", error: bool = False) -> Page:
    if _account() is None:
        return _not_configured()
    message = '\n  <p class="login-error">Invalid email or password.</p>' if error else ""
    return Page(
        200,
        _layout(
            "Sign in",
            f'<section class="login">\n  <h2>Account sign in</h2>{message}\n'
            '  <form method="post" action="/portal/login">\n'
            f'    <input type="hidden" name="next" value="{escape(_safe_next(next_path))}">\n'
            '    <label>Email <input name="email" type="email"></label>\n'
            '    <label>Password <input name="password" type="password"></label>\n'
            "    <button>Sign in</button>\n  </form>\n</section>",
        ),
    )


def sign_in(form: dict[str, list[str]]) -> Page:
    account = _account()
    if account is None:
        return _not_configured()

    def field(name: str) -> str:
        return form.get(name, [""])[0]

    next_path = _safe_next(field("next") or "/portal/track")
    email_ok = hmac.compare_digest(field("email").strip().lower().encode(), account[0].lower().encode())
    password_ok = hmac.compare_digest(field("password").encode(), account[1].encode())
    if not (email_ok and password_ok):
        return login_page(next_path, error=True)
    token, code = secrets.token_hex(16), f"{secrets.randbelow(10**6):06d}"
    with _lock:
        _trim(_pending)
        _pending[token] = _Pending(code, time.monotonic() + CODE_LIFETIME_S, CODE_TRIES)
        _inbox.append((time.time(), code))
        del _inbox[:-_INBOX_SIZE]
    cookie = f"{PENDING_COOKIE}={token}; Path=/portal; HttpOnly; SameSite=Lax; Max-Age={CODE_LIFETIME_S}"
    target = "/portal/otp?next=" + quote(next_path, safe="")
    return Page(303, "", (("Location", target), ("Set-Cookie", cookie)))


def _otp_form(next_path: str, pending: str, error: str = "") -> Page:
    message = f'\n  <p class="otp-error">{escape(error)}</p>' if error else ""
    return Page(
        200,
        _layout(
            "Verify",
            f'<section class="otp">\n  <h2>Enter your code</h2>{message}\n'
            "  <p>We sent a 6-digit code to the phone number of this account.</p>\n"
            '  <form method="post" action="/portal/otp">\n'
            f'    <input type="hidden" name="next" value="{escape(_safe_next(next_path))}">\n'
            f'    <input type="hidden" name="pending" value="{escape(pending)}">\n'
            '    <input name="code" inputmode="numeric" maxlength="6" autocomplete="one-time-code">\n'
            "    <button>Verify</button>\n  </form>\n</section>",
        ),
    )


def otp_page(next_path: str, cookie_header: str) -> Page:
    if _account() is None:
        return _not_configured()
    token = _cookie(cookie_header, PENDING_COOKIE)
    with _lock:
        pending = _pending.get(token)
    if pending is None:
        return Page(302, "", (("Location", "/portal/login"),))
    return _otp_form(next_path, token)


def check_code(form: dict[str, list[str]], cookie_header: str) -> Page:
    if _account() is None:
        return _not_configured()
    # The half-done sign-in: the form's hidden field, as a browser sends it, or the cookie.
    token = form.get("pending", [""])[0] or _cookie(cookie_header, PENDING_COOKIE)
    next_path = _safe_next(form.get("next", [""])[0] or "/portal/track")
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
    if right is None:
        return Page(
            400, _layout("Expired", '<p class="otp-expired">The code has expired. Sign in again.</p>')
        )
    if not right:
        return _otp_form(next_path, token, "The code is not right.")
    session = secrets.token_hex(16)
    with _lock:
        _trim(_sessions)
        _sessions[session] = time.monotonic() + SESSION_LIFETIME_S
    cookie = f"{SESSION_COOKIE}={session}; Path=/portal; HttpOnly; SameSite=Lax; Max-Age={SESSION_LIFETIME_S}"
    return Page(303, "", (("Location", next_path), ("Set-Cookie", cookie)))


def inbox(key: str) -> Page:
    """The account owner's pretend phone: the codes sent, newest first. Only with the key."""
    wanted = os.environ.get("DEMO_SITE_PORTAL_INBOX_KEY", "")
    if not wanted:
        return Page(503, _layout("Unavailable", "<p>The inbox is not available.</p>"))
    if not hmac.compare_digest(key.encode(), wanted.encode()):
        return Page(403, _layout("Inbox", "<p>Wrong key.</p>"))
    with _lock:
        codes = list(reversed(_inbox))
    items = "\n".join(
        f'  <li>Demo Portal: your sign-in code is <strong class="otp">{code}</strong></li>'
        for _, code in codes
    )
    return Page(200, _layout("Phone inbox", f'<ul id="inbox">\n{items}\n</ul>'))


# ----------------------------------------------------------------------------- tracking


def _captcha_page(number: str, retry: bool = False) -> Page:
    token, digits = secrets.token_hex(16), f"{secrets.randbelow(10**5):05d}"
    with _lock:
        _trim(_captchas)
        _captchas[token] = (digits, number, time.monotonic() + CAPTCHA_LIFETIME_S)
    again = '\n  <p class="verify-error">The previous answer was not accepted.</p>' if retry else ""
    return Page(
        200,
        _layout(
            "Picture check",
            f'<section id="picture-check" data-token="{token}">\n  <h2>Picture check</h2>{again}\n'
            "  <p>Type the 5 digits shown in the picture.</p>\n"
            f'  <img class="captcha" src="/portal/captcha/{token}.png" alt="picture check">\n'
            '  <form method="post" action="/portal/verify">\n'
            f'    <input type="hidden" name="token" value="{token}">\n'
            '    <input name="answer" inputmode="numeric" maxlength="5" autocomplete="off">\n'
            "    <button>Continue</button>\n  </form>\n</section>",
        ),
    )


def captcha_image(token: str) -> bytes | None:
    with _lock:
        opened = _captchas.get(token)
    if opened is None or opened[2] < time.monotonic():
        return None
    return captcha_png(opened[0])


def latest_captcha() -> str | None:
    """The digits of the newest open picture check: what a person reads off the picture.
    Tests only (the person's eyes); never served."""
    with _lock:
        if not _captchas:
            return None
        return next(reversed(_captchas.values()))[0]


def verify(form: dict[str, list[str]], cookie_header: str) -> Page:
    token = form.get("token", [""])[0]
    with _lock:
        opened = _captchas.pop(token, None)
    if opened is None or opened[2] < time.monotonic():
        return Page(400, _layout("Expired", '<p class="verify-expired">This picture check has expired.</p>'))
    digits, number, _ = opened
    if not hmac.compare_digest(form.get("answer", [""])[0].strip().encode(), digits.encode()):
        return _captcha_page(number, retry=True)
    return _tracking(number, signed_in(cookie_header))


def track(number: str, cookie_header: str) -> Page:
    if _account() is None:
        return _not_configured()
    session = signed_in(cookie_header)
    kind = number.upper().removeprefix("PORTAL-").split("-", 1)[0]
    if not session and kind == "CAPTCHA":
        return _captcha_page(number)
    if not session:
        target = quote(f"/portal/track?number={number}", safe="")
        return Page(302, "", (("Location", f"/portal/login?next={target}"),))
    return _tracking(number, True)


def _tracking(number: str, session: bool) -> Page:
    kind = number.upper().removeprefix("PORTAL-").split("-", 1)[0]
    steps = {"OK": 5, "TRANSIT": 3, "BOOKED": 1, "CAPTCHA": 3}.get(kind)
    if steps is None:
        return Page(200, _layout("Consignment", f'<p class="no-record">{NOT_FOUND}</p>', session))
    rows = "\n".join(
        f'    <tr><td class="at">{when.astimezone(IST):%d/%m/%Y %H:%M}</td>'
        f'<td class="what">{escape(status)}</td><td class="where">{escape(place.split(",")[0])}</td></tr>'
        for when, status, place, _ in reversed(_history(number, steps))
    )
    return Page(
        200,
        _layout(
            f"Consignment {number}",
            f'<section class="consignment" data-number="{escape(number)}">\n'
            f"  <h2>Consignment {escape(number)}</h2>\n"
            "  <p>Times are India Standard Time, newest first.</p>\n"
            f'  <table class="scans">\n{rows}\n  </table>\n</section>',
            session,
        ),
    )
