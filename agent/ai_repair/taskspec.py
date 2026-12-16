"""A task somebody asked for, as the AI drafts it and as its files say it (DAF Phase 14).

A draft (``TaskSpec``) is small: what the task is called, what each of its requests needs and
gives back, and the sites it uses. Everything else of ``tasks/<id>/task.json`` is the same for
every general task (``task_template.json``), so the files are written from the spec by this
module alone, never by the model: the deploy gate writes them again from the commit's parent
and takes nothing else (``deploy_gate``). The Engine judges the draft with the loader the
installed task is read with; what is checked here only keeps the files well formed.
"""

from __future__ import annotations

import json
import re
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from . import guard, psl, scaffold
from .scaffold import COMPOSE, TOPOLOGY, ProviderSpec, ScaffoldError, valid_name

#: The same limits as the Engine's (``services/task_requests.rs``).
CODE = re.compile(r"[a-z][a-z0-9]{0,29}")
REQUEST = re.compile(r"[a-z][a-z0-9_]{0,39}")
MAX_HOSTS = 5
MAX_REQUESTS = 6
MAX_MINUTES = 10
#: How the adapter reaches the site, in service.json: known only once it is written.
METHODS = ("scrape", "api", "browser")
TASKS = "tasks"

_TEMPLATE = Path(__file__).with_name("task_template.json")
_KEYS = {"id", "title", "description", "hosts", "requests"}
_REQUEST_KEYS = {"title", "inputs", "result", "irreversible", "minutes", "files", "asks_person"}
#: A file a request gives (DAF Phase 15): its kind and, as in service.json, what is expected of it.
_FILE_KEYS = {"type", "title", "optional", "columns", "minRows", "schema", "mentions", "substitute"}
FILE_TYPES = ("pdf", "xls", "xlsx", "csv", "png", "json", "other")
MAX_FILES = 5


class BadSpec(ValueError):
    """The draft is not usable; the text says what is wrong with it (the model reads it)."""


@dataclass(frozen=True)
class TaskRequestSpec:
    name: str
    title: str
    inputs: dict[str, Any]
    result: dict[str, Any]
    #: It does something that cannot be taken back: never tried for real while it is built.
    irreversible: bool
    minutes: int
    #: The files it gives back, by name (``ctx.give_file``).
    files: dict[str, dict[str, Any]] = field(default_factory=dict)
    #: The person may be asked for something while it runs (a login, a code, a CAPTCHA). Only a
    #: request that reads and asks nothing may ever leave the browser (DAF Phase 16, spec 14 §8).
    asks_person: bool = True

    @property
    def may_leave_the_browser(self) -> bool:
        return not self.irreversible and not self.asks_person

    def artifact(self, file: str) -> str:
        """The file's name in the task's files, which the adapter gives it under."""
        return f"{self.name}_{file}"

    @property
    def file_inputs(self) -> tuple[str, ...]:
        """The inputs that are files the person uploads."""
        properties = self.inputs.get("properties")
        return tuple(
            name
            for name, rule in (properties.items() if isinstance(properties, dict) else ())
            if isinstance(rule, dict) and rule.get("format") == "file"
        )


@dataclass(frozen=True)
class TaskSpec:
    id: str
    title: str
    description: str
    hosts: tuple[str, ...]
    requests: tuple[TaskRequestSpec, ...]

    def request(self, name: str) -> TaskRequestSpec | None:
        return next((r for r in self.requests if r.name == name), None)

    @property
    def irreversible(self) -> frozenset[str]:
        return frozenset(r.name for r in self.requests if r.irreversible)

    def as_json(self) -> dict[str, Any]:
        return {
            "id": self.id,
            "title": self.title,
            "description": self.description,
            "hosts": list(self.hosts),
            "requests": {
                r.name: {
                    "title": r.title,
                    "inputs": r.inputs,
                    "result": r.result,
                    "irreversible": r.irreversible,
                    "minutes": r.minutes,
                    **({"files": r.files} if r.files else {}),
                    **({} if r.asks_person else {"asks_person": False}),
                }
                for r in self.requests
            },
        }


def _line(value: object, what: str, most: int) -> str:
    if not isinstance(value, str) or not value.strip():
        raise BadSpec(f"{what}: a text is needed")
    text = " ".join(value.split())
    if len(text) > most:
        raise BadSpec(f"{what}: at most {most} characters")
    # It is written into files and shown in a terminal: no control or invisible characters.
    if not text.isprintable():
        raise BadSpec(f"{what}: only printable characters")
    return text


def _schema(value: object, what: str) -> dict[str, Any]:
    if not isinstance(value, dict) or value.get("type") != "object":
        raise BadSpec(f'{what}: a JSON Schema with "type": "object"')
    return value


def _files(value: object, what: str) -> dict[str, dict[str, Any]]:
    """The files a request gives; the Engine judges what is expected of each (task/files.rs)."""
    if value is None:
        return {}
    if not isinstance(value, dict) or len(value) > MAX_FILES:
        raise BadSpec(f"{what}: an object with at most {MAX_FILES} files")
    found = {}
    for name, said in sorted(value.items()):
        if not isinstance(name, str) or not REQUEST.fullmatch(name) or name.endswith("result"):
            raise BadSpec(
                f"{what}: a name is lowercase letters, digits and _, starting with a letter, and does not "
                "end in result"
            )
        if not isinstance(said, dict):
            raise BadSpec(f"{what}.{name}: an object")
        if unknown := sorted(str(k)[:40] for k in said.keys() - _FILE_KEYS):
            raise BadSpec(f"{what}.{name}: unknown keys: {', '.join(unknown)}")
        if said.get("type") not in FILE_TYPES:
            raise BadSpec(f"{what}.{name}.type: one of {', '.join(FILE_TYPES)}")
        if type(said.get("substitute", False)) is not bool:
            raise BadSpec(f"{what}.{name}.substitute: true or false")
        found[name] = {
            **{k: v for k, v in sorted(said.items()) if k != "substitute"},
            "title": _line(said.get("title"), f"{what}.{name}.title", 100),
            **({"substitute": True} if said.get("substitute") else {}),
        }
    return found


def parse(value: object) -> TaskSpec:
    """The spec of a JSON value, or ``BadSpec``."""
    if not isinstance(value, dict):
        raise BadSpec("the draft must be a JSON object")
    if unknown := sorted(str(k)[:40] for k in value.keys() - _KEYS):
        raise BadSpec(f"unknown keys: {', '.join(unknown)}")
    code = value.get("id")
    if not isinstance(code, str) or not CODE.fullmatch(code) or not guard.valid_key(code):
        raise BadSpec("id: 1-30 lowercase letters and digits, starting with a letter")
    hosts = value.get("hosts")
    if not isinstance(hosts, list) or not 1 <= len(hosts) <= MAX_HOSTS:
        raise BadSpec(f"hosts: a list of 1 to {MAX_HOSTS} host names")
    for host in hosts:
        if (
            not isinstance(host, str)
            or host != host.lower()
            or not psl.public_host(host)
            or psl.paste_or_file_host(host)
        ):
            raise BadSpec("hosts: public host names such as www.example.com, without https:// or a path")
    if len(set(hosts)) != len(hosts):
        raise BadSpec("hosts: a host is named twice")
    raw = value.get("requests")
    if not isinstance(raw, dict) or not 1 <= len(raw) <= MAX_REQUESTS:
        raise BadSpec(f"requests: an object with 1 to {MAX_REQUESTS} requests")
    requests = []
    for name, said in raw.items():
        if not isinstance(name, str) or not REQUEST.fullmatch(name):
            raise BadSpec("requests: a name is lowercase letters, digits and _, starting with a letter")
        if not isinstance(said, dict):
            raise BadSpec(f"requests.{name}: an object")
        if unknown := sorted(str(k)[:40] for k in said.keys() - _REQUEST_KEYS):
            raise BadSpec(f"requests.{name}: unknown keys: {', '.join(unknown)}")
        irreversible = said.get("irreversible")
        if type(irreversible) is not bool:
            # Never guessed: what cannot be taken back is never tried for real.
            raise BadSpec(f"requests.{name}.irreversible: true or false")
        asks_person = said.get("asks_person", True)
        if type(asks_person) is not bool:
            raise BadSpec(f"requests.{name}.asks_person: true or false")
        minutes = said.get("minutes", 5)
        if type(minutes) is not int or not 1 <= minutes <= MAX_MINUTES:
            raise BadSpec(f"requests.{name}.minutes: 1 to {MAX_MINUTES}")
        requests.append(
            TaskRequestSpec(
                name=name,
                title=_line(said.get("title"), f"requests.{name}.title", 100),
                inputs=_schema(said.get("inputs"), f"requests.{name}.inputs"),
                result=_schema(said.get("result"), f"requests.{name}.result"),
                irreversible=irreversible,
                minutes=minutes,
                files=_files(said.get("files"), f"requests.{name}.files"),
                # What cannot be taken back always may ask; so its files say it one way only.
                asks_person=asks_person or irreversible,
            )
        )
    names = [r.artifact(f) for r in requests for f in r.files]
    if len(set(names)) != len(names):
        raise BadSpec("requests: two files have the same name once their request's name is put before them")
    title = _line(value.get("title"), "title", 80)
    if not valid_name(title):
        raise BadSpec("title: plain words, without quotes or backslashes")
    return TaskSpec(
        id=code,
        title=title,
        description=_line(value.get("description"), "description", 600),
        hosts=tuple(hosts),
        requests=tuple(sorted(requests, key=lambda r: r.name)),
    )


def paths(code: str) -> tuple[str, str]:
    return f"{TASKS}/{code}/task.json", f"{TASKS}/{code}/service.json"


def _stage(name: str) -> str:
    return f"do_{name}"


def task_json(spec: TaskSpec) -> str:
    base = json.loads(_TEMPLATE.read_text(encoding="utf-8"))
    work = [_stage(r.name) for r in spec.requests]
    stages: dict[str, Any] = {"queue": {**base["queue"], "next": work}}
    types: dict[str, Any] = {}
    artifacts: dict[str, Any] = {}
    delivery = []
    for r in spec.requests:
        stage = _stage(r.name)
        step = {"kind": "submit", "irreversible": True} if r.irreversible else {"kind": "read"}
        work_stage = dict(base["work"])
        if r.may_leave_the_browser:
            step["transport"] = base["transport"]
            for key in ("humanInput", "idempotencyKey"):
                del work_stage[key]
            work_stage["positiveEvidence"] = ["result_reported"]
        stages[stage] = {
            **work_stage,
            "budgetMs": r.minutes * 60_000,
            "steps": {"submit" if r.irreversible else "read": step},
            "progressLabel": r.title,
        }
        types[r.name] = {"operation": r.name, "path": ["queue", stage], "parameters": r.inputs}
        artifact = f"{r.name}_result"
        artifacts[artifact] = {**base["artifact"], "producedBy": stage, "requestTypes": [r.name]}
        delivery.append(
            {**base["delivery"], "key": f"store:{r.name}", "artifacts": [artifact], "requestTypes": [r.name]}
        )
        # DAF Phase 15: the files, and everything to wherever the person wants it.
        given = [f"{r.name}_{name}" for name in r.files]
        for name, rules in r.files.items():
            artifacts[f"{r.name}_{name}"] = {
                "producedBy": stage,
                "container": rules["type"],
                **base["file"],
                **({"allowGeneratedSubstitute": True} if rules.get("substitute") else {}),
                "requestTypes": [r.name],
            }
        for target in base["targets"]:
            delivery.append(
                {
                    **target,
                    "key": f"{target['key']}:{r.name}",
                    "artifacts": [artifact, *given],
                    "requestTypes": [r.name],
                }
            )
    exceptions = dict(base["exceptions"])
    exceptions["signatures"] = [{**s, "stages": work} for s in exceptions["signatures"]]
    if not spec.irreversible:
        # The Engine refuses a route for what cannot happen: nobody can be unsure whether a task
        # that only reads did something (found in Phase 15: no such draft was ever accepted).
        exceptions["routes"] = {k: v for k, v in exceptions["routes"].items() if k != "AMBIGUOUS_*"}
    return _text(
        {
            "schemaVersion": 1,
            "id": spec.id,
            "version": "1.0.0",
            "description": spec.description,
            "requestTypes": types,
            "triggers": base["triggers"],
            "authorisation": base["authorisation"],
            "resources": base["resources"],
            "humanInputs": base["humanInputs"],
            "stages": stages,
            "artifacts": artifacts,
            "delivery": delivery,
            "cleanup": base["cleanup"],
            "exceptions": exceptions,
            "progress": base["progress"],
            "budgets": base["budgets"],
            "telemetry": base["telemetry"],
        }
    )


def service_json(spec: TaskSpec, method: str = METHODS[0]) -> str:
    if method not in METHODS:
        raise BadSpec(f"method: one of {', '.join(METHODS)}")
    return _text(
        {
            "title": spec.title,
            "method": method,
            # A site is never asked faster than a person would.
            "minIntervalMs": 1000,
            "requests": {
                r.name: {
                    "title": r.title,
                    "result": r.result,
                    **(
                        {
                            "files": {
                                f"{r.name}_{name}": {
                                    k: v for k, v in rules.items() if k not in ("type", "substitute")
                                }
                                for name, rules in r.files.items()
                            }
                        }
                        if r.files
                        else {}
                    ),
                }
                for r in spec.requests
            },
        }
    )


def _text(value: dict[str, Any]) -> str:
    return json.dumps(value, indent=2, ensure_ascii=False) + "\n"


def from_files(task: str, service: str, hosts: tuple[str, ...]) -> TaskSpec:
    """The spec two files were written from (the deploy gate writes them again from it and
    compares). ``hosts`` are not in them: the gate reads those from the topology."""
    try:
        said, shown = json.loads(task), json.loads(service)
        requests = {
            name: {
                "title": shown["requests"][name]["title"],
                "inputs": declared["parameters"],
                "result": shown["requests"][name]["result"],
                "irreversible": "submit" in said["stages"][_stage(name)]["steps"],
                "asks_person": "humanInput" in said["stages"][_stage(name)],
                "minutes": said["stages"][_stage(name)]["budgetMs"] // 60_000,
                "files": {
                    artifact.removeprefix(f"{name}_"): {
                        **rules,
                        "type": said["artifacts"][artifact]["container"],
                        "substitute": said["artifacts"][artifact].get("allowGeneratedSubstitute", False),
                    }
                    for artifact, rules in shown["requests"][name].get("files", {}).items()
                },
            }
            for name, declared in said["requestTypes"].items()
        }
        return parse(
            {
                "id": said["id"],
                "title": shown["title"],
                "description": said["description"],
                "hosts": list(hosts),
                "requests": requests,
            }
        )
    except (KeyError, TypeError, ValueError, AttributeError, RecursionError) as error:
        if isinstance(error, BadSpec):
            raise
        raise BadSpec(f"the task's files cannot be read ({type(error).__name__})") from None


def provider_spec(spec: TaskSpec) -> ProviderSpec:
    """The part a task's worker shares with a courier's: its queues and its Compose service.
    A site may be one host of a domain (requests without secrets may go to the rest of it)."""
    domain = psl.registrable(spec.hosts[0])
    return ProviderSpec.from_request(
        {
            "code": spec.id,
            "name": spec.title,
            "method": "",
            "hosts": list(spec.hosts),
            "domain": domain if domain and psl.acceptable_domain(domain) else None,
        }
    )


def scaffold_task(repo: Path, spec: TaskSpec) -> list[str]:
    """Adds the task's two files, its queues and its worker service. Returns the changed paths.
    There is no migration: the Engine reads ``tasks/`` when it starts."""
    if (repo / "workers" / "adapters" / spec.id).exists() or (repo / TASKS / spec.id).exists():
        raise ScaffoldError(f"a task or adapter named '{spec.id}' already exists")
    shared = provider_spec(spec)
    topology = scaffold._topology((repo / TOPOLOGY).read_text(), spec.id, shared.topology_domain)
    compose = scaffold._compose((repo / COMPOSE).read_text(), shared)
    task_path, service_path = paths(spec.id)
    (repo / TASKS / spec.id).mkdir(parents=True)
    (repo / task_path).write_text(task_json(spec), encoding="utf-8")
    (repo / service_path).write_text(service_json(spec), encoding="utf-8")
    (repo / TOPOLOGY).write_text(topology)
    (repo / COMPOSE).write_text(compose)
    return [task_path, service_path, TOPOLOGY, COMPOSE]


def write_method(repo: Path, spec: TaskSpec, method: str) -> None:
    """service.json again, once the adapter shows how it reaches the site."""
    (repo / paths(spec.id)[1]).write_text(service_json(spec, method), encoding="utf-8")
