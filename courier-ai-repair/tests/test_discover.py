"""Finding the site of a courier added by its name only (Phase 1): fixed rules over search
results, a fenced check of the candidates, and the report to the Engine."""

from __future__ import annotations

import json
import time
from typing import Any

import httpx
import pytest

import ai_repair.__main__ as main
import ai_repair.discover as discover
from ai_repair.discover import DiscoveryFailed, Finder, name_words, registrable, reportable
from ai_repair.engine import EngineClient, Task

KEY = "brave-key-0123456789"
SEARCH = "https://search.test.example/res/v1/web/search"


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


def search(results: list[dict[str, str]], seen: list[httpx.Request] | None = None) -> httpx.MockTransport:
    def answer(request: httpx.Request) -> httpx.Response:
        if seen is not None:
            seen.append(request)
        return httpx.Response(200, json={"web": {"results": results}})

    return httpx.MockTransport(answer)


def pages(site: dict[str, httpx.Response]) -> httpx.MockTransport:
    def answer(request: httpx.Request) -> httpx.Response:
        return site.get(str(request.url)) or httpx.Response(404)

    return httpx.MockTransport(answer)


def page(title: str, text: str = "") -> httpx.Response:
    return httpx.Response(200, html=f"<html><head><title>{title}</title></head><body>{text}</body></html>")


def finder(results: list[dict[str, str]], site: dict[str, httpx.Response], **kw: Any) -> Finder:
    return Finder(
        KEY, SEARCH, transport=search(results, kw.get("seen")), page_transport=pages(site), pause_s=0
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
    assert found.evidence["name_in_domain"] is True
    assert found.evidence["name_on_page"] is True
    assert found.evidence["status"] == 200
    assert found.evidence["page_title"] == "Acme Ship - Track"
    hosts = {c["host"] for c in found.evidence["candidates"]}
    assert hosts == {"track.acmeship.example", "www.unrelated-news.example"}
    # The key goes in its header only, never into what is reported.
    assert all(r.headers["X-Subscription-Token"] == KEY for r in seen)
    assert len(seen) == 2
    assert KEY not in json.dumps(found.evidence)
    assert len(json.dumps(found.evidence)) < 8000


def test_rejected_hosts_and_their_domains_are_never_proposed() -> None:
    results = [
        {"url": "https://acmeship.example/", "title": "Acme Ship"},
        {"url": "https://www.acmeship-parcels.example/", "title": "Acme Ship Parcels"},
    ]
    site = {
        "https://acmeship.example/": page("Acme Ship"),
        "https://www.acmeship-parcels.example/": page("Acme Ship"),
    }
    found = finder(results, site).find(task(rejected=["track.acmeship.example"]))
    assert found.url == "https://www.acmeship-parcels.example/"


def test_redirects_are_followed_only_over_https_within_the_domain() -> None:
    results = [
        {"url": "https://acmeship.example/", "title": "Acme Ship"},
        {"url": "https://acmeship-go.example/", "title": "Acme Ship"},
        {"url": "https://www.acmeship.co.in/", "title": "Acme Ship"},
    ]
    site = {
        # Away to another owner: not taken.
        "https://acmeship.example/": httpx.Response(302, headers={"location": "https://evil.example/"}),
        # Down to plain http: not taken.
        "https://acmeship-go.example/": httpx.Response(
            301, headers={"location": "http://acmeship-go.example/"}
        ),
        # Within its own domain: followed.
        "https://www.acmeship.co.in/": httpx.Response(
            302, headers={"location": "https://track.acmeship.co.in/x"}
        ),
        "https://track.acmeship.co.in/x": page("Acme Ship"),
    }
    found = finder(results, site).find(task())
    assert found.url == "https://track.acmeship.co.in/x"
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
        Finder(KEY, SEARCH, transport=transport, pause_s=0).find(task())
    assert KEY not in str(raised.value)


def test_a_search_address_inside_this_machine_is_refused_by_the_fence() -> None:
    with pytest.raises(DiscoveryFailed, match="not usable"):
        Finder(KEY, "https://127.0.0.1:8081/internal/v1/repairs/claim", pause_s=0).find(task())
    with pytest.raises(DiscoveryFailed, match="not usable"):
        Finder(KEY, "https://localhost/search", pause_s=0).find(task())


def test_domains_and_name_words() -> None:
    assert registrable("track.acme.com") == "acme.com"
    assert registrable("www.acme.co.in") == "acme.co.in"
    assert registrable("acme.in") == "acme.in"
    assert name_words("Blue Dart Express Pvt. Ltd.") == ["blue", "dart"]
    assert name_words("Express") == ["express"]
    assert name_words("Délhivery") == ["delhivery"]


# ----------------------------------------------------------------------------- reporting


def engine_with(answer: httpx.Response, seen: list[httpx.Request]) -> EngineClient:
    def handle(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return answer

    return EngineClient("http://engine.test", "repair-token", transport=httpx.MockTransport(handle))


def test_the_found_site_is_reported_with_the_claim() -> None:
    seen: list[httpx.Request] = []
    assert engine_with(httpx.Response(204), seen).discovered(task(), "https://a.example/", {"x": 1}) is None
    assert seen[0].url.path == "/internal/v1/repairs/t1/found"
    assert seen[0].headers["X-Claim-Token"] == "claim-1"
    assert json.loads(seen[0].content) == {"url": "https://a.example/", "evidence": {"x": 1}}
    refused = httpx.Response(422, json={"error": {"message": "url: a host an admin rejected"}})
    reason = engine_with(refused, []).discovered(task(), "https://a.example/", {})
    assert reason == "the Engine refused the site found: url: a host an admin rejected"
    assert engine_with(httpx.Response(404), []).discovered(task(), "https://a.example/", {}) is None


class FakeEngine:
    def __init__(self, refuse: str | None = None) -> None:
        self.refuse = refuse
        self.calls: list[tuple[str, Any]] = []

    def claim(self) -> Task:
        return task()

    def login(self, task: Task) -> None:
        self.calls.append(("login", task.id))

    def discovered(self, task: Task, url: str, evidence: dict[str, Any]) -> str | None:
        self.calls.append(("discovered", url))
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
    assert engine.calls == [
        ("failed", "finding a courier's site needs BRAVE_SEARCH_API_KEY, which is not set")
    ]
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
    with pytest.raises(DiscoveryFailed, match=r"acmeship\.example: unreachable"):
        Finder(KEY, SEARCH, transport=search(results), page_transport=slow, pause_s=0).find(task())
    assert time.monotonic() - started < 5


def test_hostile_markup_is_read_quickly_and_compressed_bodies_are_not_unpacked() -> None:
    results = [{"url": "https://acmeship.example/", "title": "Acme Ship"}]
    hostile = b"<title" * 80_000 + b"<" * 100_000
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

    # Never unpacked: the page counts as unreadable.
    with pytest.raises(DiscoveryFailed, match=r"acmeship\.example: unreachable"):
        Finder(
            KEY, SEARCH, transport=search(results), page_transport=httpx.MockTransport(compressed), pause_s=0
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
        Finder(KEY, SEARCH, transport=gz, pause_s=0).find(task())
    results = [{"url": "https://ax-parcels.example/", "title": "Parcels"}]
    with pytest.raises(DiscoveryFailed, match="no candidate site"):
        finder(results, {"https://ax-parcels.example/": page("Parcels")}).find(task(name="AX"))
