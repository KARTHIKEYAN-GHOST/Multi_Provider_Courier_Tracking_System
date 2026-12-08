"""Whether a page is a bot-protection wall instead of the site (Phase 9: discovery notes it,
and a site behind one is never trusted with a requester's login before a proof).

Only fixed signatures of the big vendors, read from the status, the headers and the first
64 KiB of the body, case-folded. A page that merely mentions a vendor in its text is not a
wall: each rule needs a vendor's own marker (a header, a script path or a challenge id), most
together with the status such a wall answers with. Plain substring searches: linear, so a
hostile page cannot slow it down.
"""

from __future__ import annotations

from collections.abc import Mapping

#: How much of a body is looked at.
MAX_BYTES = 64 * 1024


def detect(status: int, headers: Mapping[str, str], body: bytes) -> str | None:
    """The vendor whose bot wall this answer is (``cloudflare``, ``turnstile``, ``datadome``,
    ``perimeterx``, ``imperva``, ``akamai``, ``aws_waf``), or None."""
    head = {str(k).lower(): str(v).lower() for k, v in headers.items()}
    text = body[:MAX_BYTES].decode("utf-8", "replace").casefold()
    server = head.get("server", "")
    if head.get("cf-mitigated") == "challenge":
        return "cloudflare"
    if (
        "cloudflare" in server
        and status in (403, 503)
        and any(mark in text for mark in ("just a moment...", "cf-chl-", "challenge-platform"))
    ):
        return "cloudflare"
    if "challenges.cloudflare.com/turnstile" in text and text.count("<form") <= 1:
        return "turnstile"
    if "x-datadome" in head or "captcha-delivery.com" in text:
        return "datadome"
    if "px-captcha" in text or "_pxcaptcha" in text:
        return "perimeterx"
    if "_incapsula_resource" in text or "incapsula incident" in text:
        return "imperva"
    if "akamaighost" in server and status == 403 and "reference #" in text:
        return "akamai"
    if head.get("x-amzn-waf-action") == "challenge":
        return "aws_waf"
    return None
