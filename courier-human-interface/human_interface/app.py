"""The pages: sign in, see what is waiting, answer it.

What this site must get right
    * It shows a challenge only through the Engine, with the user's own API key, so it can
      never show somebody else's challenge.
    * A CAPTCHA picture is displayed as a picture and nothing else: only PNG, JPEG, GIF and
      WebP, embedded as data. All text (prompts come from adapters) is escaped.
    * An answer is forwarded to the Engine and then forgotten. It is not logged, not kept in
      the sign-in, and never shown again. A login (Review_1 part 2) is typed into one input per
      value the challenge names; a secret one is a password input, and no value is ever put
      back into a page, not even after the Engine refused the answer.
"""

from __future__ import annotations

import re
import secrets
from collections.abc import AsyncIterator, Awaitable, Callable
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Any

import httpx
from fastapi import FastAPI, Form, Request
from fastapi.responses import HTMLResponse, PlainTextResponse, RedirectResponse, Response
from jinja2 import Environment, FileSystemLoader, select_autoescape

from .config import Settings
from .engine import EngineClient, EngineRateLimited, EngineUnavailable, NotAnAdmin, NotSignedIn
from .signins import LoginThrottle, SignIn, SignIns

COOKIE = "hi_session"
#: Holds the sign-in form's token until the form is sent (double-submit forgery guard, L46).
LOGIN_COOKIE = "hi_login_csrf"
LOGIN_TOKEN_TTL_S = 600
_HERE = Path(__file__).parent
_UUID = re.compile(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$")
_BASE64 = re.compile(r"^[A-Za-z0-9+/]+={0,2}$")
_IMAGE_TYPES = {"image/png", "image/jpeg", "image/gif", "image/webp"}
_MAX_IMAGE_CHARS = 140_000
#: The kinds answered with one text, and those answered with named values (``fields``).
_TEXT_KINDS = ("otp", "captcha")
_FIELD_KINDS = ("login", "relogin", "session")
_FIELD_NAME = re.compile(r"^[a-z][a-z0-9_]{0,31}$")
_MAX_FIELDS = 8
#: The longest one text answer, and the largest answer form accepted (8 values of up to 4096
#: characters, each possibly percent-encoded, with room for the token).
_MAX_TEXT_ANSWER = 64
_MAX_FORM_BYTES = 128 * 1024
_TITLES = {
    "otp": "One-time code",
    "captcha": "Picture code (CAPTCHA)",
    "login": "Sign-in",
    "relogin": "Sign in again",
    "session": "Session details",
}
_HEADERS = {
    # No scripts at all; pictures only as embedded data; forms only back to this site.
    "Content-Security-Policy": (
        "default-src 'none'; img-src data:; style-src 'self'; form-action 'self'; "
        "frame-ancestors 'none'; base-uri 'none'"
    ),
    "X-Content-Type-Options": "nosniff",
    "Referrer-Policy": "no-referrer",
    "Cache-Control": "no-store",
}
_NOTICES = {
    "sent": ("Your answer was sent. The lookup continues.", "ok"),
    "invalid": ("That answer does not have the expected form. Please check it and try again.", "error"),
    "already_answered": ("This request has already been answered.", "info"),
    "cannot_continue": (
        "This lookup cannot continue: the courier was switched off, or it refused the stored login "
        "meanwhile. Your answer was not sent.",
        "error",
    ),
    "held_for_repair": (
        "The courier's adapter is being repaired, so your answer was not used. The lookup starts "
        "again by itself once the repair is done; it may ask you again then.",
        "info",
    ),
    "expired": ("This request is no longer open.", "error"),
    "signed_out": ("You are signed out.", "info"),
    "bad_key": ("That API key was not accepted.", "error"),
    "not_allowed": ("This API key may not see or answer verification requests.", "error"),
    "unavailable": ("The tracking service cannot be reached right now. Please try again.", "error"),
    "too_many": ("Too many attempts. Please try again in a minute.", "error"),
    "login_expired": ("The sign-in form had expired. Please enter your API key again.", "error"),
}


def refusal(error: NotSignedIn) -> str:
    """The notice shown after signing a user out."""
    return "not_allowed" if isinstance(error, NotAnAdmin) else "bad_key"


def image_src(image: Any) -> str | None:
    """A ``data:`` address for the picture, or nothing if it is not a plain image."""
    if not isinstance(image, dict):
        return None
    content_type, data = image.get("content_type"), image.get("data")
    if content_type not in _IMAGE_TYPES or not isinstance(data, str):
        return None
    if not 0 < len(data) <= _MAX_IMAGE_CHARS or not _BASE64.match(data):
        return None
    return f"data:{content_type};base64,{data}"


def answer_field(response_format: Any) -> dict[str, Any]:
    """Input hints from the challenge's answer format. The Engine still validates."""
    field: dict[str, Any] = {"min_length": 1, "max_length": 64, "inputmode": None, "pattern": None}
    if not isinstance(response_format, dict):
        return field
    low, high = response_format.get("min_length"), response_format.get("max_length")
    if isinstance(low, int) and isinstance(high, int) and 1 <= low <= high <= 64:
        field.update(min_length=low, max_length=high)
    if response_format.get("charset") == "digits":
        field.update(inputmode="numeric", pattern="[0-9]*")
    elif response_format.get("charset") == "alphanumeric":
        field.update(pattern="[A-Za-z0-9]*")
    return field


def answer_fields(fields: Any) -> list[dict[str, Any]] | None:
    """The inputs of a login, relogin or session challenge, from its ``fields``, or None if
    they are not what the contract allows (then the page offers no form). Secret unless said
    otherwise; the Engine still validates the answer."""
    if not isinstance(fields, list) or not 1 <= len(fields) <= _MAX_FIELDS:
        return None
    shown: list[dict[str, Any]] = []
    for field in fields:
        if not isinstance(field, dict):
            return None
        name, label = field.get("name"), field.get("label")
        secret, optional, longest = (
            field.get("secret", True),
            field.get("optional", False),
            field.get("max_length", 256),
        )
        if not isinstance(name, str) or not _FIELD_NAME.match(name):
            return None
        if not isinstance(label, str) or not 1 <= len(label) <= 80:
            return None
        if not isinstance(secret, bool) or not isinstance(optional, bool):
            return None
        if type(longest) is not int or not 1 <= longest <= 4096:
            return None
        shown.append(
            {"name": name, "label": label, "secret": secret, "optional": optional, "max_length": longest}
        )
    if len({field["name"] for field in shown}) != len(shown):
        return None
    return shown


def named_answer(fields: list[dict[str, Any]], form: dict[str, str]) -> dict[str, str] | None:
    """The answer to send: each declared value from its input ``f_<name>``; an empty optional
    one left out. None if a value is longer than its field allows or holds a control
    character (the Engine refuses those anyway; nothing is sent)."""
    answer: dict[str, str] = {}
    for field in fields:
        value = form.get(f"f_{field['name']}", "")
        if not field["secret"]:
            value = value.strip()  # a secret is sent exactly as typed
        # Control characters as the Engine counts them: C0, DEL and C1.
        if len(value) > field["max_length"] or any(
            ord(char) < 32 or 127 <= ord(char) <= 159 for char in value
        ):
            return None
        if value or not field["optional"]:
            answer[field["name"]] = value
    return answer


def create_app(settings: Settings, transport: httpx.AsyncBaseTransport | None = None) -> FastAPI:
    engine = EngineClient(settings.engine_url, transport)
    signins = SignIns(settings.session_ttl_s)
    throttle = LoginThrottle()
    templates = Environment(
        loader=FileSystemLoader(_HERE / "templates"), autoescape=select_autoescape(default=True)
    )
    stylesheet = (_HERE / "style.css").read_text(encoding="utf-8")

    @asynccontextmanager
    async def lifespan(_: FastAPI) -> AsyncIterator[None]:
        yield
        await engine.aclose()

    app = FastAPI(lifespan=lifespan, docs_url=None, redoc_url=None, openapi_url=None)

    @app.middleware("http")
    async def security_headers(
        request: Request, call_next: Callable[[Request], Awaitable[Response]]
    ) -> Response:
        response = await call_next(request)
        for name, value in _HEADERS.items():
            response.headers[name] = value
        return response

    def page(name: str, status: int = 200, *, notice: str | None = None, **context: Any) -> HTMLResponse:
        text, kind = _NOTICES.get(notice or "", (None, None))
        html = templates.get_template(name).render(notice=text, notice_kind=kind, **context)
        return HTMLResponse(html, status)

    def to(path: str) -> RedirectResponse:
        return RedirectResponse(path, status_code=303)

    def signed_in(request: Request) -> SignIn | None:
        return signins.get(request.cookies.get(COOKIE))

    def sign_out(request: Request, notice: str) -> RedirectResponse:
        signins.remove(request.cookies.get(COOKIE))
        response = to(f"/login?notice={notice}")
        response.delete_cookie(COOKIE)
        return response

    def csrf_ok(user: SignIn, sent: str) -> bool:
        return secrets.compare_digest(user.csrf.encode(), sent.encode())

    @app.get("/healthz")
    async def healthz() -> PlainTextResponse:
        return PlainTextResponse("ok")

    @app.get("/static/style.css")
    async def style() -> Response:
        return Response(stylesheet, media_type="text/css")

    @app.get("/")
    async def home() -> RedirectResponse:
        return to("/interventions")

    def login_page(status: int = 200, notice: str | None = None) -> HTMLResponse:
        """The sign-in form with a fresh token, which the browser also keeps in a short-lived
        cookie; a forged form from another site cannot know it (L46)."""
        token = secrets.token_urlsafe(32)
        response = page("login.html", status, notice=notice, csrf=None, login_csrf=token)
        response.set_cookie(
            LOGIN_COOKIE,
            token,
            max_age=LOGIN_TOKEN_TTL_S,
            path="/login",
            httponly=True,
            samesite="strict",
            secure=settings.cookie_secure,
        )
        return response

    @app.get("/login")
    async def login_form(notice: str | None = None) -> HTMLResponse:
        return login_page(notice=notice)

    @app.post("/login")
    async def login(
        request: Request,
        api_key: str = Form(max_length=200),
        csrf: str = Form(default="", max_length=200),
    ) -> Response:
        expected = request.cookies.get(LOGIN_COOKIE, "")
        if not expected or not secrets.compare_digest(expected.encode(), csrf.encode()):
            return login_page(403, "login_expired")
        address = request.client.host if request.client else ""
        attempt = throttle.begin(address)
        if attempt is None:
            return login_page(429, "too_many")
        # The key is checked by using it: the Engine is the only judge of API keys.
        try:
            await engine.check_key(api_key.strip())
        except NotSignedIn as refused:
            # Stays counted as a failure.
            return login_page(403 if isinstance(refused, NotAnAdmin) else 401, refusal(refused))
        except EngineRateLimited:
            return login_page(429, "too_many")
        except EngineUnavailable:
            throttle.succeeded(address, attempt)  # no key was judged
            return login_page(503, "unavailable")
        throttle.succeeded(address, attempt)
        # A new sign-in never keeps the one the browser may already carry (L47).
        signins.remove(request.cookies.get(COOKIE))
        response = to("/interventions")
        response.delete_cookie(LOGIN_COOKIE, path="/login")
        response.set_cookie(
            COOKIE,
            signins.add(api_key.strip()),
            max_age=settings.session_ttl_s,
            httponly=True,
            samesite="strict",
            secure=settings.cookie_secure,
        )
        return response

    @app.post("/logout")
    async def logout(request: Request, csrf: str = Form(default="", max_length=200)) -> Response:
        user = signed_in(request)
        if user is not None and not csrf_ok(user, csrf):
            return page(
                "message.html", 403, heading="Not allowed", text="Please use the page's own form.", csrf=None
            )
        return sign_out(request, "signed_out")

    @app.get("/interventions")
    async def waiting(request: Request, notice: str | None = None) -> Response:
        user = signed_in(request)
        if user is None:
            return to("/login")
        try:
            items = await engine.pending(user.api_key)
        except NotSignedIn as refused:
            return sign_out(request, refusal(refused))
        except EngineUnavailable:
            return page(
                "list.html",
                503,
                notice="unavailable",
                items=[],
                titles=_TITLES,
                csrf=user.csrf,
                refresh_s=settings.refresh_s,
            )
        shown = [item for item in items if _UUID.match(str(item.get("id", "")))]
        return page(
            "list.html",
            notice=notice,
            items=shown,
            titles=_TITLES,
            csrf=user.csrf,
            refresh_s=settings.refresh_s,
        )

    async def detail(
        user: SignIn, intervention_id: str, status: int = 200, notice: str | None = None
    ) -> Response:
        item = await engine.one(user.api_key, intervention_id) if _UUID.match(intervention_id) else None
        if item is None:
            return page(
                "message.html",
                404,
                heading="Not found",
                text="There is no such request for you.",
                csrf=user.csrf,
            )
        if item.get("status") != "pending":
            return to("/interventions?notice=already_answered")
        return page(
            "detail.html",
            status,
            notice=notice,
            item=item,
            image_src=image_src(item.get("image")),
            field=answer_field(item.get("response_format")),
            fields=answer_fields(item.get("fields")) if item.get("kind") in _FIELD_KINDS else None,
            title=_TITLES.get(str(item.get("kind")), "Verification"),
            text_answer=item.get("kind") in _TEXT_KINDS,
            csrf=user.csrf,
        )

    @app.get("/interventions/{intervention_id}")
    async def challenge(request: Request, intervention_id: str) -> Response:
        user = signed_in(request)
        if user is None:
            return to("/login")
        try:
            return await detail(user, intervention_id)
        except NotSignedIn as refused:
            return sign_out(request, refusal(refused))
        except EngineUnavailable:
            return to("/interventions?notice=unavailable")

    def not_found(user: SignIn) -> HTMLResponse:
        return page(
            "message.html", 404, heading="Not found", text="There is no such request for you.", csrf=user.csrf
        )

    async def read_form(request: Request) -> dict[str, str] | None:
        """The answer form, or None if it is larger than any answer can be or not one."""
        # Refused before it is read whole: every signed-in user may post here.
        declared = request.headers.get("content-length", "")
        if declared and (not declared.isdigit() or int(declared) > _MAX_FORM_BYTES):
            return None
        try:
            chunks: list[bytes] = []
            size = 0
            async for chunk in request.stream():
                size += len(chunk)
                if size > _MAX_FORM_BYTES:
                    return None
                chunks.append(chunk)
            # The form is parsed from what was read (Starlette reads a kept body again).
            request._body = b"".join(chunks)
            form = await request.form(max_files=0, max_fields=2 * _MAX_FIELDS + 4)
        except Exception:  # a malformed body, or more parts than allowed
            return None
        values = {key: value for key, value in form.items() if isinstance(value, str)}
        await form.close()
        return values

    @app.post("/interventions/{intervention_id}")
    async def respond(request: Request, intervention_id: str) -> Response:
        user = signed_in(request)
        if user is None:
            return to("/login")
        form = await read_form(request)
        if form is None:
            return page(
                "message.html", 413, heading="Too large", text="That answer is too large.", csrf=user.csrf
            )
        if not csrf_ok(user, form.get("csrf", "")[:200]):
            return page(
                "message.html",
                403,
                heading="Not allowed",
                text="Please use the page's own form.",
                csrf=user.csrf,
            )
        if not _UUID.match(intervention_id):
            return not_found(user)
        try:
            # What is asked decides what is sent: one text, or the named values.
            item = await engine.one(user.api_key, intervention_id)
            if item is None:
                return not_found(user)
            if item.get("status") != "pending":
                return to("/interventions?notice=already_answered")
            answer: str | dict[str, str] | None
            if item.get("kind") in _TEXT_KINDS:
                text = form.get("answer", "").strip()
                answer = text if 0 < len(text) <= _MAX_TEXT_ANSWER else None
            elif item.get("kind") in _FIELD_KINDS and (fields := answer_fields(item.get("fields"))):
                answer = named_answer(fields, form)
            else:
                return not_found(user)  # a kind this site does not know how to ask
            if answer is None:
                return await detail(user, intervention_id, 422, "invalid")
            submitted = await engine.answer(user.api_key, intervention_id, answer)
            if submitted.outcome == "accepted":
                return to("/interventions?notice=sent")
            if submitted.outcome == "invalid":
                return await detail(user, intervention_id, 422, "invalid")
            if submitted.outcome == "not_found":
                return not_found(user)
            return to(f"/interventions?notice={submitted.outcome}")
        except NotSignedIn as refused:
            return sign_out(request, refusal(refused))
        except EngineUnavailable:
            return to("/interventions?notice=unavailable")

    return app
