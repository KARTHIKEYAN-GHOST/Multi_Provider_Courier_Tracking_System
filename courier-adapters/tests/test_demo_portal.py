"""Demo Portal (2026-12-09): the demo courier behind an e-mail and password sign-in AND a one-time
code, with a picture check for public lookups. Test tooling for the first build that asks the
requester; these tests keep the site honest: nothing about the code or the picture can be
worked out, and the code is read only from the account's pretend phone, with its key."""

from __future__ import annotations

import re
import threading
from collections.abc import Iterator

import httpx
import pytest

from demo_site import portal
from demo_site.server import make_server

EMAIL, PASSWORD, INBOX_KEY = "ops@demo-portal.example", "Portal & <odd>/pass-123", "inbox-key-0123456789"


@pytest.fixture
def site(monkeypatch: pytest.MonkeyPatch) -> Iterator[str]:
    monkeypatch.setenv("DEMO_SITE_PORTAL_EMAIL", EMAIL)
    monkeypatch.setenv("DEMO_SITE_PORTAL_PASSWORD", PASSWORD)
    monkeypatch.setenv("DEMO_SITE_PORTAL_INBOX_KEY", INBOX_KEY)
    server = make_server("127.0.0.1", 0)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    yield f"http://127.0.0.1:{server.server_address[1]}"
    server.shutdown()
    server.server_close()


def newest_code(client: httpx.Client) -> str:
    page = client.get("/portal/inbox", params={"key": INBOX_KEY}).text
    codes = re.findall(r'<strong class="otp">(\d{6})</strong>', page)
    assert codes, page
    return str(codes[0])


def sign_in(client: httpx.Client, password: str = PASSWORD) -> httpx.Response:
    return client.post("/portal/login", data={"email": EMAIL, "password": password})


def test_tracking_needs_a_sign_in_then_a_code_then_shows_the_scans(site: str) -> None:
    with httpx.Client(base_url=site) as client:
        first = client.get("/portal/track", params={"number": "PORTAL-OK-1"})
        assert first.status_code == 302
        assert first.headers["location"].startswith("/portal/login?next=")
        assert 'name="password"' in client.get(first.headers["location"]).text
        signed = sign_in(client)
        assert signed.status_code == 303
        assert signed.headers["location"].startswith("/portal/otp?next=")
        assert "demo_portal_session" not in client.cookies, "a password alone is not enough"
        asked = client.get(signed.headers["location"]).text
        assert "We sent a 6-digit code" in asked
        assert client.get("/portal/track", params={"number": "PORTAL-OK-1"}).status_code == 302
        done = client.post(
            "/portal/otp", data={"code": newest_code(client), "next": "/portal/track?number=PORTAL-OK-1"}
        )
        assert done.status_code == 303
        assert done.headers["location"] == "/portal/track?number=PORTAL-OK-1"
        page = client.get(done.headers["location"]).text
    scans = re.findall(r'<td class="what">([^<]+)</td>', page)
    assert scans == ["Delivered", "Out for delivery", "In transit", "Picked up", "Booked"]
    assert re.search(r'<td class="at">\d\d/\d\d/2026 \d\d:\d\d</td>', page)
    assert PASSWORD not in page


def test_a_wrong_password_or_code_gets_no_session(site: str) -> None:
    with httpx.Client(base_url=site) as client:
        texted = client.get("/portal/inbox", params={"key": INBOX_KEY}).text.count('class="otp"')
        refused = sign_in(client, "wrong-password")
        assert refused.status_code == 200
        assert "Invalid email or password." in refused.text
        after = client.get("/portal/inbox", params={"key": INBOX_KEY}).text.count('class="otp"')
        assert after == texted or after == portal._INBOX_SIZE, "no code for a wrong password"
        sign_in(client)
        right = newest_code(client)
        wrong = "000000" if right != "000000" else "111111"
        again = client.post("/portal/otp", data={"code": wrong})
        assert again.status_code == 200
        assert "The code is not right." in again.text
        assert "demo_portal_session" not in client.cookies
        # Three wrong codes end the half-done sign-in.
        client.post("/portal/otp", data={"code": wrong})
        client.post("/portal/otp", data={"code": wrong})
        assert client.post("/portal/otp", data={"code": right}).status_code == 400


def test_codes_are_random_and_the_inbox_needs_its_key(site: str) -> None:
    with httpx.Client(base_url=site) as client:
        sign_in(client)
        one = newest_code(client)
        sign_in(client)
        two = newest_code(client)
        assert client.get("/portal/inbox").status_code == 403, "the agent can reach the site, not the phone"
        assert client.get("/portal/inbox", params={"key": "guess"}).status_code == 403
    assert re.fullmatch(r"\d{6}", one)
    assert re.fullmatch(r"\d{6}", two)


def test_a_public_lookup_of_a_captcha_number_asks_a_random_picture_check(site: str) -> None:
    with httpx.Client(base_url=site) as client:
        page = client.get("/portal/track", params={"number": "PORTAL-CAPTCHA-1"}).text
        token = re.search(r'name="token" value="([0-9a-f]{32})"', page)
        assert token
        picture = client.get(f"/portal/captcha/{token.group(1)}.png")
        assert picture.headers["content-type"] == "image/png"
        assert picture.content.startswith(b"\x89PNG")
        digits = portal.latest_captcha()
        assert digits is not None
        assert digits not in page, "only the picture shows the digits"
        wrong = client.post("/portal/verify", data={"token": token.group(1), "answer": "x"}).text
        assert "The previous answer was not accepted." in wrong
        token = re.search(r'name="token" value="([0-9a-f]{32})"', wrong)
        assert token
        right = client.post(
            "/portal/verify", data={"token": token.group(1), "answer": portal.latest_captcha()}
        )
        assert re.findall(r'<td class="what">([^<]+)</td>', right.text) == [
            "In transit",
            "Picked up",
            "Booked",
        ]
        # A token works once.
        assert client.post("/portal/verify", data={"token": token.group(1), "answer": "1"}).status_code == 400


def test_an_unknown_number_is_a_normal_page_saying_so(site: str) -> None:
    with httpx.Client(base_url=site) as client:
        sign_in(client)
        client.post("/portal/otp", data={"code": newest_code(client)})
        page = client.get("/portal/track", params={"number": "PORTAL-NOPE-1"})
    assert page.status_code == 200
    assert portal.NOT_FOUND in page.text


def test_without_a_password_set_the_portal_is_unavailable(site: str, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("DEMO_SITE_PORTAL_PASSWORD")
    with httpx.Client(base_url=site) as client:
        assert client.get("/portal/login").status_code == 503
        assert client.get("/portal/track", params={"number": "PORTAL-OK-1"}).status_code == 503


def test_a_next_address_with_a_line_break_never_reaches_the_redirect_header(site: str) -> None:
    with httpx.Client(base_url=site) as client:
        sign_in(client)
        done = client.post(
            "/portal/otp",
            data={"code": newest_code(client), "next": "/portal/track\r\nSet-Cookie: planted=1"},
        )
        assert done.status_code == 303
        assert done.headers["location"] == "/portal/track"
        assert "planted" not in client.cookies
        assert "planted" not in str(done.headers)


@pytest.mark.parametrize(
    "asked",
    ["/portal/track\nX: 1", "/portal/track?number=A B", "/portal/track?n=<x>", "//evil.example/portal/track"],
)
def test_only_plain_addresses_of_the_tracking_page_are_kept_as_next(asked: str) -> None:
    assert portal._safe_next(asked) == "/portal/track"
    assert portal._safe_next("/portal/track?number=PORTAL-OK-1") == "/portal/track?number=PORTAL-OK-1"
