"""Demo Locker Logistics adapter: sign-in, parsing the saved page, and its failure answers."""

from __future__ import annotations

from datetime import UTC, datetime
from pathlib import Path

import httpx
import pytest

from adapters.demolocker import DemoLockerAdapter
from adapters.demolocker.parser import login_form_token, parse_tracking_page
from courier_adapter_sdk import (
    AuthInvalid,
    Blocked,
    ProviderServerError,
    RateLimited,
    SchemaDrift,
    ShipmentNotFound,
)

from .adapter_support import run_track

FIXTURES = Path(__file__).parent / "fixtures" / "demolocker"
SECRET = {"email": "someone@example.com", "password": "made-up-password"}
TOKEN = "16d672581c24f1cd6c86cfa10a0de59a"

LOGIN_PAGE = (
    '<html><body><div class="login"><h2>Business sign in</h2>{error}'
    '<form method="post" action="/secure/login">'
    f'<input type="hidden" name="form_token" value="{TOKEN}">'
    '<input type="hidden" name="next" value="/secure/track">'
    '<input type="email" name="email"><input type="password" name="password">'
    "<button>Sign in</button></form></div></body></html>"
)
NOT_FOUND_PAGE = (
    '<html><body><div class="content">'
    '<div class="empty">Consignment not found. Check the number.</div>'
    "</div></body></html>"
)


def fixture(name: str) -> str:
    return (FIXTURES / name).read_text()


def site(track_page: str, password: str = "made-up-password") -> httpx.MockTransport:
    def handler(request: httpx.Request) -> httpx.Response:
        if request.url.path == "/secure/login" and request.method == "GET":
            return httpx.Response(200, text=LOGIN_PAGE.format(error=""))
        if request.url.path == "/secure/login" and request.method == "POST":
            form = dict(httpx.QueryParams(request.content.decode()))
            assert form["form_token"] == TOKEN
            if form.get("password") != password:
                error = '<p class="login-error">Invalid email or password.</p>'
                return httpx.Response(200, text=LOGIN_PAGE.format(error=error))
            return httpx.Response(
                303,
                headers={"location": "/secure/home", "set-cookie": "session=abc; Path=/"},
            )
        if request.url.path == "/secure/home":
            return httpx.Response(200, text="<html><body>Signed in</body></html>")
        if request.url.path == "/secure/track":
            return httpx.Response(200, text=track_page, headers={"content-type": "text/html"})
        return httpx.Response(404)

    return httpx.MockTransport(handler)


def test_the_saved_page_is_parsed_into_its_five_events_oldest_first() -> None:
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
    first, last = events[0], events[-1]
    assert first.occurred_at == datetime(2026, 4, 12, 4, 11, tzinfo=UTC), "09:41 IST"
    assert last.occurred_at == datetime(2026, 4, 14, 0, 11, tzinfo=UTC), "05:41 IST"
    assert first.location is not None
    assert (first.location.city, first.location.country) == ("Chennai", "IN")
    assert last.location is not None
    assert last.location.city == "Coimbatore"


def test_the_not_found_page_is_shipment_not_found() -> None:
    with pytest.raises(ShipmentNotFound):
        parse_tracking_page(NOT_FOUND_PAGE)


@pytest.mark.parametrize(
    "html",
    ["", "<html><body>Welcome to our homepage</body></html>", '<ol class="scans"></ol>'],
    ids=["empty", "other-page", "no-scans"],
)
def test_pages_without_the_expected_structure_are_schema_drift(html: str) -> None:
    with pytest.raises(SchemaDrift):
        parse_tracking_page(html)


@pytest.mark.parametrize(
    ("html", "error"),
    [
        ("<html><body>Down for maintenance. Please try again later.</body></html>", ProviderServerError),
        ("<html><body>Too many requests</body></html>", RateLimited),
        ("<html><body>Access denied</body></html>", Blocked),
    ],
    ids=["maintenance", "rate-limited", "blocked"],
)
def test_pages_not_about_the_shipment_get_their_own_exception(html: str, error: type[Exception]) -> None:
    with pytest.raises(error):
        parse_tracking_page(html)


def test_scans_of_the_same_minute_keep_their_order_on_a_newest_first_page() -> None:
    # Bug fixes 2, item 5: newest first on the page, so the later of two same-minute scans
    # is listed first.
    def scan(when: str, desc: str) -> str:
        return f'<li class="scan"><span class="ts">{when}</span><span class="desc">{desc}</span></li>'

    html = (
        '<ol class="scans">'
        + scan("26-11-2026 10:15", "Delivered")
        + scan("26-11-2026 10:15", "Out for delivery")
        + scan("25-11-2026 09:00", "In transit")
        + "</ol>"
    )
    assert [e.raw_status for e in parse_tracking_page(html)] == [
        "in-transit",
        "out-for-delivery",
        "delivered",
    ]


def test_an_error_word_outside_the_message_area_is_still_schema_drift() -> None:
    # A changed page whose footer says "try again later" is a page the adapter no longer
    # reads, to be repaired, not a maintenance page for ever (bug fixes 2, item 11).
    help_text = "If tracking does not load, please try again later. " * 10
    html = (
        "<html><body><div class='new-layout'>Shipment on its way</div>"
        f"<footer>{help_text}</footer></body></html>"
    )
    with pytest.raises(SchemaDrift):
        parse_tracking_page(html)


def test_a_long_page_with_an_error_message_is_still_recognized() -> None:
    filler = "<p>About us. Our network covers the whole country.</p>" * 10
    html = f"<html><body>{filler}<div class='alert'>Too many requests</div></body></html>"
    with pytest.raises(RateLimited):
        parse_tracking_page(html)


def test_a_block_page_with_a_large_style_is_still_recognized() -> None:
    # Its message sits in a plain paragraph; its inline style makes it long (bug fixes 3).
    style = "body { font-family: sans-serif; margin: 0 auto; max-width: 60rem; } " * 20
    html = (
        f"<html><head><title>Demo Locker</title><style>{style}</style></head>"
        "<body><p>Access denied.</p></body></html>"
    )
    with pytest.raises(Blocked):
        parse_tracking_page(html)


@pytest.mark.parametrize(
    "html",
    [
        # Built by a script: a changed page, not a maintenance page for ever.
        "<html><head><script>" + "var app = render(document.body); " * 30 + "</script></head>"
        "<body>Loading your shipment... If this takes too long, try again later.</body></html>",
        # A comment is no message.
        "<html><body><!-- maintenance banner goes here --><div>Shipment on its way</div></body></html>",
        # A redesigned page: its menu and footer make it long, so "try again later" in its
        # content is no maintenance message.
        "<html><body><nav>" + "<a href='/x'>Branches and service centres</a>" * 12 + "</nav>"
        "<main>Loading tracking... try again later if nothing shows</main>"
        "<footer>" + "Copyright Demo Locker Logistics. All rights reserved. " * 6 + "</footer></body></html>",
    ],
    ids=["script-built", "comment", "redesigned-with-menu"],
)
def test_a_page_that_only_looks_short_is_schema_drift(html: str) -> None:
    with pytest.raises(SchemaDrift):
        parse_tracking_page(html)


def test_a_block_page_with_its_message_in_the_title_is_recognized() -> None:
    html = "<html><head><title>Access Denied</title></head><body>Reference #18.abc</body></html>"
    with pytest.raises(Blocked):
        parse_tracking_page(html)


def test_a_short_page_with_its_message_in_a_header_heading_is_recognized() -> None:
    with pytest.raises(RateLimited):
        parse_tracking_page(
            "<html><body><header><h1>Too many requests</h1></header><p>Ref 42</p></body></html>"
        )


def test_the_form_token_is_read_from_the_sign_in_page() -> None:
    assert login_form_token(LOGIN_PAGE.format(error="")) == TOKEN


async def test_the_adapter_signs_in_and_returns_the_events_and_keeps_the_page() -> None:
    body = fixture("result_page.html")
    adapter = DemoLockerAdapter(base_url="http://127.0.0.1:18390", transport=site(body))
    result = await run_track(adapter, "TRACKING0001", SECRET)
    assert [e.raw_status for e in result.events][-1] == "delivered"
    assert len(result.events) == 5
    assert result.raw_response.body == body


async def test_a_refused_login_is_auth_invalid() -> None:
    transport = site(fixture("result_page.html"), password="the-right-one")
    adapter = DemoLockerAdapter(base_url="http://127.0.0.1:18390", transport=transport)
    with pytest.raises(AuthInvalid):
        await run_track(adapter, "TRACKING0001", SECRET)


async def test_an_unknown_number_is_shipment_not_found() -> None:
    adapter = DemoLockerAdapter(base_url="http://127.0.0.1:18390", transport=site(NOT_FOUND_PAGE))
    with pytest.raises(ShipmentNotFound):
        await run_track(adapter, "TRACKING0002", SECRET)
