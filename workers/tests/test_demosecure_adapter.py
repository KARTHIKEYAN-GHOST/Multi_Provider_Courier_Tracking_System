"""Demo Secure Logistics adapter: parsing saved pages, and signing in and fetching through a
mocked site (the tests never use the network)."""

from __future__ import annotations

import urllib.parse
from datetime import UTC, datetime
from pathlib import Path

import httpx
import pytest

from adapters.demosecure import DemoSecureAdapter
from adapters.demosecure.parser import is_login_page, login_form_token, parse_tracking_page
from courier_adapter_sdk import AuthExpired, AuthInvalid, SchemaDrift, ShipmentNotFound

from .adapter_support import run_track

FIXTURES = Path(__file__).parent / "fixtures" / "demosecure"
BASE_URL = "http://127.0.0.1:18090"
SECRET = {"email": "tester@example.com", "password": "correct-horse"}
NUMBER = "TRACKING0001"
ERROR_LINE = '<p class="login-error">Invalid email or password.</p>'


def page(name: str) -> str:
    return (FIXTURES / name).read_text()


def login_form() -> str:
    """The sign-in form as it is shown before a sign-in was tried."""
    return page("login_refused.html").replace(ERROR_LINE, "")


# ----------------------------------------------------------------------------- parser (saved pages)


def test_the_result_page_is_parsed_into_its_five_events_oldest_first() -> None:
    events = parse_tracking_page(page("result_page.html"))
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
    first = events[0]
    assert first.occurred_at == datetime(2026, 4, 12, 4, 11, tzinfo=UTC), "09:41 IST is 04:11 UTC"
    assert first.location is not None
    assert (first.location.city, first.location.country, first.location.raw) == (
        "Chennai",
        "IN",
        "Chennai",
    )
    assert events[-1].occurred_at == datetime(2026, 4, 14, 0, 11, tzinfo=UTC)
    assert [e.occurred_at for e in events] == sorted(e.occurred_at for e in events)


def test_the_not_found_page_is_shipment_not_found() -> None:
    with pytest.raises(ShipmentNotFound):
        parse_tracking_page(page("not_found.html"))


def test_the_refused_sign_in_page_is_auth_invalid_not_schema_drift() -> None:
    assert is_login_page(page("login_refused.html"))
    with pytest.raises(AuthInvalid):
        parse_tracking_page(page("login_refused.html"))


def test_the_sign_in_forms_token_is_read() -> None:
    assert login_form_token(page("login_refused.html")) == "f01a7ee5e33bf570537e4a306f184768"
    assert not is_login_page(page("result_page.html"))


@pytest.mark.parametrize(
    "html",
    [
        "",
        "<html><body>maintenance</body></html>",
        '<div class="consignment"><ol class="scans"></ol></div>',
    ],
    ids=["empty", "other-page", "no-scans"],
)
def test_pages_without_the_expected_structure_are_schema_drift(html: str) -> None:
    with pytest.raises(SchemaDrift):
        parse_tracking_page(html)


def test_a_sign_in_page_without_a_token_is_schema_drift() -> None:
    with pytest.raises(SchemaDrift):
        login_form_token("<html><body><form></form></body></html>")


# ----------------------------------------------------------------------------- adapter (mocked site)


def site(
    requests: list[httpx.Request], *, login_status: int = 200, signed_in: bool = True
) -> httpx.MockTransport:
    def handler(request: httpx.Request) -> httpx.Response:
        requests.append(request)
        path = request.url.path
        if path == "/secure/login" and request.method == "GET":
            return httpx.Response(200, html=login_form())
        if path == "/secure/login" and request.method == "POST":
            if login_status != 200:
                return httpx.Response(login_status, text="refused")
            form = urllib.parse.parse_qs(request.content.decode())
            if form.get("email") == [SECRET["email"]] and form.get("password") == [SECRET["password"]]:
                return httpx.Response(
                    303,
                    headers={"location": "/secure/track", "set-cookie": "session=abc; Path=/"},
                )
            return httpx.Response(200, html=page("login_refused.html"))
        if path == "/secure/track":
            if not signed_in:
                return httpx.Response(302, headers={"location": "/secure/login?next=%2Fsecure%2Ftrack"})
            if request.url.params.get("number") == "UNKNOWN0001":
                return httpx.Response(200, html=page("not_found.html"))
            return httpx.Response(200, html=page("result_page.html"))
        return httpx.Response(404)

    return httpx.MockTransport(handler)


async def test_the_adapter_signs_in_and_reads_the_tracking_page() -> None:
    requests: list[httpx.Request] = []
    adapter = DemoSecureAdapter(base_url=BASE_URL, transport=site(requests))
    result = await run_track(adapter, NUMBER, SECRET)
    assert [e.raw_status for e in result.events][-1] == "delivered"
    assert len(result.events) == 5
    assert result.raw_response.body == page("result_page.html")

    posts = [r for r in requests if r.method == "POST"]
    assert len(posts) == 1
    form = urllib.parse.parse_qs(posts[0].content.decode())
    assert form["form_token"] == ["f01a7ee5e33bf570537e4a306f184768"]
    assert form["email"] == [SECRET["email"]]
    assert form["password"] == [SECRET["password"]]
    tracked = [r for r in requests if r.url.params.get("number") == NUMBER]
    assert len(tracked) == 1


async def test_an_unknown_number_is_shipment_not_found() -> None:
    adapter = DemoSecureAdapter(base_url=BASE_URL, transport=site([]))
    with pytest.raises(ShipmentNotFound):
        await run_track(adapter, "UNKNOWN0001", SECRET)


async def test_a_wrong_password_is_auth_invalid() -> None:
    adapter = DemoSecureAdapter(base_url=BASE_URL, transport=site([]))
    with pytest.raises(AuthInvalid):
        await run_track(adapter, NUMBER, {"email": SECRET["email"], "password": "wrong"})


async def test_a_sign_in_answered_with_401_is_auth_invalid() -> None:
    adapter = DemoSecureAdapter(base_url=BASE_URL, transport=site([], login_status=401))
    with pytest.raises(AuthInvalid):
        await run_track(adapter, NUMBER, SECRET)


async def test_a_sign_in_the_site_does_not_keep_is_auth_expired_not_a_refused_login() -> None:
    # Bug fixes 9 (L20): a lost session is no refused login; AuthInvalid locked the login.
    adapter = DemoSecureAdapter(base_url=BASE_URL, transport=site([], signed_in=False))
    with pytest.raises(AuthExpired):
        await run_track(adapter, NUMBER, SECRET)
