"""DAF Phase 4 (M9): a repair's candidate fix finishes the courier's stopped lookups before the
fix ships. What it read for the "failed" numbers goes to the Engine once, with the claim; a
refusal or an unreachable Engine is only logged."""

from __future__ import annotations

import json
from types import SimpleNamespace

import httpx

from ai_repair.engine import EngineClient, Task
from ai_repair.service import Repairer
from ai_repair.trial import Report

READ = {"events": [{"raw_status": "PKG_DELIVERED", "occurred_at": "2026-11-24T09:00:00Z"}], "shipment": None}


def test_the_finished_lookups_reach_the_engine_with_the_claim() -> None:
    seen: list[httpx.Request] = []

    def answer(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return httpx.Response(200, json={"finished": 2})

    engine = EngineClient("http://engine.test", "repair-token", transport=httpx.MockTransport(answer))
    task = Task("t4", "repair", "dummy", "0.1.0", 1, {}, claim_token="c4")
    results = [{"tracking_number": "DUMMY-OK-1", **READ}]
    assert engine.finished_lookups(task, results) == 2
    assert seen[0].url.path == "/internal/v1/repairs/t4/finished-lookups"
    assert seen[0].headers["X-Claim-Token"] == "c4"
    assert json.loads(seen[0].content) == {"results": results}
    for status in (404, 422):
        transport = httpx.MockTransport(lambda r, s=status: httpx.Response(s))
        refusing = EngineClient("http://engine.test", "repair-token", transport=transport)
        assert refusing.finished_lookups(task, results) == 0


class FakeEngine:
    def __init__(self, fail: bool = False) -> None:
        self.sent: list[list[dict[str, object]]] = []
        self.fail = fail

    def finished_lookups(self, task: Task, results: list[dict[str, object]]) -> int:
        self.sent.append(results)
        if self.fail:
            raise httpx.ConnectError("refused")
        return len(results)


def repairer(engine: FakeEngine, kind: str = "repair") -> SimpleNamespace:
    task = Task("t4", kind, "dummy", "0.1.0", 1, {}, claim_token="c4")
    return SimpleNamespace(_engine=engine, _task=task, _finished_sent=set())


def test_each_stopped_lookup_is_finished_once_and_only_by_a_repair() -> None:
    report = Report()
    report.finished_results = {"DUMMY-OK-1": READ, "DUMMY-OK-2": READ}
    engine = FakeEngine()
    state = repairer(engine)
    Repairer._finish_lookups(state, report)  # type: ignore[arg-type]
    Repairer._finish_lookups(state, report)  # type: ignore[arg-type]
    assert len(engine.sent) == 1
    assert {r["tracking_number"] for r in engine.sent[0]} == {"DUMMY-OK-1", "DUMMY-OK-2"}
    # A new courier's build has no stopped lookup to finish.
    other = FakeEngine()
    Repairer._finish_lookups(repairer(other, "new_provider"), report)  # type: ignore[arg-type]
    assert other.sent == []


def test_an_unreachable_engine_is_never_fatal() -> None:
    report = Report()
    report.finished_results = {"DUMMY-OK-1": READ}
    Repairer._finish_lookups(repairer(FakeEngine(fail=True)), report)  # type: ignore[arg-type]
