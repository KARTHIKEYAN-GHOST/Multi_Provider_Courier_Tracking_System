"""Phase 9, A19: a bot-protection page is recognised by its vendor's own markers, and the
SDK reports it as a block the Engine pauses the courier for, never as a moved page."""

from __future__ import annotations

import httpx
import pytest

from courier_adapter_sdk import Blocked
from courier_adapter_sdk.botwall import detect
from courier_adapter_sdk.http import check_status


@pytest.mark.parametrize(
    ("status", "headers", "body", "vendor"),
    [
        (403, {"cf-mitigated": "challenge"}, b"", "cloudflare"),
        (503, {"Server": "cloudflare"}, b"<title>Just a moment...</title>", "cloudflare"),
        (403, {"server": "cloudflare"}, b"<div id='cf-chl-widget'>", "cloudflare"),
        (200, {}, b"<script src='https://challenges.cloudflare.com/turnstile/v0/api.js'>", "turnstile"),
        (403, {"x-datadome": "protected"}, b"", "datadome"),
        (403, {}, b"<script src='https://ct.captcha-delivery.com/c.js'>", "datadome"),
        (403, {}, b"<div id='px-captcha'></div>", "perimeterx"),
        (200, {}, b"<script src='/_Incapsula_Resource?x=1'>", "imperva"),
        (403, {"Server": "AkamaiGHost"}, b"Access Denied. Reference #18.2f", "akamai"),
        (405, {"x-amzn-waf-action": "challenge"}, b"", "aws_waf"),
    ],
)
def test_each_vendors_wall_is_recognised(
    status: int, headers: dict[str, str], body: bytes, vendor: str
) -> None:
    assert detect(status, headers, body) == vendor


def test_an_ordinary_403_is_not_a_bot_wall() -> None:
    assert detect(403, {"server": "nginx"}, b"<h1>Forbidden</h1>") is None
    assert detect(403, {"server": "cloudflare"}, b"<h1>Forbidden</h1>") is None


def test_a_page_that_mentions_cloudflare_in_text_is_not_a_bot_wall() -> None:
    # Hostile or innocent: words about a vendor are no vendor's marker.
    text = b"We use Cloudflare, DataDome and Akamai. Just a moment... Incapsula. PerimeterX."
    assert detect(200, {"server": "nginx"}, text) is None
    assert detect(403, {"server": "nginx"}, text) is None


def test_a_tracking_form_behind_a_turnstile_widget_is_a_captcha_not_a_wall() -> None:
    page = b"<form action='/track'><script src='https://challenges.cloudflare.com/turnstile/v0/api.js'>"
    assert detect(200, {}, page) is None


def test_only_the_first_64_kib_are_read() -> None:
    assert detect(403, {}, b" " * (64 * 1024) + b"px-captcha") is None


def test_the_http_check_raises_a_block_named_bot_wall() -> None:
    response = httpx.Response(503, headers={"server": "cloudflare"}, content=b"Just a moment...")
    with pytest.raises(Blocked, match=r"^bot_wall: cloudflare$"):
        check_status(response)
    ordinary = httpx.Response(403, content=b"Forbidden")
    with pytest.raises(Blocked, match="HTTP 403"):
        check_status(ordinary)
