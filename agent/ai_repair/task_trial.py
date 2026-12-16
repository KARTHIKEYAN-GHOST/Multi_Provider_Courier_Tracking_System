"""The trial run of a general task's adapter (DAF Phase 14): each request is done once, for
real, with the example the person gave when they approved the task.

It is the couriers' trial (``trial.Trial``: the same sandbox, fence and questions to a person)
with another judge. Two things differ:

* what is right is the shape that was approved. The Engine compares the result with it
  (``check``), so the trial and a later run can never disagree;
* a request that cannot be taken back is never finished. The adapter says where that begins
  (``ctx.point_of_no_return()``) and the trial stops there. In the trial of a task that has such
  a request, only requests that read are sent at all, for its other requests too and whatever
  the adapter says (``Net.read_only``). The person is told that its last step was never tried.

Each request has a sandbox and a fence of its own, so what one may do never depends on what
the code inside says about itself.
"""

from __future__ import annotations

import ast
import base64
import contextlib
import csv
import io
import json
import re
import time
from collections.abc import Callable, Iterator, Mapping
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import httpx

from .agent.net import ONLY_READING, checked_transport
from .agent.tools import NOBODY_ASKED
from .sandbox import BROWSER_ADDRESS_SPACE_BYTES
from .taskspec import MAX_FILES, TaskSpec
from .trial import (
    _BROWSER_STARTUP_S,
    _MAX_RUN_S,
    _REDIRECTS,
    _SLOW_S,
    _STARTUP_S,
    _TROUBLED_STATUS,
    _UNREACHABLE,
    BROWSER_UNAVAILABLE,
    HARNESS,
    INCONCLUSIVE,
    Report,
    Trial,
    _word,
    run_failure,
)

#: What a result's check answers: the problems with its shape, or None when the Engine no
#: longer takes a result for this task (it was cancelled, or given to another worker).
#: ``files``: the ones it gave (DAF Phase 15), each ``{"artifact", "name", "generated", "data"}``.
Check = Callable[[str, dict[str, Any], list[dict[str, Any]]], list[str] | None]
#: A text this short says nothing about a person and stands in any code; one plain word needs
#: more letters ("python", "monday").
_MIN_PRIVATE, _MIN_WORD = 6, 10
#: An example this short may stand in code by chance; a test or fixture must invent another.
_MIN_SHORT, _MIN_SHORT_NUMBER = 3, 4
NOTHING_PROVEN = "nothing_proven"
#: What the model is shown of an example file.
SHOWN_BYTES = 3000
#: Texts of one file the leak check looks for.
MAX_FILE_TEXTS = 5000
#: A file of 10 MB as base64, and what goes around it.
FILE_LINE_BYTES = 15_000_000


class TaskGone(Exception):
    """The Engine takes no result for this task any more: working on is of no use."""


@dataclass(frozen=True)
class TaskCase:
    """One request with the person's example."""

    request: str
    inputs: dict[str, Any]
    once: bool
    seconds: float


@dataclass(frozen=True)
class TaskWork:
    """What the agent builds or repairs, when it is a general task."""

    spec: TaskSpec
    cases: tuple[TaskCase, ...]
    check: Check
    #: Whether the person withdrew the request: then nothing more is done for it.
    withdrawn: Callable[[], bool] = lambda: False
    #: The files among the examples, by id: name and content (DAF Phase 15).
    files: Mapping[str, tuple[str, bytes]] = field(default_factory=dict)

    def go_on(self) -> None:
        if self.withdrawn():
            raise TaskGone

    def copied_example(self, text: str) -> bool:
        """Whether a test or a fixture holds one of the person's shorter examples as a word.
        The longer ones are the leak check's, in every file."""
        return any(
            re.search(rf"(?<!\w){re.escape(short)}(?!\w)", text, re.IGNORECASE)
            for short in private_texts(
                [case.inputs for case in self.cases], self.spec, _MIN_SHORT, _MIN_SHORT, _MIN_SHORT_NUMBER
            )
        )

    @property
    def read_only(self) -> bool:
        """Whether the agent itself may only read: one of the requests cannot be taken back."""
        return bool(self.spec.irreversible)

    @property
    def private(self) -> list[str]:
        """The texts of the examples: the person's own, so never in what is committed, except
        those everybody reads in the task's description anyway."""
        found = private_texts([case.inputs for case in self.cases], self.spec)
        for name, data in self.files.values():
            found += private_texts([name, name.rpartition(".")[0], *file_texts(name, data)], self.spec)
        return sorted(set(found))


def readable(data: bytes) -> bool:
    """Whether the model is shown the beginning of a file (``task_prompts``)."""
    return b"\0" not in data[:SHOWN_BYTES] and not data.startswith(b"%PDF")


def file_texts(name: str, data: bytes) -> list[str]:
    """What stands in a file that can be read: the cells of a CSV file (of its first line those
    with a digit only: the others are the names of its columns, which the code needs), the texts
    of a JSON file, else the lines. Nothing of a PDF or a workbook."""
    if not readable(data):
        return []
    # Whatever the model is shown of it counts, also when it is not quite what its name says.
    text = data.decode("utf-8-sig", errors="replace")
    ending = name.rpartition(".")[2].lower()
    found = None
    with contextlib.suppress(ValueError, csv.Error, RecursionError):
        if ending == "json":
            found = list(_texts(json.loads(text)))
        elif ending == "csv":
            sample = text.partition("\n")[0]
            separator = max(",;\t", key=sample.count)
            rows = list(csv.reader(io.StringIO(text, newline=""), delimiter=separator))
            found = [c.strip() for c in (rows[0] if rows else []) if any(map(str.isdigit, c))]
            found += [cell.strip() for row in rows[1:] for cell in row]
    if found is None:
        found = []
        for line in text.splitlines():
            found += [line.strip(), *(part.strip() for part in re.split(r"[\t,;|:=]", line))]
    return list(dict.fromkeys(found))[:MAX_FILE_TEXTS]


def _texts(value: Any) -> Iterator[str]:
    if isinstance(value, dict):
        for inner in value.values():
            yield from _texts(inner)
    elif isinstance(value, list):
        for inner in value:
            yield from _texts(inner)
    elif isinstance(value, str):
        yield value.strip()
    elif isinstance(value, (int, float)) and not isinstance(value, bool):
        yield str(value)


def private_texts(
    value: Any, spec: TaskSpec, least: int = _MIN_PRIVATE, word: int = _MIN_WORD, number: int = _MIN_PRIVATE
) -> list[str]:
    public = json.dumps(spec.as_json(), ensure_ascii=False).casefold()
    return sorted(
        {
            text
            for text in _texts(value)
            if len(text) >= (word if text.isalpha() else number if text.isdigit() else least)
            and text.casefold() not in public
        }
    )


def cases_of(spec: TaskSpec, examples: Any) -> tuple[TaskCase, ...]:
    """The requests there is an example for; those that cannot be taken back last."""
    given = examples if isinstance(examples, dict) else {}
    cases = [
        TaskCase(r.name, dict(given[r.name]), r.irreversible, r.minutes * 60.0)
        for r in spec.requests
        if isinstance(given.get(r.name), dict)
    ]
    return tuple(sorted(cases, key=lambda case: (case.once, case.request)))


def last_step_missing(spec: TaskSpec, sources: list[str]) -> str | None:
    """Why an adapter of a task that cannot be taken back may not be tried: nothing in it says
    where that begins."""
    if not spec.irreversible:
        return None
    for source in sources:
        try:
            tree = ast.parse(source)
        except SyntaxError:
            continue
        if any(
            isinstance(node, ast.Call)
            and isinstance(node.func, ast.Attribute)
            and node.func.attr == "point_of_no_return"
            for node in ast.walk(tree)
        ):
            return None
    names = ", ".join(sorted(spec.irreversible))
    return (
        f"the request {names} cannot be taken back: call ctx.point_of_no_return() right before the first "
        "request that changes anything at the site"
    )


class TaskTrial(Trial):
    def run_tasks(self, repo: Path, key: str, work: TaskWork, *, new: bool) -> Report:
        report = Report()
        proven = 0
        for case in work.cases:
            work.go_on()
            self._given: list[dict[str, Any]] = []
            outcome, held, troubled, asked_site = self._do(repo, key, case, report, work)
            if outcome is None:
                continue
            proven += self._judge(case, outcome, held, troubled, asked_site, work, report)
        report.read = proven
        if not proven and not report.problems and (new or not report.inconclusive):
            report.problems.append(
                f"{NOTHING_PROVEN}: no request gave a result for the person's example. If the site really "
                "has nothing for it, look again at how the page is asked; if the site cannot do this at "
                "all, say so with no_online_tracking"
            )
        return report

    def _do(
        self, repo: Path, key: str, case: TaskCase, report: Report, work: TaskWork
    ) -> tuple[dict[str, Any] | None, bool, bool, bool]:
        """One request in a sandbox of its own: its outcome (None when it did not end; the
        report says why), whether a request that changes something was held back, whether the
        site had trouble, and whether it answered anything at all."""
        net = self._new_net()
        net.read_only = net.read_only or work.read_only
        self._login_sent, self._filling = False, False
        self._unasked = []
        refused: list[str] = []
        held, troubled, asked_site = [False], [False], [False]
        waited = [0.0]
        ended: list[Any] = []
        with httpx.Client(
            timeout=30.0,
            follow_redirects=False,
            trust_env=False,
            transport=self._transport or checked_transport(net),
        ) as client:

            def answer(request: dict[str, Any]) -> dict[str, Any]:
                if "progress" in request:
                    ended.append(request.get("progress"))
                    return {}
                if "file" in request:
                    return self._example_file(case, work, request["file"])
                if "given" in request:
                    if isinstance(request["given"], dict) and len(self._given) < MAX_FILES:
                        self._given.append(request["given"])
                    return {}
                began = time.monotonic()
                if "ask" in request:
                    try:
                        put = self._put_to_person(request.get("ask"))
                        if not put:
                            self._unasked.append((1, self._why_not_asked()))
                        return put
                    finally:
                        waited[0] += time.monotonic() - began
                from_page = request.get("browser") is True
                answered = self._forward(client, net, request, [] if from_page else refused)
                status, why = answered.get("status"), str(answered.get("refused", ""))
                held[0] |= why == ONLY_READING
                troubling = _TROUBLED_STATUS - (_REDIRECTS if from_page else frozenset())
                troubled[0] |= (
                    why.startswith(_UNREACHABLE)
                    or (status is not None and int(status) in troubling)
                    or time.monotonic() - began > _SLOW_S
                )
                asked_site[0] |= status is not None and int(status) < 400
                return answered

            config = json.dumps(
                {
                    # What a run has in place of a tracking number (the Engine's messages too).
                    "numbers": ["trial"],
                    "fields": [],
                    "ask": self._ask is not None,
                    "task": {"request": case.request, "inputs": case.inputs, "once": case.once},
                    "timeout_s": case.seconds,
                }
            )
            startup = _BROWSER_STARTUP_S if self._browser else _STARTUP_S
            timeout_s = min(case.seconds + startup, _MAX_RUN_S)
            run, outcomes = self._sandbox.converse(
                [self._python, "-c", HARNESS.read_text(), key, config],
                repo=repo, cwd=repo / "workers", answer=answer, env=self._env, timeout_s=timeout_s,
                address_space=BROWSER_ADDRESS_SPACE_BYTES if self._browser else None,
                paused=lambda: waited[0], max_line=FILE_LINE_BYTES,
            )  # fmt: skip
        if refused:
            report.problems.append(
                f"{case.request}: the adapter asked for an address that is not approved: "
                + self._hide(", ".join(sorted(set(refused))))[:300]
            )
        for _, why in self._unasked:
            report.unasked = True
            report.problems.append(
                f"{case.request}: the adapter asked a person, but {NOBODY_ASKED} ({why}); its run could "
                "not go on"
            )
        if not isinstance(outcomes, list) or len(outcomes) != 1 or not isinstance(outcomes[0], dict):
            why, environment = run_failure(run, outcomes, len(ended), 1, timeout_s)
            report.environment |= environment
            report.problems.append(f"{case.request}: {self._hide(why)[:2500]}")
            report.lines.append(f"{case.request}: the adapter could not be run")
            return None, held[0], troubled[0], asked_site[0]
        return outcomes[0], held[0], troubled[0], asked_site[0]

    @staticmethod
    def _example_file(case: TaskCase, work: TaskWork, file: Any) -> dict[str, Any]:
        """A file of this request's example, and of no other."""
        spec = work.spec.request(case.request)
        mine = {case.inputs.get(name) for name in (spec.file_inputs if spec is not None else ())}
        if not isinstance(file, str) or file not in mine or file not in work.files:
            return {}
        name, data = work.files[file]
        return {"name": name, "data": base64.b64encode(data).decode()}

    def _judge(
        self, case: TaskCase, outcome: dict[str, Any], held: bool, troubled: bool, asked_site: bool,
        work: TaskWork, report: Report,
    ) -> bool:  # fmt: skip
        """Adds what one request's outcome means to the report: lines of names and fixed words
        only (they are committed), problems for the agent. Whether it proves the adapter."""
        name, kind = case.request, outcome.get("outcome")

        def wrong(line: str, problem: str) -> bool:
            report.lines.append(f"{name}: {line}")
            report.problems.append(f"{name}: {self._hide(problem)}")
            return False

        if kind == "last_step":
            if not case.once:
                return wrong(
                    "stopped at a last step",
                    "the adapter calls ctx.point_of_no_return(), but this request was approved as one that "
                    "changes nothing and may be repeated: it must only read",
                )
            if not asked_site:
                return wrong(
                    "stopped before asking the site",
                    "ctx.point_of_no_return() came before the site gave any answer: do everything that only "
                    "reads first (open the page, check that it can be done), and call it right before the "
                    "first request that changes something",
                )
            report.lines.append(f"{name}: works up to its last step, which was not tried")
            return True
        if kind == "done":
            result = outcome.get("result")
            if case.once:
                return wrong(
                    "gave a result without its last step",
                    "it gave a result without calling ctx.point_of_no_return(), though this request cannot "
                    "be taken back: call it right before the first request that changes something",
                )
            if not isinstance(result, dict):
                return wrong("gave no result", "the adapter returned no JSON object")
            report.strings |= set(private_texts(result, work.spec))
            for file in self._given:
                with contextlib.suppress(ValueError):
                    data = base64.b64decode(str(file.get("data")))
                    report.strings |= set(private_texts(file_texts(str(file.get("name")), data), work.spec))
            problems = work.check(name, result, self._given)
            if problems is None:
                raise TaskGone
            if problems:
                return wrong(
                    "a result of another shape",
                    "the result is not of the shape that was approved:\n  - " + "\n  - ".join(problems[:20]),
                )
            report.lines.append(f"{name}: gave a result of the approved shape")
            return True
        if kind == "person":
            # Asked, and not answered (its problem is said already), or asked again and again.
            report.lines.append(f"{name}: asks a person")
            if not report.unasked:
                report.problems.append(f"{name}: the adapter asked a person more than three times")
            return False
        if kind == "not_found":
            report.lines.append(f"{name}: nothing found for the example")
            return False
        error = _word(outcome.get("class", "?"))
        said = str(outcome.get("message", ""))[:300]
        if kind == "error" and error == "Blocked" and said.startswith("bot_wall: "):
            report.waiting_numbers.append(name)
            report.bot_walls.add(name)
            return wrong("a bot-protection page", "the site shows a bot-protection page")
        report.waiting_numbers.append(name)
        if held and kind in ("error", "crash") and not case.once:
            return wrong(
                "a request that may change something was held back",
                f"the adapter sent a request other than GET, and it was {ONLY_READING}. Another request "
                "of this task cannot be taken back, so while the task is built only GET is sent, for this "
                f"request too. Look for a GET address with the same data. (Then: {error}: {said})",
            )
        if held and kind in ("error", "crash"):
            return wrong(
                "a request that changes something was held back",
                "the adapter sent a request other than GET before ctx.point_of_no_return(); it was "
                f"{ONLY_READING}. Call ctx.point_of_no_return() right before the first such request. "
                f"(Then: {error}: {said})",
            )
        if kind == "error" and error == "NotPossible":
            report.lines.append(f"{name}: said to be not possible for the example")
            report.problems.append(
                f"{name}: the adapter raised NotPossible for the person's own example ({self._hide(said)}). "
                "If that is true, say so with no_online_tracking; if not, the adapter reads the site wrongly"
            )
            return False
        if kind == "error" and error in INCONCLUSIVE:
            report.inconclusive = True
            if troubled:
                report.lines.append(f"{name}: the site could not be asked ({error})")
                return False
            return wrong(
                error,
                f"the adapter reported {error}, but every answer the site gave was an ordinary one: read "
                f"the answer instead, or make fewer or faster requests (at most {int(case.seconds)} s)",
            )
        if error == BROWSER_UNAVAILABLE:
            report.environment = True
            return wrong("no browser here", f"the browser could not be started for the trial: {said}")
        trace = str(outcome.get("trace", ""))[-1500:]
        return wrong(error, f"{error}: {said}\n{trace}".strip())
