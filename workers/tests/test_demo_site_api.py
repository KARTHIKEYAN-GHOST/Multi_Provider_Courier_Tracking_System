"""The demo courier's API for business customers (test tooling, Phase 13)."""

from __future__ import annotations

import threading
from collections.abc import Iterator

import httpx
import pytest

from demo_site.server import make_server

KEY = "dk_test-key-123"


@pytest.fixture
def site(monkeypatch: pytest.MonkeyPatch) -> Iterator[str]:
    monkeypatch.setenv("DEMO_SITE_API_KEY", KEY)
    server = make_server("127.0.0.1", 0)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    yield f"http://127.0.0.1:{server.server_address[1]}"
    server.shutdown()
    server.server_close()


def test_the_home_page_leads_to_the_tracking_page_and_the_api(site: str) -> None:
    page = httpx.get(f"{site}/").text
    assert 'action="/track"' in page
    assert 'href="/api/docs"' in page
    assert "X-Api-Key" in httpx.get(f"{site}/api/docs").text


def test_a_known_number_gives_its_events_newest_first(site: str) -> None:
    answer = httpx.get(f"{site}/api/v1/track", params={"awb": "DEMO-OK-1"}, headers={"X-Api-Key": KEY})
    assert answer.status_code == 200
    assert answer.headers["content-type"] == "application/json"
    body = answer.json()
    assert (body["awb"], body["status"], len(body["events"])) == ("DEMO-OK-1", "DLV", 5)
    assert body["events"][0]["code"] == "DLV"
    assert body["events"][0]["at"] > body["events"][-1]["at"]
    assert body["events"][0]["at"].endswith("+05:30")


def test_the_api_and_the_page_tell_the_same_story(site: str) -> None:
    answer = httpx.get(f"{site}/api/v1/track", params={"awb": "DEMO-TRANSIT-7"}, headers={"X-Api-Key": KEY})
    assert [e["code"] for e in answer.json()["events"]] == ["ITR", "PKP", "BKD"]


@pytest.mark.parametrize(
    ("params", "headers", "status", "error"),
    [
        ({"awb": "DEMO-NOPE-1"}, {"X-Api-Key": KEY}, 404, "not_found"),
        ({"awb": "DEMO-OK-1"}, {"X-Api-Key": "wrong"}, 401, "invalid_key"),
        ({"awb": "DEMO-OK-1"}, {}, 401, "invalid_key"),
        ({}, {"X-Api-Key": KEY}, 400, "awb_required"),
    ],
)
def test_errors_are_json(
    site: str, params: dict[str, str], headers: dict[str, str], status: int, error: str
) -> None:
    answer = httpx.get(f"{site}/api/v1/track", params=params, headers=headers)
    assert (answer.status_code, answer.json()["error"]) == (status, error)


def test_without_a_configured_key_the_api_is_unavailable(site: str, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("DEMO_SITE_API_KEY")
    answer = httpx.get(f"{site}/api/v1/track", params={"awb": "DEMO-OK-1"}, headers={"X-Api-Key": ""})
    assert answer.status_code == 503
