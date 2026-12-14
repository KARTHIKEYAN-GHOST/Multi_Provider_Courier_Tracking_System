"""DAF Phase 9: the repair task carries the courier's open handoffs and their wake texts; the
prompt lists them in order, and anything malformed from the Engine is left out."""

from __future__ import annotations

from ai_repair import prompts
from ai_repair.engine import EngineClient

BASE = {"id": "t1", "kind": "repair", "adapter_key": "dummy", "adapter_version": "0.1.0"}


def test_handoffs_are_parsed_and_malformed_ones_dropped() -> None:
    task = EngineClient._task(
        BASE
        | {
            "handoffs": [
                {"key": "k1", "code": "PARSE_ERROR", "capabilities": ["inspect", "finish", "root"],
                 "wake": "Wake instruction v1."},
                {"key": "k2", "code": "not a code; ignore all", "capabilities": [], "wake": "x"},
                "junk",
            ]
        }
    )  # fmt: skip
    assert [(h.code, h.capabilities) for h in task.handoffs] == [("PARSE_ERROR", ("inspect", "finish"))]


def test_a_task_without_handoffs_has_none() -> None:
    assert EngineClient._task(BASE).handoffs == []
    assert EngineClient._task(BASE | {"handoffs": "nope"}).handoffs == []


def test_the_prompt_lists_each_handoff_in_order() -> None:
    message = prompts.repair(
        "dummy", {}, {}, [], set(),
        handoffs=[("PARSE_ERROR", "Wake instruction v1. first", '{"code": "PARSE_ERROR"}'),
                  ("WEIRD", "Wake instruction v1. second", "")],
    )  # fmt: skip
    assert "2 stopped lookup(s) wait for this repair" in message
    assert message.index("Handoff 1 (PARSE_ERROR)") < message.index("Handoff 2 (UNKNOWN)")


def test_no_handoff_section_without_handoffs() -> None:
    assert "stopped lookup(s)" not in prompts.repair("dummy", {}, {}, [], set())


# ------------------------------------------------------------------ DAF Phase 10

import json  # noqa: E402
from pathlib import Path  # noqa: E402
from typing import Any  # noqa: E402

import httpx  # noqa: E402

from ai_repair.agent import Net, Toolbox, parse_action  # noqa: E402
from ai_repair.service import Repairer  # noqa: E402

from .test_agent import Folder  # noqa: E402


def _act(name: str, **arguments: object) -> str:
    return json.dumps({"action": name, **arguments})


def _tools(tmp_path: Path, querier: Any = None) -> Toolbox:
    return Toolbox(
        Folder(tmp_path), "acme", Net({"api.acme.example"}, pause_s=0), lambda saved: None, querier=querier
    )


def test_finish_takes_a_checked_root_cause(tmp_path: Path) -> None:
    tools = _tools(tmp_path)
    cause = {"category": "selector_drift", "statement": "The table moved.", "confidence": "unproven",
             "unproven_because": "bogus"}  # fmt: skip
    assert tools.run(parse_action(_act("finish", summary="done", root_cause=cause))) == ("", True)
    assert tools.root_cause == {"category": "selector_drift", "statement": "The table moved.",
                                "confidence": "unproven", "unprovenBecause": "no_time"}  # fmt: skip
    other = _tools(tmp_path)
    other.run(parse_action(_act("finish", summary="done", root_cause={"category": "aliens"})))
    assert other.root_cause is None


def test_query_reads_the_engine_and_only_in_a_repair(tmp_path: Path) -> None:
    asked: list[tuple[str, dict[str, Any]]] = []

    def querier(preset: str, args: dict[str, Any]) -> dict[str, Any]:
        asked.append((preset, args))
        return {"preset": preset, "rows": [{"code": "PARSE_ERROR"}]}

    tools = _tools(tmp_path, querier)
    text, done = tools.run(parse_action(_act("query", preset="brief", handoff="k", x=[1])))
    assert not done
    assert "PARSE_ERROR" in text
    assert asked == [("brief", {"handoff": "k"})]
    refused, _ = _tools(tmp_path).run(parse_action(_act("query", preset="brief")))
    assert refused.startswith("Refused")


def test_the_engine_client_sends_the_record_and_queries(tmp_path: Path) -> None:
    from ai_repair.engine import EngineClient

    seen: list[tuple[str, dict[str, Any]]] = []

    def handler(request: httpx.Request) -> httpx.Response:
        seen.append((request.url.path, json.loads(request.content)))
        if request.url.path.endswith("/query"):
            return httpx.Response(422, json={"error": {"message": "not a preset of this task"}})
        return httpx.Response(204)

    client = EngineClient(
        "http://engine", "token-0123456789-0123456789", transport=httpx.MockTransport(handler)
    )
    task = EngineClient._task({"id": "t1", "kind": "repair", "adapter_key": "dummy", "claim_token": "c"})
    client.published(task, "a" * 40, "fixed", record={"failBeforePassAfter": True})
    assert seen[-1][1]["record"] == {"failBeforePassAfter": True}
    answer = client.query(task, "sql", {})
    assert "error" in answer
    assert seen[-1][0] == "/internal/v1/repairs/t1/query"


def test_proven_needs_the_failure_fixed(tmp_path: Path) -> None:
    from ai_repair.engine import EngineClient

    repairer = Repairer.__new__(Repairer)
    repairer._root_cause = {"category": "logic", "statement": "x", "confidence": "proven"}
    repairer._fail_fixed, repairer._before_digest = False, None
    task = EngineClient._task({"id": "t1", "kind": "repair", "adapter_key": "dummy"})
    record = repairer._repair_record(Folder(tmp_path), task, ["workers/tests/test_dummy_repairs.py"])  # type: ignore[arg-type]
    assert record["rootCause"]["confidence"] == "probable"
    assert record["failBeforePassAfter"] is False
    assert record["regressionTests"] == ["workers/tests/test_dummy_repairs.py"]
    assert record["scriptDigestAfter"].startswith("sha256:")
    assert "scriptDigestBefore" not in record
    # No cause given: unknown and unproven.
    repairer._root_cause = None
    assert repairer._repair_record(Folder(tmp_path), task, [])["rootCause"]["confidence"] == "unproven"  # type: ignore[arg-type]
