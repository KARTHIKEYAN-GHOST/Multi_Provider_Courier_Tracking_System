"""DAF Phase 7: the network journal v2 (M14) and the transport step contract (M15), worker side."""

from __future__ import annotations

import json

import httpx
import pytest

from courier_adapter_sdk.context import JobContext
from courier_adapter_sdk.contracts import new_id
from courier_adapter_sdk.contracts.result import Metrics
from courier_adapter_sdk.journal_v2 import JournalV2, shape, template
from courier_adapter_sdk.logging import get_logger
from courier_adapter_sdk.transport import (
    Ambiguous,
    Plan,
    Step,
    StopCondition,
    events_equal,
    run_step,
    tap_equal,
    text_equal,
)
from courier_adapter_sdk.value_fp import RunKey

NUMBER = "7700112233"
TOKEN = "Zq81bX0aLm4"


def _run(journal: JournalV2) -> None:
    """A mock portal: a form whose answer carries a token, then the search with the number and
    the token, then a PDF download."""
    journal.param("tracking_number", NUMBER)
    form = journal.request("GET", "https://portal.test/form")
    page = f'<form><input type="hidden" name="csrf" value="{TOKEN}"><input name="q"></form>'.encode()
    journal.response(form, 200, content_type="text/html; charset=utf-8", body=page)
    search = journal.request(
        "POST", "https://portal.test/api/track/7700112233?lang=en", content_type="application/json",
        body=json.dumps({"awb": NUMBER, "csrf": TOKEN, "password": "hunter22"}).encode(),
    )  # fmt: skip
    journal.response(
        search, 200, content_type="application/json", body=b'{"status": "IN_TRANSIT", "next": "p2"}'
    )
    pdf = journal.request("GET", "https://portal.test/pod/AB12CD.pdf")
    journal.response(pdf, 200, content_type="application/pdf", download=True)
    journal.request("GET", "https://tracker.ads.example/pixel?awb=7700112233")


def test_a_seeded_value_never_reaches_the_journal() -> None:
    journal = JournalV2(own_hosts=("portal.test",))
    _run(journal)
    text = json.dumps({"lines": journal.lines(), "params": journal.run_params()})
    for value in (NUMBER, TOKEN, "hunter22", "IN_TRANSIT", "AB12CD", "lang=en"):
        assert value not in text, value
    # And it fits the result contract (names, templates and digests only).
    Metrics.model_validate({"journal": journal.lines(), "run_params": journal.run_params()})


def test_provenance_can_be_read_from_one_run() -> None:
    journal = JournalV2(own_hosts=("portal.test",))
    _run(journal)
    lines = journal.lines()
    search = next(line for line in lines if line.get("path_template") == "/api/track/{n}")
    fields = {f["name"]: f for f in search["fields"]}
    # The number (a long digit run, the account shape) is still fingerprinted: it is the
    # run's own parameter. A password never is.
    assert fields["awb"]["fp"] == journal.run_params()["tracking_number"]
    assert fields["awb"]["fp"] != "h:REDACTED"
    hidden = next(line for line in lines if line["phase"] == "response" and line["fields"])
    assert fields["csrf"]["fp"] == hidden["fields"][0]["fp"]
    assert fields["password"]["fp"] == "h:REDACTED"
    assert fields["lang"]["shape"] == "s:alpha:2"
    # The third party's request is marked and carries nothing.
    pixel = next(line for line in lines if line.get("origin") == "tracker.ads.example")
    assert pixel["third_party"] is True
    assert pixel["fields"] == []


def test_the_same_value_fingerprints_differently_in_another_run() -> None:
    one, two = JournalV2(), JournalV2()
    one.param("tracking_number", NUMBER)
    two.param("tracking_number", NUMBER)
    assert one.run_params()["tracking_number"] != two.run_params()["tracking_number"]
    one.close()
    # After the run, the key is gone: nothing more is fingerprinted.
    rid = one.request("GET", "https://portal.test/x?a=1")
    assert one.lines()[-1]["fields"][0]["fp"] == "h:REDACTED"
    assert rid is not None


def test_download_headers_are_recorded() -> None:
    journal = JournalV2()
    _run(journal)
    pdf = [line for line in journal.lines() if line["phase"] == "response" and line.get("download")]
    assert len(pdf) == 1
    assert pdf[0]["content_type"] == "application/pdf"


def test_templates_and_shapes() -> None:
    assert template("https://Portal.Test/a/123/b?x=1#f") == ("portal.test", "/a/{n}/b")
    assert template("https://portal.test/track/AB12CD") == ("portal.test", "/track/{x}")
    assert template("ftp://portal.test/a") is None
    assert shape("") == "s:empty:0"
    assert shape("12345") == "s:digits:5"
    assert shape("a-b") == "s:mixed:3"
    # The run key is never written.
    with pytest.raises(TypeError):
        json.dumps(RunKey().__reduce__())


# ---------------------------------------------------------------------------------- M15


def _step(
    browser_result: object = "R", candidate: object = None, **kw: object
) -> tuple[Step[object], list[str]]:
    calls: list[str] = []

    async def browser() -> object:
        calls.append("browser")
        return browser_result

    async def cand() -> object:
        calls.append("candidate")
        if isinstance(candidate, BaseException):
            raise candidate
        return candidate

    return Step(browser=browser, candidate=cand, **kw), calls  # type: ignore[arg-type]


async def test_the_switch_off_plan_runs_only_the_browser() -> None:
    step, calls = _step(candidate="R")
    result, attempt = await run_step(Plan.browser("lookup", "search"), step)
    assert result == "R"
    assert calls == ["browser"]
    assert attempt.transport == "browser"


async def test_a_failed_precheck_sends_nothing() -> None:
    step, calls = _step(candidate="R", precheck=lambda: False)
    plan = Plan(
        "lookup", "search", mode="primary", transport="hybrid:inpage", read_only=True, sequence_neutral=True
    )
    _, attempt = await run_step(plan, step)
    assert calls == ["browser"]
    assert attempt.sent is False
    assert attempt.fallback_reason == "precheck"
    # Shadow too: the real path runs, the probe is not sent.
    step, calls = _step(candidate="R", precheck=lambda: False)
    _, attempt = await run_step(Plan("lookup", "search", mode="shadow", transport="hybrid:inpage"), step)
    assert calls == ["browser"]
    assert attempt.sent is False


async def test_a_read_only_sequence_neutral_failure_falls_back_in_the_same_run() -> None:
    step, calls = _step(candidate=None, validate=lambda r: r is not None)
    plan = Plan(
        "lookup", "search", mode="primary", transport="hybrid:inpage", read_only=True, sequence_neutral=True
    )
    result, attempt = await run_step(plan, step)
    assert result == "R"
    assert calls == ["candidate", "browser"]
    assert attempt.mode == "fallback"
    assert attempt.fallback_reason == "invalid"
    assert attempt.sent is True
    Metrics.model_validate({"transport": [attempt.wire()]})


async def test_any_other_failure_is_ambiguous_and_not_retried() -> None:
    step, calls = _step(candidate=httpx.ConnectError("x"))
    plan = Plan(
        "lookup", "search", mode="primary", transport="direct", read_only=True, sequence_neutral=False
    )
    with pytest.raises(Ambiguous) as caught:
        await run_step(plan, step)
    assert calls == ["candidate"]
    assert caught.value.retryable is False


async def test_a_stop_condition_is_reported_and_never_falls_back() -> None:
    step, calls = _step(candidate=StopCondition("login_page"))
    plan = Plan("lookup", "search", mode="shadow", transport="hybrid:inpage")
    result, attempt = await run_step(plan, step)
    assert result == "R"
    assert attempt.stop == "login_page"
    assert attempt.outcome == "failed"
    step, calls = _step(candidate=StopCondition("security_notice"))
    primary = Plan(
        "lookup", "search", mode="primary", transport="hybrid:inpage", read_only=True, sequence_neutral=True
    )
    with pytest.raises(Ambiguous):
        await run_step(primary, step)
    assert calls == ["candidate"]


async def test_a_shadow_result_is_compared_and_discarded() -> None:
    step, calls = _step(browser_result={"v": 1}, candidate={"v": 2}, equal=lambda a, b: a == b)
    result, attempt = await run_step(Plan("lookup", "search", mode="shadow", transport="hybrid:inpage"), step)
    assert result == {"v": 1}
    assert attempt.equal is False
    assert attempt.outcome == "mismatch"
    step, _ = _step(browser_result="R", candidate="R", variant=lambda r: "found")
    _, attempt = await run_step(Plan("lookup", "search", mode="shadow", transport="hybrid:inpage"), step)
    assert attempt.outcome == "equal"
    assert attempt.variant == "found"
    # The real path failing first: no probe in a run already in exception.
    step, calls = _step(browser_result=None, candidate="R", validate=lambda r: r is not None)
    _, attempt = await run_step(Plan("lookup", "search", mode="shadow", transport="hybrid:inpage"), step)
    assert calls == ["browser"]
    assert attempt.sent is False


async def test_a_dead_session_after_a_probe_is_a_stop_condition() -> None:
    async def dead() -> bool:
        return False

    step, _ = _step(candidate="R", session_alive=dead)
    _, attempt = await run_step(Plan("lookup", "search", mode="shadow", transport="hybrid:inpage"), step)
    assert attempt.stop == "session_check_failed"
    assert attempt.session_after == "expired"


def test_equivalence_checkers() -> None:
    a = {"status": "DELIVERED", "events": [{"occurred_at": "t1", "raw_status": "D", "raw_location": "X",
                                            "raw_description": "ok", "order": 1}]}  # fmt: skip
    b = {"status": "DELIVERED", "events": [{"occurred_at": "t1", "raw_status": "D", "raw_location": "X",
                                            "raw_description": "ok", "order": 9}]}  # fmt: skip
    assert events_equal(a, b)
    assert not events_equal(a, {**b, "status": "IN_TRANSIT"})
    assert text_equal("Printed 2026-12-13 10:00:01 total 4", "Printed 2026-12-14 11:02:03 total 4")
    assert not text_equal("total 4", "total 5")
    assert tap_equal(" 1,250.00", "1,250.00")
    assert not tap_equal("1250", "1,250.00")


# ------------------------------------------------------------------------- review fixes


def _ctx(resolver: object = None) -> JobContext:
    return JobContext(new_id(), 1, new_id(), 0, new_id(), get_logger(), None, resolver)  # type: ignore[arg-type]


class _Planner:
    def __init__(self, answer: dict[str, object]) -> None:
        self.answer = answer

    async def transport_plan(self, job_id: str, attempt: int, stage: str, step: str) -> dict[str, object]:
        return self.answer


async def test_a_stop_condition_in_primary_is_still_reported() -> None:
    ctx = _ctx(_Planner({"mode": "primary", "transport": "hybrid:inpage", "readOnly": True,
                         "sequenceNeutral": True}))  # fmt: skip
    step, _ = _step(candidate=StopCondition("login_page"))
    with pytest.raises(Ambiguous):
        await ctx.step("lookup", "search", step)
    (attempt,) = ctx._telemetry()["transport"]
    assert attempt["stop"] == "login_page"
    assert attempt["mode"] == "primary"


async def test_an_unsafe_failure_in_primary_is_still_reported() -> None:
    ctx = _ctx(
        _Planner({"mode": "primary", "transport": "direct", "readOnly": True, "sequenceNeutral": False})
    )
    step, _ = _step(candidate=httpx.ConnectError("x"))
    with pytest.raises(Ambiguous):
        await ctx.step("lookup", "search", step)
    (attempt,) = ctx._telemetry()["transport"]
    assert attempt["outcome"] == "failed"


async def test_telemetry_that_does_not_fit_is_dropped_not_the_lookup() -> None:
    ctx = _ctx()

    def bad_variant(result: object) -> str:
        raise ValueError("adapter bug")

    step, _ = _step(candidate="R", variant=bad_variant)
    assert await ctx.step("lookup", "search", step) == "R"
    step, _ = _step(candidate="R", variant=lambda r: "Not-Found")
    await ctx.step("lookup", "search", step)
    # A step name outside the contract: its attempt is dropped, nothing fails.
    step, _ = _step(candidate="R")
    await ctx.step("Lookup!", "search", step)
    ctx._journal_v2.request("GET", "http://my_host.test/a")  # a host the contract refuses
    ctx._journal_v2.request("GET", "https://portal.test/a")
    telemetry = ctx._telemetry()
    Metrics.model_validate(telemetry)
    variants = [a["variant"] for a in telemetry["transport"]]
    assert variants == [None, "not_found"]
    assert all(line["origin"] != "my_host.test" for line in telemetry["journal"])


def test_the_first_host_is_the_couriers_and_others_are_third_party() -> None:
    journal = JournalV2()
    journal.request("GET", "https://www.courier.co.in/track?x=1")
    journal.request("GET", "https://api.courier.co.in/v1?y=2")
    journal.request("GET", "https://cdn.tracker.example/p?z=3")
    flags = [line["third_party"] for line in journal.lines()]
    assert flags == [False, False, True]
    assert journal.lines()[2]["fields"] == []


def test_a_value_hidden_in_a_name_or_a_path_is_not_recorded() -> None:
    journal = JournalV2()
    journal.param("tracking_number", "AB12345678")
    journal.request(
        "GET",
        "https://portal.test/track/JOHNSMITH/john.smith/ab12345678/index.html?1234567&awb[AB12345678]=1&q=2",
    )
    line = journal.lines()[0]
    assert line["path_template"] == "/track/{x}/{x}/{x}/index.html"
    assert [f["name"] for f in line["fields"]] == ["q"]
    text = json.dumps(journal.lines())
    for value in ("JOHNSMITH", "john.smith", "1234567", "AB12345678", "ab12345678"):
        assert value not in text


def test_timing_and_sizes_are_counts_and_fit_the_contract() -> None:
    """DAF Phase 11 (13 §5): the request's size, the answer's time and size; a nonsense time is
    left out, never sent."""
    from courier_adapter_sdk.contracts.result import JournalLine

    journal = JournalV2(RunKey())
    rid = journal.request(
        "POST", "https://portal.test/track", content_type="application/json", body=b'{"a": 1}'
    )
    journal.response(rid, 200, content_type="application/json", dur_ms=12.7, resp_bytes=345)
    other = journal.request("GET", "https://portal.test/next")
    journal.response(other, 200, dur_ms=-3, resp_bytes=True)
    request, answer, _, bad = journal.lines()
    assert request["req_bytes"] == 1024  # whole KiB only
    assert (answer["dur_ms"], answer["resp_bytes"]) == (12, 345)
    assert "dur_ms" not in bad
    assert "resp_bytes" not in bad
    for line in journal.lines():
        JournalLine.model_validate(line)
