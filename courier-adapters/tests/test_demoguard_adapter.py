"""Demo Guard Logistics: signing in on every lookup, and reading the (provisional) result page."""

from __future__ import annotations

from datetime import UTC, datetime
from urllib.parse import parse_qs

import httpx
import pytest

from adapters.demoguard import DemoGuardAdapter
from adapters.demoguard.parser import is_login_page, login_form_token, parse_tracking_page
from courier_adapter_sdk import AuthExpired, AuthInvalid, SchemaDrift, ShipmentNotFound

from .adapter_support import run_track

BASE = "http://127.0.0.1:18090"
SECRET = {"email": "ops@example.com", "password": "not-a-real-password"}
TOKEN = "0123456789abcdef0123456789abcdef"

LOGIN_PAGE = (
    "<html><body><form method='post' action='/secure/login'>"
    f"<input type='hidden' name='form_token' value='{TOKEN}'>"
    "<input name='email'><input type='password' name='password'>"
    "<button>Sign in</button></form></body></html>"
)
TRACK_PAGE = (
    "<html><body><main><table><thead><tr><th>Date</th><th>Status</th><th>Location</th></tr></thead>"
    "<tbody>"
    "<tr><td>06-12-2026 10:30</td><td>Delivered</td><td>Bengaluru</td></tr>"
    "<tr><td>05-12-2026 08:00</td><td>In Transit</td><td>Chennai</td></tr>"
    "<tr><td>04-12-2026 09:00</td><td>Booked</td><td>Chennai</td></tr>"
    "</tbody></table></main></body></html>"
)
NOT_FOUND_PAGE = "<html><body><main><p>No shipment found for this number.</p></main></body></html>"


def site(
    track_page: str, accept_login: bool = True, seen: list[httpx.Request] | None = None
) -> DemoGuardAdapter:
    def handler(request: httpx.Request) -> httpx.Response:
        if seen is not None:
            seen.append(request)
        if request.url.path == "/secure/login" and request.method == "GET":
            return httpx.Response(200, text=LOGIN_PAGE, headers={"content-type": "text/html"})
        if request.url.path == "/secure/login" and request.method == "POST":
            if accept_login:
                return httpx.Response(302, headers={"location": "/secure/track?number=DEMO-OK-1"})
            return httpx.Response(200, text=LOGIN_PAGE, headers={"content-type": "text/html"})
        if request.url.path == "/secure/track":
            return httpx.Response(200, text=track_page, headers={"content-type": "text/html"})
        return httpx.Response(404)

    return DemoGuardAdapter(base_url=BASE, transport=httpx.MockTransport(handler))


def test_the_sign_in_forms_token_is_read() -> None:
    assert login_form_token(LOGIN_PAGE) == TOKEN
    assert is_login_page(LOGIN_PAGE)
    assert not is_login_page(TRACK_PAGE)


@pytest.mark.parametrize(
    "html",
    [
        "<html><body><form><input type='password' name='password'></form></body></html>",
        "<html><body><input name='form_token' value='../../admin'></body></html>",
    ],
)
def test_a_sign_in_page_without_a_usable_token_is_schema_drift(html: str) -> None:
    with pytest.raises(SchemaDrift):
        login_form_token(html)


def test_the_history_table_is_read_oldest_first_in_utc() -> None:
    events = parse_tracking_page(TRACK_PAGE)
    assert [e.raw_status for e in events] == ["booked", "in-transit", "delivered"]
    assert events[-1].occurred_at == datetime(2026, 12, 6, 5, 0, tzinfo=UTC), "10:30 IST is 05:00 UTC"


def test_a_not_found_page_is_shipment_not_found() -> None:
    with pytest.raises(ShipmentNotFound):
        parse_tracking_page(NOT_FOUND_PAGE)


def test_a_page_without_history_is_schema_drift() -> None:
    with pytest.raises(SchemaDrift):
        parse_tracking_page("<html><body><main>Something else</main></body></html>")


async def test_the_adapter_signs_in_with_the_stored_login_and_reads_the_page() -> None:
    seen: list[httpx.Request] = []
    result = await run_track(site(TRACK_PAGE, seen=seen), "DEMO-OK-1", SECRET)
    assert [e.raw_status for e in result.events] == ["booked", "in-transit", "delivered"]
    assert result.raw_response.body == TRACK_PAGE
    posted = next(r for r in seen if r.method == "POST")
    form = parse_qs(posted.content.decode())
    assert form["email"] == [SECRET["email"]]
    assert form["password"] == [SECRET["password"]]
    assert form["form_token"] == [TOKEN]
    assert seen[-1].url.params["number"] == "DEMO-OK-1"


async def test_a_refused_login_is_auth_invalid() -> None:
    with pytest.raises(AuthInvalid):
        await run_track(site(TRACK_PAGE, accept_login=False), "DEMO-OK-1", SECRET)


async def test_a_session_that_ends_before_the_tracking_page_is_auth_expired() -> None:
    with pytest.raises(AuthExpired):
        await run_track(site(LOGIN_PAGE), "DEMO-OK-1", SECRET)


async def test_an_unknown_number_is_shipment_not_found() -> None:
    with pytest.raises(ShipmentNotFound):
        await run_track(site(NOT_FOUND_PAGE), "DEMO-NOPE-1", SECRET)
