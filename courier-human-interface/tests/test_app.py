"""The human interface against a stand-in for the Engine's public API."""

from __future__ import annotations

import base64
import json
import re
from collections.abc import Iterator
from typing import Any

import httpx
import pytest
from fastapi.testclient import TestClient

from human_interface.app import COOKIE, LOGIN_COOKIE, answer_field, answer_fields, create_app, image_src
from human_interface.config import Settings, insecure_cookie_warning
from human_interface.signins import LoginThrottle, SignIns

KEY_A, KEY_B = "ctk_aaaaaaaaaaaa_" + "a" * 64, "ctk_bbbbbbbbbbbb_" + "b" * 64
KEY_ORG = "ctk_cccccccccccc_" + "c" * 64
OTP_ID = "01a2111d-b3a8-7cc2-a6b1-c5e86fea3eba"
CAPTCHA_ID = "01a2111d-b3a8-7cc2-a6b1-c5e86fea3ebb"
PNG = base64.b64encode(b"\x89PNG\r\n\x1a\n" + b"\x00" * 16).decode()


def challenge(intervention_id: str, kind: str, **extra: Any) -> dict[str, Any]:
    return {
        "id": intervention_id,
        "kind": kind,
        "prompt": "Enter the code.",
        "status": "pending",
        "response_format": {"min_length": 6, "max_length": 6, "charset": "digits"},
        "has_image": kind == "captcha",
        "expires_at": "2026-11-25T10:00:00Z",
        "created_at": "2026-11-25T09:50:00Z",
        "provider_code": "demosite",
        "tracking_number": "DEMO-OTP-1",
        "image": {"content_type": "image/png", "data": PNG} if kind == "captcha" else None,
        **extra,
    }


class FakeEngine:
    """Admin A sees two open challenges; admin B sees none (another moment of the queue).
    KEY_ORG belongs to an organization user, whom the Engine refuses. Other keys are unknown."""

    def __init__(self) -> None:
        self.items = {OTP_ID: challenge(OTP_ID, "otp"), CAPTCHA_ID: challenge(CAPTCHA_ID, "captcha")}
        self.answers: list[tuple[str, Any]] = []
        self.answer_status = 202
        self.answer_code = ""
        self.down = False
        self.revoked = False
        self.demoted = False
        self.requests: list[httpx.Request] = []
        self.page_size = 200
        self.limited = False
        #: A 200 body that is not the expected JSON object (L45), or None.
        self.odd_body: bytes | None = None
        self.answer_body: bytes | None = None

    def __call__(self, request: httpx.Request) -> httpx.Response:
        self.requests.append(request)
        if self.down:
            raise httpx.ConnectError("refused")
        if self.odd_body is not None:
            return httpx.Response(200, content=self.odd_body)
        if self.limited:
            return httpx.Response(429, headers={"retry-after": "7"}, json={"error": {"code": "rate_limited"}})
        key = request.headers.get("authorization", "").removeprefix("Bearer ")
        if key == KEY_ORG or (self.demoted and key == KEY_A):
            return httpx.Response(403, json={"error": {"code": "admins_only"}})
        if self.revoked or key not in (KEY_A, KEY_B):
            return httpx.Response(401, json={"error": {"code": "unauthorized"}})
        mine = self.items if key == KEY_A else {}
        path = request.url.path
        if path == "/v1/interventions":
            listed = [{k: v for k, v in item.items() if k != "image"} for item in mine.values()]
            ids = [item["id"] for item in listed]
            cursor = request.url.params.get("cursor")
            start = ids.index(cursor) + 1 if cursor in ids else 0
            size = min(self.page_size, int(request.url.params.get("limit", self.page_size)))
            page = listed[start : start + size]
            more = start + size < len(listed)
            return httpx.Response(200, json={"items": page, "next_cursor": page[-1]["id"] if more else None})
        intervention_id = path.split("/")[3]
        if intervention_id not in mine:
            return httpx.Response(404, json={"error": {"code": "not_found"}})
        if request.method == "GET":
            return httpx.Response(200, json=mine[intervention_id])
        sent = json.loads(request.content)
        assert len(sent) == 1, "exactly one of response and answer"
        self.answers.append((intervention_id, sent.get("response", sent.get("answer"))))
        if self.answer_status == 202:
            mine[intervention_id]["status"] = "answered"
        if self.answer_body is not None:
            return httpx.Response(self.answer_status, content=self.answer_body)
        return httpx.Response(self.answer_status, json={"error": {"code": self.answer_code}})


@pytest.fixture
def engine() -> FakeEngine:
    return FakeEngine()


@pytest.fixture
def site(engine: FakeEngine) -> TestClient:
    app = create_app(Settings(_env_file=None), httpx.MockTransport(engine))  # type: ignore[call-arg]
    return TestClient(app, follow_redirects=False)


def login_token(site: TestClient) -> str:
    found = re.search(r'name="csrf" value="([^"]+)"', site.get("/login").text)
    assert found
    return found.group(1)


def log_in(site: TestClient, key: str) -> httpx.Response:
    """Sends the sign-in form the way a browser does: with the form's token and its cookie."""
    response: httpx.Response = site.post("/login", data={"api_key": key, "csrf": login_token(site)})
    return response


def sign_in(site: TestClient, key: str = KEY_A) -> None:
    response = log_in(site, key)
    assert response.status_code == 303, response.text
    assert response.headers["location"] == "/interventions"


def csrf(site: TestClient, path: str = f"/interventions/{OTP_ID}") -> str:
    found = re.search(r'name="csrf" value="([^"]+)"', site.get(path).text)
    assert found
    return found.group(1)


def test_nothing_is_shown_without_signing_in(site: TestClient, engine: FakeEngine) -> None:
    for path in ("/interventions", f"/interventions/{OTP_ID}"):
        response = site.get(path)
        assert (response.status_code, response.headers["location"]) == (303, "/login")
    response = site.post(f"/interventions/{OTP_ID}", data={"answer": "123456"})
    assert response.headers["location"] == "/login"
    assert engine.requests == [], "the Engine is not even asked"
    assert site.get("/").headers["location"] == "/interventions"
    assert site.get("/healthz").text == "ok"


def test_a_wrong_api_key_is_refused_and_no_session_is_created(site: TestClient) -> None:
    response = log_in(site, "ctk_wrong")
    assert response.status_code == 401
    assert "not accepted" in response.text
    assert COOKIE not in response.cookies
    assert "ctk_wrong" not in response.text


def test_the_cookie_is_a_random_id_not_the_api_key(site: TestClient) -> None:
    response = log_in(site, KEY_A)
    header = response.headers["set-cookie"]
    assert KEY_A not in header
    assert "HttpOnly" in header
    assert "SameSite=strict" in header
    assert "Secure" not in header  # off by default for http://localhost; see the next test


def test_the_cookie_is_marked_secure_when_configured(engine: FakeEngine) -> None:
    settings = Settings(_env_file=None, cookie_secure=True)  # type: ignore[call-arg]
    client = TestClient(create_app(settings, httpx.MockTransport(engine)), follow_redirects=False)
    page = client.get("/login")
    assert "Secure" in page.headers["set-cookie"], "the form's token cookie too"
    token = login_token(client)
    client.cookies.clear()
    client.cookies.set(LOGIN_COOKIE, token)  # the test client sends no Secure cookie over http
    assert "Secure" in client.post("/login", data={"api_key": KEY_A, "csrf": token}).headers["set-cookie"]


def test_the_list_shows_the_users_open_challenges(site: TestClient) -> None:
    sign_in(site)
    page = site.get("/interventions")
    assert page.status_code == 200
    assert f'href="/interventions/{OTP_ID}"' in page.text
    assert f'href="/interventions/{CAPTCHA_ID}"' in page.text
    assert "One-time code" in page.text
    assert "Picture code" in page.text
    assert 'http-equiv="refresh"' in page.text
    assert KEY_A not in page.text


def test_another_user_sees_nothing_and_cannot_open_or_answer(site: TestClient, engine: FakeEngine) -> None:
    sign_in(site, KEY_B)
    assert "Nothing is waiting" in site.get("/interventions").text
    assert site.get(f"/interventions/{OTP_ID}").status_code == 404
    token = re.search(r'name="csrf" value="([^"]+)"', site.get("/interventions").text)
    assert token
    response = site.post(f"/interventions/{OTP_ID}", data={"answer": "123456", "csrf": token.group(1)})
    assert response.status_code == 404
    assert engine.items[OTP_ID]["status"] == "pending"


def test_an_otp_page_asks_for_digits(site: TestClient) -> None:
    sign_in(site)
    page = site.get(f"/interventions/{OTP_ID}").text
    assert "Enter the code." in page
    assert 'inputmode="numeric"' in page
    assert 'maxlength="6"' in page
    assert "<img" not in page


def test_a_captcha_is_shown_as_an_embedded_picture(site: TestClient) -> None:
    sign_in(site)
    page = site.get(f"/interventions/{CAPTCHA_ID}").text
    assert f'<img class="challenge" src="data:image/png;base64,{PNG}"' in page


def test_an_answer_is_forwarded_once_and_never_shown_again(site: TestClient, engine: FakeEngine) -> None:
    sign_in(site)
    response = site.post(f"/interventions/{OTP_ID}", data={"answer": " 424242 ", "csrf": csrf(site)})
    assert (response.status_code, response.headers["location"]) == (303, "/interventions?notice=sent")
    assert engine.answers == [(OTP_ID, "424242")]
    after = site.get("/interventions?notice=sent")
    assert "Your answer was sent" in after.text
    assert "424242" not in after.text
    # Opening it again leads back to the list: it is no longer pending.
    assert (
        site.get(f"/interventions/{OTP_ID}").headers["location"] == "/interventions?notice=already_answered"
    )


@pytest.mark.parametrize(
    ("status", "code", "location"),
    [
        (409, "already_answered", "/interventions?notice=already_answered"),
        (409, "lookup_cannot_continue", "/interventions?notice=cannot_continue"),
        (409, "lookup_held_for_repair", "/interventions?notice=held_for_repair"),
        (410, "intervention_expired", "/interventions?notice=expired"),
    ],
)
def test_engine_refusals_are_explained(
    site: TestClient, engine: FakeEngine, status: int, code: str, location: str
) -> None:
    sign_in(site)
    token = csrf(site)
    engine.answer_status, engine.answer_code = status, code
    response = site.post(f"/interventions/{OTP_ID}", data={"answer": "424242", "csrf": token})
    assert response.headers["location"] == location
    assert site.get(location).status_code == 200


def test_an_answer_of_the_wrong_form_shows_the_challenge_again(site: TestClient, engine: FakeEngine) -> None:
    sign_in(site)
    token = csrf(site)
    engine.answer_status = 422
    response = site.post(f"/interventions/{OTP_ID}", data={"answer": "12ab", "csrf": token})
    assert response.status_code == 422
    assert "does not have the expected form" in response.text
    assert "12ab" not in response.text, "the answer is not echoed back"


def test_a_form_without_the_pages_token_is_refused(site: TestClient, engine: FakeEngine) -> None:
    sign_in(site)
    for data in ({"answer": "424242"}, {"answer": "424242", "csrf": "guess"}):
        assert site.post(f"/interventions/{OTP_ID}", data=data).status_code == 403
    assert engine.answers == []
    assert site.post("/logout", data={"csrf": "guess"}).status_code == 403


def test_signing_out_ends_the_session(site: TestClient) -> None:
    sign_in(site)
    response = site.post("/logout", data={"csrf": csrf(site)})
    assert response.headers["location"] == "/login?notice=signed_out"
    assert site.get("/interventions").headers["location"] == "/login"


def test_a_revoked_key_signs_the_user_out(site: TestClient, engine: FakeEngine) -> None:
    sign_in(site)
    engine.revoked = True
    assert site.get("/interventions").headers["location"] == "/login?notice=bad_key"
    assert site.get("/interventions").headers["location"] == "/login"


def test_a_key_the_engine_refuses_the_challenges_is_explained(site: TestClient) -> None:
    # Since Review_1 part 2 organization users may answer their own; a 403 is still handled.
    response = log_in(site, KEY_ORG)
    assert response.status_code == 403
    assert "may not see or answer verification requests" in response.text
    assert COOKIE not in response.cookies


def test_an_admin_who_loses_the_role_is_signed_out(site: TestClient, engine: FakeEngine) -> None:
    sign_in(site)
    engine.demoted = True
    assert site.get("/interventions").headers["location"] == "/login?notice=not_allowed"
    assert site.get("/interventions").headers["location"] == "/login"


def test_an_unreachable_engine_is_reported_without_details(site: TestClient, engine: FakeEngine) -> None:
    sign_in(site)
    token = csrf(site)
    engine.down = True
    page = site.get("/interventions")
    assert page.status_code == 503
    assert "cannot be reached" in page.text
    assert "ConnectError" not in page.text
    response = site.post(f"/interventions/{OTP_ID}", data={"answer": "424242", "csrf": token})
    assert response.headers["location"] == "/interventions?notice=unavailable"
    assert log_in(site, KEY_A).status_code == 503


def test_the_engines_rate_limit_is_shown_as_unavailable_for_now(site: TestClient, engine: FakeEngine) -> None:
    """Bug fixes 7b: a 429 is neither a list nor a sign-out; the page says to try later."""
    sign_in(site)
    token = csrf(site)
    engine.limited = True
    page = site.get("/interventions")
    assert page.status_code == 503
    assert "cannot be reached" in page.text
    response = site.post(f"/interventions/{OTP_ID}", data={"answer": "424242", "csrf": token})
    assert response.headers["location"] == "/interventions?notice=unavailable"
    engine.limited = False
    assert site.get("/interventions").status_code == 200, "still signed in"


def test_text_from_a_challenge_is_escaped(site: TestClient, engine: FakeEngine) -> None:
    engine.items[OTP_ID]["prompt"] = '<script>alert(1)</script><img src=x onerror="steal()">'
    engine.items[OTP_ID]["tracking_number"] = '"><b>x</b>'
    sign_in(site)
    for path in ("/interventions", f"/interventions/{OTP_ID}"):
        page = site.get(path).text
        assert "<script>" not in page
        assert "<b>x</b>" not in page
    assert "&lt;script&gt;" in site.get(f"/interventions/{OTP_ID}").text


@pytest.mark.parametrize(
    "image",
    [
        {"content_type": "image/svg+xml", "data": PNG},
        {"content_type": "text/html", "data": PNG},
        {"content_type": "image/png", "data": 'x" onerror="steal()'},
        {"content_type": "image/png", "data": ""},
        {"content_type": "image/png", "data": "A" * 200_000},
        {"content_type": "image/png"},
        "data:image/png;base64,AAAA",
        None,
    ],
)
def test_only_a_plain_picture_is_ever_embedded(image: Any) -> None:
    assert image_src(image) is None


def test_answer_hints_follow_the_format_and_fall_back_safely() -> None:
    assert answer_field({"min_length": 5, "max_length": 5, "charset": "alphanumeric"}) == {
        "min_length": 5,
        "max_length": 5,
        "inputmode": None,
        "pattern": "[A-Za-z0-9]*",
    }
    for odd in (None, "x", {"min_length": 9, "max_length": 2}, {"min_length": "1", "max_length": 500}):
        assert answer_field(odd)["max_length"] == 64


def test_every_page_forbids_scripts_and_caching(site: TestClient) -> None:
    sign_in(site)
    for path in ("/login", "/interventions", f"/interventions/{CAPTCHA_ID}", "/static/style.css"):
        headers = site.get(path).headers
        assert "default-src 'none'" in headers["content-security-policy"]
        assert "script-src" not in headers["content-security-policy"]
        assert headers["cache-control"] == "no-store"
        assert headers["x-content-type-options"] == "nosniff"
    assert "<script" not in site.get(f"/interventions/{CAPTCHA_ID}").text


def test_ids_that_are_not_uuids_never_reach_the_engine(site: TestClient, engine: FakeEngine) -> None:
    sign_in(site)
    token = csrf(site)
    before = len(engine.requests)
    assert site.get("/interventions/..%2F..%2Fadmin").status_code == 404
    assert site.post("/interventions/not-a-uuid", data={"answer": "1", "csrf": token}).status_code == 404
    assert len(engine.requests) == before


def test_sign_ins_expire_and_are_bounded() -> None:
    expired = SignIns(ttl_s=0)
    assert expired.get(expired.add(KEY_A)) is None
    store = SignIns(ttl_s=60)
    first = store.add(KEY_A)
    found = store.get(first)
    assert found is not None
    assert found.api_key == KEY_A
    assert store.get("unknown") is None
    assert store.get(None) is None
    store.remove(first)
    assert store.get(first) is None


def test_every_page_of_open_challenges_is_shown(site: TestClient, engine: FakeEngine) -> None:
    # Bug fixes 4c4: the Engine answers a page at a time; only the first page was shown.
    engine.page_size = 1
    sign_in(site)
    page = site.get("/interventions").text
    assert OTP_ID in page
    assert CAPTCHA_ID in page
    listed = [r for r in engine.requests if r.url.path == "/v1/interventions"]
    assert [r.url.params.get("cursor") for r in listed][-2:] == [None, OTP_ID]


# --- Bug fixes L44-L48 -----------------------------------------------------------------------


def test_signing_in_checks_the_key_with_one_small_request(site: TestClient, engine: FakeEngine) -> None:
    # L44: the list's pages (up to ten, each with its own timeout) are not read to sign in.
    engine.page_size = 1
    sign_in(site)
    assert [str(r.url) for r in engine.requests] == ["http://127.0.0.1:8080/v1/interventions?limit=1"]
    # Neighbour: the list itself still follows every page.
    page = site.get("/interventions").text
    assert OTP_ID in page
    assert CAPTCHA_ID in page


@pytest.mark.parametrize("body", [b"<html>proxy error</html>", b"[1, 2]", b'"text"', b"\xff\xfe", b""])
def test_a_body_that_is_not_a_json_object_is_the_engine_failing(
    site: TestClient, engine: FakeEngine, body: bytes
) -> None:
    # L45: a 200 with a body that is not a JSON object was an unhandled 500.
    sign_in(site)
    token = csrf(site)
    engine.odd_body = body
    page = site.get("/interventions")
    assert page.status_code == 503
    assert "cannot be reached" in page.text
    assert site.get(f"/interventions/{OTP_ID}").headers["location"] == "/interventions?notice=unavailable"
    assert log_in(site, KEY_A).status_code == 503
    engine.odd_body = None
    # Neighbour: the same sign-in works again once the Engine answers properly.
    assert site.post(f"/interventions/{OTP_ID}", data={"answer": "424242", "csrf": token}).status_code == 303


def test_a_list_whose_items_are_not_a_list_is_the_engine_failing(
    site: TestClient, engine: FakeEngine
) -> None:
    sign_in(site)
    engine.odd_body = b'{"items": 5}'
    assert site.get("/interventions").status_code == 503


def test_a_refusal_with_an_odd_body_is_still_explained(site: TestClient, engine: FakeEngine) -> None:
    # L45, _error_code: a 409 whose body is a JSON list was an AttributeError.
    sign_in(site)
    token = csrf(site)
    engine.answer_status, engine.answer_body = 409, b"[]"
    response = site.post(f"/interventions/{OTP_ID}", data={"answer": "424242", "csrf": token})
    assert response.headers["location"] == "/interventions?notice=already_answered"


def test_the_sign_in_form_carries_a_token_that_must_come_back(site: TestClient, engine: FakeEngine) -> None:
    # L46: without the form's token (a forged form from another site) the Engine is not asked.
    assert site.post("/login", data={"api_key": KEY_A}).status_code == 403
    token = login_token(site)
    assert site.post("/login", data={"api_key": KEY_A, "csrf": "guess"}).status_code == 403
    other = TestClient(site.app, follow_redirects=False)  # another browser: no token cookie
    response = other.post("/login", data={"api_key": KEY_A, "csrf": token})
    assert response.status_code == 403
    assert "expired" in response.text
    assert COOKIE not in response.cookies
    assert engine.requests == []
    # Neighbour: the form as served signs in, and its token cookie is short-lived and scoped.
    header = site.get("/login").headers["set-cookie"]
    assert f"{LOGIN_COOKIE}=" in header
    assert "Max-Age=600" in header
    assert "Path=/login" in header
    assert "HttpOnly" in header
    sign_in(site)


def test_failed_sign_ins_are_throttled_per_address_before_the_engine(engine: FakeEngine) -> None:
    # L46: one client's wrong keys must not use up the Engine's allowance for everyone.
    app = create_app(Settings(_env_file=None), httpx.MockTransport(engine))  # type: ignore[call-arg]
    attacker = TestClient(app, follow_redirects=False, client=("203.0.113.9", 1))
    for _ in range(20):
        assert log_in(attacker, "ctk_wrong").status_code == 401
    asked = len(engine.requests)
    response = log_in(attacker, KEY_A)
    assert response.status_code == 429
    assert "Too many attempts" in response.text
    assert len(engine.requests) == asked, "refused before the Engine is asked"
    # Neighbour: another address still signs in.
    sign_in(TestClient(app, follow_redirects=False, client=("198.51.100.7", 1)))


def test_nineteen_failures_still_allow_the_right_key(site: TestClient) -> None:
    for _ in range(19):
        assert log_in(site, "ctk_wrong").status_code == 401
    sign_in(site)


def test_the_throttle_forgets_failures_after_the_window(monkeypatch: pytest.MonkeyPatch) -> None:
    now = [1000.0]
    monkeypatch.setattr("human_interface.signins.time.monotonic", lambda: now[0])
    throttle = LoginThrottle(limit=2, window_s=60)
    throttle.failed("a")
    throttle.failed("a")
    assert throttle.blocked("a")
    assert not throttle.blocked("b")
    now[0] += 61
    assert not throttle.blocked("a")


def test_attempts_sent_at_once_cannot_all_pass_the_throttle() -> None:
    # Review of L46: the place is taken before the Engine is asked, so attempts waiting for
    # its answer count already.
    throttle = LoginThrottle(limit=2, window_s=60)
    first, second = throttle.begin("a"), throttle.begin("a")
    assert first is not None
    assert second is not None
    assert throttle.begin("a") is None, "a third, while two wait, is refused"
    # A right key frees its place; a wrong one keeps it.
    throttle.succeeded("a", first)
    assert throttle.begin("a") is not None
    assert throttle.begin("b") is not None, "another address is its own"


def test_the_engines_rate_limit_at_sign_in_says_try_again_later(site: TestClient, engine: FakeEngine) -> None:
    # L46: a 429 from the Engine is "too many attempts", not "cannot be reached".
    engine.limited = True
    response = log_in(site, KEY_A)
    assert response.status_code == 429
    assert "Too many attempts. Please try again in a minute." in response.text
    assert "cannot be reached" not in response.text
    engine.limited = False
    sign_in(site)


def test_signing_in_again_ends_the_old_session(site: TestClient) -> None:
    # L47: the session the browser already carried is deleted on the server.
    sign_in(site)
    old = site.cookies[COOKIE]
    sign_in(site)
    new = site.cookies[COOKIE]
    assert new != old
    assert site.get("/interventions").status_code == 200, "the new session works"
    site.cookies.set(COOKIE, old)
    assert site.get("/interventions").headers["location"] == "/login"


def test_signing_out_deletes_the_session_on_the_server(site: TestClient) -> None:
    # L47: replaying the old cookie after signing out does not work.
    sign_in(site)
    old = site.cookies[COOKIE]
    assert site.post("/logout", data={"csrf": csrf(site)}).status_code == 303
    site.cookies.set(COOKIE, old)
    assert site.get("/interventions").headers["location"] == "/login"


@pytest.mark.parametrize(
    ("host", "secure", "warns"),
    [
        ("127.0.0.1", False, False),
        ("localhost", False, False),
        ("::1", False, False),
        ("[::1]", False, False),
        ("0.0.0.0", False, True),
        ("::", False, True),
        ("192.0.2.4", False, True),
        ("web.example", False, True),
        ("0.0.0.0", True, False),
    ],
)
def test_an_insecure_cookie_on_a_public_address_is_warned_about(host: str, secure: bool, warns: bool) -> None:
    # L48: the local default stays quiet; anything else without Secure cookies is reported.
    settings = Settings(_env_file=None, host=host, cookie_secure=secure)  # type: ignore[call-arg]
    warning = insecure_cookie_warning(settings)
    assert (warning is not None) == warns
    if warning:
        assert "HUMAN_INTERFACE_COOKIE_SECURE" in warning


# --- Review_1 part 2: logins a person types, questions of the AI building a courier ----------

LOGIN_ID = "01a2111d-b3a8-7cc2-a6b1-c5e86fea3ebc"
BUILD_ID = "01a2111d-b3a8-7cc2-a6b1-c5e86fea3ebd"
SECRET = "pa55-typed-by-a-person"
FIELDS = [
    {"name": "username", "label": "User <b>name</b>", "secret": False},
    {"name": "password", "label": "Password"},
    {"name": "otp", "label": "One-time code", "optional": True, "max_length": 8},
]


def login_challenge(intervention_id: str = LOGIN_ID, **extra: Any) -> dict[str, Any]:
    item = challenge(intervention_id, "relogin", **{"fields": FIELDS, "purpose": "lookup", **extra})
    item.pop("response_format")
    return item


@pytest.fixture
def with_login(engine: FakeEngine) -> FakeEngine:
    engine.items[LOGIN_ID] = login_challenge()
    return engine


def test_a_login_challenge_asks_one_input_per_value(site: TestClient, with_login: FakeEngine) -> None:
    sign_in(site)
    page = site.get(f"/interventions/{LOGIN_ID}").text
    assert "<h1>Sign in again</h1>" in page
    assert 'name="f_username" type="text"' in page
    assert 'name="f_password" type="password"' in page, "secret unless said otherwise"
    assert 'name="f_otp" type="password"' in page
    assert re.search(r'name="f_otp"[^>]*maxlength="8"(?![^>]*required)', page)
    assert re.search(r'name="f_password"[^>]*maxlength="256"[^>]*required', page)
    assert "(optional)" in page
    assert "<b>name</b>" not in page, "labels are escaped"
    assert 'name="answer"' not in page
    assert "Sign in again" in site.get("/interventions").text


def test_named_values_are_sent_as_an_answer_without_empty_optional_ones(
    site: TestClient, with_login: FakeEngine
) -> None:
    sign_in(site)
    token = csrf(site, f"/interventions/{LOGIN_ID}")
    data = {
        "f_username": "  someone ",
        "f_password": f" {SECRET} ",
        "f_otp": "",
        "f_other": "x",
        "csrf": token,
    }
    response = site.post(f"/interventions/{LOGIN_ID}", data=data)
    assert (response.status_code, response.headers["location"]) == (303, "/interventions?notice=sent")
    # A secret is sent as typed; an undeclared input is not sent; an empty optional one is left out.
    assert with_login.answers == [(LOGIN_ID, {"username": "someone", "password": f" {SECRET} "})]


def test_a_refused_login_is_never_put_back_into_the_page(site: TestClient, with_login: FakeEngine) -> None:
    sign_in(site)
    token = csrf(site, f"/interventions/{LOGIN_ID}")
    with_login.answer_status = 422
    data = {"f_username": "someone-visible", "f_password": SECRET, "csrf": token}
    response = site.post(f"/interventions/{LOGIN_ID}", data=data)
    assert response.status_code == 422
    assert "does not have the expected form" in response.text
    assert SECRET not in response.text
    assert "someone-visible" not in response.text


@pytest.mark.parametrize(
    "values",
    [
        {"f_username": "a", "f_password": "x\ny"},
        {"f_username": "a", "f_password": "x\x85y"},
        {"f_username": "a", "f_password": "p", "f_otp": "123456789"},
        {"f_username": "a" * 257, "f_password": "p"},
    ],
)
def test_a_value_the_engine_would_refuse_is_not_sent(
    site: TestClient, with_login: FakeEngine, values: dict[str, str]
) -> None:
    sign_in(site)
    token = csrf(site, f"/interventions/{LOGIN_ID}")
    response = site.post(f"/interventions/{LOGIN_ID}", data={**values, "csrf": token})
    assert response.status_code == 422
    assert with_login.answers == []


def test_a_login_answer_needs_the_pages_token_and_a_sane_size(
    site: TestClient, with_login: FakeEngine
) -> None:
    sign_in(site)
    assert site.post(f"/interventions/{LOGIN_ID}", data={"f_password": SECRET}).status_code == 403
    token = csrf(site, f"/interventions/{LOGIN_ID}")
    huge = {"f_password": "x" * 200_000, "csrf": token}
    assert site.post(f"/interventions/{LOGIN_ID}", data=huge).status_code == 413
    # Refused by its declared size, and also when it does not say (sent in pieces).
    declared = site.post(
        f"/interventions/{LOGIN_ID}", content=b"csrf=x", headers={"content-length": "999999999",
        "content-type": "application/x-www-form-urlencoded"},
    )  # fmt: skip
    assert declared.status_code == 413

    def pieces() -> Iterator[bytes]:
        yield f"csrf={token}&f_password=".encode()
        for _ in range(200):
            yield b"x" * 1000

    streamed = site.post(
        f"/interventions/{LOGIN_ID}", content=pieces(),
        headers={"content-type": "application/x-www-form-urlencoded"},
    )  # fmt: skip
    assert streamed.status_code == 413
    assert with_login.answers == []


def test_a_text_answer_is_still_one_response(site: TestClient, engine: FakeEngine) -> None:
    sign_in(site)
    token = csrf(site)
    assert site.post(f"/interventions/{OTP_ID}", data={"answer": "1" * 65, "csrf": token}).status_code == 422
    assert engine.answers == []
    site.post(f"/interventions/{OTP_ID}", data={"answer": "424242", "f_password": "x", "csrf": token})
    assert engine.answers == [(OTP_ID, "424242")]


def test_broken_fields_offer_no_form(site: TestClient, engine: FakeEngine) -> None:
    engine.items[LOGIN_ID] = login_challenge(fields=[{"name": "Bad-Name", "label": "x"}])
    sign_in(site)
    page = site.get(f"/interventions/{LOGIN_ID}").text
    assert "cannot be answered here" in page
    assert '<form method="post" action="/interventions/' not in page
    token = csrf(site)
    assert site.post(f"/interventions/{LOGIN_ID}", data={"f_password": "x", "csrf": token}).status_code == 404
    assert engine.answers == []


def test_a_question_of_the_ai_building_a_courier_names_no_tracking_number(
    site: TestClient, engine: FakeEngine
) -> None:
    engine.items[BUILD_ID] = challenge(BUILD_ID, "otp", purpose="build", tracking_number=None)
    sign_in(site)
    page = site.get(f"/interventions/{BUILD_ID}").text
    assert "The AI building demosite asks" in page
    assert "None" not in page
    # The AI wrote the question after reading a site anyone could change: people are warned.
    assert "never with any other password or code" in page
    assert "The AI&#39;s words:" in page or "The AI's words:" in page
    assert '<blockquote class="prompt untrusted">' in page
    listed = site.get("/interventions").text
    assert "the AI building this courier asks" in listed


@pytest.mark.parametrize(
    "fields",
    [
        None,
        [],
        "x",
        [{"name": "a", "label": "A"}] * 2,
        [{"name": "a", "label": "A", "secret": "no"}],
        [{"name": "a", "label": "A", "max_length": 5000}],
        [{"name": "a", "label": ""}],
        [{"name": f"f{i}", "label": "F"} for i in range(9)],
    ],
)
def test_only_well_formed_fields_become_inputs(fields: Any) -> None:
    assert answer_fields(fields) is None


def test_fields_get_the_contracts_defaults() -> None:
    assert answer_fields([{"name": "pw", "label": "Password"}]) == [
        {"name": "pw", "label": "Password", "secret": True, "optional": False, "max_length": 256}
    ]
