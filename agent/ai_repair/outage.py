"""Whether this machine can reach the internet at all (2026-12-09).

The owner's laptop lost its connection for a few minutes while a courier's site was searched
for: every site failed to connect, and the search was counted as a failed try. Before a task
is reported as failed because nothing answered, a few well-known hosts the service uses anyway
are asked (Wikidata's API host, GitHub's API host; no other third party). When none of them
answers either, the internet is down, not the courier: the Engine is told so
(``network_unreachable``), uses no try and asks again in a few minutes.

Any HTTP answer counts as reachable (an error page is an answer); only no answer at all
(a name that cannot be looked up, a refused or timed-out connection) is not.
"""

from __future__ import annotations

import time
from collections.abc import Sequence
from urllib.parse import urlsplit

import httpx
import structlog

from .agent.net import Net, NetRefused, checked_transport

log = structlog.get_logger()

#: Each reference host's wait for an answer: shorter than a courier's (a well-known host that
#: has not answered in 15 s on a working network is very unusual).
REFERENCE_TIMEOUT_S = 15.0
#: The reference hosts when nothing else is configured.
DEFAULT_REFERENCES = ("https://www.wikidata.org/", "https://api.github.com/")


def reference_urls(wikidata_url: str, github_api_url: str) -> list[str]:
    """The start pages of the Wikidata and GitHub API hosts the service is configured with."""
    found: list[str] = []
    for url in (wikidata_url, github_api_url):
        try:
            host = (urlsplit(url.strip()).hostname or "").lower()
        except ValueError:
            continue
        if host and f"https://{host}/" not in found:
            found.append(f"https://{host}/")
    return found or list(DEFAULT_REFERENCES)


def answers(
    urls: Sequence[str],
    *,
    transport: httpx.BaseTransport | None = None,
    timeout_s: float = REFERENCE_TIMEOUT_S,
    budget_s: float | None = None,
) -> bool | None:
    """True when one of ``urls`` gave any HTTP answer; False when each was asked and none
    answered; None when the fence let none be asked (a host on this machine, say).
    ``budget_s``: the most all the hosts may take together (the caller's task has a bound, so
    the check must not run past it, 2026-12-09); the first host gets a second at least."""
    asked = False
    end = None if budget_s is None else time.monotonic() + max(0.0, budget_s)
    for url in urls[:3]:
        wait = timeout_s
        if end is not None:
            left = end - time.monotonic()
            if asked and left <= 0.1:
                break
            wait = max(1.0 if not asked else 0.1, min(timeout_s, left))
        host = (urlsplit(url).hostname or "").lower()
        net = Net({host}, max_requests=1, pause_s=0)
        try:
            net.spend(url)
        except NetRefused:
            continue
        asked = True
        try:
            with (
                httpx.Client(
                    transport=transport or checked_transport(net),
                    timeout=wait,
                    follow_redirects=False,
                ) as client,
                client.stream("GET", url, headers={"User-Agent": "courier-tracking-connectivity-check"}),
            ):
                return True
        except (httpx.HTTPError, NetRefused):
            continue
    return None if not asked else False


def internet_down(
    urls: Sequence[str],
    *,
    transport: httpx.BaseTransport | None = None,
    budget_s: float | None = None,
) -> bool:
    """Whether none of the reference hosts ``urls`` answers: this machine is offline.
    ``budget_s``: as in :func:`answers`."""
    down = answers(urls, transport=transport, budget_s=budget_s) is False
    if down:
        log.warning("internet_unreachable", references=len(urls))
    return down
