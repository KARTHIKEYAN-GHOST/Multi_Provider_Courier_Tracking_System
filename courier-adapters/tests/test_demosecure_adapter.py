"""Demo Secure Logistics adapter: parsing saved pages, and signing in against a mocked site."""

from __future__ import annotations

from datetime import UTC, datetime
from pathlib import Path
from urllib.parse import parse_qs

import httpx
import pytest

from adapters.demosecure import DemoSecureAdapter
from adapters.demosecure.parser import (
    form_token,
    is_login_page,
    login_refused,
    parse_tracking_page,
)
from courier_adapter_sdk import AuthInvalid, ParseError, SchemaDrift, ShipmentNotFound

from .adapter_support import run_track

FIXTURES = Path(__file__).parent / "fixtures" / "demosecure"
BASE_URL = "http://127.0.0.1:18190"
LOGIN = {"email": "tester@example.com", "password": "not-a-real-password"}


def fixture(name: str) -> str:
    return (FIXTURES / name).read_text()


def refused_page() -> str:
    return fixture("login_page.html").replace(
        "<h2>Business sign in</h2>",
        '<h2>Business sign in</h2>\n  <p class="login-error">Invalid email or password.</p>',
    )


# ----------------------------------------------------------------------------- parser (saved pages)


def test_the_saved_result_page_is_parsed_into_its_five_events_oldest_first() -> None:
    events = parse_tracking_page(fixture("result_page.html"))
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
    assert events[0].occurred_at == datetime(2026, 4, 12, 4, 11, tzinfo=UTC), "09:41 IST is 04:11 UTC"
    assert events[-1].occurred_at == datetime(2026, 4, 14, 0, 11, tzinfo=UTC), "05:41 IST is 00:11 UTC"
    assert [e.occurred_at for e in events] == sorted(e.occurred_at for e in events)
    first = events[0]
    assert first.location is not None
    assert (first.location.city, first.location.country, first.location.raw) == (
        "Chennai",
        "IN",
        "Chennai",
    )
    assert events[-1].location is not None
    assert events[-1].location.city == "Coimbatore"


def test_the_saved_not_found_page_is_shipment_not_found() -> None:
    with pytest.raises(ShipmentNotFound):
        parse_tracking_page(fixture("not_found_page.html"))


def test_the_sign_in_page_gives_its_form_token() -> None:
    page = fixture("login_page.html")
    assert form_token(page) == "1cde30155e1be2452c6a5fc6dde576fd"
    assert is_login_page(page)
    assert not login_refused(page)
    assert login_refused(refused_page())
    assert not is_login_page(fixture("result_page.html"))


@pytest.mark.parametrize(
    "html",
    [
        '<html><body><form action="/secure/login"></form></body></html>',
        '<html><body><form action="/secure/login">'
        '<input name="form_token" value="../../admin"></form></body></html>',
        "<html><body>maintenance</body></html>",
    ],
    ids=["no-token", "odd-token", "no-form"],
)
def test_a_sign_in_page_without_a_usable_token_is_schema_drift(html: str) -> None:
    with pytest.raises(SchemaDrift):
        form_token(html)


@pytest.mark.parametrize(
    "html",
    [
        "",
        "<html><body>maintenance</body></html>",
        '<ol class="scans"></ol>',
        '<ol class="scans"><li class="scan"><span class="ts">12-04-2026 09:41</span></li></ol>',
    ],
    ids=["empty", "other-page", "no-scans", "missing-description"],
)
def test_pages_without_the_expected_structure_are_schema_drift(html: str) -> None:
    with pytest.raises(SchemaDrift):
        parse_tracking_page(html)


def test_an_unreadable_date_is_a_parse_error_that_does_not_quote_the_page() -> None:
    html = (
        '<ol class="scans"><li class="scan"><span class="ts">last week</span>'
        '<span class="desc">Booked</span><span class="loc">Chennai</span></li></ol>'
    )
    with pytest.raises(ParseError) as raised:
        parse_tracking_page(html)
    assert "week" not in str(raised.value)


# ----------------------------------------------------------------------------- adapter (mocked site)


def site(
    track_html: str, signin_answer: httpx.Response | None = None
) -> tuple[DemoSecureAdapter, list[httpx.Request]]:
    seen: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        html = {"content-type": "text/html; charset=utf-8"}
        if request.url.path == "/secure/login" and request.method == "GET":
            return httpx.Response(200, text=fixture("login_page.html"), headers=html)
        if request.url.path == "/secure/login" and request.method == "POST":
            if signin_answer is not None:
                return signin_answer
            return httpx.Response(
                303,
                headers={
                    "location": "/secure/track?number=TRACKING0001",
                    "set-cookie": "session=abc123; Path=/; HttpOnly",
                },
            )
        if request.url.path == "/secure/track":
            return httpx.Response(200, text=track_html, headers=html)
        return httpx.Response(404, text="not here")

    return DemoSecureAdapter(base_url=BASE_URL, transport=httpx.MockTransport(handler)), seen


async def test_the_adapter_signs_in_and_reads_the_tracking_page() -> None:
    html = fixture("result_page.html")
    adapter, seen = site(html)
    result = await run_track(adapter, "TRACKING0001", LOGIN)
    assert [e.raw_status for e in result.events][-1] == "delivered"
    assert len(result.events) == 5
    assert result.raw_response.body == html

    assert [(r.method, r.url.path) for r in seen] == [
        ("GET", "/secure/login"),
        ("POST", "/secure/login"),
        ("GET", "/secure/track"),
    ]
    form = parse_qs(seen[1].content.decode())
    assert form["form_token"] == ["1cde30155e1be2452c6a5fc6dde576fd"]
    assert form["email"] == [LOGIN["email"]]
    assert form["password"] == [LOGIN["password"]]
    assert seen[2].url.params["number"] == "TRACKING0001"


async def test_an_unknown_number_is_shipment_not_found() -> None:
    adapter, _ = site(fixture("not_found_page.html"))
    with pytest.raises(ShipmentNotFound):
        await run_track(adapter, "TRACKING0001", LOGIN)


async def test_a_sign_in_form_coming_back_with_its_error_is_auth_invalid() -> None:
    refused = httpx.Response(200, text=refused_page(), headers={"content-type": "text/html; charset=utf-8"})
    adapter, seen = site(fixture("result_page.html"), refused)
    with pytest.raises(AuthInvalid):
        await run_track(adapter, "TRACKING0001", LOGIN)
    assert all(r.url.path != "/secure/track" for r in seen), "no tracking page without a login"


@pytest.mark.parametrize("status", [401, 403])
async def test_a_sign_in_answered_with_401_or_403_is_auth_invalid(status: int) -> None:
    adapter, _ = site(fixture("result_page.html"), httpx.Response(status, text="denied"))
    with pytest.raises(AuthInvalid):
        await run_track(adapter, "TRACKING0001", LOGIN)
