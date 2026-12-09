"""2026-12-09, the owner's live test: the laptop's internet dropped while SkyKing's site was
searched for, the failed search counted as a try, slow sites were called unreachable, the
keyless search's bot check was given as a reason, and the first result reached the user only
after the whole build although the agent held the scans at minute three.

No test here reaches the network: every host is a stand-in."""

from __future__ import annotations

import json
import time
from pathlib import Path
from typing import Any

import httpx
import pytest

import ai_repair.__main__ as main
import ai_repair.discover as discover
from ai_repair import early, outage
from ai_repair.agent import Net, Toolbox, parse_action
from ai_repair.config import Settings
from ai_repair.discover import DiscoveryFailed, Finder, NetworkUnreachable
from ai_repair.engine import EngineClient, Task
from ai_repair.service import Repairer, TaskFailed

from .test_agent import SKYKING_ANSWER, Folder, act
from .test_discover import KEYLESS, WIKI, page, pages, task

SEARCH = "https://search.test.example/search"
#: The scans of the stand-in SkyKing answer, typed for the cases below.
SCANS: list[dict[str, str]] = json.loads(json.dumps(SKYKING_ANSWER["scans"]))


@pytest.fixture(autouse=True)
def no_dns(monkeypatch: pytest.MonkeyPatch) -> None:
    """No real name lookups: every request goes to a stand-in."""

    def unknown(host: str, *_: object) -> list[str]:
        raise OSError(f"{host}: no name lookups in these tests")

    monkeypatch.setattr("ai_repair.agent.net._addresses", unknown)


def cut(request: httpx.Request) -> httpx.Response:
    raise httpx.ConnectError("network is unreachable", request=request)


class Recorder:
    """The Engine, recording what the service reports."""

    def __init__(self, early_taken: bool = True) -> None:
        self.failed: list[tuple[str, dict[str, Any]]] = []
        self.results: list[tuple[str, dict[str, Any], bool]] = []
        self.early_taken = early_taken

    def failed_(self, task: Task, reason: str, **flags: Any) -> None:
        self.failed.append((reason, flags))

    def first_result(self, task: Task, number: str, result: dict[str, Any], *, early: bool = False) -> bool:
        self.results.append((number, result, early))
        return self.early_taken


# ----------------------------------------------------------------------------- the outage


def test_a_search_while_every_host_is_unreachable_is_reported_as_no_internet() -> None:
    offline = httpx.MockTransport(cut)
    finder = Finder(
        "", SEARCH, wikidata_url=WIKI, keyless_url=KEYLESS, transport=offline,
        page_transport=offline, pause_s=0,
    )  # fmt: skip
    with pytest.raises(NetworkUnreachable, match="could not reach the internet") as raised:
        finder.find(task(name="Sky King"))
    # Each source's failure is said once.
    assert str(raised.value).count("the keyless search could not be reached") == 1

    reported = Recorder()
    engine: Any = type("E", (), {"failed": lambda self, t, r, **f: reported.failed_(t, r, **f)})()
    main.discover_once(engine, task(name="Sky King"), finder)
    assert reported.failed[0][1] == {"network_unreachable": True}


def test_sites_that_do_not_answer_while_the_reference_hosts_do_are_an_ordinary_failed_search() -> None:
    def only_wikidata(request: httpx.Request) -> httpx.Response:
        if request.url.host == "wikidata.test.example":
            return httpx.Response(200, json={"search": []})
        raise httpx.ConnectError("refused", request=request)

    finder = Finder(
        "", SEARCH, wikidata_url=WIKI, transport=httpx.MockTransport(only_wikidata),
        page_transport=httpx.MockTransport(cut), pause_s=0,
    )  # fmt: skip
    with pytest.raises(DiscoveryFailed) as failed:
        finder.find(task(name="Sky King"))
    assert not isinstance(failed.value, NetworkUnreachable)


def test_the_reference_check_tells_an_answer_from_no_answer() -> None:
    urls = outage.reference_urls("https://www.wikidata.org/w/api.php", "https://api.github.com")
    assert urls == ["https://www.wikidata.org/", "https://api.github.com/"]
    assert outage.internet_down(urls, transport=httpx.MockTransport(cut))
    # Any HTTP answer, an error page too, is the internet working.
    assert not outage.internet_down(urls, transport=httpx.MockTransport(lambda r: httpx.Response(503)))
    # Hosts the fence refuses cannot tell: never "down".
    assert not outage.internet_down(["https://127.0.0.1/"], transport=httpx.MockTransport(cut))


def test_the_reference_check_keeps_within_the_time_it_is_given() -> None:
    waits: list[tuple[str, float]] = []

    def slow(request: httpx.Request) -> httpx.Response:
        waits.append((request.url.host, request.extensions["timeout"]["read"]))
        time.sleep(0.3)
        raise httpx.ReadTimeout("no answer", request=request)

    urls = ["https://www.wikidata.org/", "https://api.github.com/"]
    assert outage.answers(urls, transport=httpx.MockTransport(slow), budget_s=4.0) is False
    assert [host for host, _ in waits] == ["www.wikidata.org", "api.github.com"]
    assert all(wait <= 4.0 for _, wait in waits)
    # Nothing left after the first host: the second is not asked.
    waits.clear()
    assert outage.answers(urls, transport=httpx.MockTransport(slow), budget_s=0.0) is False
    assert [host for host, _ in waits] == ["www.wikidata.org"]
    # The search keeps a twelfth of the task's bound (30 s of 6 minutes) for the check.
    finder = Finder("", SEARCH, wikidata_url=WIKI, transport=httpx.MockTransport(cut), pause_s=0)
    assert finder._task_end - finder._deadline == pytest.approx(discover.TASK_DEADLINE_S / 12)


def test_a_timeout_repair_while_the_reference_hosts_are_down_is_no_internet_not_an_unreachable_courier(
    settings: Settings,
) -> None:
    from .test_service import ScriptedModel, timeout_task

    reaching = settings.model_copy(update={"ai_repair_trial_base_url": "https://courier.example.com"})
    repairer = Repairer(reaching, ScriptedModel([]), sandbox=None)  # type: ignore[arg-type]
    repairer.probe_transport = httpx.MockTransport(cut)
    repairer.references = ["https://www.wikidata.org/"]
    repairer.reference_transport = httpx.MockTransport(cut)
    with pytest.raises(TaskFailed) as failed:
        repairer.process(timeout_task())
    assert failed.value.network_unreachable
    assert not failed.value.courier_unreachable


def test_a_failed_build_while_offline_uses_no_try_and_one_with_the_internet_up_counts() -> None:
    build = Task("b1", "new_provider", "skyking", None, 1, {"hosts": ["skyking.example"]}, claim_token="c")

    class Failing:
        pushed_task = None
        metered = None

        def __init__(self) -> None:
            self.courier_hosts: list[str] = []
            self.references = ["https://www.wikidata.org/"]
            self.probe_transport: httpx.BaseTransport | None = httpx.MockTransport(cut)
            self.reference_transport: httpx.BaseTransport | None = httpx.MockTransport(cut)

        def process(self, task: Task, **_: Any) -> None:
            self.courier_hosts = ["skyking.example"]
            raise TaskFailed("the agent gave up: the site did not answer")

    reported = Recorder()

    class Engine:
        def claim(self) -> Task:
            return build

        def login(self, task: Task) -> None:
            return None

        def link(self, task: Task) -> None:
            return None

        def failed(self, task: Task, reason: str, **flags: Any) -> None:
            reported.failed_(task, reason, **flags)

    failing: Any = Failing()
    assert main.run_once(Engine(), failing, None, offline=Repairer.offline)  # type: ignore[arg-type]
    assert reported.failed[-1][1] == {"network_unreachable": True}
    failing.reference_transport = httpx.MockTransport(lambda r: httpx.Response(200))
    main.run_once(Engine(), failing, None, offline=Repairer.offline)  # type: ignore[arg-type]
    assert "network_unreachable" not in reported.failed[-1][1]


def test_the_engine_client_sends_the_no_internet_flag_and_an_early_result_without_shipment_details() -> None:
    sent: list[dict[str, Any]] = []

    def answer(request: httpx.Request) -> httpx.Response:
        sent.append(json.loads(request.content))
        return httpx.Response(204)

    client = EngineClient(
        "http://engine.test", "token-0123456789-0123456789", transport=httpx.MockTransport(answer)
    )
    the_task = Task("t1", "new_provider", "skyking", None, 1, {}, claim_token="c1")
    client.failed(the_task, "offline", network_unreachable=True)
    assert sent[0]["network_unreachable"] is True
    client.failed(the_task, "plain")
    assert "network_unreachable" not in sent[1]
    assert client.first_result(
        the_task, "SK123456", {"events": [{"raw_status": "x"}], "shipment": {}}, early=True
    )
    assert sent[2]["early"] is True
    assert "shipment" not in sent[2]


# ----------------------------------------------------------------------------- slow sites


def test_a_slow_site_that_answers_gets_its_own_time_and_slower_ones_are_said_to_be_slow(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The live site answered in 10.6 s and was called unreachable: here, scaled down, a
    candidate answering after most of its request's time is still found after two that never
    answer, and those are "too slow", never "unreachable"."""
    monkeypatch.setattr(discover, "TIMEOUT_S", 1.0)
    monkeypatch.setattr(discover, "TASK_DEADLINE_S", 12.0)

    def sites(request: httpx.Request) -> httpx.Response:
        if request.url.host in ("skyking-a.example", "skyking-b.example"):
            time.sleep(1.0)
            raise httpx.ReadTimeout("no answer", request=request)
        if request.url.host == "skyking.example":
            time.sleep(0.8)
            return page("Sky King", "Sky King")
        raise httpx.ConnectError("no such site", request=request)

    results = [
        {"url": "https://skyking-a.example/", "title": "Sky King"},
        {"url": "https://skyking-b.example/", "title": "Sky King"},
        {"url": "https://skyking.example/", "title": "Sky King"},
    ]

    def api(request: httpx.Request) -> httpx.Response:
        if request.url.host == "wikidata.test.example":
            return httpx.Response(200, json={"search": []})
        return httpx.Response(200, json={"results": results})

    found = Finder(
        "tvly-key-0123456789", SEARCH, wikidata_url=WIKI, transport=httpx.MockTransport(api),
        page_transport=httpx.MockTransport(sites), pause_s=0,
    ).find(task(name="Sky King"))  # fmt: skip
    assert found.url == "https://skyking.example/"
    tried = {t["host"]: t["outcome"] for t in found.evidence["tried"]}
    assert tried.get("skyking-a.example", "").startswith("too slow"), tried
    assert "unreachable" not in tried.values()


# ----------------------------------------------------------------------------- the keyless search


def test_the_keyless_searchs_bot_check_is_skipped_quietly_and_never_a_reason() -> None:
    def answer(request: httpx.Request) -> httpx.Response:
        if request.url.host == "wikidata.test.example":
            return httpx.Response(200, json={"search": []})
        return httpx.Response(202, html="<html><body>Please wait</body></html>")

    with pytest.raises(DiscoveryFailed) as failed:
        Finder(
            "", SEARCH, wikidata_url=WIKI, keyless_url=KEYLESS, transport=httpx.MockTransport(answer),
            page_transport=pages({}), pause_s=0,
        ).find(task(name="Sky King"))  # fmt: skip
    assert "keyless" not in str(failed.value)
    assert "202" not in str(failed.value)
    # No search ran: its results are not said to have been looked at.
    assert "no search result was a possible courier site" not in str(failed.value)
    assert "no web search could be used" in str(failed.value)
    # With a site found by guessing, nothing of the bot check is in the evidence either.
    site = {"https://skyking.in/": page("Sky King - track your parcel", "Sky King")}
    found = Finder(
        "", SEARCH, wikidata_url=WIKI, keyless_url=KEYLESS, transport=httpx.MockTransport(answer),
        page_transport=pages(site), pause_s=0,
    ).find(task(name="Sky King"))  # fmt: skip
    assert found.url == "https://skyking.in/"
    assert all("keyless" not in str(t["host"]) for t in found.evidence["tried"])


def test_a_keyless_page_without_a_single_link_is_a_bot_check_too() -> None:
    def answer(request: httpx.Request) -> httpx.Response:
        if request.url.host == "wikidata.test.example":
            return httpx.Response(200, json={"search": []})
        return httpx.Response(200, html="<html><body>anomaly detected</body></html>")

    with pytest.raises(DiscoveryFailed) as failed:
        Finder(
            "", SEARCH, wikidata_url=WIKI, keyless_url=KEYLESS, transport=httpx.MockTransport(answer),
            page_transport=pages({}), pause_s=0,
        ).find(task(name="Sky King"))  # fmt: skip
    assert "no results at all" not in str(failed.value)
    assert "keyless" not in str(failed.value)


# ----------------------------------------------------------------------------- the early result


def test_the_scans_of_a_json_answer_are_read_oldest_first_in_the_courier_s_local_time() -> None:
    events = early.events_from_answer(json.dumps(SKYKING_ANSWER), "application/json", "990012345")
    assert events == [
        {"raw_status": status, "location": {"raw": place}, "occurred_at": at, "time_precision": "exact"}
        for status, place, at in (
            ("Booked", "DELHI", "2026-12-05T10:12:00+05:30"),
            ("In Transit", "AMBALA", "2026-12-06T08:40:00+05:30"),
            ("Out For Delivery", "AMBALA", "2026-12-07T09:05:00+05:30"),
        )
    ]


@pytest.mark.parametrize(
    ("body", "kind"),
    [
        # Not the requester's number.
        (json.dumps({**SKYKING_ANSWER, "cnote": "999000111222"}), "application/json"),
        # HTML is never read.
        ("<table><tr><td>05/12/2026 10:12</td><td>Booked</td></tr></table>", "text/html"),
        # An item without a time.
        (json.dumps({"cnote": "990012345", "scans": [{"status": "Booked"}, *SCANS]}), ""),
        # Two lists that disagree.
        (
            json.dumps(
                {
                    "cnote": "990012345",
                    "a": SCANS,
                    "b": [{**scan, "status": "Other"} for scan in SCANS],
                }
            ),
            "",
        ),
        # Control characters only: no text left.
        (json.dumps({"cnote": "990012345", "scans": [{"date": "05/12/2026", "status": "\x1b\x07"}]}), ""),
        # Not JSON at all, or too long.
        ("{not json 990012345", "application/json"),
        (json.dumps({"cnote": "990012345", "pad": "x" * 700_000}), "application/json"),
    ],
)
def test_an_answer_that_cannot_be_read_for_sure_gives_no_early_result(body: str, kind: str) -> None:
    assert early.events_from_answer(body, kind, "990012345") is None


def test_dates_without_a_time_and_epoch_times_are_read_and_a_future_one_is_not() -> None:
    answer = {"awb": "SK123456", "history": [
        {"scan_date": "2026-12-05", "activity": "Booked", "remarks": "at counter"},
        {"timestamp": 1765000000000, "activity": "Shipped"},
    ]}  # fmt: skip
    events = early.events_from_answer(json.dumps(answer), "application/json", "SK123456")
    assert events is not None
    assert events[0]["time_precision"] in ("date", "exact")
    dated = [e for e in events if e["time_precision"] == "date"]
    assert dated == [{"raw_status": "Booked", "raw_description": "at counter",
                      "occurred_at": "2026-12-05T00:00:00+05:30", "time_precision": "date"}]  # fmt: skip
    future = {"awb": "SK123456", "history": [{"date": "01/01/2099 10:00", "status": "Booked"}]}
    assert early.events_from_answer(json.dumps(future), "application/json", "SK123456") is None


@pytest.mark.parametrize(
    "items",
    [
        # Two parcels, the requester's first: the second's status is not the requester's.
        [
            {"awb": "990012345", "status": "Delivered", "bookingDate": "2026-12-01 10:00"},
            {"awb": "770099999", "status": "In transit", "bookingDate": "2026-12-02 11:00"},
        ],
        # The same with a number written under a plain "number" key, and as a whole number.
        [
            {"number": 990012345, "status": "Delivered", "date": "2026-12-01 10:00"},
            {"number": 770099999, "status": "In transit", "date": "2026-12-02 11:00"},
        ],
        # Only one item carries the requester's number: the others are something else.
        [
            {"ref": "990012345", "status": "Delivered", "date": "2026-12-01 10:00"},
            {"status": "In transit", "date": "2026-12-02 11:00"},
        ],
    ],
)
def test_a_list_of_several_parcels_is_never_read_as_one_parcels_scans(items: list[dict[str, Any]]) -> None:
    answer = json.dumps({"results": items})
    assert early.events_from_answer(answer, "application/json", "990012345") is None


def test_scans_that_each_repeat_the_number_or_carry_a_phone_are_still_read() -> None:
    answer = {"scans": [
        {"awb": "990012345", "status": "Booked", "date": "2026-12-01 10:00", "mobile_no": "9876543210"},
        {"awb": "990012345", "status": "In transit", "date": "2026-12-02 11:00", "scan_id": "55501"},
    ]}  # fmt: skip
    events = early.events_from_answer(json.dumps(answer), "application/json", "990012345")
    assert [e["raw_status"] for e in events or []] == ["Booked", "In transit"]


def test_a_date_of_digits_is_read_day_first_and_a_list_with_a_month_first_date_is_not_read() -> None:
    day_first = {"cnote": "990012345", "scans": [{"date": "12/08/2026 10:00", "status": "Booked"}]}
    events = early.events_from_answer(json.dumps(day_first), "application/json", "990012345")
    assert events is not None
    assert events[0]["occurred_at"] == "2026-08-12T10:00:00+05:30"
    month_first = {"cnote": "990012345", "scans": [
        {"date": "08/12/2026 10:00", "status": "Booked"},
        {"date": "08/13/2026 09:00", "status": "In transit"},
    ]}  # fmt: skip
    assert early.events_from_answer(json.dumps(month_first), "application/json", "990012345") is None


def _skyking(request: httpx.Request) -> httpx.Response:
    if request.url.path == "/api/track":
        return httpx.Response(200, json=SKYKING_ANSWER)
    return httpx.Response(200, text="<html>Track your consignment</html>")


def test_an_answer_of_the_couriers_own_host_reaches_on_data_and_a_strangers_host_never_does(
    tmp_path: Path,
) -> None:
    seen: list[tuple[str, str]] = []
    net = Net({"api.acme.example"}, pause_s=0)
    tools = Toolbox(
        Folder(tmp_path), "acme", net, lambda saved: None, transport=httpx.MockTransport(_skyking),
        ask_method=True, new_courier=True, requester_numbers=["990012345"],
        on_data=lambda number, body, kind: seen.append((number, kind)),
    )  # fmt: skip
    tools.run(parse_action(act("http", method="POST", url="https://api.acme.example/api/track",
                               json={"cnote": "990012345"})))  # fmt: skip
    assert seen == [("990012345", "application/json")]
    # A stranger's host is refused by the fence, and never handed over even if asked directly.
    shown, _ = tools.run(parse_action(act("http", url="https://search.example/?q=990012345")))
    assert "Refused" in shown
    tools._note_early(json.dumps(SKYKING_ANSWER), "https://search.example/r", "application/json")
    assert len(seen) == 1


def test_an_early_result_goes_to_the_engine_once_for_a_new_courier_and_never_for_a_repair(
    settings: Settings,
) -> None:
    from .test_service import ScriptedModel

    recorder = Recorder()
    repairer = Repairer(settings, ScriptedModel([]), sandbox=None, engine=recorder)  # type: ignore[arg-type]
    answer = json.dumps(SKYKING_ANSWER)
    repairer._task = Task("b1", "new_provider", "skyking", None, 1, {}, claim_token="c")
    repairer._early_sent, repairer._first_sent = set(), set()
    repairer._send_early_result("990012345", answer, "application/json")
    repairer._send_early_result("990012345", answer, "application/json")
    assert [(n, e) for n, _, e in recorder.results] == [("990012345", True)]
    assert len(recorder.results[0][1]["events"]) == 3
    # Unreadable: nothing sent, and a later readable answer may still go.
    repairer._send_early_result("111222333", "<html>", "text/html")
    assert len(recorder.results) == 1
    # Never for a repair of a live courier, nor once the trial's own result went.
    repairer._task = Task("r1", "repair", "skyking", "0.1.0", 1, {}, claim_token="c")
    repairer._early_sent = set()
    repairer._send_early_result("990012345", answer, "application/json")
    repairer._task = Task("b2", "new_provider", "skyking", None, 1, {}, claim_token="c")
    repairer._first_sent = {"990012345"}
    repairer._send_early_result("990012345", answer, "application/json")
    assert len(recorder.results) == 1
