"""DAF Phase 7: the network journal v2 (M14) and the transport step contract (M15), worker side."""

from __future__ import annotations

import asyncio
import importlib.util
import json
import re
import sys
import time
from pathlib import Path
from typing import get_args

import httpx
import pytest

from courier_adapter_sdk.context import JobContext, _not_from_the_page
from courier_adapter_sdk.contracts import new_id
from courier_adapter_sdk.contracts.result import Metrics, TransportAttempt
from courier_adapter_sdk.errors import SchemaDrift
from courier_adapter_sdk.fence import AddressRefused
from courier_adapter_sdk.journal_v2 import JournalV2, shape, template
from courier_adapter_sdk.logging import get_logger
from courier_adapter_sdk.transport import (
    EQUIVALENCES,
    Ambiguous,
    Attempt,
    Plan,
    Step,
    StopCondition,
    _on_rung,
    csv_equal,
    events_equal,
    json_equal,
    run_step,
    running_rung,
    tap_equal,
    text_equal,
)
from courier_adapter_sdk.value_fp import RunKey
from courier_adapter_sdk.worker import code_digest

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
    step, calls = _step(candidate=httpx.ConnectError("x"), rung="direct")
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

    async def transport_plan(
        self, job_id: str, attempt: int, stage: str, step: str, code: str | None = None
    ) -> dict[str, object]:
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
    step, _ = _step(candidate=httpx.ConnectError("x"), rung="direct")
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
    # The two names are not recorded, only that something was sent that has no line of its own.
    assert [f["name"] for f in line["fields"]] == ["q", "body.unread"]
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


# ------------------------------------------------------------------------- DAF Phase 16


def _plan(mode: str, rung: str = "hybrid:inpage", **kw: object) -> Plan:
    return Plan("read", "price", mode=mode, transport=rung, **kw)  # type: ignore[arg-type]


async def test_a_candidate_runs_only_on_the_rung_it_was_written_for() -> None:
    """An approval for the tap, which sends nothing, never sends an in-page request."""
    for mode in ("shadow", "primary"):
        step, calls = _step(candidate="R")
        result, attempt = await run_step(_plan(mode, "hybrid:tap"), step)
        assert (result, calls) == ("R", ["browser"])
        assert attempt.sent is False
        step, calls = _step(candidate="R", rung="hybrid:tap")
        await run_step(_plan(mode, "hybrid:tap"), step)
        assert "candidate" in calls


async def test_a_candidate_that_takes_too_long_is_stopped() -> None:
    stopped: list[str] = []

    async def browser() -> str:
        return "R"

    async def slow() -> str:
        try:
            await asyncio.sleep(30)
        except asyncio.CancelledError:
            stopped.append("yes")
            raise
        return "R"

    step = Step(browser=browser, candidate=slow)
    _, attempt = await run_step(_plan("shadow", budget_ms=20), step)
    assert attempt.outcome == "failed"
    result, attempt = await run_step(
        _plan("primary", budget_ms=20, read_only=True, sequence_neutral=True), step
    )
    assert (result, attempt.mode, attempt.fallback_reason) == ("R", "fallback", "timeout")
    assert attempt.browser_ms is not None
    assert stopped == ["yes", "yes"]
    Metrics.model_validate({"transport": [attempt.wire()]})


async def test_nothing_is_tried_after_the_point_of_no_return() -> None:
    ctx = _ctx(_Planner({"mode": "shadow", "transport": "hybrid:inpage"}))
    step, calls = _step(candidate="R")
    await ctx.step("read", "price", step)
    assert calls == ["browser", "candidate"]
    ctx.point_of_no_return()
    await ctx.step("read", "price", step)
    assert calls == ["browser", "candidate", "browser"]


async def test_a_declared_constant_is_explained_and_hides_no_path() -> None:
    ctx = _ctx()
    seen: list[None] = []

    async def browser() -> str:
        ctx._journal_v2.request("GET", "https://shop.test/search/list?lang=en&view=search&sid=77aa")
        seen.append(None)
        return "R"

    await ctx.step("read", "price", Step(browser=browser, constants={"lang": "en", "view": "search"}))
    telemetry = ctx._telemetry()
    Metrics.model_validate(telemetry)
    fixed = {fp for name, fp in telemetry["run_params"].items() if name.startswith("config.")}
    (line,) = telemetry["journal"]
    assert line["path_template"] == "/search/list"
    by_name = {f["name"]: f["fp"] for f in line["fields"]}
    assert {by_name["lang"], by_name["view"]} == fixed
    assert by_name["sid"] not in fixed


def test_the_parameters_of_a_result_stay_within_the_contract() -> None:
    journal = JournalV2()
    for n in range(10):
        journal.param(f"input_{chr(97 + n)}", f"value{n}")
    for n in range(30):
        journal.constant(f"fixed_{chr(97 + n % 26)}{'x' * (n // 26)}", f"c{n}")
    Metrics.model_validate({"run_params": journal.run_params()})
    assert len(journal.run_params()) == 20


def test_an_answer_read_late_explains_what_follows() -> None:
    journal = JournalV2()
    form = journal.request("GET", "https://shop.test/form")
    journal.response(form, 200, content_type="text/html")
    journal.request("GET", "https://shop.test/list?k=abc77")
    assert form is not None
    journal.response_body(form, "text/html; charset=utf-8", b'<input type="hidden" name="k" value="abc77">')
    _, answer, later = journal.lines()
    assert answer["fields"][0]["fp"] == later["fields"][0]["fp"]
    assert answer["seq"] < later["seq"]
    journal.response_body(form, "application/json", b"{broken")  # never fails a run


def test_json_and_csv_are_compared_by_what_they_say() -> None:
    a = {"rows": [{"price": 1, "at": "10:00"}], "at": "x"}
    b = {"at": "y", "rows": [{"at": "10:05", "price": 1}]}
    assert json_equal("at")(a, b)
    assert not json_equal()(a, b)
    assert not json_equal("at")(a, {"rows": [{"price": 2}]})
    assert csv_equal(b'\xef\xbb\xbfa,b\r\n"1",2\r\n\r\n', "a,b\n1,2\n")
    assert not csv_equal("a,b\n1,2\n", "a,b\n1,3\n")


async def test_a_candidate_cannot_do_what_another_rung_would() -> None:
    """An approval for reading in the page sends nothing of the worker's own."""
    ctx = _ctx()

    async def ask() -> None:
        async with httpx.AsyncClient(transport=httpx.MockTransport(lambda _: httpx.Response(200))) as client:
            client.event_hooks = {"request": [_not_from_the_page]}
            await client.get("https://shop.test/")

    await ask()
    for rung, allowed in (("hybrid:tap", False), ("hybrid:inpage", False), ("direct", True)):
        with _on_rung(rung):
            if allowed:
                await ask()
            else:
                with pytest.raises(AddressRefused):
                    await ask()
            with pytest.raises(SchemaDrift):
                ctx.point_of_no_return()
    assert _not_from_the_page in ctx.http().event_hooks["request"]
    await ctx._close(1)


async def test_no_probe_after_what_cannot_be_taken_back_or_without_the_time() -> None:
    tried: list[str] = []

    async def candidate() -> str:
        tried.append("x")
        return "x"

    async def browser() -> str:
        return "x"

    step = Step(browser=browser, candidate=candidate)
    for said in ({"past_return": lambda: True}, {"time_left": lambda: 7.0}):
        result, attempt = await run_step(_plan("shadow", budget_ms=3000), step, **said)
        assert (result, attempt.outcome, attempt.sent, attempt.precheck_ok) == ("x", "skipped", False, True)
    assert tried == []
    await run_step(_plan("shadow", budget_ms=3000), step, time_left=lambda: 9.0)
    assert tried == ["x"]


async def test_a_candidate_that_failed_is_told_of_even_when_the_browser_fails_too() -> None:
    async def fails() -> str:
        raise ValueError("the site is down")

    told: list[Attempt] = []
    with pytest.raises(ValueError, match="site is down"):
        await run_step(
            _plan("primary", sequence_neutral=True), Step(browser=fails, candidate=fails), lost=told.append
        )
    assert [(a.mode, a.outcome) for a in told] == [("fallback", "failed")]


def test_the_attempt_that_matters_is_not_pushed_out() -> None:
    ctx = _ctx()
    bad = Attempt("do_list", "read", "hybrid:inpage", "shadow", outcome="mismatch", sent=True)
    ctx._note_attempt(bad)
    for n in range(9):
        ctx._note_attempt(Attempt("do_list", f"s{n}", "browser", "browser", outcome="ok"))
    assert len(ctx._transport_attempts) == 5
    assert ctx._transport_attempts[0]["outcome"] == "mismatch"


def test_whatever_a_request_sends_is_seen_or_said_to_be_unread() -> None:
    def names(kind: str, body: bytes) -> list[str]:
        journal = JournalV2(own_hosts=("shop.test",))
        journal.request("POST", "https://shop.test/a", content_type=kind, body=body)
        return [f["name"] for f in journal.lines()[0]["fields"]]

    json_kind = "application/json"
    nested = b'{"a": {"token": "x1"}, "list": [1, {"b": true}], "none": null, "empty": {}}'
    assert names(json_kind, nested) == ["a.token", "list[]", "list[].b", "none", "empty"]
    assert names(json_kind, b'{"a": 1}') == ["a"]
    for kind, body in (
        (json_kind, b"not json"),
        (json_kind, b'{"a b": 1}'),
        (json_kind, b'{"a":{"a":{"a":{"a":{"a":{"a":1}}}}}}'),
        (json_kind, b"[" * 100_000),
        ("multipart/form-data; boundary=x", b"--x"),
        ("text/plain", b"abc"),
        ("application/x-www-form-urlencoded", "&".join(f"f{n}=1" for n in range(70)).encode()),
    ):
        assert names(kind, body)[-1] == "body.unread", (kind, body[:20])


def test_a_hostile_page_cannot_hold_the_worker() -> None:
    journal = JournalV2(own_hosts=("shop.test",))
    rid = journal.request("GET", "https://shop.test/a")
    started = time.monotonic()
    journal.response(rid, 200, content_type="text/html", body=b"<input " * 140_000)
    assert time.monotonic() - started < 2
    rid = journal.request("GET", "https://shop.test/a")
    journal.response(rid, 200, content_type="text/html", body=b"<input type=hidden name=k value=v>")
    assert journal.lines()[-1]["fields"][0]["name"] == "k"


def test_changed_files_are_another_adapter(tmp_path: Path) -> None:
    def digest(text: str) -> str | None:
        (tmp_path / "adapter.py").write_text(text)
        spec = importlib.util.spec_from_file_location("changing_adapter", tmp_path / "adapter.py")
        assert spec is not None
        assert spec.loader is not None
        module = importlib.util.module_from_spec(spec)
        sys.modules["changing_adapter"] = module
        spec.loader.exec_module(module)
        return code_digest(module.A)

    first = digest("class A:\n    version = '1.0.0'\n")
    assert first == digest("class A:\n    version = '1.0.0'\n")
    assert first != digest("class A:\n    version = '1.0.0'\n    other = 1\n")
    assert first is not None
    assert re.fullmatch("[0-9a-f]{16}", first)


async def test_the_question_about_the_session_stays_on_the_rung() -> None:
    seen: list[str | None] = []

    async def alive() -> bool:
        seen.append(running_rung())
        return True

    step, _ = _step(candidate="R")
    step.session_alive = alive
    _, attempt = await run_step(_plan("shadow"), step)
    assert (seen, attempt.session_after, attempt.stop) == (["hybrid:inpage"], "alive", None)


async def test_a_run_whose_time_is_up_still_reports_what_its_candidate_did() -> None:
    async def hangs() -> str:
        await asyncio.sleep(30)
        return "x"

    async def fails() -> str:
        raise ValueError("no")

    for candidate in (hangs, fails):  # the time is up in the candidate, or in the browser after it
        told: list[Attempt] = []
        plan = _plan("primary", sequence_neutral=True, budget_ms=20_000)
        running = run_step(plan, Step(browser=hangs, candidate=candidate), lost=told.append)
        with pytest.raises(TimeoutError):
            await asyncio.wait_for(running, 0.05)
        assert [a.outcome for a in told] == ["failed"]


async def test_an_unknown_word_for_equivalence_does_not_cost_the_report() -> None:
    step, _ = _step(candidate="other", equivalence="html")
    _, attempt = await run_step(_plan("shadow"), step)
    assert (attempt.outcome, attempt.equivalence) == ("mismatch", None)
    TransportAttempt.model_validate(attempt.wire())
    assert set(EQUIVALENCES) == set(
        get_args(get_args(TransportAttempt.model_fields["equivalence"].annotation)[0])
    )


def test_an_empty_json_body_sends_nothing_to_explain() -> None:
    for body in (b"{}", b"[]"):
        journal = JournalV2(own_hosts=("shop.test",))
        journal.request("POST", "https://shop.test/a", content_type="application/json", body=body)
        assert journal.lines()[0]["fields"] == []
