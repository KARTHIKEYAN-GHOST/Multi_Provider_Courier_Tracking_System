"""Finding the site of a courier added by its name only (Phase 1): Wikidata first, then fixed
rules over web search results, a fenced check of the candidates, and the report to the
Engine. No test reaches the network: both APIs and every page are stand-ins."""

from __future__ import annotations

import json
import re
import time
from typing import Any

import httpx
import pytest

import ai_repair.__main__ as main
import ai_repair.discover as discover
from ai_repair.agent.net import NetRefused
from ai_repair.discover import DiscoveryFailed, Finder, name_words, reportable, site_problem
from ai_repair.engine import EngineClient, Task

KEY = "tvly-test-key-0123456789"
SEARCH = "https://search.test.example/search"
WIKI = "https://wikidata.test.example/w/api.php"


@pytest.fixture(autouse=True)
def no_dns(monkeypatch: pytest.MonkeyPatch) -> None:
    """No real name lookups: every request here goes to a stand-in, and a slow resolver made the
    file stall for minutes (2026-12-07). An unknown name is what the fence sees for these
    made-up hosts anyway; addresses and "localhost" are refused before any lookup."""

    def unknown(host: str, *_: object) -> list[str]:
        raise OSError(f"{host}: no name lookups in these tests")

    monkeypatch.setattr("ai_repair.agent.net._addresses", unknown)


def task(name: str = "Acme Ship", rejected: list[str] | None = None) -> Task:
    return Task(
        id="t1",
        kind="discover",
        adapter_key="acmeship",
        adapter_version=None,
        attempts=1,
        request={"code": "acmeship", "name": name, "rejected_hosts": rejected or []},
        claim_token="claim-1",
    )


def wikidata_item(
    item_id: str, label: str, description: str, *sites: str, ranks: tuple[str, ...] = ()
) -> dict[str, Any]:
    statements = [
        {"mainsnak": {"datavalue": {"value": site}}, "rank": ranks[n] if n < len(ranks) else "normal"}
        for n, site in enumerate(sites)
    ]
    return {
        "id": item_id,
        "labels": {"en": {"value": label}},
        "descriptions": {"en": {"value": description}},
        "claims": {"P856": statements},
    }


def search(
    results: list[dict[str, str]],
    seen: list[httpx.Request] | None = None,
    wikidata: list[dict[str, Any]] | None = None,
) -> httpx.MockTransport:
    """Tavily answering ``results``, and Wikidata knowing the items ``wikidata`` (none)."""
    items = {item["id"]: item for item in wikidata or []}

    def answer(request: httpx.Request) -> httpx.Response:
        if seen is not None:
            seen.append(request)
        if request.url.host == "wikidata.test.example":
            action = request.url.params.get("action")
            if action == "wbsearchentities":
                return httpx.Response(200, json={"search": [{"id": i} for i in items]})
            if action == "wbgetclaims":
                item = items.get(request.url.params.get("entity", ""), {})
                return httpx.Response(200, json={"claims": item.get("claims", {})})
            wanted = request.url.params.get("ids", "").split("|")
            return httpx.Response(200, json={"entities": {i: items[i] for i in wanted if i in items}})
        return httpx.Response(200, json={"results": results})

    return httpx.MockTransport(answer)


def pages(site: dict[str, httpx.Response]) -> httpx.MockTransport:
    def answer(request: httpx.Request) -> httpx.Response:
        return site.get(str(request.url)) or httpx.Response(404)

    return httpx.MockTransport(answer)


def page(
    title: str, text: str = "", form: str = '<form action="/track"><input name="awb"></form>'
) -> httpx.Response:
    """A courier's page: by default with a tracking form (Phase 7.1: a site without any
    tracking word is a verdict, not a find)."""
    return httpx.Response(
        200, html=f"<html><head><title>{title}</title></head><body>{text}{form}</body></html>"
    )


def finder(results: list[dict[str, str]], site: dict[str, httpx.Response], **kw: Any) -> Finder:
    return Finder(
        kw.get("key", KEY),
        SEARCH,
        wikidata_url=WIKI,
        transport=search(results, kw.get("seen"), kw.get("wikidata")),
        page_transport=pages(site),
        pause_s=0,
    )


HOSTILE = [
    {"url": "https://www.aftership.com/couriers/acme-ship", "title": "Acme Ship tracking"},
    {"url": "https://www.facebook.com/acmeship", "title": "Acme Ship"},
    {"url": "http://acmeship-plain.example/", "title": "Acme Ship"},
    {"url": "https://xn--acmeshp-9za.example/", "title": "Acme Ship"},
    {"url": "https://acmeship.example:8443/", "title": "Acme Ship"},
    {"url": "https://user:pw@acmeship.example/", "title": "Acme Ship"},
    {"url": "https://10.0.0.5/track", "title": "Acme Ship"},
    {"url": "https://acmeship.internal/", "title": "Acme Ship"},
    {"url": "javascript:alert(1)", "title": "Acme Ship"},
    # Portals named after the courier, and a news page that names it on the page only.
    {"url": "https://acmeshiptracking.example/", "title": "Acme Ship Tracking"},
    {"url": "https://www.acmeship-status-online.example/", "title": "Acme Ship status"},
]


def test_the_couriers_own_site_is_found_past_aggregators_and_look_alikes() -> None:
    seen: list[httpx.Request] = []
    results = [
        *HOSTILE,
        {"url": "https://www.unrelated-news.example/acme", "title": "News about Acme Ship"},
        {"url": "https://track.acmeship.example/track?awb=#top", "title": "Track your parcel"},
    ]
    site = {"https://track.acmeship.example/track?awb=": page("Acme Ship - Track", "Acme Ship tracking")}
    found = finder(results, site, seen=seen).find(task())
    # Proposed without the query (it came from a stranger); the whole address is evidence.
    assert found.url == "https://track.acmeship.example/track"
    assert found.evidence["final_url"] == "https://track.acmeship.example/track?awb="
    assert found.evidence["name_in_domain"] == ["name_in_domain", "domain_is_the_name"]
    assert found.evidence["name_on_page"] is True
    assert found.evidence["status"] == 200
    assert found.evidence["page_title"] == "Acme Ship - Track"
    hosts = {c["host"] for c in found.evidence["candidates"]}
    assert hosts == {"track.acmeship.example"}
    # The key goes in its header only, never into what is reported.
    searches = [r for r in seen if r.url.host == "search.test.example"]
    assert all(r.headers["Authorization"] == f"Bearer {KEY}" for r in searches)
    assert len(searches) == 2
    assert all(r.headers["User-Agent"].startswith("courier-tracking-system") for r in seen)
    assert found.evidence["source"] == "web search"
    assert KEY not in json.dumps(found.evidence)
    assert len(json.dumps(found.evidence)) < 8000


def test_rejected_hosts_and_their_domains_are_never_proposed() -> None:
    results = [
        {"url": "https://acmeship.example/", "title": "Acme Ship"},
        {"url": "https://www.acmeship-india.example/", "title": "Acme Ship India"},
    ]
    site = {
        "https://acmeship.example/": page("Acme Ship"),
        "https://www.acmeship-india.example/": page("Acme Ship"),
    }
    found = finder(results, site).find(task(rejected=["track.acmeship.example"]))
    assert found.url == "https://www.acmeship-india.example/"


def test_redirects_are_followed_only_over_https_within_the_domain() -> None:
    results = [
        {"url": "https://acmeship.example/", "title": "Acme Ship"},
        {"url": "https://acmeship-go.example/", "title": "Acme Ship"},
        {"url": "https://www.acmeship-in.co.in/", "title": "Acme Ship"},
    ]
    site = {
        # Away to another owner: not taken.
        "https://acmeship.example/": httpx.Response(302, headers={"location": "https://evil.example/"}),
        # Down to plain http: not taken.
        "https://acmeship-go.example/": httpx.Response(
            301, headers={"location": "http://acmeship-go.example/"}
        ),
        # Within its own domain: followed.
        "https://www.acmeship-in.co.in/": httpx.Response(
            302, headers={"location": "https://track.acmeship-in.co.in/x"}
        ),
        "https://track.acmeship-in.co.in/x": page("Acme Ship"),
    }
    found = finder(results, site).find(task())
    assert found.url == "https://track.acmeship-in.co.in/x"
    tried = {t["host"]: t["outcome"] for t in found.evidence["tried"]}
    assert tried["acmeship.example"] == "unreachable"
    assert tried["acmeship-go.example"] == "unreachable"


def test_a_site_without_the_name_or_that_does_not_answer_is_not_reported() -> None:
    results = [
        {"url": "https://parcels-everywhere.example/", "title": "Acme Ship tracking"},
        {"url": "https://acmeship.example/", "title": "Acme Ship"},
    ]
    site = {
        "https://parcels-everywhere.example/": page("Parcels", "we track everything"),
        "https://acmeship.example/": httpx.Response(503),
    }
    with pytest.raises(DiscoveryFailed, match="no candidate site answered"):
        finder(results, site).find(task())
    with pytest.raises(DiscoveryFailed, match="no search result"):
        finder(HOSTILE, {}).find(task())
    with pytest.raises(DiscoveryFailed, match="names no courier"):
        finder([], {}).find(task(name="  "))


@pytest.mark.parametrize(
    ("status", "reason"), [(401, "refused the key"), (429, "allowance"), (500, "HTTP 500")]
)
def test_a_search_api_that_refuses_says_why_without_the_key(status: int, reason: str) -> None:
    transport = httpx.MockTransport(lambda request: httpx.Response(status))
    with pytest.raises(DiscoveryFailed, match=reason) as raised:
        Finder(KEY, SEARCH, wikidata_url=WIKI, transport=transport, pause_s=0).find(task())
    assert KEY not in str(raised.value)


def test_a_search_address_inside_this_machine_is_refused_by_the_fence() -> None:
    with pytest.raises(DiscoveryFailed, match="not usable") as refused:
        Finder(
            KEY,
            "https://127.0.0.1:8081/internal/v1/repairs/claim?token=secret",
            wikidata_url="https://127.0.0.1:8081/internal/v1/repairs/claim?token=secret",
            pause_s=0,
        ).find(task())
    # The configured address (which may carry a token) is never repeated in the reason.
    assert "8081" not in str(refused.value)
    assert "secret" not in str(refused.value)
    with pytest.raises(DiscoveryFailed, match="not usable"):
        Finder(KEY, "https://localhost/search", wikidata_url="https://localhost/w/api.php", pause_s=0).find(
            task()
        )


@pytest.mark.parametrize(
    ("refusal", "said"),
    [
        ("search.test.example cannot be resolved", "could not be looked up (DNS)"),
        ("search.test.example leads into this machine or a private network", "private network"),
        ("the allowance of requests for this task is used up", "allowance"),
        ("not an approved address: https://search.test.example/search?q=acme", "not an approved address"),
    ],
)
def test_a_refused_connection_says_why_without_the_address(refusal: str, said: str) -> None:
    # The live test of 2026-12-07 logged only "NetRefused" for a short network drop.
    def refuse(request: httpx.Request) -> httpx.Response:
        raise NetRefused(refusal)

    transport = httpx.MockTransport(refuse)
    with pytest.raises(DiscoveryFailed) as failed:
        Finder(KEY, SEARCH, wikidata_url=WIKI, transport=transport, pause_s=0).find(task())
    assert said in str(failed.value)
    assert "test.example" not in str(failed.value)
    assert "acme" not in str(failed.value).lower()


def test_domains_and_name_words() -> None:
    assert discover._domain("track.acme.com") == "acme.com"
    assert discover._domain("www.acme.co.in") == "acme.co.in"
    assert discover._domain("acme.in") == "acme.in"
    assert name_words("Blue Dart Express Pvt. Ltd.") == ["blue", "dart"]
    assert name_words("Express") == ["express"]
    assert name_words("Délhivery") == ["delhivery"]


# ----------------------------------------------------------------------------- reporting


def engine_with(answer: httpx.Response, seen: list[httpx.Request]) -> EngineClient:
    def handle(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return answer

    return EngineClient("http://engine.test", "repair-token", transport=httpx.MockTransport(handle))


def test_the_found_sites_are_reported_with_the_claim() -> None:
    seen: list[httpx.Request] = []
    found = [("https://a.example/", {"x": 1}), ("https://b.example/", {})]
    assert engine_with(httpx.Response(204), seen).discovered(task(), found) is None
    assert seen[0].url.path == "/internal/v1/repairs/t1/found"
    assert seen[0].headers["X-Claim-Token"] == "claim-1"
    assert json.loads(seen[0].content) == {
        "candidates": [
            {"url": "https://a.example/", "evidence": {"x": 1}},
            {"url": "https://b.example/", "evidence": {}},
        ]
    }
    refused = httpx.Response(422, json={"error": {"message": "candidates: 1 to 5 sites"}})
    reason = engine_with(refused, []).discovered(task(), found)
    assert reason == "the Engine refused the sites found: candidates: 1 to 5 sites"
    assert engine_with(httpx.Response(404), []).discovered(task(), found) is None


class FakeEngine:
    def __init__(self, refuse: str | None = None) -> None:
        self.refuse = refuse
        self.calls: list[tuple[str, Any]] = []

    def claim(self) -> Task:
        return task()

    def login(self, task: Task) -> None:
        self.calls.append(("login", task.id))

    def discovered(self, task: Task, candidates: list[tuple[str, dict[str, Any]]]) -> str | None:
        self.calls.append(("discovered", candidates[0][0]))
        return self.refuse

    def failed(self, task: Task, reason: str, **kw: Any) -> None:
        self.calls.append(("failed", reason))


class NoRepairs:
    def process(self, task: Task, *, login: object = None) -> None:
        raise AssertionError("a discovery task is never given to the repairer")


def test_a_discovery_task_gets_no_login_and_no_clone() -> None:
    results = [{"url": "https://acmeship.example/", "title": "Acme Ship"}]
    found = finder(results, {"https://acmeship.example/": page("Acme Ship")})
    engine = FakeEngine()
    assert main.run_once(engine, NoRepairs(), found)  # type: ignore[arg-type]
    assert engine.calls == [("discovered", "https://acmeship.example/")]


def test_without_a_search_key_or_when_the_engine_refuses_the_task_fails() -> None:
    engine = FakeEngine()
    main.run_once(engine, NoRepairs(), None)  # type: ignore[arg-type]
    assert engine.calls == [("failed", "finding a courier's site is not set up in this repair service")]
    results = [{"url": "https://acmeship.example/", "title": "Acme Ship"}]
    found = finder(results, {"https://acmeship.example/": page("Acme Ship")})
    engine = FakeEngine(refuse="the Engine refused the site found: no")
    main.run_once(engine, NoRepairs(), found)  # type: ignore[arg-type]
    assert engine.calls == [
        ("discovered", "https://acmeship.example/"),
        ("failed", "the Engine refused the site found: no"),
    ]


# ----------------------------------------------------------------------------- hostile pages


def test_a_site_that_answers_slowly_cannot_hold_the_service(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(discover, "TASK_DEADLINE_S", 0.5)

    def trickle() -> Any:
        for _ in range(1000):
            time.sleep(0.05)
            yield b"Acme Ship "

    results = [{"url": "https://acmeship.example/", "title": "Acme Ship"}]
    slow = httpx.MockTransport(lambda request: httpx.Response(200, content=trickle()))
    started = time.monotonic()
    # It answered, slowly: said so, never "unreachable" (2026-12-09).
    with pytest.raises(DiscoveryFailed, match=r"acmeship\.example: too slow"):
        Finder(
            KEY, SEARCH, wikidata_url=WIKI, transport=search(results), page_transport=slow, pause_s=0
        ).find(task())
    assert time.monotonic() - started < 5


def test_hostile_markup_is_read_quickly_and_compressed_bodies_are_not_unpacked() -> None:
    results = [{"url": "https://acmeship.example/", "title": "Acme Ship"}]
    # The name and a tracking word up front (a site needs both, Phase 7.1), then the markup.
    hostile = b"Acme Ship: track a parcel " + b"<title" * 80_000 + b"<" * 100_000
    started = time.monotonic()
    found = finder(results, {"https://acmeship.example/": httpx.Response(200, content=hostile)}).find(task())
    assert time.monotonic() - started < 5
    assert found.evidence["page_title"] == ""
    # A page sent compressed although plain bytes were asked for: read as sent, never unpacked.
    import gzip

    bomb = gzip.compress(b"Acme Ship " * 2_000_000)
    seen: list[httpx.Request] = []

    def compressed(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return httpx.Response(200, content=iter([bomb]), headers={"Content-Encoding": "gzip"})

    # Never unpacked: the page counts as unreadable, and is said to be compressed (2026-12-09:
    # it was called unreachable).
    with pytest.raises(DiscoveryFailed, match=r"acmeship\.example: compressed answer, not read"):
        Finder(
            KEY,
            SEARCH,
            wikidata_url=WIKI,
            transport=search(results),
            page_transport=httpx.MockTransport(compressed),
            pause_s=0,
        ).find(task())
    assert seen[0].headers["Accept-Encoding"] == "identity"


def test_the_proposed_address_is_the_host_and_a_clean_path() -> None:
    assert (
        reportable("https://Track.Acme.example/a b/\u00fc?x=1#y") == "https://track.acme.example/a%20b/%C3%BC"
    )
    assert reportable("https://acme.example") == "https://acme.example/"
    assert reportable("https://acme.example/" + "a" * 600) == "https://acme.example/"


def test_a_compressed_search_answer_says_so_and_a_short_name_is_not_in_every_domain() -> None:
    gz = httpx.MockTransport(
        lambda request: httpx.Response(200, content=iter([b"x"]), headers={"Content-Encoding": "gzip"})
    )
    with pytest.raises(DiscoveryFailed, match="compressed"):
        Finder(KEY, SEARCH, wikidata_url=WIKI, transport=gz, pause_s=0).find(task())
    results = [{"url": "https://axfoods.example/", "title": "Foods"}]
    with pytest.raises(DiscoveryFailed, match="no search result was a possible courier site"):
        finder(results, {"https://axfoods.example/": page("Foods")}).find(task(name="AX"))


# ----------------------------------------------------------------------------- Wikidata first


BLUE_DART = [
    wikidata_item("Q4929036", "Blue Dart", "project of the US States Navy"),
    wikidata_item("Q237246", "Blue Dart Aviation", "Indian airline", "http://bluedartaviation.example"),
    wikidata_item(
        "Q54621493", "Blue Dart Express", "Indian logistics company", "http://www.bluedart.example/"
    ),
]


def test_wikidata_names_the_site_and_it_ranks_first() -> None:
    seen: list[httpx.Request] = []
    site = {"https://www.bluedart.example/": page("Blue Dart - Track", "Blue Dart Express")}
    found = finder([], site, seen=seen, wikidata=BLUE_DART).find(task(name="Blue Dart"))
    # The logistics company, not the airline or the navy project; asked for over https.
    assert found.url == "https://www.bluedart.example/"
    assert found.evidence["source"] == "wikidata"
    assert found.evidence["wikidata"] == {
        "id": "Q54621493", "label": "Blue Dart Express", "description": "Indian logistics company"
    }  # fmt: skip
    assert found.evidence["official_website"] == "https://www.bluedart.example/"
    assert found.evidence["sources"] == ["wikidata"]


def test_without_a_matching_courier_on_wikidata_the_web_search_follows() -> None:
    results = [{"url": "https://www.bluedart.example/", "title": "Blue Dart"}]
    site = {"https://www.bluedart.example/": page("Blue Dart")}
    # Only the navy project and the airline: neither is a courier.
    found = finder(results, site, wikidata=BLUE_DART[:2]).find(task(name="Blue Dart"))
    assert found.evidence["source"] == "web search"
    # Wikidata down: the same.
    down = httpx.MockTransport(
        lambda request: (
            httpx.Response(503)
            if request.url.host == "wikidata.test.example"
            else httpx.Response(200, json={"results": results})
        )
    )
    found = Finder(
        KEY, SEARCH, wikidata_url=WIKI, transport=down, page_transport=pages(site), pause_s=0
    ).find(task(name="Blue Dart"))
    assert found.evidence["source"] == "web search"
    assert found.evidence["tried"][0]["host"] == "wikidata"


def test_a_wikidata_site_that_was_rejected_or_does_not_answer_over_https_is_skipped() -> None:
    results = [{"url": "https://bluedartexpress.example/", "title": "Blue Dart"}]
    site = {"https://bluedartexpress.example/": page("Blue Dart")}
    found = finder(results, site, wikidata=BLUE_DART).find(
        task(name="Blue Dart", rejected=["www.bluedart.example"])
    )
    assert found.url == "https://bluedartexpress.example/"
    assert {"host": "www.bluedart.example", "outcome": "rejected by an admin before"} in found.evidence[
        "tried"
    ]
    # Not reachable over https (no page): the web search follows.
    found = finder(results, site, wikidata=BLUE_DART).find(task(name="Blue Dart"))
    assert found.url == "https://bluedartexpress.example/"
    assert {"host": "www.bluedart.example", "outcome": "HTTP 404"} in found.evidence["tried"]


def test_without_a_key_tavily_is_never_asked_and_wikidata_still_names_the_site() -> None:
    seen: list[httpx.Request] = []
    with pytest.raises(DiscoveryFailed, match=r"no web search is set up \(TAVILY_API_KEY"):
        finder([{"url": "https://acmeship.example/"}], {}, seen=seen, key="").find(task())
    assert seen
    assert all(r.url.host == "wikidata.test.example" for r in seen)
    site = {"https://www.bluedart.example/": page("Blue Dart")}
    found = finder([], site, key="", wikidata=BLUE_DART).find(task(name="Blue Dart"))
    assert found.evidence["source"] == "wikidata"


def test_tracking_portals_for_many_couriers_are_not_the_courier() -> None:
    # What a real search for "Blue Dart courier tracking" answered: portals only.
    portals = [
        {"url": "https://www.youtube.com/watch?v=x", "title": "Blue Dart tracking"},
        {"url": "https://www.ordertracker.com/carriers/bluedart", "title": "Blue Dart"},
        {"url": "https://trackmypackage.net/c/bluedart-tracking", "title": "Blue Dart"},
        {"url": "https://www.ship24.com/couriers/bluedart-tracking", "title": "Blue Dart"},
        {"url": "https://track-package.io/carriers/bluedart", "title": "Blue Dart"},
        {"url": "https://www.parcelstatus-now.example/bluedart", "title": "Blue Dart tracking"},
    ]
    with pytest.raises(DiscoveryFailed, match="no search result was a possible courier site"):
        finder(portals, {}).find(task(name="Blue Dart"))
    # A courier whose own name holds such a word is still its own site.
    results = [{"url": "https://www.acmeparcel.example/", "title": "Acme Parcel"}]
    found = finder(results, {"https://www.acmeparcel.example/": page("Acme Parcel")}).find(
        task(name="Acme Parcel")
    )
    assert found.url == "https://www.acmeparcel.example/"


def test_a_courier_on_wikidata_under_another_name_is_not_taken() -> None:
    # Wikidata's search also returns items that merely resemble the name.
    others = [
        wikidata_item("Q1", "Red Dart Logistics", "Indian logistics company", "https://reddart.example/")
    ]
    site = {"https://reddart.example/": page("Red Dart"), "https://www.bluedart.example/": page("Blue Dart")}
    results = [{"url": "https://www.bluedart.example/", "title": "Blue Dart"}]
    found = finder(results, site, wikidata=others).find(task(name="Blue Dart"))
    assert found.url == "https://www.bluedart.example/"
    assert found.evidence["source"] == "web search"


# ----------------------------------------------------------------------------- review round


def test_odd_wikidata_answers_fall_back_to_the_web_search() -> None:
    results = [{"url": "https://www.bluedart.example/", "title": "Blue Dart"}]
    site = {"https://www.bluedart.example/": page("Blue Dart")}
    express = BLUE_DART[2]
    shapes: list[dict[str, Any]] = [
        {"search": 5},
        {"search": [{"id": "Q1"}], "entities": None},
        {"search": [{"id": "Q1"}], "entities": {"Q1": express}, "claims": {"P856": 7}},
        {"search": [{"id": "Q1"}], "entities": {"Q1": express}, "claims": {"P856": [{"mainsnak": None}]}},
        {
            "search": [{"id": "Q1"}],
            "entities": {"Q1": express},
            "claims": {"P856": [{"mainsnak": {"datavalue": None}}]},
        },
        {"search": [{"id": "Q1"}], "entities": {"Q1": {"labels": 3, "descriptions": [1]}}},
    ]
    for shape in shapes:

        def answer(request: httpx.Request, shape: dict[str, Any] = shape) -> httpx.Response:
            if request.url.host != "wikidata.test.example":
                return httpx.Response(200, json={"results": results})
            key = {"wbsearchentities": "search", "wbgetentities": "entities", "wbgetclaims": "claims"}[
                request.url.params["action"]
            ]
            return httpx.Response(200, json={key: shape.get(key)})

        found = Finder(
            KEY,
            SEARCH,
            wikidata_url=WIKI,
            transport=httpx.MockTransport(answer),
            page_transport=pages(site),
            pause_s=0,
        ).find(task(name="Blue Dart"))
        assert found.evidence["source"] == "web search", shape


def test_the_key_goes_to_tavily_only_in_a_post_and_wikidata_gets_a_generic_client_name() -> None:
    seen: list[httpx.Request] = []
    results = [{"url": "https://acmeship.example/", "title": "Acme Ship"}]
    finder(results, {"https://acmeship.example/": page("Acme Ship")}, seen=seen).find(task())
    wikidata = [r for r in seen if r.url.host == "wikidata.test.example"]
    tavily = [r for r in seen if r.url.host == "search.test.example"]
    assert wikidata
    assert all("authorization" not in r.headers and KEY not in str(r.url) for r in wikidata)
    assert all(r.headers["User-Agent"] == discover.USER_AGENT for r in wikidata)
    assert all(r.method == "POST" for r in tavily)
    body = json.loads(tavily[0].content)
    assert body["query"] == "Acme Ship official website"
    assert body["include_raw_content"] is False
    assert KEY not in tavily[0].content.decode()


@pytest.mark.parametrize(
    ("status", "reason"), [(432, "allowance"), (433, "allowance"), (401, "TAVILY_API_KEY")]
)
def test_tavilys_own_answers_are_explained(status: int, reason: str) -> None:
    def answer(request: httpx.Request) -> httpx.Response:
        return httpx.Response(403 if request.url.host == "wikidata.test.example" else status)

    with pytest.raises(DiscoveryFailed, match=reason):
        Finder(KEY, SEARCH, wikidata_url=WIKI, transport=httpx.MockTransport(answer), pause_s=0).find(task())
    # Wikidata has no key: its 403 is not called a refused key.
    with pytest.raises(DiscoveryFailed, match=r"Wikidata refused the request \(HTTP 403\)"):
        Finder("", SEARCH, wikidata_url=WIKI, transport=httpx.MockTransport(answer), pause_s=0).find(task())


def test_a_key_that_cannot_be_sent_is_named_without_its_value() -> None:
    with pytest.raises(DiscoveryFailed, match="TAVILY_API_KEY holds characters") as raised:
        finder([], {}, key="tvly-ключ").find(task())
    assert "ключ" not in str(raised.value)


def test_a_wikidata_website_on_a_social_network_or_a_portal_is_not_taken() -> None:
    items = [
        wikidata_item(
            "Q7", "Acme Ship", "courier company in India",
            "https://www.facebook.com/acmeship", "https://acmeship-tracking.example/",
        )
    ]  # fmt: skip
    results = [{"url": "https://acmeship.example/", "title": "Acme Ship"}]
    found = finder(results, {"https://acmeship.example/": page("Acme Ship")}, wikidata=items).find(task())
    assert found.evidence["source"] == "web search"
    outcomes = {t["host"]: t["outcome"] for t in found.evidence["tried"]}
    assert outcomes["www.facebook.com"] == "not a courier's own site"
    assert outcomes["acmeship-tracking.example"] == "a portal or reseller named after the courier"


def test_a_wikidata_website_must_carry_the_name_in_its_domain() -> None:
    # Phase 9 (P3): the name on its page is not enough; an admin approves such a site by hand.
    items = [
        wikidata_item("Q7", "Acme Ship", "courier company in India", "https://example-holdings.example/")
    ]
    holdings = {"https://example-holdings.example/": page("Holdings", "Acme Ship couriers")}
    with pytest.raises(DiscoveryFailed, match="the domain does not carry the courier's name"):
        finder([], holdings, wikidata=items, key="").find(task())


def test_deprecated_websites_are_skipped_and_preferred_ones_come_first() -> None:
    urls = ["https://old-acmeship.example/", "https://acmeship.example/", "https://www.acmeship.example/"]
    items = [
        wikidata_item(
            "Q7", "Acme Ship", "courier company", *urls, ranks=("deprecated", "normal", "preferred")
        )
    ]
    site = {u: page("Acme Ship") for u in urls}
    found = finder([], site, wikidata=items, key="").find(task())
    assert found.url == "https://www.acmeship.example/"
    # The preferred one not answering: the normal one beside it is not used instead.
    del site["https://www.acmeship.example/"]
    with pytest.raises(DiscoveryFailed, match=r"www\.acmeship\.example: HTTP 404"):
        finder([], site, wikidata=items, key="").find(task())
    only_old = [wikidata_item("Q7", "Acme Ship", "courier company", urls[0], ranks=("deprecated",))]
    with pytest.raises(DiscoveryFailed, match="no search result was a possible courier site"):
        finder([], site, wikidata=only_old, key="").find(task())


def test_a_cargo_airline_listed_first_is_not_the_courier_and_an_exact_name_wins() -> None:
    items = [
        wikidata_item("Q1", "Blue Dart Aviation", "cargo airline", "https://bluedartaviation.example/"),
        wikidata_item(
            "Q2", "Blue Dart Express Logistics", "Indian logistics company", "https://bdel.example/"
        ),
        wikidata_item("Q3", "Blue Dart", "Indian courier company", "https://www.bluedart.example/"),
    ]
    urls = ["https://bluedartaviation.example/", "https://bdel.example/", "https://www.bluedart.example/"]
    found = finder([], {u: page("Blue Dart") for u in urls}, wikidata=items, key="").find(
        task(name="Blue Dart")
    )
    assert found.evidence["wikidata"]["id"] == "Q3"


def test_look_alikes_named_after_the_courier_are_dropped_and_its_exact_domain_wins() -> None:
    results = [
        {"url": "https://bluedart-parcels.example/", "title": "Blue Dart"},
        {"url": "https://bluedartpackage.example/", "title": "Blue Dart"},
        {"url": "https://bluedartcustomercare.example/", "title": "Blue Dart"},
        {"url": "https://bluedart-india.example/", "title": "Blue Dart"},
        {"url": "https://www.bluedart.example/", "title": "Blue Dart"},
    ]
    found = finder(results, {r["url"]: page("Blue Dart") for r in results}).find(task(name="Blue Dart"))
    assert found.url == "https://www.bluedart.example/"
    assert [c["host"] for c in found.evidence["candidates"]] == [
        "www.bluedart.example",
        "bluedart-india.example",
    ]
    # A courier's own <name>courier.com stays its own.
    results = [{"url": "https://www.trackoncourier.example/", "title": "Trackon"}]
    found = finder(results, {"https://www.trackoncourier.example/": page("Trackon")}).find(
        task(name="Trackon")
    )
    assert found.url == "https://www.trackoncourier.example/"


def test_pages_are_asked_for_under_the_same_generic_client_name() -> None:
    asked: list[httpx.Request] = []

    def answer(request: httpx.Request) -> httpx.Response:
        asked.append(request)
        return page("Acme Ship")

    results = [{"url": "https://acmeship.example/", "title": "Acme Ship"}]
    Finder(
        KEY,
        SEARCH,
        wikidata_url=WIKI,
        transport=search(results),
        page_transport=httpx.MockTransport(answer),
        pause_s=0,
    ).find(task())
    assert asked[0].headers["User-Agent"] == discover.USER_AGENT


def test_wikidata_is_asked_for_labels_and_descriptions_only() -> None:
    seen: list[httpx.Request] = []
    finder(
        [], {"https://www.bluedart.example/": page("Blue Dart")}, seen=seen, wikidata=BLUE_DART, key=""
    ).find(task(name="Blue Dart"))
    entities = [r for r in seen if r.url.params.get("action") == "wbgetentities"]
    assert [r.url.params["props"] for r in entities] == ["labels|descriptions"]


@pytest.mark.parametrize("key", ["tvly-with space", "tvly-line\nbreak"])
def test_a_key_with_whitespace_is_refused_plainly(key: str) -> None:
    with pytest.raises(DiscoveryFailed, match="TAVILY_API_KEY holds characters") as raised:
        finder([], {}, key=key).find(task())
    assert key not in str(raised.value)


def test_a_slow_wikidata_site_leaves_the_web_search_its_time(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(discover, "TASK_DEADLINE_S", 2.0)

    def trickle() -> Any:
        for _ in range(1000):
            time.sleep(0.05)
            yield b"Blue Dart "

    def answer(request: httpx.Request) -> httpx.Response:
        if request.url.host == "www.bluedart.example":
            return httpx.Response(200, content=trickle())
        if request.url.host == "bluedartexpress.example":
            return page("Blue Dart")
        return httpx.Response(404)

    results = [{"url": "https://bluedartexpress.example/", "title": "Blue Dart"}]
    found = Finder(
        KEY,
        SEARCH,
        wikidata_url=WIKI,
        transport=search(results, wikidata=BLUE_DART),
        page_transport=httpx.MockTransport(answer),
        pause_s=0,
    ).find(task(name="Blue Dart"))
    assert found.url == "https://bluedartexpress.example/"
    assert {"host": "www.bluedart.example", "outcome": "too slow: no whole answer in time"} in found.evidence[
        "tried"
    ]


def test_when_the_search_fails_the_reason_still_says_what_wikidata_gave() -> None:
    # 2026-12-07: Wikidata named www.bluedart.com, which answered too slowly, then the search
    # API timed out, and the reason said only the latter.
    items = {item["id"]: item for item in BLUE_DART}

    def answer(request: httpx.Request) -> httpx.Response:
        if request.url.host == "wikidata.test.example":
            action = request.url.params.get("action")
            if action == "wbsearchentities":
                return httpx.Response(200, json={"search": [{"id": i} for i in items]})
            if action == "wbgetclaims":
                item = items.get(request.url.params.get("entity", ""), {})
                return httpx.Response(200, json={"claims": item.get("claims", {})})
            wanted = request.url.params.get("ids", "").split("|")
            return httpx.Response(200, json={"entities": {i: items[i] for i in wanted if i in items}})
        raise httpx.ReadTimeout("slow")

    def slow_site(request: httpx.Request) -> httpx.Response:
        raise httpx.ReadTimeout("slow")

    found = Finder(
        KEY, SEARCH, wikidata_url=WIKI, transport=httpx.MockTransport(answer),
        page_transport=httpx.MockTransport(slow_site), pause_s=0,
    )  # fmt: skip
    with pytest.raises(DiscoveryFailed) as failed:
        found.find(task(name="Blue Dart"))
    assert "could not be reached (ReadTimeout)" in str(failed.value)
    assert "www.bluedart.example: too slow" in str(failed.value)


# ----------------------------------------------------------------------------- Phase 4


def test_a_hosting_site_is_never_proposed() -> None:
    """A site on shared hosting or a public suffix is never a courier's own domain (critique M1),
    from Wikidata or from a search: anyone can register acmeship.vercel.app."""
    items = [wikidata_item("Q7", "Acme Ship", "courier company in India", "https://acmeship.vercel.app/")]
    results = [
        {"url": "https://acmeship.wixsite.com/track", "title": "Acme Ship tracking"},
        {"url": "https://acmeship.github.io/", "title": "Acme Ship"},
        {"url": "https://acmeship.co.in.example/", "title": "Acme Ship"},
    ]
    site = {
        "https://acmeship.vercel.app/": page("Acme Ship"),
        "https://acmeship.wixsite.com/track": page("Acme Ship"),
        "https://acmeship.github.io/": page("Acme Ship"),
    }
    with pytest.raises(DiscoveryFailed):
        finder(results, site, wikidata=items).find(task())
    for host in ("acmeship.vercel.app", "acmeship.wixsite.com", "acmeship.github.io", "co.in"):
        assert site_problem(host, "Acme Ship", set()) is not None
    assert site_problem("acmeship.vercel.app", "Acme Ship", set()) == (
        "shared hosting or a public suffix, not a courier's own domain"
    )


def test_search_and_wikidata_never_receive_a_tracking_number() -> None:
    """A discover task carries the courier's name only; a tracking number given anywhere near it
    (a fixture's, or a negative control's made-up one) never reaches Wikidata or the search."""
    seen: list[httpx.Request] = []
    numbers = ["AB123456789IN", "9400111899223197428490", "1Z999AA10123456784"]
    sent = task("Acme Ship")
    sent.request["trial_numbers"] = []  # a discover task never has any (repairs.rs)
    items = [wikidata_item("Q7", "Acme Ship", "courier company in India", "https://acmeship.example/")]
    with pytest.raises(DiscoveryFailed):
        finder([], {}, seen=seen, wikidata=items).find(sent)
    finder(
        [{"url": "https://acmeship.example/", "title": "Acme Ship"}],
        {"https://acmeship.example/": page("Acme Ship")},
        seen=seen,
    ).find(sent)
    assert seen, "the APIs were asked"
    for request in seen:
        text = str(request.url) + request.content.decode("utf-8", "replace")
        for number in numbers:
            assert number not in text
        # No run of five digits or more: the name has none, so none can be a number.
        assert not re.search(r"\d{5,}", text)


# ----------------------------------------------------------------------------- Phase 7.1: no online tracking

from ai_repair.discover import NoOnlineTracking, name_in_domain, tracking_signals  # noqa: E402

NEWS = [
    {"url": "https://www.city-news.example/local/azeem", "title": "Azeem Transport Company opens a godown"},
    {"url": "https://www.besttransport.example/", "title": "Best Transport: lorries for hire"},
    {"url": "https://www.directory.example/transporters", "title": "Transporters in Chennai"},
]


def test_a_domain_matching_only_a_generic_word_is_not_proposed() -> None:
    assert name_in_domain("besttransport.example", "Azeem Transport") is None
    assert name_in_domain("transportlogistics.example", "Azeem Transport Logistics") is None
    assert name_in_domain("azeemtransport.example", "Azeem Transport") is not None
    assert name_in_domain("azeem-roadlines.example", "Azeem Transport") is not None
    site = {"https://www.besttransport.example/": page("Best Transport: track your consignment")}
    with pytest.raises(DiscoveryFailed) as raised:
        finder(NEWS, site).find(task(name="Azeem Transport"))
    assert "besttransport" not in str(raised.value)


def test_a_domain_missing_a_distinctive_word_is_not_proposed() -> None:
    assert name_in_domain("maruti.example", "Shree Maruti Courier") is None
    assert name_in_domain("shree.example", "Shree Maruti Courier") is None
    assert name_in_domain("shreemaruticourier.example", "Shree Maruti Courier") is not None
    assert name_in_domain("shree-maruti-express.example", "Shree Maruti Courier") is not None
    # A name of generic words only matches by its run-together form.
    assert name_in_domain("expresscargo.example", "Express Cargo") is not None
    assert name_in_domain("cargoexpressindia.example", "Global Transport Agency") is None


def test_a_site_without_the_name_on_its_page_is_not_proposed() -> None:
    results = [{"url": "https://acmeship-india.example/", "title": "Acme Ship India"}]
    site = {"https://acmeship-india.example/": page("Domain for sale", "buy this domain")}
    with pytest.raises(DiscoveryFailed, match="name not on the page") as raised:
        finder(results, site).find(task())
    assert not isinstance(raised.value, NoOnlineTracking)


def test_searches_without_any_own_site_give_no_own_site() -> None:
    with pytest.raises(NoOnlineTracking) as raised:
        finder(NEWS, {}).find(task(name="Azeem Transport Company"))
    assert raised.value.kind == "no_own_site"


def test_an_own_site_with_no_tracking_words_gives_no_tracking_on_site() -> None:
    results = [{"url": "https://www.azeemtransport.example/", "title": "Azeem Transport Company"}]
    brochure = page("Azeem Transport Company", "Lorries from Chennai to Delhi. Call 044 0000 0000.", form="")
    with pytest.raises(NoOnlineTracking) as raised:
        finder(results, {"https://www.azeemtransport.example/": brochure}).find(
            task(name="Azeem Transport Company")
        )
    assert raised.value.kind == "no_tracking_on_site"
    assert "azeemtransport.example" in str(raised.value)


def test_a_missing_key_a_failed_search_or_no_results_are_never_a_verdict() -> None:
    with pytest.raises(DiscoveryFailed) as raised:
        finder(NEWS, {}, key="").find(task(name="Azeem Transport Company"))
    assert not isinstance(raised.value, NoOnlineTracking)
    failing = httpx.MockTransport(
        lambda r: (
            httpx.Response(200, json={"search": []}) if "wikidata" in str(r.url) else httpx.Response(500)
        )
    )
    with pytest.raises(DiscoveryFailed) as raised:
        Finder(KEY, SEARCH, wikidata_url=WIKI, transport=failing, pause_s=0).find(
            task(name="Azeem Transport")
        )
    assert not isinstance(raised.value, NoOnlineTracking)
    with pytest.raises(DiscoveryFailed, match="no results at all") as raised:
        finder([], {}).find(task(name="Azeem Transport"))
    assert not isinstance(raised.value, NoOnlineTracking)
    # An own site that could not be reached is no verdict either.
    results = [{"url": "https://www.azeemtransport.example/", "title": "Azeem Transport"}]
    with pytest.raises(DiscoveryFailed) as raised:
        finder(results, {"https://www.azeemtransport.example/": httpx.Response(503)}).find(
            task(name="Azeem Transport")
        )
    assert not isinstance(raised.value, NoOnlineTracking)


def test_a_courier_listed_by_tracking_portals_is_never_said_to_have_no_tracking() -> None:
    portals = [
        {"url": "https://www.aftership.com/couriers/azeem-transport", "title": "Azeem Transport tracking"},
        {"url": "https://www.city-news.example/local/azeem", "title": "Azeem Transport news"},
    ]
    with pytest.raises(DiscoveryFailed, match="no search result was a possible courier site") as raised:
        finder(portals, {}).find(task(name="Azeem Transport"))
    assert not isinstance(raised.value, NoOnlineTracking)


def test_a_site_whose_script_mentions_tracking_is_proposed() -> None:
    results = [{"url": "https://www.azeemtransport.example/", "title": "Azeem Transport"}]
    scripted = page("Azeem Transport", "Welcome", form="<script>fetch('/api/consignment/' + id)</script>")
    found = finder(results, {"https://www.azeemtransport.example/": scripted}).find(
        task(name="Azeem Transport")
    )
    assert found.url == "https://www.azeemtransport.example/"
    assert found.evidence["tracking_signals"] == ["consignment"]
    assert tracking_signals(b"<input placeholder='Enter LR No'>") == ["lr no"]
    assert tracking_signals(b"<p>About us</p>") == []


def test_the_verdict_is_reported_to_the_engine_with_its_kind() -> None:
    reported: list[tuple[str, Any]] = []

    class Recording(FakeEngine):
        def failed(self, task: Task, reason: str, **kw: Any) -> None:
            reported.append((reason, kw))

    main.run_once(Recording(), NoRepairs(), finder(NEWS, {}))  # type: ignore[arg-type]
    assert len(reported) == 1
    assert reported[0][1] == {"no_online_tracking": "no_own_site"}
    seen: list[httpx.Request] = []
    engine_with(httpx.Response(204), seen).failed(task(), "x", no_online_tracking="agent")
    assert json.loads(seen[0].content) == {
        "status": "failed", "reason": "x", "no_online_tracking": {"kind": "agent"}
    }  # fmt: skip


def test_the_agents_verdict_is_reported_with_kind_agent() -> None:
    from ai_repair.service import TaskFailed

    reported: list[dict[str, Any]] = []
    build = Task(
        id="t2", kind="new_provider", adapter_key="acmeship", adapter_version=None, attempts=1,
        request={"code": "acmeship"}, claim_token="claim-2",
    )  # fmt: skip

    class Engine(FakeEngine):
        def claim(self) -> Task:
            return build

        def link(self, task: Task) -> None:
            return None

        def failed(self, task: Task, reason: str, **kw: Any) -> None:
            reported.append({"reason": reason, **kw})

    class Verdict:
        def process(self, task: Task, *, login: object = None, link: object = None) -> None:
            raise TaskFailed(
                "the courier has no online tracking: a brochure site", no_online_tracking="agent"
            )

    main.run_once(Engine(), Verdict(), None)  # type: ignore[arg-type]
    assert len(reported) == 1
    assert reported[0]["no_online_tracking"] == "agent"
    assert reported[0]["reason"].startswith("the courier has no online tracking")


# ----------------------------------------------------------------------------- Phase 9: no person, no key


def test_guesses_are_built_from_the_name_with_and_without_generic_words() -> None:
    guesses = discover.guessed_domains("Azeem Transport Co")
    # The whole name first, and every base under .com and .in before a rarer ending (2026-12-09).
    assert guesses[:4] == ["azeemtransport.com", "azeemtransport.in", "azeem.com", "azeem.in"]
    assert guesses.index("azeemcargo.in") < guesses.index("azeemtransport.co.in")
    assert "azeem.com" in guesses
    assert "azeem-transport.in" in guesses
    assert len(guesses) == discover.MAX_GUESSES
    assert all(g.isascii() and not g.startswith("-") for g in guesses)
    # A courier word is added to a short name (azeemcourier.com), never twice.
    assert "acmeshipcourier.com" in discover.guessed_domains("Acme Ship")
    assert not [g for g in discover.guessed_domains("Swift Courier") if "couriercourier" in g]


def test_a_name_without_latin_letters_gives_no_guesses() -> None:
    assert discover.guessed_domains("ஸ்கை கிங்") == []
    assert discover.guessed_domains("12") == []


def test_a_guessed_domain_that_does_not_resolve_is_skipped_quietly() -> None:
    # No page transport: every guess goes to the fence, whose name lookups fail here.
    results = [{"url": "https://acmeship.example/", "title": "Acme Ship"}]
    found = Finder(
        KEY, SEARCH, wikidata_url=WIKI, transport=search(results),
        page_transport=pages({"https://acmeship.example/": page("Acme Ship")}), pause_s=0,
    ).find(task())  # fmt: skip
    assert found.url == "https://acmeship.example/"
    # Counted once, never listed name by name.
    guesses = [t for t in found.evidence["tried"] if t["host"] == "guesses"]
    assert guesses == [{"host": "guesses", "outcome": "24 domains made from the name do not answer"}]
    assert not [t for t in found.evidence["tried"] if str(t["host"]).startswith("acmeship.co")]


def keyless(body: bytes, seen: list[httpx.Request] | None = None) -> httpx.MockTransport:
    """The keyless search page answering ``body``; Wikidata knows nothing."""

    def answer(request: httpx.Request) -> httpx.Response:
        if seen is not None:
            seen.append(request)
        if request.url.host == "wikidata.test.example":
            return httpx.Response(200, json={"search": []})
        return httpx.Response(200, content=body, headers={"Content-Type": "text/html"})

    return httpx.MockTransport(answer)


KEYLESS = "https://html.search.test.example/html/"


def test_the_keyless_search_page_links_are_read_and_the_uddg_address_decoded() -> None:
    body = (
        b'<html><body><a class="result__a" rel="nofollow" '
        b'href="//duckduckgo.com/l/?uddg=https%3A%2F%2Ftrack.acmeship.example%2Fstatus&amp;rut=1">Acme</a>'
        b'<a href="https://acmeship-parcel.example/">x</a></body></html>'
    )
    seen: list[httpx.Request] = []
    site = {"https://track.acmeship.example/status": page("Acme Ship", "Acme Ship")}
    found = Finder(
        "", SEARCH, wikidata_url=WIKI, keyless_url=KEYLESS, transport=keyless(body, seen),
        page_transport=pages(site), pause_s=0,
    ).find(task())  # fmt: skip
    assert found.url == "https://track.acmeship.example/status"
    assert found.evidence["sources"] == ["keyless"]
    asked = [r for r in seen if r.url.host == "html.search.test.example"]
    assert len(asked) == 1
    assert asked[0].url.params["q"] == "Acme Ship courier tracking"
    assert "cookie" not in {k.lower() for k in asked[0].headers}


def test_a_keyless_page_with_a_script_and_a_javascript_link_proposes_nothing() -> None:
    body = (
        b'<script>location="https://acmeship.example/"</script>'
        b"<a href=\"javascript:fetch('https://acmeship.example/')\">Acme Ship</a>"
        b'<a href="http://acmeship.example/">plain http</a>'
        b'<a href="//duckduckgo.com/l/?uddg=javascript%3Aalert(1)">x</a>'
    )
    with pytest.raises(DiscoveryFailed, match="the searches gave no results at all"):
        Finder(
            "", SEARCH, wikidata_url=WIKI, keyless_url=KEYLESS, transport=keyless(body),
            page_transport=pages({"https://acmeship.example/": page("Acme Ship")}), pause_s=0,
        ).find(task())  # fmt: skip


def test_a_missing_tavily_key_still_finds_a_site_by_guessing() -> None:
    site = {"https://www.acmeship.in/": page("Acme Ship - track your parcel", "Acme Ship")}
    found = finder([], site, key="").find(task())
    assert found.url == "https://www.acmeship.in/"
    assert found.evidence["sources"] == ["guess"]
    assert found.evidence["source"] == "guess"
    assert found.evidence["name_in_domain"] == ["name_in_domain", "domain_is_the_name"]


def test_a_missing_key_and_failed_searches_are_never_a_no_online_tracking_verdict() -> None:
    from ai_repair.discover import NoOnlineTracking

    broken = httpx.MockTransport(
        lambda request: (
            httpx.Response(200, json={"search": []})
            if request.url.host == "wikidata.test.example"
            else httpx.Response(503)
        )
    )
    for kwargs in ({"keyless_url": ""}, {"keyless_url": KEYLESS}):
        with pytest.raises(DiscoveryFailed) as failed:
            Finder(
                "", SEARCH, wikidata_url=WIKI, transport=broken, page_transport=pages({}), pause_s=0, **kwargs
            ).find(task())
        assert not isinstance(failed.value, NoOnlineTracking), kwargs


def test_candidates_from_two_sources_are_merged_and_ranked_higher() -> None:
    results = [
        {"url": "https://acmeship-express.example/", "title": "Acme Ship Express"},
        {"url": "https://www.acmeship.in/track", "title": "Acme Ship"},
    ]
    site = {
        "https://acmeship-express.example/": page("Acme Ship Express", "Acme Ship"),
        "https://www.acmeship.in/track": page("Acme Ship", "Acme Ship"),
        "https://www.acmeship.in/": page("Acme Ship", "Acme Ship"),
    }
    found = finder(results, site).find(task())
    assert found.candidates[0][1]["sources"] == ["guess", "tavily"]
    assert found.url == "https://www.acmeship.in/"
    assert [url for url, _ in found.candidates][1:] == ["https://acmeship-express.example/"]
    assert found.candidates[0][1]["score"] > found.candidates[1][1]["score"]


def test_a_punycode_ip_paste_site_or_hosting_candidate_is_never_fetched() -> None:
    fetched: list[str] = []

    def answer(request: httpx.Request) -> httpx.Response:
        fetched.append(str(request.url.host))
        return page("Acme Ship", "Acme Ship")

    hostile = [
        {"url": "https://xn--acmeshp-9za.example/", "title": "Acme Ship"},
        {"url": "https://10.0.0.5/acmeship", "title": "Acme Ship"},
        {"url": "https://acmeship.pastebin.com/raw", "title": "Acme Ship"},
        {"url": "https://acmeship.vercel.app/", "title": "Acme Ship"},
        {"url": "https://acmeship.wixsite.com/track", "title": "Acme Ship"},
    ]
    Finder(
        KEY, SEARCH, wikidata_url=WIKI, transport=search(hostile),
        page_transport=httpx.MockTransport(answer), pause_s=0,
    ).find(task())  # fmt: skip
    for host in ("xn--acmeshp-9za.example", "10.0.0.5", "acmeship.pastebin.com", "acmeship.vercel.app"):
        assert host not in fetched
    assert "acmeship.wixsite.com" not in fetched


def test_at_most_five_candidates_are_reported_without_page_text() -> None:
    results = [{"url": f"https://acmeship-{n}.example/", "title": "Acme Ship"} for n in range(8)]
    secret_text = "PAGE-TEXT-NEVER-SENT"
    site = {r["url"]: page("Acme Ship", f"Acme Ship {secret_text}") for r in results}
    found = finder(results, site).find(task())
    assert len(found.candidates) == 5
    sent = json.dumps(found.candidates)
    assert secret_text not in sent
    assert all(len(json.dumps(evidence)) < 16 * 1024 for _, evidence in found.candidates)
    # The whole report's tries are said once, on the best.
    assert "tried" in found.candidates[0][1]
    assert all("tried" not in evidence for _, evidence in found.candidates[1:])


def test_a_login_form_and_a_bot_wall_are_noted_in_the_evidence() -> None:
    results = [{"url": "https://acmeship.example/", "title": "Acme Ship"}]
    login = httpx.Response(
        200,
        html='<title>Acme Ship</title>Acme Ship <form><input name="u"><input type="password"></form>',
    )
    found = finder(results, {"https://acmeship.example/": login}).find(task())
    assert found.evidence["login_form"] is True
    assert found.evidence["bot_wall"] is False
    walled = httpx.Response(
        200,
        html="<title>Acme Ship</title>Acme Ship track <div id='px-captcha'></div>",
    )
    found = finder(results, {"https://acmeship.example/": walled}).find(task())
    assert found.evidence["bot_wall"] == "perimeterx"


@pytest.mark.parametrize(
    ("name", "domain", "expected"),
    [
        ("Acme Ship", "acmeship.example", True),
        ("Acme Ship", "acme-ship.example", True),
        ("Acme Ship", "acmeshiptracking.example", True),
        ("Shree Maruti Courier", "shreemaruticourier.com", True),
        ("Shree Maruti Courier", "maruti.com", False),
        ("Azeem Transport", "besttransport.com", False),
        ("Azeem Transport", "azeemtransport.in", True),
        ("Express Cargo", "cargo.example", True),
        ("Sky King Logistics", "skyking.co", True),
        ("Sky King Logistics", "kingdom.co", False),
        ("DTDC", "dtdc.in", True),
        ("Ab", "abcourier.com", False),
        ("North Superfast Service Limited", "northsuperfastservice.com", True),
    ],
)
def test_the_name_rule_matches_the_engines(name: str, domain: str, expected: bool) -> None:
    # The same pairs as courier-engine's discovery.rs tests: both sides must agree.
    assert (discover.name_in_domain(domain, name) is not None) == expected


def test_a_bot_wall_needs_a_vendors_own_marker() -> None:
    from ai_repair import botwall

    assert botwall.detect(403, {"Server": "cloudflare"}, b"<title>Just a moment...</title>") == "cloudflare"
    assert botwall.detect(200, {"cf-mitigated": "challenge"}, b"") == "cloudflare"
    assert botwall.detect(403, {"x-datadome": "protected"}, b"") == "datadome"
    assert botwall.detect(200, {}, b"<script src=_Incapsula_Resource>") == "imperva"
    assert botwall.detect(403, {"server": "AkamaiGHost"}, b"Access Denied Reference #18.1") == "akamai"
    assert botwall.detect(405, {"x-amzn-waf-action": "challenge"}, b"") == "aws_waf"
    # An ordinary 403, and a page that only mentions a vendor, are no walls.
    assert botwall.detect(403, {"server": "nginx"}, b"Forbidden") is None
    assert botwall.detect(200, {"server": "nginx"}, b"We use Cloudflare and Akamai. Just a moment...") is None


# ----------------------------------------------------------------------------- 2026-12-09


def test_the_legal_form_is_not_part_of_the_name() -> None:
    """ "North Superfast Service Limited" is northsuperfastservice.com, exactly the name, and
    that domain is the first guess."""
    name = "North Superfast Service Limited"
    assert name_in_domain("northsuperfastservice.com", name) == (
        12.0,
        ("name_in_domain", "domain_is_the_name"),
    )
    assert discover.guessed_domains(name)[:2] == ["northsuperfastservice.com", "northsuperfastservice.in"]
    assert name_in_domain("acme.example", "Acme Corp") is not None
    longer = name_in_domain("northsuperfastservicelimitedtracking.com", name)
    assert longer is not None
    assert longer[1] == ("name_in_domain",)


def test_a_name_written_apart_on_the_page_still_names_the_courier() -> None:
    page = b"<html><head><title>North Super Fast Service</title></head><body>Track</body></html>"
    assert discover.name_on_page("North Superfast Service Limited", page)
    meta = b'<meta property="og:site_name" content="North-Superfast"><img alt="logo">'
    assert discover.name_on_page("North Superfast Service Limited", meta)
    assert discover.name_on_page("Acme Ship", b'<img src="x.png" alt="Acme Ship logo">')


def test_a_name_only_in_a_script_style_or_attribute_does_not_count() -> None:
    """Hostile: an unrelated site whose words of the name are only in its scripts (2026-12-09:
    text inside a script counted as the page naming the courier)."""
    name = "North Superfast Service Limited"
    hostile = (
        b"<html><head><title>Cheap Flights</title><script>var brand='North Superfast';"
        b"/* northsuperfast */</script><style>.north{}.superfast{}</style></head>"
        b"<body><noscript>North Superfast</noscript><a href='/north-superfast'>Book now</a>"
        b'<meta name="keywords" content="north superfast"></body></html>'
    )
    assert not discover.name_on_page(name, hostile)
    assert not discover.name_on_page("Acme Ship", b"<script>document.title='Acme Ship'</script>")
