"""Demo Secure Logistics adapter: parsing the saved result page, and the sign-in and lookup
against a mocked site (no network)."""

from __future__ import annotations

import urllib.parse
from datetime import UTC, datetime
from pathlib import Path

import httpx
import pytest

from adapters.demosecure import DemoSecureAdapter
from adapters.demosecure.parser import (
    is_login_page,
    login_refused,
    login_token,
    parse_tracking_page,
)
from courier_adapter_sdk import AuthInvalid, SchemaDrift, ShipmentNotFound

from .adapter_support import run_track

FIXTURES = Path(__file__).parent / "fixtures" / "demosecure"
BASE = "http://127.0.0.1:18090"
SECRET = {"email": "someone@example.com", "password": "made-up-password"}
TOKEN = "0123456789abcdef0123456789abcdef"

LOGIN_FORM = (
    "<html><body><div class='login'><h2>Business sign in</h2>"
    '<form method="post" action="/secure/login">'
    f'<input type="hidden" name="form_token" value="{TOKEN}">'
    '<input type="email" name="email"><input type="password" name="password">'
    "<button>Sign in</button></form></div></body></html>"
)
LOGIN_REFUSED = LOGIN_FORM.replace(
    "<h2>Business sign in</h2>",
    '<h2>Business sign in</h2><p class="login-error">Invalid email or password.</p>',
)
NOT_FOUND = (
    "<html><body><div class='content'><p>Consignment not found. Check the number.</p></div></body></html>"
)


def result_page() -> str:
    return (FIXTURES / "result_page.html").read_text()


# ----------------------------------------------------------------------------- parser


def test_the_saved_result_page_is_read_oldest_first() -> None:
    events = parse_tracking_page(result_page())
    assert [e.raw_status for e in events] == [
        "booked",
        "picked-up",
        "in-transit",
        "out-for-delivery",
        "delivered",
    ]
    assert [e.raw_description for e in events] == [
        "Booked",
        "Picked up",
        "In transit",
        "Out for delivery",
        "Delivered",
    ]
    first, last = events[0], events[-1]
    assert first.occurred_at == datetime(2026, 4, 12, 4, 11, tzinfo=UTC), "09:41 IST is 04:11 UTC"
    assert last.occurred_at == datetime(2026, 4, 14, 0, 11, tzinfo=UTC), "05:41 IST is 00:11 UTC"
    assert [e.location.city if e.location else None for e in events] == [
        "Chennai",
        "Chennai",
        "Bengaluru",
        "Coimbatore",
        "Coimbatore",
    ]
    assert first.location is not None
    assert first.location.country == "IN"
    assert [e.occurred_at for e in events] == sorted(e.occurred_at for e in events)


def test_the_not_found_page_is_shipment_not_found() -> None:
    with pytest.raises(ShipmentNotFound):
        parse_tracking_page(NOT_FOUND)


@pytest.mark.parametrize(
    "html",
    [
        "",
        "<html><body>maintenance</body></html>",
        '<ol class="scans"><li class="scan"><span class="desc">Booked</span></li></ol>',
    ],
    ids=["empty", "other-page", "missing-time"],
)
def test_pages_without_the_expected_structure_are_schema_drift(html: str) -> None:
    with pytest.raises(SchemaDrift):
        parse_tracking_page(html)


def test_the_sign_in_form_is_recognized_and_its_token_read() -> None:
    assert login_token(LOGIN_FORM) == TOKEN
    assert is_login_page(LOGIN_FORM)
    assert not login_refused(LOGIN_FORM)
    assert login_refused(LOGIN_REFUSED)
    assert not is_login_page(result_page())


def test_a_sign_in_form_without_a_token_is_schema_drift() -> None:
    with pytest.raises(SchemaDrift):
        login_token("<form><input name='password'></form>")


# ----------------------------------------------------------------------------- adapter (mocked)


class Site:
    """A mocked site: the sign-in form, the sign-in answer and the tracking answer."""

    def __init__(
        self,
        signin: httpx.Response | None = None,
        track: httpx.Response | None = None,
    ) -> None:
        self.signin = signin or httpx.Response(
            303, headers={"location": "/secure/track", "set-cookie": "session=abc; Path=/"}
        )
        self.track = track or httpx.Response(200, text=result_page())
        self.posted: list[dict[str, list[str]]] = []
        self.numbers: list[str] = []

    def handler(self, request: httpx.Request) -> httpx.Response:
        path = request.url.path
        if request.method == "GET" and path == "/secure/login":
            return httpx.Response(200, text=LOGIN_FORM)
        if request.method == "POST" and path == "/secure/login":
            self.posted.append(urllib.parse.parse_qs(request.content.decode()))
            return self.signin
        if request.method == "GET" and path == "/secure/track":
            self.numbers.append(request.url.params.get("number", ""))
            return self.track
        raise AssertionError(f"unexpected request {request.method} {path}")

    def adapter(self) -> DemoSecureAdapter:
        return DemoSecureAdapter(base_url=BASE, transport=httpx.MockTransport(self.handler))


async def test_the_adapter_signs_in_and_reads_the_tracking_page() -> None:
    site = Site()
    result = await run_track(site.adapter(), "DEMO-OK-1", SECRET)
    assert [e.raw_status for e in result.events][-1] == "delivered"
    assert len(result.events) == 5
    assert result.raw_response.body == result_page()
    assert site.posted == [
        {
            "form_token": [TOKEN],
            "email": ["someone@example.com"],
            "password": ["made-up-password"],
        }
    ]
    assert site.numbers == ["DEMO-OK-1"]


async def test_a_refused_sign_in_is_auth_invalid_not_schema_drift() -> None:
    site = Site(signin=httpx.Response(200, text=LOGIN_REFUSED))
    with pytest.raises(AuthInvalid):
        await run_track(site.adapter(), "DEMO-OK-1", SECRET)
    assert site.numbers == []


@pytest.mark.parametrize("status", [401, 403])
async def test_a_sign_in_answered_with_401_or_403_is_auth_invalid(status: int) -> None:
    site = Site(signin=httpx.Response(status, text="no"))
    with pytest.raises(AuthInvalid):
        await run_track(site.adapter(), "DEMO-OK-1", SECRET)


async def test_a_tracking_page_that_sends_back_to_sign_in_is_auth_invalid() -> None:
    site = Site(track=httpx.Response(302, headers={"location": "/secure/login?next=%2Fsecure%2Ftrack"}))
    with pytest.raises(AuthInvalid):
        await run_track(site.adapter(), "DEMO-OK-1", SECRET)


async def test_the_not_found_answer_is_shipment_not_found() -> None:
    site = Site(track=httpx.Response(200, text=NOT_FOUND))
    with pytest.raises(ShipmentNotFound):
        await run_track(site.adapter(), "DEMO-NOPE-1", SECRET)


async def test_a_number_of_the_wrong_shape_is_not_looked_up() -> None:
    site = Site()
    with pytest.raises(ShipmentNotFound):
        await run_track(site.adapter(), "<script>", SECRET)
    assert site.posted == []
    assert site.numbers == []
