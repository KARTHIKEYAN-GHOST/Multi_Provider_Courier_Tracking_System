"""Finds the official site of a courier added by its name only (Phase 1 of the Review_1
features). The Engine opens a task of kind ``discover``; this answers it.

No model is involved: what is read here (search results, a stranger's page) only feeds fixed
rules, so nothing in it can steer what is done. The steps:

1. Two searches on the Brave Search API, the only host the search may ask.
2. Candidates: https addresses on public hosts, without aggregators, marketplaces, social
   networks, look-alike (punycode) names and the hosts a platform admin rejected.
3. Ranked by fixed rules: the courier's name in the domain counts most, then its words in the
   domain, the search rank, and "track" in the address or title.
4. The best few are fetched, each through a fence that lets only that host (and redirects
   within its own domain, https only) be reached, with the checked-address connection of the
   agent (``checked_transport``): a name that resolves into this machine is refused.
5. The first that answers and carries the courier's name in its domain or on its page is
   reported with what was seen. A platform admin approves it before anything is built: the
   approved host becomes the fence of the AI's work and of the adapter.
"""

from __future__ import annotations

import re
import time
import unicodedata
from dataclasses import dataclass, field
from typing import Any
from urllib.parse import quote, urlsplit, urlunsplit

import httpx
import structlog

from .agent.net import Net, NetRefused, checked_transport
from .engine import Task

log = structlog.get_logger()

#: The most search results read per query, and how many candidates are fetched.
RESULTS_PER_QUERY = 10
MAX_VERIFIED = 3
MAX_REDIRECTS = 3
#: The most bytes read of a search answer and of a candidate page.
MAX_SEARCH_BYTES = 2 * 1024 * 1024
MAX_PAGE_BYTES = 512 * 1024
#: Per connect or read; and the whole task's time: a site that sends a byte every few seconds
#: must not hold the repair service, which does one task at a time.
TIMEOUT_S = 15.0
TASK_DEADLINE_S = 120.0
#: How much of a page is looked at for the name and the title.
MAX_ANALYSED_BYTES = 128 * 1024
#: The pages and the search API are asked for uncompressed bytes: a compressed answer could
#: grow far past the read limit before it is counted.
_PLAIN = {"Accept-Encoding": "identity"}

#: Sites that list or sell many couriers, or are no courier's own: never the answer.
NOT_A_COURIER = frozenset(
    {
        "17track.net", "aftership.com", "trackingmore.com", "parcelsapp.com", "ship24.com",
        "parcelmonitor.com", "packagetrackr.com", "track24.net", "track-trace.com",
        "trackcourier.io", "shiprocket.in", "shipway.com", "clickpost.ai", "pickrr.com",
        "wikipedia.org", "wikidata.org", "facebook.com", "instagram.com", "twitter.com", "x.com",
        "linkedin.com", "youtube.com", "reddit.com", "quora.com", "medium.com", "pinterest.com",
        "justdial.com", "indiamart.com", "glassdoor.com", "ambitionbox.com", "naukri.com",
        "indeed.com", "crunchbase.com", "zaubacorp.com", "tofler.in", "google.com", "apple.com",
        "amazon.com", "amazon.in", "flipkart.com", "trustpilot.com", "mouthshut.com",
        "consumercomplaints.in", "github.com",
    }
)  # fmt: skip

#: Second-level labels under which a domain is registered one level deeper (acme.co.in).
_SECOND_LEVEL = frozenset(
    {"co", "com", "net", "org", "gov", "ac", "edu", "ne", "or", "go", "gen", "firm", "ind"}
)
_WORD = re.compile(r"[a-z0-9]+")
#: Bounded so a hostile page cannot make them scan quadratically.
_TAG = re.compile(rb"<[^<>]{0,2000}>")
#: Words of a courier's name that say nothing about which courier it is.
_FILLER = frozenset(
    {"the", "and", "of", "courier", "couriers", "express", "logistics", "ltd", "limited", "pvt",
     "private", "inc", "co", "company", "services", "service", "india", "parcel", "parcels"}
)  # fmt: skip


class DiscoveryFailed(Exception):
    """No site could be found. The text is reported to the Engine and holds no secret."""


class _TooSlow(Exception):
    """The task's time is up."""


@dataclass(frozen=True)
class Discovered:
    url: str
    evidence: dict[str, Any]


@dataclass
class _Candidate:
    url: str
    host: str
    domain: str
    title: str
    rank: int
    score: float = 0.0
    reasons: list[str] = field(default_factory=list)


def registrable(host: str) -> str:
    """The domain a host is registered under: track.acme.com -> acme.com, www.acme.co.in ->
    acme.co.in. A fixed rule rather than the public suffix list: good enough to group a
    courier's hosts and to keep redirects within one owner; a person approves the result."""
    labels = host.lower().strip(".").split(".")
    if len(labels) >= 3 and len(labels[-1]) == 2 and labels[-2] in _SECOND_LEVEL:
        return ".".join(labels[-3:])
    return ".".join(labels[-2:])


def _ascii_words(text: str) -> list[str]:
    folded = unicodedata.normalize("NFKD", text).encode("ascii", "ignore").decode().lower()
    return _WORD.findall(folded)


def name_words(name: str) -> list[str]:
    """The words of a courier's name that tell it apart (fillers dropped, unless that leaves
    nothing)."""
    words = _ascii_words(name)
    telling = [w for w in words if w not in _FILLER and len(w) >= 2]
    return telling or words


def _https_public(url: str) -> tuple[str, str] | None:
    """(url without its fragment, host) of an https address on a plausible public name."""
    try:
        parts = urlsplit(url.strip())
        host = (parts.hostname or "").lower()
        port = parts.port
    except ValueError:
        return None
    if parts.scheme != "https" or parts.username or parts.password or port not in (None, 443):
        return None
    labels = host.split(".")
    if len(labels) < 2 or not all(re.fullmatch(r"[a-z0-9-]{1,63}", label) for label in labels):
        return None
    if labels[-1].isdigit() or host.endswith((".local", ".internal", ".localhost", ".onion")):
        return None
    clean = urlunsplit(("https", host, parts.path or "/", parts.query, ""))
    return (clean, host) if len(clean) <= 500 else (f"https://{host}/", host)


class Finder:
    """Searches with ``api_key`` at ``search_url``. ``transport``/``page_transport`` replace the
    network in tests; in service both connect only through the fence."""

    def __init__(
        self,
        api_key: str,
        search_url: str = "https://api.search.brave.com/res/v1/web/search",
        *,
        transport: httpx.BaseTransport | None = None,
        page_transport: httpx.BaseTransport | None = None,
        pause_s: float = 1.1,
    ) -> None:
        self._key, self._search_url = api_key, search_url
        self._transport, self._page_transport, self._pause_s = transport, page_transport, pause_s
        self._deadline = time.monotonic() + TASK_DEADLINE_S

    # ------------------------------------------------------------------ the search

    def _search(self, query: str) -> list[dict[str, Any]]:
        host = (urlsplit(self._search_url).hostname or "").lower()
        net = Net({host}, max_requests=1, pause_s=0)
        try:
            net.spend(self._search_url)
        except NetRefused as error:
            raise DiscoveryFailed(f"the search address is not usable ({error})") from None
        transport = self._transport or checked_transport(net)
        with httpx.Client(transport=transport, timeout=self._timeout(), follow_redirects=False) as client:
            try:
                with client.stream(
                    "GET",
                    self._search_url,
                    params={"q": query, "count": RESULTS_PER_QUERY, "safesearch": "strict"},
                    headers={"Accept": "application/json", "X-Subscription-Token": self._key, **_PLAIN},
                ) as response:
                    if response.status_code in (401, 403):
                        raise DiscoveryFailed("the search API refused the key (BRAVE_SEARCH_API_KEY)")
                    if response.status_code == 429:
                        raise DiscoveryFailed("the search API's allowance is used up for now")
                    if response.status_code != 200:
                        raise DiscoveryFailed(f"the search API answered HTTP {response.status_code}")
                    if _compressed(response):
                        raise DiscoveryFailed("the search API sent a compressed answer, though asked not to")
                    body = _read_capped(response, MAX_SEARCH_BYTES, self._deadline)
            except _TooSlow:
                raise DiscoveryFailed("the search API answered too slowly") from None
            except (httpx.HTTPError, NetRefused) as error:
                # Only the kind: the text can carry the address with the query.
                raise DiscoveryFailed(
                    f"the search API could not be reached ({type(error).__name__})"
                ) from None
        try:
            results = httpx.Response(200, content=body).json()["web"]["results"]
        except (ValueError, KeyError, TypeError):
            return []
        return [r for r in results if isinstance(r, dict)] if isinstance(results, list) else []

    # ------------------------------------------------------------------ ranking

    @staticmethod
    def _rank(name: str, rejected: set[str], results: list[list[dict[str, Any]]]) -> list[_Candidate]:
        words = name_words(name)
        compact = "".join(words)
        rejected_domains = {registrable(h) for h in rejected}
        best: dict[str, _Candidate] = {}
        for query_results in results:
            for rank, result in enumerate(query_results):
                checked = _https_public(str(result.get("url") or ""))
                if checked is None:
                    continue
                url, host = checked
                domain = registrable(host)
                if (
                    domain in NOT_A_COURIER
                    or host in rejected
                    or domain in rejected_domains
                    or "xn--" in host
                ):
                    continue
                title = str(result.get("title") or "")[:200]
                label = domain.split(".")[0]
                candidate = _Candidate(url, host, domain, title, rank)
                # Under three letters a name is part of nearly every domain: not counted.
                if len(compact) >= 3 and (label == compact or compact in label.replace("-", "")):
                    candidate.score += 10
                    candidate.reasons.append("name_in_domain")
                else:
                    hits = sum(1 for w in words if len(w) >= 3 and w in label)
                    if hits:
                        candidate.score += 4 * hits / max(len(words), 1)
                        candidate.reasons.append("name_words_in_domain")
                candidate.score += max(0.0, 3 - rank * 0.3)
                if "track" in url.lower() or "track" in title.lower():
                    candidate.score += 1
                    candidate.reasons.append("about_tracking")
                kept = best.get(domain)
                if kept is None or candidate.score > kept.score:
                    best[domain] = candidate
        return sorted(best.values(), key=lambda c: (-c.score, c.rank, c.domain))

    # ------------------------------------------------------------------ checking a candidate

    def _fetch(self, candidate: _Candidate) -> tuple[int, str, bytes] | None:
        """(status, final url, start of the body), following redirects only over https within
        the candidate's own domain; None when it cannot be reached."""
        url = candidate.url
        for _ in range(MAX_REDIRECTS + 1):
            if time.monotonic() >= self._deadline:
                return None
            checked = _https_public(url)
            if checked is None or registrable(checked[1]) != candidate.domain:
                return None
            url, host = checked
            net = Net({host}, max_requests=1, pause_s=0)
            try:
                net.spend(url)
                transport = self._page_transport or checked_transport(net)
                with (
                    httpx.Client(
                        transport=transport, timeout=self._timeout(), follow_redirects=False
                    ) as client,
                    client.stream(
                        "GET", url, headers={"Accept": "text/html,*/*;q=0.5", **_PLAIN}
                    ) as response,
                ):
                    if response.is_redirect:
                        location = response.headers.get("location", "")
                        url = str(httpx.URL(url).join(location))
                        continue
                    if _compressed(response):
                        # Never unpacked (it could grow far past the read limit); not readable.
                        return None
                    return response.status_code, url, _read_capped(response, MAX_PAGE_BYTES, self._deadline)
            except (httpx.HTTPError, NetRefused, ValueError, _TooSlow):
                return None
        return None

    def _timeout(self) -> httpx.Timeout:
        left = max(0.1, min(TIMEOUT_S, self._deadline - time.monotonic()))
        return httpx.Timeout(left)

    def find(self, task: Task) -> Discovered:
        self._deadline = time.monotonic() + TASK_DEADLINE_S
        name = str(task.request.get("name") or "").strip()
        if not name:
            raise DiscoveryFailed("the task names no courier")
        rejected = {str(h).lower() for h in task.request.get("rejected_hosts") or [] if isinstance(h, str)}
        queries = [f"{name} courier tracking", f"{name} track shipment official site"]
        results = []
        for number, query in enumerate(queries):
            if number:
                # The free plan answers one request a second.
                time.sleep(self._pause_s)
            results.append(self._search(query))
        candidates = self._rank(name, rejected, results)
        if not candidates:
            raise DiscoveryFailed("no search result was a possible courier site")
        words = name_words(name)
        tried: list[dict[str, Any]] = []
        for candidate in candidates[:MAX_VERIFIED]:
            fetched = self._fetch(candidate)
            if fetched is None:
                tried.append({"host": candidate.host, "outcome": "unreachable"})
                continue
            status, final_url, body = fetched
            body = body[:MAX_ANALYSED_BYTES]
            page = _TAG.sub(b" ", body).decode("utf-8", "replace")
            on_page = bool(words) and all(w in _ascii_words(page) for w in words)
            page_title = _title(body)
            in_domain = "name_in_domain" in candidate.reasons
            tried.append({"host": candidate.host, "outcome": f"HTTP {status}"})
            if status >= 400 or not (in_domain or on_page):
                continue
            evidence = {
                "queries": queries,
                "name_in_domain": in_domain,
                "name_on_page": on_page,
                "status": status,
                "final_url": final_url,
                "page_title": page_title,
                "search_title": candidate.title,
                "search_rank": candidate.rank + 1,
                "score": round(candidate.score, 2),
                "reasons": candidate.reasons,
                "tried": tried,
                "candidates": [{"host": c.host, "score": round(c.score, 2)} for c in candidates[:8]],
                "note": "found by fixed rules from search results; check the site before approving",
            }
            log.info("site_found", task=task.id, courier=task.adapter_key, host=candidate.host)
            return Discovered(reportable(final_url), evidence)
        raise DiscoveryFailed(
            "no candidate site answered and carried the courier's name ("
            + ", ".join(f"{t['host']}: {t['outcome']}" for t in tried)[:600]
            + ")"
        )


def _compressed(response: httpx.Response) -> bool:
    """Whether the answer is compressed although plain bytes were asked for."""
    return response.headers.get("content-encoding", "identity").strip().lower() not in ("", "identity")


def reportable(url: str) -> str:
    """What is proposed as the courier's address: https, the host and the path (percent-encoded
    where needed), without the query, which came from a stranger's page or redirect and would
    become part of the build's instructions. The whole address stays in the evidence."""
    parts = urlsplit(url)
    path = quote(parts.path or "/", safe="/%-._~!$&'()*+,;=:@")
    clean = f"https://{(parts.hostname or '').lower()}{path}"
    return clean if len(clean) <= 500 else f"https://{(parts.hostname or '').lower()}/"


def _title(body: bytes) -> str:
    """The page's title, found without a regular expression a hostile page could slow down."""
    lower = body.lower()
    start = lower.find(b"<title")
    if start < 0:
        return ""
    opened = lower.find(b">", start, start + 300)
    if opened < 0:
        return ""
    end = lower.find(b"</title>", opened, opened + 2000)
    if end < 0:
        return ""
    return " ".join(body[opened + 1 : end].decode("utf-8", "replace").split())[:200]


def _read_capped(response: httpx.Response, limit: int, deadline: float) -> bytes:
    """At most ``limit`` bytes, as sent (no decompression), before ``deadline``."""
    if response.is_stream_consumed:
        # An answer held in memory already (never one from the network, which streams).
        return response.content[:limit]
    chunks, size = [], 0
    for chunk in response.iter_raw():
        if time.monotonic() >= deadline:
            raise _TooSlow
        chunks.append(chunk)
        size += len(chunk)
        if size >= limit:
            break
    return b"".join(chunks)[:limit]
