"""A tiny HTTP server for the demo courier website (standard library only)."""

from __future__ import annotations

import re
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlsplit

from . import api, freight, portal, secure
from .pages import Page, captcha_image, inbox, render, verify

_NUMBER = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._/-]{0,99}$")
_CAPTCHA = re.compile(r"^/captcha/([0-9a-f]{32})\.png$")
_PORTAL_CAPTCHA = re.compile(r"^/portal/captcha/([0-9a-f]{32})\.png$")
_MAX_FORM_BYTES = 2048


class Handler(BaseHTTPRequestHandler):
    server_version = "DemoCourier/1.0"

    def do_GET(self) -> None:
        url = urlsplit(self.path)
        if url.path == "/healthz":
            return self._send(200, "ok", "text/plain")
        if picture := _CAPTCHA.match(url.path):
            image = captcha_image(picture.group(1))
            if image is None:
                return self._send(404, "<p>Page not found.</p>")
            return self._send(200, image, "image/png", (("Cache-Control", "no-store"),))
        if picture := _PORTAL_CAPTCHA.match(url.path):
            image = portal.captcha_image(picture.group(1))
            if image is None:
                return self._send(404, "<p>Page not found.</p>")
            return self._send(200, image, "image/png", (("Cache-Control", "no-store"),))
        query = parse_qs(url.query)
        cookies = self.headers.get("Cookie", "")
        if url.path == "/portal/login":
            return self._page(portal.login_page(query.get("next", ["/portal/track"])[0]))
        if url.path == "/portal/otp":
            return self._page(portal.otp_page(query.get("next", ["/portal/track"])[0], cookies))
        if url.path == "/portal/inbox":
            return self._page(portal.inbox(query.get("key", [""])[0]))
        if url.path == "/portal/track":
            number = query.get("number", [""])[0]
            if not _NUMBER.match(number):
                return self._send(400, "<p>Enter a tracking number.</p>")
            return self._page(portal.track(number, cookies))
        if url.path == "/freight/track":
            number = query.get("number", [""])[0]
            if not _NUMBER.match(number):
                return self._page(freight.track("", query.get("kind", ["awb"])[0]))
            return self._page(freight.track(number, query.get("kind", ["awb"])[0]))
        if url.path == "/freight/inbox":
            return self._page(freight.inbox(query.get("mobile", [""])[0]))
        if url.path == "/":
            return self._page(api.home())
        if url.path == "/api/docs":
            return self._page(api.docs())
        if url.path == "/api/v1/track":
            awb = query.get("awb", [""])[0]
            if not _NUMBER.match(awb):
                return self._send(400, '{"error": "awb_required"}', "application/json")
            return self._page(api.track(awb, self.headers.get("X-Api-Key", "")))
        if url.path == "/secure/login":
            return self._page(secure.login_page(query.get("next", ["/secure/track"])[0]))
        if url.path not in ("/track", "/inbox", "/secure/track"):
            return self._send(404, "<p>Page not found.</p>")
        number = query.get("number", [""])[0]
        if not _NUMBER.match(number):
            return self._send(400, "<p>Enter a tracking number.</p>")
        if url.path == "/secure/track":
            return self._page(secure.track(number, self.headers.get("Cookie", "")))
        self._page(render(number) if url.path == "/track" else inbox(number))

    def do_POST(self) -> None:
        path = urlsplit(self.path).path
        if path not in (
            "/verify",
            "/secure/login",
            "/portal/login",
            "/portal/otp",
            "/portal/verify",
            "/freight/details",
            "/freight/verify",
        ):
            return self._send(404, "<p>Page not found.</p>")
        try:
            length = int(self.headers.get("Content-Length", ""))
        except ValueError:
            return self._send(400, "<p>Bad request.</p>")
        if not 0 < length <= _MAX_FORM_BYTES:
            return self._send(400, "<p>Bad request.</p>")
        form = parse_qs(self.rfile.read(length).decode("utf-8", "replace"))
        if path == "/secure/login":
            return self._page(secure.sign_in(form))
        if path == "/freight/details":
            return self._page(freight.send_code(form))
        if path == "/freight/verify":
            return self._page(freight.verify(form))
        cookies = self.headers.get("Cookie", "")
        if path == "/portal/login":
            return self._page(portal.sign_in(form))
        if path == "/portal/otp":
            return self._page(portal.check_code(form, cookies))
        if path == "/portal/verify":
            return self._page(portal.verify(form, cookies))
        self._page(verify(form.get("token", [""])[0], form.get("answer", [""])[0]))

    def _page(self, page: Page) -> None:
        kind = dict(page.headers).get("Content-Type", "text/html; charset=utf-8")
        rest = tuple((k, v) for k, v in page.headers if k != "Content-Type")
        self._send(page.status, page.body, kind, rest)

    def _send(
        self,
        status: int,
        body: str | bytes,
        content_type: str = "text/html; charset=utf-8",
        headers: tuple[tuple[str, str], ...] = (),
    ) -> None:
        data = body if isinstance(body, bytes) else body.encode()
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(data)))
        for name, value in headers:
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, format: str, *args: object) -> None:
        """Quiet: this is a test fixture."""


def make_server(host: str = "127.0.0.1", port: int = 8090) -> ThreadingHTTPServer:
    return ThreadingHTTPServer((host, port), Handler)
