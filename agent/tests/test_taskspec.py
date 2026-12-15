"""A drafted task's spec, its files, and what the deploy gate takes of them (DAF Phase 14)."""

from __future__ import annotations

import copy
import json
from pathlib import Path
from typing import Any

import pytest
import yaml

from ai_repair import scaffold, taskspec
from ai_repair.scaffold import ScaffoldError

from .conftest import ROOT, git
from .test_deploy_gate import ADAPTER, ai_commit, repo, run_gate  # noqa: F401

DRAFT: dict[str, Any] = {
    "id": "bookfinder",
    "title": "Book Finder",
    "description": "Looks a book up by its title and can reserve a copy.",
    "hosts": ["www.books.example.com"],
    "requests": {
        "search": {
            "title": "Find a book",
            "inputs": {
                "type": "object",
                "required": ["title"],
                "additionalProperties": False,
                "properties": {"title": {"type": "string", "minLength": 1, "description": "The title"}},
            },
            "result": {
                "type": "object",
                "required": ["price"],
                "additionalProperties": False,
                "properties": {"price": {"type": "number"}},
            },
            "irreversible": False,
            "minutes": 2,
        },
        "reserve": {
            "title": "Reserve a copy",
            "inputs": {
                "type": "object",
                "required": ["title"],
                "additionalProperties": False,
                "properties": {"title": {"type": "string"}},
            },
            "result": {
                "type": "object",
                "required": ["confirmation"],
                "properties": {"confirmation": {"type": "string"}},
            },
            "irreversible": True,
        },
    },
}
#: Loaded by the Engine's own loader in engine/tests/daf_phase14.rs.
GOLDEN = ROOT / "engine" / "tests" / "fixtures" / "drafted-task"


def test_the_files_are_those_the_engine_is_tested_with() -> None:
    spec = taskspec.parse(DRAFT)
    assert (GOLDEN / "task.json").read_text() == taskspec.task_json(spec)
    assert (GOLDEN / "service.json").read_text() == taskspec.service_json(spec)


#: A request that takes a file and gives two (DAF Phase 15), and the fixture of its files.
WITH_FILES: dict[str, Any] = {
    **DRAFT,
    "requests": {
        "report": {
            "title": "A report of a list of books",
            "inputs": {
                "type": "object",
                "required": ["list", "week"],
                "additionalProperties": False,
                "properties": {
                    "list": {"type": "string", "format": "file", "fileTypes": ["csv", "xlsx"]},
                    "week": {"type": "string", "format": "date"},
                },
            },
            "result": {"type": "object", "properties": {"books": {"type": "integer"}}},
            "irreversible": False,
            "asks_person": False,
            "files": {
                "table": {"type": "csv", "title": "The books", "columns": ["title", "price"],
                          "minRows": 1, "mentions": ["week"], "substitute": True},
                "page": {"type": "pdf", "title": "The shop's page", "optional": True},
            },
        }
    },
}  # fmt: skip
GOLDEN_FILES = ROOT / "engine" / "tests" / "fixtures" / "drafted-task-with-files"


def test_the_files_of_a_task_with_files_are_those_the_engine_is_tested_with() -> None:
    spec = taskspec.parse(WITH_FILES)
    assert (GOLDEN_FILES / "task.json").read_text() == taskspec.task_json(spec)
    assert (GOLDEN_FILES / "service.json").read_text() == taskspec.service_json(spec)
    assert spec.requests[0].file_inputs == ("list",)
    read = taskspec.from_files(taskspec.task_json(spec), taskspec.service_json(spec, "api"), spec.hosts)
    assert read == spec


@pytest.mark.parametrize(
    ("files", "why"),
    [
        ([], "an object"),
        ({"a_result": {"type": "csv", "title": "T"}}, "end in result"),
        ({"Report": {"type": "csv", "title": "T"}}, "lowercase"),
        ({"a": {"type": "exe", "title": "T"}}, "one of pdf"),
        ({"a": {"type": "csv"}}, "title"),
        ({"a": {"type": "csv", "title": "T", "path": "/etc"}}, "unknown keys: path"),
        ({f"f{n}": {"type": "png", "title": "T"} for n in range(6)}, "at most 5"),
    ],
)
def test_a_draft_with_wrong_files_is_refused(files: Any, why: str) -> None:
    draft = copy.deepcopy(WITH_FILES)
    draft["requests"]["report"]["files"] = files
    with pytest.raises(taskspec.BadSpec, match=why):
        taskspec.parse(draft)


def test_only_what_reads_and_asks_nobody_may_leave_the_browser() -> None:
    def step(**said: Any) -> tuple[bool, bool]:
        draft = copy.deepcopy(DRAFT)
        draft["requests"]["search"].update(said)
        spec = taskspec.parse(draft)
        stage = json.loads(taskspec.task_json(spec))["stages"]["do_search"]
        assert taskspec.from_files(taskspec.task_json(spec), taskspec.service_json(spec), spec.hosts) == spec
        return "humanInput" in stage, any("transport" in s for s in stage["steps"].values())

    assert step() == (True, False)
    assert step(asks_person=True) == (True, False)
    assert step(asks_person=False) == (False, True)
    assert step(asks_person=False, irreversible=True) == (True, False)


def test_a_spec_survives_its_files() -> None:
    spec = taskspec.parse(DRAFT)
    read = taskspec.from_files(taskspec.task_json(spec), taskspec.service_json(spec, "api"), spec.hosts)
    assert read == spec
    assert read.irreversible == {"reserve"}
    assert taskspec.parse(json.loads(json.dumps(spec.as_json()))) == spec


def changed(path: str, value: Any) -> dict[str, Any]:
    draft = copy.deepcopy(DRAFT)
    at: Any = draft
    *way, last = path.split(".")
    for part in way:
        at = at[part]
    at[last] = value
    return draft


@pytest.mark.parametrize(
    ("path", "value"),
    [
        ("id", "book-finder"),
        ("id", "../evil"),
        ("id", "dummy_x"),
        ("title", "a\x07b"),
        ("title", 'say "hi"'),
        ("title", ""),
        ("description", "x" * 601),
        ("hosts", []),
        ("hosts", ["localhost"]),
        ("hosts", ["10.0.0.1"]),
        ("hosts", ["https://www.books.example.com"]),
        ("hosts", ["www.books.example.com"] * 2),
        ("hosts", "www.books.example.com"),
        ("requests", {}),
        ("requests.search.irreversible", "no"),
        ("requests.search.irreversible", None),
        ("requests.search.asks_person", "no"),
        ("requests.search.asks_person", None),
        ("requests.search.minutes", 11),
        ("requests.search.minutes", True),
        ("requests.search.result", {"type": "array"}),
        ("requests.search.extra", 1),
        ("extra", 1),
    ],
)
def test_a_draft_that_is_not_well_formed_is_refused(path: str, value: Any) -> None:
    with pytest.raises(taskspec.BadSpec):
        taskspec.parse(changed(path, value))


def new_task(repo: Path, *, adapter: str = ADAPTER) -> taskspec.TaskSpec:  # noqa: F811
    spec = taskspec.parse(DRAFT)
    taskspec.scaffold_task(repo, spec)
    folder = repo / "workers" / "adapters" / spec.id
    folder.mkdir()
    (folder / "__init__.py").write_text(ADAPTER)
    (folder / "adapter.py").write_text(adapter)
    (repo / "workers" / "tests" / f"test_{spec.id}_adapter.py").write_text("def test_it():\n    pass\n")
    git(repo, "add", "-A")
    return spec


def test_a_new_task_written_by_the_templates_passes(repo: Path) -> None:  # noqa: F811
    start = git(repo, "rev-parse", "HEAD")
    before = sorted((repo / "engine" / "migrations").iterdir())
    new_task(repo)
    assert sorted((repo / "engine" / "migrations").iterdir()) == before
    queues = {q["name"]: q for q in yaml.safe_load((repo / scaffold.TOPOLOGY).read_text())["queues"]}
    assert queues["adapter.bookfinder.jobs"]["domain"] == "example.com"
    ai_commit(repo, "AI: new task Book Finder")
    assert run_gate(repo, start) == []
    with pytest.raises(ScaffoldError):
        taskspec.scaffold_task(repo, taskspec.parse(DRAFT))


@pytest.mark.parametrize(
    ("path", "old", "new"),
    [
        ("tasks/bookfinder/task.json", '"irreversible": true', '"irreversible": false'),
        ("tasks/bookfinder/task.json", '"maxAttempts": 3', '"maxAttempts": 9'),
        ("tasks/bookfinder/service.json", '"minIntervalMs": 1000', '"minIntervalMs": 0'),
        ("tasks/bookfinder/service.json", '"method": "scrape"', '"method": "browser"'),
        ("infrastructure/docker-compose.yml", "adapters.bookfinder", "adapters.demosite"),
        ("contracts/topology.yaml", "job.track.v1.bookfinder", "job.track.v1.demosite"),
    ],
)
def test_a_task_file_the_templates_did_not_write_is_refused(
    repo: Path,  # noqa: F811
    path: str,
    old: str,
    new: str,
) -> None:
    start = git(repo, "rev-parse", "HEAD")
    new_task(repo)
    text = (repo / path).read_text()
    assert old in text
    (repo / path).write_text(text.replace(old, new, 1))
    git(repo, "add", "-A")
    ai_commit(repo, "AI: new task")
    [reason] = run_gate(repo, start)
    assert path in reason


def test_a_new_task_may_bring_no_migration(repo: Path) -> None:  # noqa: F811
    start = git(repo, "rev-parse", "HEAD")
    new_task(repo)
    (repo / "engine" / "migrations" / "9000_provider_bookfinder.sql").write_text("SELECT 1;\n")
    git(repo, "add", "-A")
    ai_commit(repo, "AI: new task")
    assert "nothing else" in run_gate(repo, start)[0]


def test_a_repair_may_not_change_what_a_task_promises(repo: Path) -> None:  # noqa: F811
    new_task(repo)
    start = ai_commit(repo, "AI: new task")
    (repo / "workers" / "adapters" / "bookfinder" / "adapter.py").write_text("VALUE = 2\n")
    git(repo, "add", "-A")
    ai_commit(repo, "AI: repair bookfinder")
    assert run_gate(repo, start) == []
    path = repo / "tasks" / "bookfinder" / "service.json"
    path.write_text(path.read_text().replace('"Find a book"', '"Find any book"'))
    git(repo, "add", "-A")
    ai_commit(repo, "AI: repair bookfinder")
    # Alone it names no adapter; with one it is no file the AI may change.
    assert run_gate(repo, start) != []


def test_a_task_of_another_name_than_its_adapter_is_refused(repo: Path) -> None:  # noqa: F811
    start = git(repo, "rev-parse", "HEAD")
    new_task(repo)
    path = repo / "tasks" / "bookfinder" / "task.json"
    path.write_text(path.read_text().replace('"id": "bookfinder"', '"id": "demosite"'))
    git(repo, "add", "-A")
    ai_commit(repo, "AI: new task")
    assert "not 'bookfinder'" in run_gate(repo, start)[0]
