"""The task manifest schema (spec 09 §2 and §23), the worked examples, the courier task and
the invalid cases. The Engine's loader (engine/src/task) enforces the rules beyond the
schema; engine/tests/task_manifest.rs runs the same fixtures through it."""

import copy
import json
from pathlib import Path

import pytest
from jsonschema import Draft202012Validator

ROOT = Path(__file__).resolve().parents[2]
V1 = ROOT / "contracts" / "task-manifest" / "v1"
SCHEMA = json.loads((V1 / "schema.json").read_text())
VALIDATOR = Draft202012Validator(SCHEMA)
EXAMPLES = sorted(p.name for p in (V1 / "examples").iterdir() if p.is_dir())
INVALID = sorted(p.stem for p in (V1 / "invalid").glob("*.json") if not p.name.startswith("_"))
EXPECTATIONS = json.loads((V1 / "invalid" / "_expectations.json").read_text())


def no_duplicate_keys(pairs):
    keys = [k for k, _ in pairs]
    assert len(keys) == len(set(keys)), f"duplicate keys: {keys}"
    return dict(pairs)


def load(path: Path):
    return json.loads(path.read_text(), object_pairs_hook=no_duplicate_keys)


def apply(manifest, patch):
    out = copy.deepcopy(manifest)
    for op in patch:
        *parents, last = op["path"]
        node = out
        for key in parents:
            node = node[key]
        if op["op"] == "set":
            if isinstance(node, list) and last == len(node):
                node.append(op["value"])
            else:
                node[last] = op["value"]
        elif op["op"] == "remove":
            del node[last]
        else:
            raise AssertionError(f"unknown op {op['op']}")
    return out


def test_schema_is_valid_draft_2020_12():
    Draft202012Validator.check_schema(SCHEMA)


def test_irreversible_rule_applies_only_to_irreversible_stages():
    # The spec's conditional had no `required`, so it applied to every stage (fixed here).
    stage = {"handler": "h", "next": ["$complete"], "budgetMs": 1}
    sub = {"$defs": SCHEMA["$defs"], "$ref": "#/$defs/stage"}
    assert list(Draft202012Validator(sub).iter_errors(stage)) == []
    assert list(Draft202012Validator(sub).iter_errors({**stage, "irreversible": True}))


@pytest.mark.parametrize("name", EXAMPLES)
def test_examples_match_the_schema(name):
    errors = list(VALIDATOR.iter_errors(load(V1 / "examples" / name / "task.json")))
    assert errors == [], [e.message for e in errors]


def test_courier_task_matches_the_schema():
    manifest = load(ROOT / "tasks" / "courier-tracking" / "task.json")
    errors = list(VALIDATOR.iter_errors(manifest))
    assert errors == [], [e.message for e in errors]


def test_courier_task_stages_are_telemetry_stages():
    manifest = load(ROOT / "tasks" / "courier-tracking" / "task.json")
    registry = json.loads((ROOT / "contracts" / "telemetry" / "v1" / "registry.json").read_text())
    assert set(manifest["stages"]) <= set(registry["tasks"][manifest["id"]]["stages"])


def test_courier_task_codes_are_engine_error_classes():
    # Every code the courier task declares beyond the taxonomy is an error class the Engine
    # and the workers use (contracts/schemas/v1).
    manifest = load(ROOT / "tasks" / "courier-tracking" / "task.json")
    registry = json.loads((ROOT / "contracts" / "telemetry" / "v1" / "registry.json").read_text())
    declared = {s["code"] for s in manifest["exceptions"]["signatures"]}
    for stage in manifest["stages"].values():
        declared |= set(stage.get("retry", {}).get("retryOn", []))
    assert declared <= set(registry["errorCodes"])
    assert set(registry["errorCodes"]) - {"UNKNOWN"} <= declared


def test_every_invalid_case_has_an_expectation():
    assert sorted(EXPECTATIONS) == INVALID


@pytest.mark.parametrize("name", INVALID)
def test_invalid_case_against_the_schema(name):
    case = load(V1 / "invalid" / f"{name}.json")
    base = load(V1 / "examples" / case["base"] / "task.json")
    manifest = apply(base, case["patch"])
    valid = not list(VALIDATOR.iter_errors(manifest))
    assert valid == EXPECTATIONS[name]["schemaValid"]
