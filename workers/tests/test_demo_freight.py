"""Demo Freight (2026-12-10): the demo courier that tracks an AWB and an LRN apart and shows the
full history only after the mobile number given at booking and a code then texted to it. Test
tooling for the live test; these tests keep the site honest: the code exists only after the
mobile number was sent, and is read only from that number's pretend phone."""

from __future__ import annotations

import re
import threading
from collections.abc import Iterator

import httpx
import pytest

from demo_site.freight import BOOKING_MOBILE
from demo_site.server import make_server


@pytest.fixture
def site() -> Iterator[str]:
    server = make_server("127.0.0.1", 0)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    yield f"http://127.0.0.1:{server.server_address[1]}"
    server.shutdown()
    server.server_close()


def codes(client: httpx.Client, mobile: str = BOOKING_MOBILE) -> list[str]:
    page = client.get("/freight/inbox", params={"mobile": mobile}).text
    return re.findall(r'<strong class="otp">(\d{6})</strong>', page)


def scans(page: str) -> int:
    return page.count('<td class="what">')


def test_each_kind_is_tracked_apart(site: str) -> None:
    with httpx.Client(base_url=site) as client:
        as_lrn = client.get("/freight/track", params={"number": "FR-LRN-1", "kind": "lrn"}).text
        assert scans(as_lrn) == 2
        assert 'data-number="FR-LRN-1"' in as_lrn
        as_awb = client.get("/freight/track", params={"number": "FR-LRN-1", "kind": "awb"}).text
        assert "Please enter a valid waybill number." in as_awb
        assert scans(as_awb) == 0
        awb = client.get("/freight/track", params={"number": "FR-AWB-1", "kind": "awb"}).text
        assert scans(awb) == 2
        assert "No consignment found." in client.get("/freight/track", params={"number": "X-1"}).text


def test_the_full_history_needs_the_mobile_number_first_then_the_code_sent_to_it(site: str) -> None:
    with httpx.Client(base_url=site) as client:
        assert codes(client) == [], "no code exists before the mobile number is sent"
        wrong = client.post(
            "/freight/details", data={"number": "FR-LRN-2", "kind": "lrn", "mobile": "9111111111"}
        )
        assert "not registered" in wrong.text
        assert codes(client) == []
        asked = client.post(
            "/freight/details", data={"number": "FR-LRN-2", "kind": "lrn", "mobile": BOOKING_MOBILE}
        )
        token = re.search(r'name="token" value="([0-9a-f]{32})"', asked.text)
        assert token is not None
        (code,) = codes(client)
        bad = client.post(
            "/freight/verify", data={"token": token.group(1), "code": "000000" if code != "000000" else "1"}
        )
        assert "The code is not right." in bad.text
        full = client.post("/freight/verify", data={"token": token.group(1), "code": code}).text
        assert scans(full) == 5
        assert "full history" in full
        # The code is used up.
        again = client.post("/freight/verify", data={"token": token.group(1), "code": code})
        assert again.status_code == 400
