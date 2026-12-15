"""Telemetry contract tests (DAF v3 chapter 13, milestone M0c).

The registry (telemetry/v1/registry.json) is the one definition of every telemetry event: its
writers, its retention tier and the only fields its data may hold. These tests turn it into a
JSON Schema per event type and hold three things to it: the shared vectors (which the Engine's
Rust check must also agree with, engine/src/telemetry), and every event the Engine actually
produced in its own tests (telemetry/v1/produced/, written by engine/tests/telemetry.rs).
An event with a field the registry does not list fails here: that is "an unregistered field
fails CI".
"""

from __future__ import annotations

import json
import re
from pathlib import Path
from typing import Any

import pytest
from jsonschema import Draft202012Validator

ROOT = Path(__file__).resolve().parent.parent
TELEMETRY = ROOT / "telemetry"
REGISTRY: dict[str, Any] = json.loads((TELEMETRY / "v1" / "registry.json").read_text(encoding="utf-8"))
VECTORS: dict[str, Any] = json.loads((TELEMETRY / "v1" / "vectors.json").read_text(encoding="utf-8"))
PRODUCED = TELEMETRY / "v1" / "produced"
PRICES: dict[str, Any] = json.loads((TELEMETRY / "price-table.json").read_text(encoding="utf-8"))
PATTERNS: dict[str, Any] = REGISTRY["kindPatterns"]
KINDS = {"enum", "integer", "boolean", "timestamp", "uuid", "digest", "ref", "name", "refmap"}


def strict(pattern: str) -> str:
    """The registry's patterns end in `$`; Python's `$` also matches before a final newline,
    which the Rust check (and ECMA-262) do not allow: anchor at the very end instead."""
    assert pattern.endswith("$"), pattern
    return pattern[:-1] + r"\Z"


def missing_schema() -> dict[str, Any]:
    return {
        "type": "object",
        "additionalProperties": False,
        "required": ["missing"],
        "properties": {"missing": {"enum": REGISTRY["missingReasons"]}},
    }


def field_schema(spec: dict[str, Any]) -> dict[str, Any]:
    kind = spec["kind"]
    if kind == "enum":
        values = spec["values"]
        schema: dict[str, Any] = {"enum": REGISTRY[values] if isinstance(values, str) else values}
    elif kind == "integer":
        # A JSON boolean is not an integer here (jsonschema already treats it so).
        schema = {"type": "integer", "minimum": spec.get("min", 0)}
    elif kind == "boolean":
        schema = {"type": "boolean"}
    elif kind in ("timestamp", "uuid", "digest", "name"):
        schema = {"type": "string", "pattern": strict(PATTERNS[kind])}
    elif kind == "ref":
        schema = {"type": "string", "pattern": strict(f"^{re.escape(spec['prefix'])}:{PATTERNS['refValue'][1:]}")}
    elif kind == "refmap":
        schema = {
            "type": "object",
            "maxProperties": PATTERNS["refmapMaxKeys"],
            "propertyNames": {"pattern": strict(PATTERNS["refmapKey"])},
            "additionalProperties": {"type": "string", "pattern": strict(PATTERNS["refmapValue"])},
        }
    else:  # pragma: no cover - the registry test below refuses unknown kinds
        raise AssertionError(kind)
    alternatives = [schema]
    if spec.get("nullable"):
        alternatives.append({"type": "null"})
    if spec.get("missingOk"):
        alternatives.append(missing_schema())
    return alternatives[0] if len(alternatives) == 1 else {"oneOf": alternatives}


def event_schema(event_type: str) -> dict[str, Any]:
    spec = REGISTRY["events"][event_type]
    run, stage = spec["run"], spec.get("stage", False)
    stages = sorted({s for task in REGISTRY["tasks"].values() for s in task["stages"]})
    uuid = {"type": "string", "pattern": strict(PATTERNS["uuid"])}
    null = {"type": "null"}
    data = spec["data"]
    properties = {
        "v": {"const": 1},
        "id": uuid,
        "at": {"type": "string", "pattern": strict(PATTERNS["timestamp"])},
        "monoMs": {"type": "integer", "minimum": 0} if run else null,
        "writer": {"enum": spec["writers"]},
        "seq": {"type": "integer", "minimum": 1},
        "taskId": {"enum": sorted(REGISTRY["tasks"])},
        "runId": uuid if run else null,
        "launchId": uuid if run else null,
        "lifecyclePhase": {"enum": REGISTRY["lifecyclePhases"]},
        "scriptDigest": field_schema({"kind": "digest", "missingOk": True}),
        "taskVersion": field_schema({"kind": "name", "missingOk": True}),
        "envDigest": field_schema({"kind": "digest", "missingOk": True}),
        "type": {"const": event_type},
        "stage": {"enum": stages} if stage else null,
        "step": null,
        "attempt": {"type": "integer", "minimum": 1} if run else null,
        "transport": {"enum": [*REGISTRY["transports"], None]} if stage else null,
        "data": {
            "type": "object",
            "additionalProperties": False,
            # A field added later may be absent from events written before it existed.
            "required": sorted(name for name, field in data.items() if not field.get("absentOk")),
            "properties": {name: field_schema(field) for name, field in data.items()},
        },
    }
    keys = REGISTRY["envelope"]["keys"]
    assert sorted(properties) == sorted(keys)
    return {"type": "object", "additionalProperties": False, "required": keys, "properties": properties}


SCHEMAS = {name: Draft202012Validator(event_schema(name)) for name in REGISTRY["events"]}


def canonical(event: dict[str, Any]) -> str:
    """The exact line a writer appends: sorted keys, no spaces (as serde_json writes it)."""
    return json.dumps(event, sort_keys=True, separators=(",", ":"), ensure_ascii=False)


def has_float(value: Any) -> bool:
    """jsonschema counts 1.0 as an integer; the Rust check (rightly) does not."""
    if isinstance(value, float):
        return True
    if isinstance(value, dict):
        return any(has_float(v) for v in value.values())
    if isinstance(value, list):
        return any(has_float(v) for v in value)
    return False


def problems(event: Any) -> list[str]:
    """Every reason the event breaks the registry; empty when it is valid."""
    if not isinstance(event, dict):
        return ["not an object"]
    validator = SCHEMAS.get(event.get("type"))  # type: ignore[arg-type]
    if validator is None:
        return [f"unregistered type {event.get('type')!r}"]
    found = [error.message for error in validator.iter_errors(event)]
    # The task's own stages (the schema allows the union of every task's stages).
    task = REGISTRY["tasks"].get(event.get("taskId"))
    if task is not None and event.get("stage") is not None and event["stage"] not in task["stages"]:
        found.append(f"stage {event['stage']!r} is not a stage of {event['taskId']}")
    if has_float(event):
        found.append("a number with a fraction or exponent (no registered field is fractional)")
    if len(canonical(event).encode("utf-8")) > REGISTRY["maxLineBytes"]:
        found.append("line longer than maxLineBytes")
    return found


# ----------------------------------------------------------------------------- the registry


def test_the_registry_is_consistent() -> None:
    writers = set(REGISTRY["writers"])
    assert set(REGISTRY["envelope"]["keys"]) >= {"v", "id", "type", "data"}
    assert REGISTRY["maxLineBytes"] < 4096, "one append must stay a single write of under 4 KB"
    for name, spec in REGISTRY["events"].items():
        assert re.fullmatch(r"[a-z]+(\.[a-z_]+)+", name), name
        assert spec["writers"] and set(spec["writers"]) <= writers, name
        assert spec["tier"] in {"run_records", "traces", "restricted", "index"}, name
        assert isinstance(spec["run"], bool), name
        assert not spec.get("stage") or spec["run"], f"{name}: a stage event belongs to a run"
        for field, field_spec in spec["data"].items():
            assert re.fullmatch(r"[a-z][A-Za-z]{0,31}", field), f"{name}.{field}"
            assert field_spec["kind"] in KINDS, f"{name}.{field}"
            assert set(field_spec) <= {"kind", "values", "min", "prefix", "nullable", "missingOk", "absentOk"}, f"{name}.{field}"
            if field_spec["kind"] == "enum":
                values = field_spec["values"]
                values = REGISTRY[values] if isinstance(values, str) else values
                assert values and len(values) == len(set(values)), f"{name}.{field}"
            if field_spec["kind"] == "ref":
                assert re.fullmatch(r"[a-z]+", field_spec["prefix"]), f"{name}.{field}"
    for task, spec in REGISTRY["tasks"].items():
        assert spec["stages"] and len(spec["stages"]) == len(set(spec["stages"])), task


def test_every_engine_error_class_is_a_registered_code() -> None:
    common = json.loads((ROOT / "schemas" / "v1" / "common.schema.json").read_text(encoding="utf-8"))
    worker_classes = set(common["$defs"]["workerErrorClass"]["enum"])
    engine_only = {
        "DELIVERY_LIMIT_EXCEEDED",
        "QUEUE_WAIT_EXCEEDED",
        "WORKER_LOST",
        "INTERVENTION_EXPIRED",
        "CHALLENGE_LIMIT_EXCEEDED",
        "AMBIGUOUS_LOOKUP",
        "DISABLED",
    }
    assert set(REGISTRY["errorCodes"]) == worker_classes | engine_only


# ----------------------------------------------------------------------------- the vectors


@pytest.mark.parametrize("event", VECTORS["valid"], ids=lambda e: e["type"])
def test_valid_vectors_pass(event: dict[str, Any]) -> None:
    assert problems(event) == []


@pytest.mark.parametrize("case", VECTORS["invalid"], ids=lambda c: c["why"])
def test_invalid_vectors_fail(case: dict[str, Any]) -> None:
    assert problems(case["event"]), case["why"]


def test_every_registered_type_has_a_valid_vector() -> None:
    assert {event["type"] for event in VECTORS["valid"]} == set(REGISTRY["events"])


def test_the_privacy_vectors_name_registered_rules() -> None:
    rules = set(REGISTRY["events"]["privacy.redaction_blocked"]["data"]["rule"]["values"])
    assert {case["rule"] for case in VECTORS["privacy"]} - {None} == rules


# ----------------------------------------------------------------------------- what the Engine produced


def produced_lines() -> list[tuple[str, int, str]]:
    return [
        (path.name, number, line)
        for path in sorted(PRODUCED.glob("*.jsonl"))
        for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1)
    ]


def test_the_engine_has_produced_events_to_check() -> None:
    lines = produced_lines()
    assert lines, "run the Engine's telemetry tests with UPDATE_CONTRACT_FIXTURES=1"
    produced_types = {json.loads(line)["type"] for _, _, line in lines}
    for required in ("run.started", "run.ended", "stage.started", "stage.ended", "exception.raised", "input.prompted"):
        assert required in produced_types


@pytest.mark.parametrize("name,number,line", produced_lines() or [("none", 0, "{}")])
def test_every_produced_event_is_registered_and_canonical(name: str, number: int, line: str) -> None:
    event = json.loads(line)
    assert problems(event) == [], f"{name}:{number}"
    assert line == canonical(event), f"{name}:{number}: not the canonical serialization"


# ----------------------------------------------------------------------------- the price table


def test_the_price_table_is_well_formed() -> None:
    assert re.fullmatch(r"\d{4}-\d{2}-\d{2}\.\d+", PRICES["version"])
    assert PRICES["unit"] == "per_million_tokens"
    assert PRICES["models"]
    for model, prices in PRICES["models"].items():
        assert set(prices) == {"in", "out", "cacheRead", "cacheWrite"}, model
        for value in prices.values():
            assert value is None or (isinstance(value, (int, float)) and not isinstance(value, bool) and value >= 0)
