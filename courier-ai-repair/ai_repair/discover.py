"""Finds the official site of a courier added by its name only (Phase 1 of the Review_1
features). The Engine opens a task of kind ``discover``; this answers it.

No model is involved: what is read here (Wikidata, search results, a stranger's page) only
feeds fixed rules, so nothing in it can steer what is done. The steps:

1. Wikidata first (no key): an item named like the courier whose description says it is a
   courier or logistics company, and its "official website" (P856). People curate it, so a
   look-alike site ranking well in search results does not get there.
2. Otherwise two web searches on Tavily (``TAVILY_API_KEY``). Candidates: https addresses on
   public hosts whose domain carries the courier's name, without aggregators and tracking
   portals (also those named after the courier, like <name>tracking.com), marketplaces,
   social networks, look-alike (punycode) names and the hosts a platform admin rejected.
3. Ranked by fixed rules: the courier's name in the domain counts most, then its words in the
   domain, the search rank, and "track" in the address or title.
4. The best few are fetched, each through a fence that lets only that host (and redirects
   within its own domain, https only) be reached, with the checked-address connection of the
   agent (``checked_transport``): a name that resolves into this machine is refused.
5. The first that answers is reported with what was seen. A platform admin approves it
   before anything is built: the approved host becomes the fence of the AI's work and of the
   adapter.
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

#: Wikidata asks every client to name itself; a generic name, no personal details.
USER_AGENT = "courier-tracking-system-ai-repair/1.0 (courier site discovery)"
#: Words in a Wikidata description that say the item is a courier (or its company). Only
#: telling ones: "cargo airline", "post-punk band" or "mail-order company" are no couriers.
_COURIER_WORDS = frozenset(
    {"courier", "couriers", "logistic", "logistics", "delivery", "deliveries", "parcel",
     "parcels", "postal", "shipping"}
)  # fmt: skip
#: Wikidata items whose official website is looked at (each costs a request).
MAX_WIKIDATA_ITEMS = 3
#: A domain naming one of these but not the courier is a tracking portal for many couriers.
_PORTAL_WORDS = ("track", "parcel", "package", "shipment", "courier", "cargo")
#: What a portal or a reseller adds to a courier's name in its domain (the courier's own site
#: adds none of these; "courier" is left out: trackoncourier.com is Trackon's own).
_LOOK_ALIKE_WORDS = (
    "track", "trace", "status", "online", "check", "parcel", "package", "shipment", "care",
    "help", "support",
)  # fmt: skip

#: The most search results read per query, and how many candidates are fetched.
RESULTS_PER_QUERY = 10
MAX_VERIFIED = 3
MAX_REDIRECTS = 3
#: The most bytes read of a search answer and of a candidate page.
MAX_SEARCH_BYTES = 2 * 1024 * 1024
MAX_PAGE_BYTES = 512 * 1024
#: Per connect or read; and the whole task's time: a site that sends a byte every few seconds
#: must not hold the repair service, which does one task at a time.
#: One request's time. 30 s: a real courier's site answered in 15-23 s from a slow network on
#: 2026-12-07 and was taken for unreachable; the task's own deadline still bounds the whole.
TIMEOUT_S = 30.0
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
        "consumercomplaints.in", "github.com", "ordertracker.com", "trackmypackage.net",
        "track-package.io", "tavily.com",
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


def _refused_because(error: NetRefused) -> str:
    """Why the fence refused, in fixed words: its own text can name the address with the query.
    A name that could not be looked up is usually a short network drop, and the search is
    tried again later (the live test of 2026-12-07 showed only "NetRefused")."""
    text = str(error)
    if "cannot be resolved" in text:
        return "NetRefused: its name could not be looked up (DNS); is the network up?"
    if "private network" in text:
        return "NetRefused: its name leads into this machine or a private network"
    if "allowance" in text:
        return "NetRefused: the allowance of requests is used up"
    return "NetRefused: not an approved address"


class Finder:
    """Looks the courier up on Wikidata (``wikidata_url``, no key) and searches with ``api_key``
    at ``search_url`` (Tavily; empty: no web search). ``transport`` (both APIs) and
    ``page_transport`` replace the network in tests; in service every connection goes through
    the fence."""

    def __init__(
        self,
        api_key: str,
        search_url: str = "https://api.tavily.com/search",
        *,
        wikidata_url: str = "https://www.wikidata.org/w/api.php",
        transport: httpx.BaseTransport | None = None,
        page_transport: httpx.BaseTransport | None = None,
        pause_s: float = 1.0,
    ) -> None:
        self._key, self._search_url, self._wikidata_url = api_key, search_url, wikidata_url
        self._transport, self._page_transport, self._pause_s = transport, page_transport, pause_s
        self._deadline = time.monotonic() + TASK_DEADLINE_S

    # ------------------------------------------------------------------ asking an API

    def _api(
        self,
        what: str,
        url: str,
        *,
        params: dict[str, Any] | None = None,
        body: dict[str, Any] | None = None,
        headers: dict[str, str] | None = None,
        key_name: str | None = None,
    ) -> Any:
        """The JSON answer of ``url`` (a POST of ``body`` if given), reached only through the
        fence, read uncompressed, bounded in size and time. Fails with ``DiscoveryFailed``,
        saying what (``what``) failed but never the address or the key."""
        host = (urlsplit(url).hostname or "").lower()
        net = Net({host}, max_requests=1, pause_s=0)
        try:
            net.spend(url)
        except NetRefused as error:
            raise DiscoveryFailed(f"{what}: its address is not usable ({_refused_because(error)})") from None
        transport = self._transport or checked_transport(net)
        sent = {"Accept": "application/json", "User-Agent": USER_AGENT, **_PLAIN, **(headers or {})}
        with httpx.Client(transport=transport, timeout=self._timeout(), follow_redirects=False) as client:
            try:
                with client.stream(
                    "POST" if body is not None else "GET", url, params=params, json=body, headers=sent
                ) as response:
                    if response.status_code in (401, 403):
                        raise DiscoveryFailed(
                            f"{what} refused the key ({key_name})"
                            if key_name
                            else f"{what} refused the request (HTTP {response.status_code})"
                        )
                    if response.status_code in (429, 432, 433):
                        raise DiscoveryFailed(f"{what}: the allowance is used up for now")
                    if response.status_code != 200:
                        raise DiscoveryFailed(f"{what} answered HTTP {response.status_code}")
                    if _compressed(response):
                        raise DiscoveryFailed(f"{what} sent a compressed answer, though asked not to")
                    raw = _read_capped(response, MAX_SEARCH_BYTES, self._deadline)
            except _TooSlow:
                raise DiscoveryFailed(f"{what} answered too slowly") from None
            except NetRefused as error:
                raise DiscoveryFailed(f"{what} could not be reached ({_refused_because(error)})") from None
            except httpx.HTTPError as error:
                # Only the kind: the text can carry the address with the query, or the key.
                raise DiscoveryFailed(f"{what} could not be reached ({type(error).__name__})") from None
        try:
            return httpx.Response(200, content=raw).json()
        except ValueError:
            raise DiscoveryFailed(f"{what} answered something that is not JSON") from None

    # ------------------------------------------------------------------ Wikidata

    def _wikidata(self, name: str) -> tuple[list[str], dict[str, str]]:
        """The official websites Wikidata gives for the courier (as https addresses, preferred
        ones first, deprecated ones never), with the item they came from; nothing when no item
        is named like it and described as a courier or logistics company. An answer of an
        unexpected shape gives nothing too."""
        found = _dict(
            self._api(
                "Wikidata",
                self._wikidata_url,
                params={"action": "wbsearchentities", "search": name[:100], "language": "en",
                        "type": "item", "limit": 7, "format": "json"},
            )
        )  # fmt: skip
        ids = [
            str(hit["id"])
            for hit in _list(found.get("search"))
            if isinstance(hit, dict) and re.fullmatch(r"Q\d{1,12}", str(hit.get("id")))
        ][:7]
        if not ids:
            return [], {}
        # Labels and descriptions only: all claims of seven items can be megabytes.
        entities = _dict(
            _dict(
                self._api(
                    "Wikidata",
                    self._wikidata_url,
                    params={"action": "wbgetentities", "ids": "|".join(ids), "props": "labels|descriptions",
                            "languages": "en", "format": "json"},
                )
            ).get("entities")
        )  # fmt: skip
        wanted = name_words(name)
        matching: list[tuple[int, int, str, str, str]] = []
        for order, item_id in enumerate(ids):
            entity = _dict(entities.get(item_id))
            label = _text_of(entity.get("labels"))
            description = _text_of(entity.get("descriptions"))
            if not wanted or not set(wanted) <= set(_ascii_words(label)):
                continue
            if not _COURIER_WORDS & set(_ascii_words(description)):
                continue
            # Named exactly like the courier first, then in Wikidata's order of relevance.
            if _ascii_words(label) == _ascii_words(name):
                exact = 0
            elif name_words(label) == wanted:
                exact = 1  # the same but for words like "Express" or "Logistics"
            else:
                exact = 2
            matching.append((exact, order, item_id, label, description))
        for _, _, item_id, label, description in sorted(matching)[:MAX_WIKIDATA_ITEMS]:
            claims = _dict(
                self._api(
                    "Wikidata",
                    self._wikidata_url,
                    params={"action": "wbgetclaims", "entity": item_id, "property": "P856", "format": "json"},
                )
            ).get("claims")  # fmt: skip
            statements = [c for c in _list(_dict(claims).get("P856")) if isinstance(c, dict)]
            # A deprecated website may have lapsed and been taken over by someone else.
            statements = [c for c in statements if c.get("rank") != "deprecated"]
            # Preferred ones are the current ones: when there are, the others are not used (a
            # failing official site must not hand over to a directory listed beside it).
            preferred = [c for c in statements if c.get("rank") == "preferred"]
            statements = preferred or statements
            urls = []
            for statement in statements:
                value = _dict(_dict(statement.get("mainsnak")).get("datavalue")).get("value")
                if isinstance(value, str):
                    # Often stored as http://: asked for over https, and kept only if it answers.
                    urls.append(re.sub(r"^http://", "https://", value.strip()[:500], flags=re.IGNORECASE))
            if urls:
                return urls[:3], {"id": item_id, "label": label[:200], "description": description[:200]}
        return [], {}

    # ------------------------------------------------------------------ the web search

    def _search(self, query: str) -> list[dict[str, Any]]:
        if not self._key.isascii() or any(c in self._key for c in "\r\n "):
            # httpx cannot send it in a header; said plainly, without the key.
            raise DiscoveryFailed("TAVILY_API_KEY holds characters a key cannot have; check it in .env")
        found = self._api(
            "the search API",
            self._search_url,
            body={"query": query, "max_results": RESULTS_PER_QUERY, "search_depth": "basic",
                  "include_answer": False, "include_raw_content": False},
            headers={"Authorization": f"Bearer {self._key}"},
            key_name="TAVILY_API_KEY",
        )  # fmt: skip
        results = found.get("results") if isinstance(found, dict) else None
        return [r for r in results if isinstance(r, dict)] if isinstance(results, list) else []

    # ------------------------------------------------------------------ ranking

    @staticmethod
    def _rank(name: str, rejected: set[str], results: list[list[dict[str, Any]]]) -> list[_Candidate]:
        best: dict[str, _Candidate] = {}
        for query_results in results:
            for rank, result in enumerate(query_results):
                checked = _https_public(str(result.get("url") or ""))
                if checked is None:
                    continue
                url, host = checked
                domain = registrable(host)
                if site_problem(host, name, rejected) is not None:
                    continue
                # Only its own domain makes a site the courier's: portals and news pages name
                # every courier on the page.
                matched = name_in_domain(domain, name)
                if matched is None:
                    continue
                title = str(result.get("title") or "")[:200]
                candidate = _Candidate(url, host, domain, title, rank, matched[0], list(matched[1]))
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
                        "GET",
                        url,
                        headers={"Accept": "text/html,*/*;q=0.5", "User-Agent": USER_AGENT, **_PLAIN},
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

    def _from_wikidata(
        self, task: Task, name: str, rejected: set[str], tried: list[dict[str, Any]]
    ) -> Discovered | None:
        """The courier's official website from Wikidata, if it passes the same rules as a
        search result and answers over https with the name in its domain or on its page. A
        failing Wikidata is not the task's failure: the web search follows."""
        try:
            urls, item = self._wikidata(name)
        except DiscoveryFailed as error:
            log.warning("wikidata_not_asked", task=task.id, reason=str(error)[:200])
            tried.append({"host": "wikidata", "outcome": str(error)[:120]})
            return None
        except (TypeError, AttributeError, KeyError, ValueError) as error:
            log.warning("wikidata_not_usable", task=task.id, error=type(error).__name__)
            tried.append(
                {"host": "wikidata", "outcome": f"an answer of an unexpected shape ({type(error).__name__})"}
            )
            return None
        words = name_words(name)
        for url in urls:
            checked = _https_public(url)
            if checked is None:
                tried.append({"host": "wikidata", "outcome": "its website is no plain public address"})
                continue
            host = checked[1]
            domain = registrable(host)
            problem = site_problem(host, name, rejected)
            if problem is not None:
                # A social network page, a portal: a small company's "website" can be one.
                tried.append({"host": host, "outcome": problem})
                continue
            candidate = _Candidate(checked[0], host, domain, item.get("label", ""), 0)
            fetched = self._fetch(candidate)
            if fetched is None or fetched[0] >= 400:
                tried.append(
                    {"host": host, "outcome": "unreachable" if fetched is None else f"HTTP {fetched[0]}"}
                )
                continue
            status, final_url, body = fetched
            body = body[:MAX_ANALYSED_BYTES]
            on_page = bool(words) and all(
                w in _ascii_words(_TAG.sub(b" ", body).decode("utf-8", "replace")) for w in words
            )
            matched = name_in_domain(domain, name)
            in_domain = matched is not None
            if not (in_domain or on_page):
                tried.append(
                    {"host": host, "outcome": "the courier's name is neither in its domain nor on its page"}
                )
                continue
            evidence = {
                "source": "wikidata",
                "wikidata": item,
                "official_website": url[:500],
                "status": status,
                "final_url": final_url,
                "page_title": _title(body),
                # How the name matched (the whole name, or some of its words), as for a search
                # result: one word in the domain is weaker evidence than the whole name.
                "name_in_domain": list(matched[1]) if matched else [],
                "name_on_page": on_page,
                "tried": tried,
                "note": "the official website Wikidata gives for this courier; check it before approving",
            }
            log.info("site_found", task=task.id, courier=task.adapter_key, host=host, source="wikidata")
            return Discovered(reportable(final_url), evidence)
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
        words = name_words(name)
        tried: list[dict[str, Any]] = []
        # Wikidata gets half the task's time: a slow site it names must not leave the web
        # search none.
        deadline, self._deadline = self._deadline, min(self._deadline, time.monotonic() + TASK_DEADLINE_S / 2)
        try:
            found = self._from_wikidata(task, name, rejected, tried)
        finally:
            self._deadline = deadline
        if found is not None:
            return found
        if not self._key:
            raise DiscoveryFailed(
                "Wikidata gave no usable site for this courier"
                + (f" ({_tried(tried)})" if tried else "")
                + ", and TAVILY_API_KEY is not set for a web search; add the key, or add the courier "
                "with its tracking address"
            )
        queries = [f"{name} official website", f"{name} courier tracking"]
        results = []
        for number, query in enumerate(queries):
            if number:
                time.sleep(self._pause_s)
            try:
                results.append(self._search(query))
            except DiscoveryFailed as error:
                # What Wikidata gave is said too: a site it named may be right but slow.
                raise DiscoveryFailed(f"{error}" + (f" ({_tried(tried)})" if tried else "")) from None
        candidates = self._rank(name, rejected, results)
        if not candidates:
            raise DiscoveryFailed(
                "no search result was a possible courier site" + (f" ({_tried(tried)})" if tried else "")
            )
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
            tried.append({"host": candidate.host, "outcome": f"HTTP {status}"})
            # The name is in its domain (every candidate's is, see ``_rank``).
            if status >= 400:
                continue
            evidence = {
                "source": "web search",
                "queries": queries,
                "name_in_domain": [r for r in candidate.reasons if r != "about_tracking"],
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


def _dict(value: Any) -> dict[str, Any]:
    return value if isinstance(value, dict) else {}


def _list(value: Any) -> list[Any]:
    return value if isinstance(value, list) else []


def _tried(tried: list[dict[str, Any]]) -> str:
    return ", ".join(f"{t['host']}: {t['outcome']}" for t in tried)[:300]


def _compacts(name: str) -> tuple[str, str]:
    """The name's telling words run together, and all its words run together."""
    return "".join(name_words(name)), "".join(_ascii_words(name))


def site_problem(host: str, name: str, rejected: set[str]) -> str | None:
    """Why a site cannot be the courier's own, or None. The same rules for a Wikidata website
    and a search result."""
    domain = registrable(host)
    if "xn--" in host:
        return "a punycode (look-alike) name"
    if host in rejected or domain in {registrable(h) for h in rejected}:
        return "rejected by an admin before"
    if domain in NOT_A_COURIER:
        return "not a courier's own site"
    compact, full = _compacts(name)
    bare = domain.split(".")[0].replace("-", "")
    named = len(compact) >= 3 and compact in bare
    if any(word in bare for word in _PORTAL_WORDS) and not named:
        # ordertracker.com, trackmypackage.net: a portal for many couriers.
        return "a tracking portal"
    if named:
        rest = bare.replace(full, "", 1) if full and full in bare else bare.replace(compact, "", 1)
        if any(word in rest for word in _LOOK_ALIKE_WORDS):
            # shreemaruticouriertracking.com, bluedart-parcels.com: named after the courier.
            return "a portal or reseller named after the courier"
    return None


def name_in_domain(domain: str, name: str) -> tuple[float, tuple[str, ...]] | None:
    """(score, reasons) when the domain carries the courier's name; None otherwise. Under three
    letters a name is part of nearly every domain and does not count."""
    compact, full = _compacts(name)
    bare = domain.split(".")[0].replace("-", "")
    if len(compact) >= 3 and bare in (compact, full):
        # Exactly the name: ahead of <name>-something.
        return 12.0, ("name_in_domain", "domain_is_the_name")
    if len(compact) >= 3 and compact in bare:
        return 10.0, ("name_in_domain",)
    words = name_words(name)
    hits = sum(1 for w in words if len(w) >= 3 and w in bare)
    if hits:
        return 4 * hits / max(len(words), 1), ("name_words_in_domain",)
    return None


def _text_of(field_value: Any) -> str:
    """The English text of a Wikidata labels or descriptions field."""
    if isinstance(field_value, dict):
        english = field_value.get("en")
        if isinstance(english, dict) and isinstance(english.get("value"), str):
            return str(english["value"])
    return ""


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
