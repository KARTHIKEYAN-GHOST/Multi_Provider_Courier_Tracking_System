"""Demo Vault Logistics adapter: parsing a saved page, and signing in and fetching (mocked)."""

from __future__ import annotations

from datetime import UTC, datetime
from pathlib import Path
from urllib.parse import parse_qs

import httpx
import pytest

from adapters.demovault import DemoVaultAdapter
from adapters.demovault.parser import parse_tracking_page
from courier_adapter_sdk import AuthExpired, AuthInvalid, SchemaDrift, ShipmentNotFound

from .adapter_support import run_track

FIXTURES = Path(__file__).parent / "fixtures" / "demovault"
SECRET = {"email": "someone@example.com", "password": "made-up-password"}
TOKEN = "0123456789abcdef0123456789abcdef"
BASE = "http://127.0.0.1:18290"


def fixture(name: str) -> str:
    return (FIXTURES / name).read_text()


def login_page(error: bool = False) -> str:
    message = '<p class="login-error">Sign-in failed.</p>' if error else ""
    return (
        '<html><body><div class="login"><h2>Business sign in</h2>'
        f"{message}"
        '<form method="post" action="/secure/login">'
        f'<input type="hidden" name="form_token" value="{TOKEN}">'
        '<input name="email"><input name="password" type="password">'
        "<button>Sign in</button></form></div></body></html>"
    )


NOT_FOUND = (
    '<html><body><div class="content">'
    '<div class="empty">Consignment not found. Check the number.</div>'
    "</div></body></html>"
)


def site(track_page: str, login_accepted: bool = True) -> httpx.MockTransport:
    def handler(request: httpx.Request) -> httpx.Response:
        if request.url.path == "/secure/login" and request.method == "GET":
            return httpx.Response(200, text=login_page(), headers={"content-type": "text/html"})
        if request.url.path == "/secure/login" and request.method == "POST":
            form = parse_qs(request.content.decode())
            assert form["form_token"] == [TOKEN]
            assert form["email"] == [SECRET["email"]]
            assert form["password"] == [SECRET["password"]]
            if not login_accepted:
                return httpx.Response(200, text=login_page(error=True), headers={"content-type": "text/html"})
            return httpx.Response(
                303,
                headers={
                    "location": "/secure/track?number=TRACKING0001",
                    "set-cookie": "demo_secure_session=abc; Path=/",
                },
            )
        if request.url.path == "/secure/track":
            return httpx.Response(200, text=track_page, headers={"content-type": "text/html"})
        return httpx.Response(404)

    return httpx.MockTransport(handler)


def adapter(transport: httpx.MockTransport) -> DemoVaultAdapter:
    return DemoVaultAdapter(base_url=BASE, transport=transport)


# ----------------------------------------------------------------------------- parser (saved page)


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
    assert (first.location.city, first.location.country) == ("Chennai", "IN")


def test_the_not_found_page_is_shipment_not_found() -> None:
    with pytest.raises(ShipmentNotFound):
        parse_tracking_page(NOT_FOUND)


@pytest.mark.parametrize(
    "html",
    ["", "<html><body>other</body></html>", '<ol class="scans"></ol>'],
    ids=["empty", "other-page", "no-scans"],
)
def test_pages_without_the_expected_structure_are_schema_drift(html: str) -> None:
    with pytest.raises(SchemaDrift):
        parse_tracking_page(html)


# ----------------------------------------------------------------------------- adapter (mocked HTTP)


async def test_the_adapter_signs_in_and_returns_the_events_and_keeps_the_page() -> None:
    body = fixture("result_page.html")
    result = await run_track(adapter(site(body)), "TRACKING0001", SECRET)
    assert [e.raw_status for e in result.events][-1] == "delivered"
    assert len(result.events) == 5
    assert result.raw_response.body == body


async def test_an_unknown_number_is_shipment_not_found() -> None:
    with pytest.raises(ShipmentNotFound):
        await run_track(adapter(site(NOT_FOUND)), "TRACKING0002", SECRET)


async def test_a_refused_login_is_auth_invalid() -> None:
    with pytest.raises(AuthInvalid):
        await run_track(
            adapter(site(fixture("result_page.html"), login_accepted=False)), "TRACKING0001", SECRET
        )


async def test_a_sign_in_page_instead_of_the_result_is_an_ended_session() -> None:
    with pytest.raises(AuthExpired):
        await run_track(adapter(site(login_page())), "TRACKING0001", SECRET)
