"""Finds the official site of a courier added by its name only (Phase 9, item 0: the system
finds it and proves it; nobody approves it). The Engine opens a task of kind ``discover``; this
answers it with up to ``MAX_CANDIDATES`` ranked candidate sites.

No model is involved: what is read here (Wikidata, search results, strangers' pages) only feeds
fixed rules, so nothing in it can steer what is done. The sources, in this order:

1. Wikidata (no key): an item named like the courier whose description says it is a courier or
   logistics company, and its "official website" (P856). People curate it.
2. Domains made from the courier's name (``guessed_domains``: acmeship.com, acmeship.in, ...),
   each checked by the same rules before it is fetched; one that does not exist costs a failed
   name lookup.
3. A keyless web search (DuckDuckGo's HTML page, ``AI_REPAIR_KEYLESS_SEARCH_URL``; empty: off),
   one request fenced to that one host. It shows scripts a bot check (HTTP 202, or a page
   without any link) most of the time: then it is "not available", skipped quietly and noted
   once in the log, never a reason for a failure (2026-12-09).
4. Tavily, only when ``TAVILY_API_KEY`` is set. No source is required: a missing key or a failed
   search only means fewer candidates.

Candidates must be https addresses on public hosts whose domain carries the courier's name,
without aggregators, tracking portals (also those named after the courier), marketplaces,
social networks, shared hosting, look-alike (punycode) names and hosts rejected before. They are
merged by registrable domain and ranked by fixed rules (the name in the domain, the sources that
named it, the name on its page, tracking words, the domain being exactly the name). Each is
fetched through a fence that lets only its own host (and redirects within its own domain, https
only) be reached, with the checked-address connection of the agent (``checked_transport``).

The Engine checks every candidate again from its address alone, chooses the first that passes,
and builds it: the build is the proof (a made-up number must be "not found", the requester's own
number must give events). A failed proof moves to the next candidate.

Some couriers have no online tracking (Phase 7.1). Only two narrow cases say so
(``NoOnlineTracking``): Wikidata answered, the guesses and at least one search worked and gave no
site of the courier's own; or every own site a search found carries none of the tracking words.
A missing key, failed searches or an unreachable site are never such a verdict.

When nothing answered at all (every source and site failed to connect, their names could not
be looked up, or they timed out) and the well-known reference hosts do not answer either, the
internet is down (``NetworkUnreachable``, 2026-12-09): the Engine uses no try and asks again in
a few minutes. Each candidate site gets its own time (30 s a request), and one that answers
slowly is said to be slow, never unreachable.
"""

from __future__ import annotations

import html.parser
import re
import time
import unicodedata
from collections.abc import Sequence
from dataclasses import dataclass, field
from typing import Any
from urllib.parse import parse_qs, quote, urlsplit, urlunsplit

import httpx
import structlog

from . import botwall, outage, psl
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

#: The most search results read per query, how many candidates of Wikidata and the searches are
#: fetched, how many are reported, and how many domains are guessed from the name.
RESULTS_PER_QUERY = 10
MAX_VERIFIED = 8
MAX_CANDIDATES = 5
MAX_GUESSES = 24
#: The endings tried for a guessed domain, and the words added to the name for more guesses.
GUESS_SUFFIXES = (".com", ".in", ".co.in", ".co", ".net", ".org")
GUESS_WORDS = ("courier", "couriers", "logistics", "express", "cargo", "transport")
MAX_REDIRECTS = 3
#: The most bytes read of a search answer and of a candidate page.
MAX_SEARCH_BYTES = 2 * 1024 * 1024
MAX_PAGE_BYTES = 512 * 1024
#: Per connect or read; and the whole task's time: a site that sends a byte every few seconds
#: must not hold the repair service, which does one task at a time.
#: One request's time. 30 s: a real courier's site answered in 15-23 s from a slow network on
#: 2026-12-07 and was taken for unreachable; the task's own deadline still bounds the whole.
TIMEOUT_S = 30.0
#: The whole task's bound (2026-12-09: 3 minutes left the candidates of a slow network no time,
#: and a site that answered in 10.6 s was taken for unreachable). Wikidata and the guesses get
#: a sixth each at most; the candidates share the rest, each its own part (at least 30 s when
#: all eight are fetched).
TASK_DEADLINE_S = 360.0
#: The part of the task's bound kept for the outage check (two reference hosts, 15 s each at
#: the default bound): the check runs after the search and must not take the task past its
#: bound (2026-12-09: it ran 30 s over).
OUTAGE_SHARE = 1 / 12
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

_WORD = re.compile(r"[a-z0-9]+")
#: Words of a courier's name that say nothing about which courier it is.
_FILLER = frozenset(
    {"the", "and", "of", "courier", "couriers", "express", "logistics", "ltd", "limited", "pvt",
     "private", "inc", "co", "company", "services", "service", "india", "parcel", "parcels",
     "llp", "corp", "corporation", "plc"}
)  # fmt: skip

#: The legal-form words of a company's name: taken off before its words are run together, so
#: the site of "North Superfast Service Limited" is exactly the name northsuperfastservice.com
#: (2026-12-09). The Engine has the same set (discovery.rs: ``LEGAL_WORDS``).
_LEGAL = frozenset(
    {"limited", "ltd", "pvt", "private", "llp", "inc", "co", "company", "corp", "corporation", "plc"}
)


#: Words that tell no courier apart: a domain that holds only these of a name is not the
#: courier's ("Azeem Transport" is not besttransport.com). A superset of ``_FILLER``.
_GENERIC = frozenset(
    {"transport", "transports", "transporter", "transporters", "logistic", "logistics", "cargo",
     "cargos", "express", "courier", "couriers", "carrier", "carriers", "freight", "roadways",
     "roadlines", "roadline", "movers", "packers", "shipping", "travels", "lines", "parcel",
     "parcels", "delivery", "services", "service", "company", "agency", "agencies", "enterprises",
     "trading", "global", "international", "india", "group", "the", "and", "of", "co", "ltd",
     "limited", "pvt", "private", "inc", "llp", "corp", "corporation", "plc"}
)  # fmt: skip

#: Words a page that offers tracking carries somewhere (its text, a form's attributes, a
#: script): case-folded. English only (a known limit: the owner is told).
TRACKING_WORDS = (
    "track", "trace", "consignment", "docket", "awb", "airway bill", "waybill", "way bill",
    "lr no", "lr number", "c-note", "cnote", "shipment status", "where is my",
)  # fmt: skip


class DiscoveryFailed(Exception):
    """No site could be found. The text is reported to the Engine and holds no secret."""


class NetworkUnreachable(DiscoveryFailed):
    """Nothing answered, not even the well-known reference hosts: this machine is offline. The
    Engine uses no try and asks again in a few minutes (2026-12-09)."""


class _SearchUnavailable(Exception):
    """The keyless search showed a bot check instead of results: not a failure of anything."""


#: Whether the keyless search's bot check was logged already (once a process).
_keyless_unavailable_logged = False


class NoOnlineTracking(DiscoveryFailed):
    """The courier has no online tracking (Phase 7.1): ``kind`` is ``no_own_site`` (both
    searches worked and none gave a site of its own) or ``no_tracking_on_site`` (its own site
    answered and carries none of the tracking words). The Engine marks the courier and looks
    again after weeks; its users are told plainly."""

    def __init__(self, reason: str, kind: str) -> None:
        super().__init__(reason)
        self.kind = kind


def tracking_signals(body: bytes) -> list[str]:
    """The tracking words found in a page: its raw HTML case-folded (text, attributes and
    script alike), the first ``MAX_ANALYSED_BYTES`` only. A plain substring search: linear, so a
    hostile page cannot slow it down."""
    text = body[:MAX_ANALYSED_BYTES].decode("utf-8", "replace").casefold()
    return [word for word in TRACKING_WORDS if word in text]


class _TooSlow(Exception):
    """The task's time is up."""


@dataclass(frozen=True)
class Discovered:
    """The candidate sites found, best first: (address to propose, what was seen)."""

    candidates: list[tuple[str, dict[str, Any]]]

    @property
    def url(self) -> str:
        """The best candidate's address."""
        return self.candidates[0][0]

    @property
    def evidence(self) -> dict[str, Any]:
        """What was seen of the best candidate (with ``tried`` and the other candidates)."""
        return self.candidates[0][1]


@dataclass
class _Page:
    status: int
    url: str
    body: bytes
    headers: dict[str, str]


@dataclass
class _Site:
    """A candidate site, merged by registrable domain from every source that named it."""

    url: str
    host: str
    domain: str
    sources: list[str]
    score: float
    reasons: list[str]
    title: str = ""
    rank: int = 99
    official_website: str | None = None
    wikidata: dict[str, str] | None = None
    page: _Page | None = None
    fetched: bool = False


@dataclass
class _Candidate:
    url: str
    host: str
    domain: str
    title: str
    rank: int
    score: float = 0.0
    reasons: list[str] = field(default_factory=list)


def _domain(host: str) -> str:
    """The domain a host is registered under, from the public suffix list (``psl.py``):
    track.acme.com -> acme.com, www.acme.co.in -> acme.co.in. A host with none (a public
    suffix itself, punycode) stands for itself; ``site_problem`` refuses such a host anyway."""
    return psl.registrable(host) or host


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


_LABEL = re.compile(r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?")
#: A result link of the keyless search page: bounded, so a hostile page cannot slow it down.
_RESULT_LINK = re.compile(rb'<a[^<>]{0,400}href="([^"]{1,600})"')
#: A password field: the page signs people in (a courier's customer login).
_PASSWORD_FIELD = re.compile(rb"<input[^<>]{0,500}type\s{0,3}=\s{0,3}[\"']?password", re.IGNORECASE)


def guessed_domains(name: str) -> list[str]:
    """Domains a courier's own site is likely at, made from its name alone: all its words but the
    legal form run together first ("North Superfast Service Limited": northsuperfastservice),
    then its telling words (with and without generic words, and with dashes), then with a
    courier word added. Every base under .com and .in before any rarer ending (2026-12-09: the
    cap left out the likely ones). ASCII only: a name without Latin letters gives none. At most
    ``MAX_GUESSES``, each a valid name; ``site_problem`` still checks each before it is fetched."""
    words = name_words(name)
    if not any(c.isalpha() for word in words for c in word):
        # Nothing of the name to make a domain from (no Latin letters, or digits only).
        return []
    distinct = [w for w in words if w not in _GENERIC]
    bases: list[str] = []
    for base in (
        _compacts(name)[1],
        "".join(words),
        "".join(distinct) if len("".join(distinct)) >= 3 else "",
        "-".join(words),
    ):
        if base and base not in bases:
            bases.append(base)
    core = "".join(distinct) or "".join(words)
    for word in GUESS_WORDS:
        if core and word not in words and core + word not in bases:
            bases.append(core + word)
    bases = [
        base
        for base in bases
        if 3 <= len(base) <= 63 and _LABEL.fullmatch(base) and any(c.isalpha() for c in base)
    ]
    common, rare = GUESS_SUFFIXES[:2], GUESS_SUFFIXES[2:]
    guesses: list[str] = []
    for suffixes in (common, rare):
        for base in bases:
            for suffix in suffixes:
                domain = base + suffix
                if domain not in guesses:
                    guesses.append(domain)
    return guesses[:MAX_GUESSES]


def login_form(body: bytes) -> bool:
    """Whether a page carries a password field (the first ``MAX_ANALYSED_BYTES``)."""
    return _PASSWORD_FIELD.search(body[:MAX_ANALYSED_BYTES]) is not None


#: The meta tags whose content is part of a page's own words (its name, title, description).
_META_NAMES = frozenset({"og:site_name", "application-name", "og:title", "description"})


class _PageText(html.parser.HTMLParser):
    """What a page says to a person: its title, the text outside scripts, styles and noscript,
    the content of its naming meta tags (``_META_NAMES``) and the alt text of its images. Not
    the scripts (2026-12-09: a word inside a script counted as the page naming the courier)."""

    _HIDDEN = frozenset({"script", "style", "noscript", "template"})

    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.parts: list[str] = []
        self._hidden = 0

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        if tag in self._HIDDEN:
            self._hidden += 1
            return
        values = {key.lower(): value or "" for key, value in attrs}
        if tag == "meta":
            label = (values.get("property") or values.get("name") or "").strip().lower()
            if label in _META_NAMES:
                self.parts.append(values.get("content", ""))
        elif tag == "img" and values.get("alt"):
            self.parts.append(values["alt"])

    def handle_startendtag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        if tag not in self._HIDDEN:
            self.handle_starttag(tag, attrs)

    def handle_endtag(self, tag: str) -> None:
        if tag in self._HIDDEN and self._hidden:
            self._hidden -= 1

    def handle_data(self, data: str) -> None:
        if not self._hidden:
            self.parts.append(data)


def page_text(body: bytes) -> str:
    """The words a page shows (``_PageText``), from its first ``MAX_ANALYSED_BYTES``."""
    reader = _PageText()
    try:
        reader.feed(body[:MAX_ANALYSED_BYTES].decode("utf-8", "replace"))
        reader.close()
    except (AssertionError, ValueError):  # a page html.parser gives up on: what was read so far
        pass
    return " ".join(reader.parts)


def name_on_page(name: str, body: bytes) -> bool:
    """Whether the page names the courier: every telling word of the name is a word of what
    the page shows (``page_text``), or those words run together are written as a few
    consecutive words of it ("North Super Fast Service" names "North Superfast"): the run
    starts at a word's start and spans at most one word more than the name has. The second
    only for a run of 8 letters or more (review of 2026-12-10: "dhl" was found in the letters
    of "and help", "skyking" in "risky kingdom")."""
    words = name_words(name)
    if not words:
        return False
    text = page_text(body)
    if set(words) <= set(_ascii_words(text)):
        return True
    page = [w for w in ("".join(c for c in word if c.isalpha()) for word in _ascii_words(text)) if w]
    joined = "".join(c for c in "".join(words) if c.isalpha())
    if len(joined) < 8:
        return False
    for start in range(len(page)):
        run = ""
        for word in page[start : start + len(words) + 1]:
            run += word
            if run.startswith(joined):
                return True
            if not joined.startswith(run):
                break
    return False


class Finder:
    """Looks the courier up on Wikidata (``wikidata_url``, no key), guesses its domains, and
    searches with the keyless page at ``keyless_url`` (empty: off) and with ``api_key`` at
    ``search_url`` (Tavily; no key: no Tavily search). ``transport`` (the APIs and the keyless
    page) and ``page_transport`` (candidate sites) replace the network in tests; in service
    every connection goes through the fence."""

    def __init__(
        self,
        api_key: str,
        search_url: str = "https://api.tavily.com/search",
        *,
        wikidata_url: str = "https://www.wikidata.org/w/api.php",
        keyless_url: str = "",
        transport: httpx.BaseTransport | None = None,
        page_transport: httpx.BaseTransport | None = None,
        pause_s: float = 1.0,
        references: Sequence[str] | None = None,
    ) -> None:
        self._key, self._search_url, self._wikidata_url = api_key, search_url, wikidata_url
        #: Hosts asked when nothing answered, to tell an outage from absent sites.
        self._references = list(references or outage.reference_urls(wikidata_url, "https://api.github.com"))
        #: Whether anything gave an HTTP answer in this task, and how many requests failed to
        #: connect (no name, refused, timed out).
        self._answered, self._unreached = False, 0
        #: Why the last candidate page could not be read: "slow" or "unreachable".
        self._fetch_problem = "unreachable"
        self._keyless_url = keyless_url.strip()
        self._transport, self._page_transport, self._pause_s = transport, page_transport, pause_s
        self._task_end = time.monotonic() + TASK_DEADLINE_S
        self._deadline = self._task_end - TASK_DEADLINE_S * OUTAGE_SHARE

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
                    self._answered = True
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
                self._count_unreached(error)
                raise DiscoveryFailed(f"{what} could not be reached ({_refused_because(error)})") from None
            except httpx.HTTPError as error:
                self._count_unreached(error)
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

    def _keyless(self, query: str) -> list[dict[str, Any]]:
        """The result links of the keyless search page (one GET, fenced to its host, no
        cookies), as ``{"url", "title"}`` like Tavily's results. Only https addresses; a
        DuckDuckGo redirect (``uddg=``) is decoded. Fails with ``DiscoveryFailed``."""
        url = self._keyless_url
        host = (urlsplit(url).hostname or "").lower()
        net = Net({host}, max_requests=1, pause_s=0)
        try:
            net.spend(url)
        except NetRefused as error:
            raise DiscoveryFailed(
                f"the keyless search: its address is not usable ({_refused_because(error)})"
            ) from None
        transport = self._transport or checked_transport(net)
        headers = {"Accept": "text/html", "User-Agent": USER_AGENT, **_PLAIN}
        with httpx.Client(transport=transport, timeout=self._timeout(), follow_redirects=False) as client:
            try:
                with client.stream("GET", url, params={"q": query[:200]}, headers=headers) as response:
                    self._answered = True
                    if response.status_code in (202, 403, 429):
                        # DuckDuckGo answers scripts with a bot check (HTTP 202): no results to
                        # read, and nothing failed (2026-12-09).
                        raise _SearchUnavailable
                    if response.status_code != 200:
                        raise DiscoveryFailed(f"the keyless search answered HTTP {response.status_code}")
                    if _compressed(response):
                        raise DiscoveryFailed(
                            "the keyless search sent a compressed answer, though asked not to"
                        )
                    raw = _read_capped(response, MAX_SEARCH_BYTES, self._deadline)
            except _TooSlow:
                raise DiscoveryFailed("the keyless search answered too slowly") from None
            except NetRefused as error:
                self._count_unreached(error)
                raise DiscoveryFailed(
                    f"the keyless search could not be reached ({_refused_because(error)})"
                ) from None
            except httpx.HTTPError as error:
                self._count_unreached(error)
                raise DiscoveryFailed(
                    f"the keyless search could not be reached ({type(error).__name__})"
                ) from None
        if b"<a" not in raw[:MAX_SEARCH_BYTES].lower():
            # A page without a single link is a bot check too, not a search that found nothing.
            raise _SearchUnavailable
        found: list[dict[str, Any]] = []
        for match in _RESULT_LINK.finditer(raw):
            href = match.group(1).decode("utf-8", "replace").replace("&amp;", "&")
            if "uddg=" in href:
                target = parse_qs(urlsplit(href).query).get("uddg", [""])[0]
                href = target
            if not href.startswith("https://") or any(r["url"] == href for r in found):
                continue
            found.append({"url": href[:600], "title": ""})
            if len(found) >= RESULTS_PER_QUERY:
                break
        return found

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
                domain = _domain(host)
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

    def _fetch(self, start: str, domain: str, deadline: float | None = None) -> _Page | None:
        """The page at ``start`` (status, final url, start of the body, headers), following
        redirects only over https within ``domain``; None when it cannot be reached before
        ``deadline`` (the task's by default)."""
        deadline = min(deadline or self._deadline, self._deadline)
        url = start
        for _ in range(MAX_REDIRECTS + 1):
            if time.monotonic() >= deadline:
                return None
            checked = _https_public(url)
            if checked is None or _domain(checked[1]) != domain:
                return None
            url, host = checked
            net = Net({host}, max_requests=1, pause_s=0)
            try:
                net.spend(url)
                transport = self._page_transport or checked_transport(net)
                with (
                    httpx.Client(
                        transport=transport, timeout=self._timeout(deadline), follow_redirects=False
                    ) as client,
                    client.stream(
                        "GET",
                        url,
                        headers={"Accept": "text/html,*/*;q=0.5", "User-Agent": USER_AGENT, **_PLAIN},
                    ) as response,
                ):
                    self._answered = True
                    if response.is_redirect:
                        location = response.headers.get("location", "")
                        url = str(httpx.URL(url).join(location))
                        continue
                    if _compressed(response):
                        # Never unpacked (it could grow far past the read limit); not readable,
                        # but it answered: said so, never "unreachable" (2026-12-09).
                        self._fetch_problem = "compressed"
                        return None
                    body = _read_capped(response, MAX_PAGE_BYTES, deadline)
                    headers = {k.lower(): v[:300] for k, v in list(response.headers.items())[:50]}
                    return _Page(response.status_code, url, body, headers)
            except (httpx.TimeoutException, _TooSlow) as error:
                # It may answer, slowly: said so, never "unreachable" (2026-12-09).
                self._fetch_problem = "slow"
                if isinstance(error, httpx.ConnectTimeout):
                    self._count_unreached(error)
                return None
            except (httpx.HTTPError, NetRefused) as error:
                self._count_unreached(error)
                self._fetch_problem = "unreachable"
                return None
            except ValueError:
                self._fetch_problem = "unreachable"
                return None
        self._fetch_problem = "unreachable"
        return None

    def _timeout(self, deadline: float | None = None) -> httpx.Timeout:
        """One request's time: ``TIMEOUT_S``, or what is left before ``deadline`` (the task's
        by default)."""
        until = min(deadline or self._deadline, self._deadline)
        left = max(0.1, min(TIMEOUT_S, until - time.monotonic()))
        return httpx.Timeout(left)

    def _count_unreached(self, error: Exception) -> None:
        """Counts a request that never reached its host: no connection, no name, or a timeout.
        A fence refusal for any other reason (a private address, the allowance) is not one."""
        if isinstance(error, NetRefused):
            if "cannot be resolved" in str(error):
                self._unreached += 1
        elif isinstance(error, httpx.TransportError):
            self._unreached += 1

    def _offline(self) -> bool:
        """Whether nothing answered in this task, something failed to connect, and the reference
        hosts do not answer either: this machine is offline."""
        if self._answered or not self._unreached:
            return False
        return outage.internet_down(
            self._references,
            transport=self._transport,
            budget_s=self._task_end - time.monotonic(),
        )

    def find(self, task: Task) -> Discovered:
        self._task_end = time.monotonic() + TASK_DEADLINE_S
        self._deadline = self._task_end - TASK_DEADLINE_S * OUTAGE_SHARE
        self._answered, self._unreached = False, 0
        name = str(task.request.get("name") or "").strip()
        if not name:
            raise DiscoveryFailed("the task names no courier")
        rejected = {str(h).lower() for h in task.request.get("rejected_hosts") or [] if isinstance(h, str)}
        tried: list[dict[str, Any]] = []
        failures: list[str] = []
        sites: dict[str, _Site] = {}

        def add(url: str, source: str, **known: Any) -> None:
            """A candidate from ``source``, merged by domain; one that breaks a rule is noted
            (Wikidata's) or left out silently (a search result: most are other sites)."""
            checked = _https_public(url)
            note = source == "wikidata"
            if checked is None:
                if note:
                    tried.append({"host": "wikidata", "outcome": "its website is no plain public address"})
                return
            url, host = checked
            domain = _domain(host)
            problem = site_problem(host, name, rejected)
            matched = name_in_domain(domain, name)
            if problem is None and matched is None:
                problem = "the domain does not carry the courier's name"
            if problem is not None:
                if note:
                    tried.append({"host": host, "outcome": problem})
                return
            assert matched is not None
            site = sites.get(domain)
            if site is None:
                site = sites[domain] = _Site(url, host, domain, [], matched[0], list(matched[1]))
            if source not in site.sources:
                site.sources.append(source)
            for attribute, value in known.items():
                if value is not None and getattr(site, attribute) in (None, "", 99):
                    setattr(site, attribute, value)
            if known.get("rank") is not None:
                site.rank = min(site.rank, int(known["rank"]))

        # 1. Wikidata, with a sixth of the task's time at most: a slow site it names must not
        # leave the others none.
        wikidata_answered, wikidata_named = False, False
        deadline, self._deadline = self._deadline, min(self._deadline, time.monotonic() + TASK_DEADLINE_S / 6)
        try:
            urls, item = self._wikidata(name)
            wikidata_answered, wikidata_named = True, bool(urls)
            for url in urls:
                add(url, "wikidata", official_website=url[:500], wikidata=item, title=item.get("label", ""))
        except DiscoveryFailed as error:
            log.warning("wikidata_not_asked", task=task.id, reason=str(error)[:200])
            tried.append({"host": "wikidata", "outcome": str(error)[:120]})
            failures.append(str(error))
        except (TypeError, AttributeError, KeyError, ValueError) as error:
            log.warning("wikidata_not_usable", task=task.id, error=type(error).__name__)
            tried.append(
                {"host": "wikidata", "outcome": f"an answer of an unexpected shape ({type(error).__name__})"}
            )
        finally:
            self._deadline = deadline

        # 2. Domains made from the name, each fetched now (a name that does not exist fails at
        # once), with a third of what is left at most.
        guessed_alive = self._guess(name, rejected, sites, tried)

        # 3. and 4. The searches. None is required; each that worked is noted.
        searched: list[list[dict[str, Any]]] = []
        if self._keyless_url:
            try:
                results = self._keyless(f"{name} courier tracking")
                searched.append(results)
                for candidate in self._rank(name, rejected, [results]):
                    add(candidate.url, "keyless", title=candidate.title, rank=candidate.rank)
            except _SearchUnavailable:
                global _keyless_unavailable_logged
                if not _keyless_unavailable_logged:
                    _keyless_unavailable_logged = True
                    log.info("keyless_search_not_available", note="a bot check instead of results; skipped")
            except DiscoveryFailed as error:
                tried.append({"host": "keyless search", "outcome": str(error)[:120]})
                failures.append(str(error))
        if self._key:
            try:
                tavily = self._tavily(name)
                searched.extend(tavily)
                for candidate in self._rank(name, rejected, tavily):
                    add(candidate.url, "tavily", title=candidate.title, rank=candidate.rank)
            except DiscoveryFailed as error:
                tried.append({"host": "the search API", "outcome": str(error)[:120]})
                failures.append(str(error))

        reported, without_tracking = self._check(name, sites, tried)
        if reported:
            return self._report(task, name, reported, tried)
        if without_tracking:
            seen = without_tracking[0]
            where = seen.page.url if seen.page else seen.url
            title = _title(seen.page.body) if seen.page else ""
            raise NoOnlineTracking(
                "the courier's own website shows no way to track a consignment ("
                + f"{where}: {title!r}"[:300]
                + ")",
                "no_tracking_on_site",
            )
        searched_from_search = any(set(site.sources) & {"keyless", "tavily"} for site in sites.values())
        if (
            wikidata_answered
            and not wikidata_named
            and not guessed_alive
            and searched
            and any(searched)
            and not searched_from_search
            and not _listed_by_portals(name, searched)
        ):
            raise NoOnlineTracking(
                "no website of the courier's own was found: Wikidata names none, no domain made from "
                "its name answers, and the searches that worked gave no site with its name in the address",
                "no_own_site",
            )
        if self._offline():
            outside = [t for t in tried if t["host"] != "wikidata"]
            raise NetworkUnreachable(
                "could not reach the internet: no site, search or reference host answered ("
                + "; ".join(x for x in (_tried(outside), *_not_in(failures, outside)) if x)[:400]
                + ")"
            )
        # The sites' own outcomes first, then the sources' failures, then the guesses' count.
        shown = [t for t in tried if t["host"] not in ("guesses", "wikidata")]
        shown += [t for t in tried if t["host"] == "guesses"]
        if searched and not any(searched) and not sites:
            reason = "the searches gave no results at all; tried again later"
        elif not sites and not searched and (self._key or self._keyless_url):
            # No search gave an answer to read (a bot check, a failure): none was looked at
            # (2026-12-09: "no search result was a possible courier site" was said then).
            reason = "no web search could be used and no site of the courier's was found"
        elif not sites:
            reason = "no search result was a possible courier site"
        else:
            reason = "no candidate site answered and carried the courier's name"
        details = "; ".join(x for x in (_tried(shown), *_not_in(failures, shown)) if x)[:600]
        if not self._key and not self._keyless_url:
            details = (
                details + "; " if details else ""
            ) + "no web search is set up (TAVILY_API_KEY, the keyless search)"
        raise DiscoveryFailed(reason + (f" ({details})" if details else ""))

    def _tavily(self, name: str) -> list[list[dict[str, Any]]]:
        """Tavily's results for the two queries, a pause between them."""
        results = []
        for number, query in enumerate((f"{name} official website", f"{name} courier tracking")):
            if number:
                time.sleep(self._pause_s)
            results.append(self._search(query))
        return results

    def _guess(
        self, name: str, rejected: set[str], sites: dict[str, _Site], tried: list[dict[str, Any]]
    ) -> bool:
        """Fetches the domains made from the name (``https://<d>/``, then ``https://www.<d>/``)
        and adds those that answer. Returns whether any answered with the courier's name on its
        page. A domain Wikidata named already is not fetched twice: it only gains the source."""
        until = min(self._deadline, time.monotonic() + TASK_DEADLINE_S / 6)
        alive, missing = False, 0
        for domain_name in guessed_domains(name):
            if time.monotonic() >= until:
                break
            domain = _domain(domain_name)
            if site_problem(domain_name, name, rejected) is not None or domain != domain_name:
                continue
            matched = name_in_domain(domain, name)
            if matched is None:
                continue
            if domain in sites:
                if "guess" not in sites[domain].sources:
                    sites[domain].sources.append("guess")
                continue
            page = None
            for url in (f"https://{domain}/", f"https://www.{domain}/"):
                page = self._fetch(url, domain, until)
                if page is not None and page.status < 400:
                    break
            if page is None or page.status >= 400:
                # Most guesses name no site at all: counted, not listed one by one.
                missing += 1
                continue
            checked = _https_public(page.url)
            host = checked[1] if checked else domain
            site = _Site(
                page.url, host, domain, ["guess"], matched[0], list(matched[1]), page=page, fetched=True
            )
            sites[domain] = site
            alive |= name_on_page(name, page.body)
        if missing:
            tried.append(
                {"host": "guesses", "outcome": f"{missing} domains made from the name do not answer"}
            )
        return alive

    def _check(
        self, name: str, sites: dict[str, _Site], tried: list[dict[str, Any]]
    ) -> tuple[list[_Site], list[_Site]]:
        """Fetches the best candidates not fetched yet (at most ``MAX_VERIFIED``) and scores
        each by fixed rules. Returns those that may be reported, best first, and the search's
        own sites that answered with the name but carry no tracking (Phase 7.1)."""

        def first_score(site: _Site) -> float:
            bonus = max(0.0, 3 - site.rank * 0.3) if site.rank < 99 else 0.0
            return site.score + bonus + 6 * ("wikidata" in site.sources) + 3 * (len(site.sources) - 1)

        waiting = [
            site
            for site in sorted(sites.values(), key=lambda s: (-first_score(s), s.rank, s.domain))
            if not site.fetched
        ][:MAX_VERIFIED]
        problems: dict[str, str] = {}
        for number, site in enumerate(waiting):
            # Each its own share of what is left (two requests' time at most, for a redirect):
            # a slow site must not leave the next ones no time (2026-12-09).
            left = max(0.0, self._deadline - time.monotonic())
            until = time.monotonic() + min(2 * TIMEOUT_S, left / (len(waiting) - number))
            site.page, site.fetched = self._fetch(site.url, site.domain, until), True
            if site.page is None:
                problems[site.domain] = self._fetch_problem
        reported: list[_Site] = []
        without_tracking: list[_Site] = []
        for site in sites.values():
            page = site.page
            if not site.fetched:
                continue
            if page is None or page.status >= 400:
                if "guess" not in site.sources or len(site.sources) > 1:
                    if page is not None:
                        outcome = f"HTTP {page.status}"
                    elif problems.get(site.domain) == "slow":
                        outcome = "too slow: no whole answer in time"
                    elif problems.get(site.domain) == "compressed":
                        outcome = "compressed answer, not read"
                    else:
                        outcome = "unreachable"
                    tried.append({"host": site.host, "outcome": outcome})
                continue
            on_page = name_on_page(name, page.body)
            signals = tracking_signals(page.body)
            password = login_form(page.body)
            if not on_page:
                # A domain that happens to hold the name's words: the page must say it too.
                tried.append({"host": site.host, "outcome": "name not on the page"})
                continue
            if not (signals or password or "wikidata" in site.sources):
                # A guess alone that shows no tracking may be anyone of that name: no verdict.
                if set(site.sources) & {"keyless", "tavily"}:
                    tried.append({"host": site.host, "outcome": "no tracking on the page"})
                    without_tracking.append(site)
                continue
            tried.append({"host": site.host, "outcome": f"HTTP {page.status}"})
            site.score = (
                first_score(site)
                + 4
                + 3 * bool(signals)
                + 2 * ("domain_is_the_name" in site.reasons)
                + (1 if "track" in site.url.lower() or "track" in site.title.lower() else 0)
            )
            reported.append(site)
        reported.sort(key=lambda s: (-s.score, s.rank, s.domain))
        return reported[:MAX_CANDIDATES], without_tracking

    def _report(self, task: Task, name: str, sites: list[_Site], tried: list[dict[str, Any]]) -> Discovered:
        """The candidates with what was seen of each, never the pages themselves."""
        candidates: list[tuple[str, dict[str, Any]]] = []
        for number, site in enumerate(sites):
            page = site.page
            assert page is not None
            body = page.body[:MAX_ANALYSED_BYTES]
            wall = botwall.detect(page.status, page.headers, body)
            evidence: dict[str, Any] = {
                "source": "wikidata"
                if "wikidata" in site.sources
                else ("guess" if site.sources == ["guess"] else "web search"),
                "sources": site.sources,
                "name_in_domain": [r for r in site.reasons if r != "about_tracking"],
                "name_on_page": True,
                "tracking_signals": tracking_signals(body),
                "login_form": login_form(body),
                "bot_wall": wall or False,
                "status": page.status,
                "final_url": page.url,
                "page_title": _title(body),
                "score": round(site.score, 2),
            }
            if site.official_website:
                evidence["official_website"] = site.official_website
                evidence["wikidata"] = site.wikidata or {}
            if site.title and "wikidata" not in site.sources:
                evidence["search_title"] = site.title
            if site.rank < 99:
                evidence["search_rank"] = site.rank + 1
            if number == 0:
                # Once for the whole report.
                evidence["tried"] = tried[:30]
                evidence["candidates"] = [{"host": s.host, "score": round(s.score, 2)} for s in sites]
                evidence["note"] = "found by fixed rules; the Engine checks it again and the build proves it"
            candidates.append((reportable(page.url), evidence))
        log.info(
            "sites_found", task=task.id, courier=task.adapter_key, hosts=[s.host for s in sites],
            sources=[s.sources for s in sites],
        )  # fmt: skip
        return Discovered(candidates)


def _listed_by_portals(name: str, results: list[list[dict[str, Any]]]) -> bool:
    """Whether some search result names the courier together with tracking (a portal's page
    "acme-ship tracking"): portals track it, so it has tracking online somewhere, and a search
    that only found them is no verdict. A name under three letters is in nearly everything and
    never allows a verdict either."""
    compact = _compacts(name)[0]
    if len(compact) < 3:
        return True
    for query_results in results:
        for result in query_results:
            text = f"{result.get('url') or ''} {result.get('title') or ''}".casefold()[:2000]
            plain = "".join(c for c in text if c.isalnum())
            if compact in plain and any(word in text for word in TRACKING_WORDS):
                return True
    return False


def _dict(value: Any) -> dict[str, Any]:
    return value if isinstance(value, dict) else {}


def _list(value: Any) -> list[Any]:
    return value if isinstance(value, list) else []


def _not_in(failures: list[str], tried: list[dict[str, Any]]) -> list[str]:
    """The sources' failures not already given as an outcome in ``tried`` (a search's failure
    is noted in both: said once, 2026-12-09)."""
    outcomes = {str(t["outcome"]) for t in tried}
    return [f for f in failures if f[:120] not in outcomes]


def _tried(tried: list[dict[str, Any]]) -> str:
    return ", ".join(f"{t['host']}: {t['outcome']}" for t in tried)[:300]


def _compacts(name: str) -> tuple[str, str]:
    """The name's telling words run together, and all its words but the legal form's run
    together (all of them when that leaves none; discovery.rs ``name_parts`` alike)."""
    words = _ascii_words(name)
    legal_free = [w for w in words if w not in _LEGAL]
    return "".join(name_words(name)), "".join(legal_free or words)


def site_problem(host: str, name: str, rejected: set[str]) -> str | None:
    """Why a site cannot be the courier's own, or None. The same rules for a Wikidata website
    and a search result."""
    domain = _domain(host)
    if "xn--" in host:
        return "a punycode (look-alike) name"
    if host in rejected or domain in {_domain(h) for h in rejected}:
        return "rejected by an admin before"
    if domain in NOT_A_COURIER:
        return "not a courier's own site"
    if not psl.acceptable_domain(domain):
        # vercel.app, wixsite.com, a public suffix: strangers register there, so the site is
        # never taken for a courier's own domain (and its whole domain would open to the AI).
        return "shared hosting or a public suffix, not a courier's own domain"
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
    letters a name is part of nearly every domain and does not count. Some of its words count
    only when they are all of its telling words (generic words such as "transport" or
    "logistics" left out): "Azeem Transport" is not besttransport.com, and "Shree Maruti
    Courier" is not maruti.com."""
    compact, full = _compacts(name)
    bare = domain.split(".")[0].replace("-", "")
    if len(compact) >= 3 and bare in (compact, full):
        # Exactly the name: ahead of <name>-something.
        return 12.0, ("name_in_domain", "domain_is_the_name")
    if len(compact) >= 3 and compact in bare:
        return 10.0, ("name_in_domain",)
    distinctive = [w for w in name_words(name) if w not in _GENERIC and len(w) >= 3]
    if distinctive and all(w in bare for w in distinctive):
        words = name_words(name)
        return 4 * len(distinctive) / max(len(words), 1), ("name_words_in_domain",)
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
