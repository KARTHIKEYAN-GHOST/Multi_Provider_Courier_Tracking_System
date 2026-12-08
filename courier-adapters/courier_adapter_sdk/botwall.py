"""Whether an answer is a bot-protection wall instead of the courier's page (Phase 9, A19).

A wall is not the adapter's to get past, and asking again soon does not help: ``http`` and
``browser`` raise ``Blocked("bot_wall: <vendor>")`` for one, the worker never takes it for a
moved page, and the Engine pauses the courier for a day (its breaker) instead of repairing the
adapter. No contract change: an older Engine sees an ordinary block.

Only fixed signatures of the big vendors, read from the status, the headers and the first
64 KiB of the body, case-folded. A page that merely mentions a vendor in its text is not a
wall: each rule needs a vendor's own marker (a header, a script path or a challenge id), most
together with the status such a wall answers with. Plain substring searches: linear, so a
hostile page cannot slow it down. The AI service keeps the same list
(``courier-ai-repair/ai_repair/botwall.py``) to note walls while it looks for a site; change
both together.
"""

from __future__ import annotations

from collections.abc import Mapping

#: How much of a body is looked at.
MAX_BYTES = 64 * 1024
#: The message prefix of the ``Blocked`` error a wall raises; the Engine reads it.
PREFIX = "bot_wall: "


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
    # Only a page that is nothing but the challenge: a tracking form protected by a Turnstile
    # widget is a CAPTCHA a person may answer (``captcha_required``), not a wall.
    if "challenges.cloudflare.com/turnstile" in text and (status in (403, 503) or "<form" not in text):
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
