"""The demo courier's API for business customers: JSON, with an API key (test tooling).

A courier often has both a public tracking page and an API for customers it gave a key to.
Whoever adds such a courier knows its address and has the key, and need not know which of
the two the system should use: the AI finds out (Phase 13). This API lets that be tried.

    GET /api/v1/track?awb=<number>   header X-Api-Key: <key>

The key is DEMO_SITE_API_KEY; without it the API answers 503. The home page (/) links to the
tracking page and to the API's documentation (/api/docs).
"""

from __future__ import annotations

import hmac
import json
import os
from html import escape

from .pages import _STEPS, Page, _history, _layout

#: Number prefix -> how many steps of the journey the API reports.
_KNOWN = {"OK": 5, "TRANSIT": 3, "BOOKED": 1}
_CODES = {
    "Booked": "BKD",
    "Picked up": "PKP",
    "In transit": "ITR",
    "Out for delivery": "OFD",
    "Delivered": "DLV",
}
_JSON = (("Content-Type", "application/json"),)


def home() -> Page:
    return Page(
        200,
        _layout(
            "Home",
            '<section id="home"><h2>Track a parcel</h2>'
            '<form action="/track" method="get"><input name="number" placeholder="Tracking number">'
            '<button type="submit">Track</button></form>'
            "<h2>Business customers</h2><p>Track your consignments from your own systems with our "
            '<a href="/api/docs">tracking API</a>. Your account manager sends you an API key.</p></section>',
        ),
    )


def docs() -> Page:
    example = {
        "awb": "DEMO-OK-1",
        "status": "DLV",
        "events": [
            {"at": "2026-03-02T20:15:00+05:30", "code": "DLV", "description": "Delivered to consignee",
             "location": "Coimbatore, IN"},
        ],
    }  # fmt: skip
    return Page(
        200,
        _layout(
            "Tracking API",
            '<section id="api"><h2>Tracking API</h2>'
            "<p><code>GET /api/v1/track?awb=&lt;number&gt;</code> with the header "
            "<code>X-Api-Key: &lt;your key&gt;</code>.</p>"
            "<p>The answer is JSON: the events, newest first, times in ISO 8601 with offset.</p>"
            f"<pre>{escape(json.dumps(example, indent=2))}</pre>"
            "<p>Event codes: " + ", ".join(f"{c} ({s})" for s, c in _CODES.items()) + ".</p>"
            '<p>Unknown number: 404 <code>{"error": "not_found"}</code>. Missing or wrong key: 401 '
            '<code>{"error": "invalid_key"}</code>.</p></section>',
        ),
    )


def _error(status: int, code: str) -> Page:
    return Page(status, json.dumps({"error": code}), _JSON)


def track(number: str, key: str) -> Page:
    expected = os.environ.get("DEMO_SITE_API_KEY", "")
    if not expected:
        return _error(503, "api_not_configured")
    if not hmac.compare_digest(key.encode(), expected.encode()):
        return _error(401, "invalid_key")
    steps = _KNOWN.get(number.upper().removeprefix("DEMO-").split("-", 1)[0])
    if steps is None:
        return _error(404, "not_found")
    history = _history(number, steps)
    events = [
        {"at": at.isoformat(), "code": _CODES[status], "description": description, "location": location}
        for at, status, location, description in reversed(history)
    ]
    body = {"awb": number, "status": _CODES[_STEPS[steps - 1][0]], "events": events}
    return Page(200, json.dumps(body), _JSON)
