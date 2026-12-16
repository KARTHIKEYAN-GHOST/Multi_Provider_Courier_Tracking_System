"""One task from start to finish: clone, let the agent work, check, publish.

The order matters and is the safety design:

 1. a fresh clone of the repository, so nothing local can leak in or be damaged;
 2. the provider's answers are scrubbed before they go anywhere;
 3. the agent works in steps (``agent``): it looks, writes the adapter's files and runs the
    checks; the model is used nowhere else;
 4. ``guard`` checks what it wrote, and the adapter's tests, the linter and the type checker
    run in the sandbox (no network, no secrets). The agent can ask for this as often as
    its steps allow; it cannot skip it;
 5. only what passed is committed, and only the files that belong to the task. Real pages
    and answers stay on this machine; the fixtures committed are invented copies, compared
    with the real pages here (the shape check). One choke point (``Workspace.commit``)
    refuses any file, message, title, body or branch name that holds real data (``leaks``);
 6. the commit is pushed to a branch of its own and a pull request is opened (S4); the
    Engine is told the outcome. Nothing reaches the base branch until a person merges it:
    the model read untrusted courier pages, so what it wrote is reviewed first.
"""

from __future__ import annotations

import contextlib
import hashlib
import ipaddress
import json
import os
import re
import shutil
import sys
import time
from collections.abc import Callable, Iterable, Sequence
from copy import copy as shallow_copy
from copy import deepcopy
from dataclasses import dataclass, replace
from pathlib import Path
from typing import Any

import httpx
import structlog

from . import early, guard, outage, prompts, psl, task_prompts, taskspec
from .agent import Agent, AgentGaveUp, BadAction, Net, Toolbox
from .agent.browser import Browser
from .agent.net import NetRefused, checked_transport, origins_in
from .agent.tools import (
    ASK_NOTE,
    LOGIN_NOTE,
    REAL_COURIER_NOTE,
    Asker,
    LocalPage,
    nothing_written,
    stalled_kind,
)
from .config import Settings
from .engine import EngineClient, EngineUnavailable, Task, TaskQuestions
from .github import GitHub, GitHubError, PullRequest
from .guard import ADAPTERS, TESTS, ProposedFile, Rejected
from .llm import BudgetUsedUp, Metered, Model, ModelError
from .recording import Recorder, RecordingRefused, recordings_dir
from .sandbox import Sandbox
from .scaffold import (
    COMPOSE,
    ProviderSpec,
    ScaffoldError,
    adapter_number_examples,
    scaffold,
    tracking_origin,
    use_browser_worker,
    write_migration,
)
from .scrub import TRACKING_PLACEHOLDER, scrub, scrub_all
from .synthesis import WriterTools
from .task_trial import TaskGone, TaskTrial, TaskWork, cases_of, last_step_missing
from .trial import (
    NO_DATA_FOR_NUMBER,
    Case,
    Replayed,
    Report,
    Shape,
    Trial,
    credential_mode_of,
    implausible_like,
    invented_like,
    with_negative_control,
)
from .workspace import COMMIT_SLOT, GitError, Workspace

log = structlog.get_logger()

#: Shown to the model when it writes a new adapter, with the shared helpers: the demo-site
#: adapter, the one shipped adapter that calls a courier (HTTP, evidence, parser, tests). The
#: rules in prompts.py say what differs for an API or a login.
_REFERENCE = "demosite"
_SHARED = (f"{ADAPTERS}/india.py", f"{ADAPTERS}/tables.py", f"{TESTS}/adapter_support.py")
#: How long one task may take, waiting for people included: well within the two hours after
#: which the Engine hands a silent task out again (CLAIM_TIMEOUT_HOURS).
TASK_DEADLINE_S = 90 * 60


def _on_this_machine(host: str) -> bool:
    """Whether ``host`` is this machine or its private network (the demo couriers: 127.0.0.1,
    or the Compose service ``demo-site``), not a real courier's site. A real courier is a public
    name with a dot, or a public address."""
    name = host.strip("[]").rstrip(".").lower()
    try:
        return not ipaddress.ip_address(name).is_global
    except ValueError:
        pass
    return "." not in name or name.endswith((".localhost", ".local", ".internal", ".lan", ".home.arpa"))


#: What the agent is told when a trial speaks against a site the system chose (Phase 9). The
#: verdict is taken only if it gives up: a draft's own bug must not decide about the site.
CONTROL_DATA_NOTE = (
    "The adapter returned tracking data for a made-up number of the same shape. If it reads an "
    "empty or template part of the page as an event, or misses the courier's 'no record' answer, "
    "fix that. If the courier's own page really shows data for any number, this site is not the "
    "courier's tracking: give up (never single out numbers in the code)."
)


@dataclass(frozen=True)
class PassedWork:
    """The adapter's files (and invented fixtures) when their trial passed: path -> content."""

    files: dict[str, str | None]
    trial_note: str

    @property
    def digest(self) -> str:
        return _digest(self.files)


def _digest(files: dict[str, str | None]) -> str:
    return hashlib.sha256(json.dumps(sorted(files.items())).encode()).hexdigest()


#: Told to the agent after a trial passed (2026-12-10: the agent kept changing a passed
#: adapter, and every new trial asked the user, who had their result and had gone).
AFTER_PASS = "The trial passed{result}. Call finish now; do not change the code unless a check above failed."

#: Told when a trial could not ask a person while an earlier version passed (2026-12-10).
KEEP_PASSED_NOTE = (
    "\nAn earlier version of the adapter passed its trial in this task; the files changed since. "
    'finish with "keep_passed": true hands in that version as it was (the changes since are '
    "dropped), with no new trial and no new question to a person."
)


def after_a_pass(report: Report) -> bool:
    """A later trial of a task one of whose trials passed (and proved a chosen site): a
    made-up number that could not be checked now does not undo that, and is taken out of the
    report (2026-12-09). A made-up number read as tracking data still fails this version (the
    adapter may read a "no record" page as events; review of 2026-12-10); the version that
    passed stays restorable (finish with keep_passed). Whether anything was taken out."""
    if not report.site_unverified or report.control_data:
        return False
    report.problems = [problem for problem in report.problems if "(a made-up number)" not in problem]
    report.site_unverified = False
    return True


class TrialProgress:
    """How many lookups each trial run read right (``Report.read``), for the agent's step
    budget: it gets more steps while the work is getting somewhere."""

    def __init__(self) -> None:
        self.reads: list[int] = []
        self._asked_at = 0
        #: Whether any trial run of this task passed (2026-12-09: a build that ends without one,
        #: the same way as the one before, ends its round; ``stalled_kind``).
        self.passed = False

    def record(self, read: int, *, passed: bool = False) -> None:
        self.reads.append(read)
        self.passed = self.passed or passed

    def improving(self) -> bool:
        """Whether a trial since the last time this said yes read more lookups right than the
        trial before it (no trial before counts as 0). Each improvement says yes once."""
        if len(self.reads) <= self._asked_at:
            return False
        before = self.reads[-2] if len(self.reads) >= 2 else 0
        if self.reads[-1] <= before:
            return False
        self._asked_at = len(self.reads)
        return True


def waiting_cases(task: Task, spec: ProviderSpec) -> list[Case]:
    """A new courier's trial numbers, the ones users wait for. "requester" (their results may
    reach the users before the merge) only when both the Engine's numbers and the build's spec
    say so: a site the system chose (proved first, Phase 9) or one the operator or a platform
    admin set (2026-12-09). Otherwise "any": looked up, but nothing is sent."""
    trusted = spec.verify_site or spec.site_trusted
    return [
        Case(
            n.tracking_number,
            "requester" if n.expect == "requester" and trusted else "any",
            number_type=n.number_type,
        )
        for n in task.trial_numbers
    ]


def probe_number(cases: list[Case]) -> str | None:
    """A new courier's invented number of the shape of a number users wait for (2026-12-09):
    the agent looks it up to see how the courier answers a number it does not know. Never one
    of the task's numbers; None without a number to take the shape of."""
    shaped = [case.number for case in cases if case.expect in ("requester", "any")]
    if not shaped:
        return None
    try:
        return invented_like(shaped[0], [case.number for case in cases])
    except ValueError:
        return None


#: A new courier (2026-12-09, SkyKing): the draft read the courier's answer for an unknown
#: number (an empty list) as tracking data, and the trial's made-up number rightly failed it.
#: The kind a user said their number is (2026-12-10, the owner's live test: the build looked an
#: LRN up as Delhivery's AWB 80 times and gave up).
NUMBER_KIND_NOTE = (
    "The users say their numbers are: {kinds}. A courier often tracks each kind apart (a "
    "selector, a tab or another address for AWB, LR/LRN, order id, reference): find where the "
    "courier takes this kind and look it up there first. The adapter gets the kind as "
    "request.number_type and tries that kind first, then the others."
)

#: What a stored kind is called, with the other names sites use for it.
_KIND_WORDS = {
    "LR": "LR (lorry receipt; sites also call it LRN, GR, bilty or consignment note)",
    "GR": "GR (a lorry receipt; also LR, LRN or bilty)",
    "BILTY": "bilty (a lorry receipt; also LR, LRN or GR)",
    "AWB": "AWB (air waybill; also waybill or tracking number)",
    "WAYBILL": "waybill (also AWB)",
    "DOCKET": "docket number",
    "CONSIGNMENT": "consignment number (also C-note or docket)",
    "CNOTE": "C-note (consignment note; also docket)",
}


def kind_note(cases: Iterable[Case]) -> str:
    """What the agent's task says of the kinds the users gave their numbers (2026-12-10), or
    nothing when none gave one."""
    kinds = sorted({case.number_type for case in cases if case.number_type})
    if not kinds:
        return ""
    return "\n\n" + NUMBER_KIND_NOTE.format(kinds=", ".join(kind_words(k) for k in kinds))


def kind_words(kind: str) -> str:
    return _KIND_WORDS.get(kind, kind)


NOT_FOUND_PROBE_NOTE = (
    "An invented number of the same shape, for the courier's answer to a number it does not "
    "know: {number}. Look it up once, with the same request the courier's page uses for the "
    "users' numbers, before you write the adapter, and make the adapter raise ShipmentNotFound "
    "for that answer. Never write this number into a file. If the courier answers it with a real "
    "shipment (places, dates, scans), it is a stranger's parcel: do not keep that answer "
    "(save_page), copy none of it, and do not make the adapter raise ShipmentNotFound for it; "
    "learn the 'not found' answer from the trial's made-up number instead."
)
#: Tokens a whole build of a new courier needs, about (2026-12-09: 80 steps were about 1-2M). A
#: task stopped by the day's token cap with less than this to spend is not counted as one of the
#: courier's tries; one that had this much and still ran out is.
ENOUGH_FOR_A_BUILD = 2_000_000

#: The trial reaches the courier where the operator points its workers, not at its own site.
TRIAL_ADDRESS_NOTE = (
    "The trial run reaches this courier at {address} ({variable}, set by the operator), not at "
    'the courier\'s own address: the adapter takes its address from os.environ.get("{variable}") '
    "with the courier's own address as the default."
)
NUMBER_UNKNOWN_NOTE = (
    "Every number a user is waiting for came back 'not found'. Check that the adapter asks the "
    "way the courier's own page does (the form's fields, method and address). If the courier's "
    "own page says it has no record of these numbers either, give up."
)

#: Why a new courier that needs a login is not built yet (shown to its users by the Engine).
LOGIN_MISSING = (
    "the courier needs a login, and none this build may use is stored: the platform's, or that of "
    "the organization that added the courier"
)


class TaskFailed(Exception):
    """The task cannot be completed. The text is reported to the Engine and holds no secret.

    ``login_refused``: the courier refuses the stored login. The Engine then marks the login
    refused and, for a new courier, waits for a new login instead of trying again.
    ``login_missing``: a new courier needs a login and none this build may use is stored. The
    Engine lets the courier wait for one (storing it starts the build again) instead of spending
    its tries: without a stored login the trial run can never pass (bug fixes 2026-12-06).
    ``proof`` (Phase 9): the proof of a site the system chose failed, and no pull request is
    opened: ``site_answers_anything`` (it gave data for the made-up number) or ``no_events``
    (the requester's numbers never gave events) makes the Engine try its next candidate;
    ``number_unknown`` (every requester's number answered "not found") keeps the site and marks
    ``proof_numbers`` unknown there. ``site_not_trusted``: the courier answers only with a login
    and its site is not confirmed well enough to send one to it."""

    def __init__(
        self,
        reason: str,
        *,
        login_refused: bool = False,
        login_missing: bool = False,
        proof: str | None = None,
        proof_numbers: list[str] | None = None,
        site_not_trusted: bool = False,
        needs_login: list[str] | None = None,
        needs_host: str | None = None,
        no_online_tracking: str | None = None,
        courier_unreachable: bool = False,
        bot_wall: bool = False,
        token_cap: bool = False,
        network_unreachable: bool = False,
    ) -> None:
        super().__init__(reason)
        #: 2026-12-09: neither the courier's site nor the reference hosts answered: this
        #: machine is offline. The Engine uses no try and asks again in a few minutes.
        self.network_unreachable = network_unreachable
        #: The day's AI token cap stopped the work (2026-12-09): not the courier's fault, so the
        #: Engine does not count it as one of the courier's tries.
        self.token_cap = token_cap
        #: Phase 9: the courier's site did not answer the probe before a timeout repair (A17),
        #: or showed a bot-protection page to every number users wait for (A19). Nothing for
        #: the AI to fix: the Engine pauses the courier instead of counting a try.
        self.courier_unreachable = courier_unreachable
        self.bot_wall = bot_wall
        self.login_refused = login_refused
        self.login_missing = login_missing
        self.proof = proof
        self.proof_numbers = list(proof_numbers or [])
        self.site_not_trusted = site_not_trusted
        #: Phase 6: the courier answers only with a login of these kinds, and none is stored
        #: (the build pauses for it); or it is reached on a host outside its domain (a
        #: platform admin decides).
        self.needs_login = needs_login
        self.needs_host = needs_host
        #: Phase 7.1: the agent found no tracking on a new courier's site ("agent").
        self.no_online_tracking = no_online_tracking
        #: 2026-12-09: the agent's steps ran out without any passing trial, and its checks last
        #: failed this way (``stalled_kind``); None otherwise.
        self.stalled: str | None = None

    @property
    def plain(self) -> bool:
        """An ordinary failure: none of the outcomes the Engine treats in its own way. Only such
        a failure may turn out to be an outage (2026-12-09)."""
        return not (
            self.token_cap or self.courier_unreachable or self.bot_wall or self.login_refused
            or self.login_missing or self.proof or self.site_not_trusted or self.needs_login
            or self.needs_host or self.no_online_tracking or self.network_unreachable
        )  # fmt: skip


@dataclass(frozen=True)
class Published:
    commit_sha: str
    summary: str
    paths: list[str]
    pushed: bool
    #: The pull request that proposes the work (empty in a dry run).
    pull_request: str = ""
    #: A site the system chose was proven by this build's trial: a requester's own number gave
    #: events and the made-up one was "not found" (Phase 9). Only then may the Engine mark it
    #: proven; a build that published without trying a requester's number proves nothing.
    proven: bool = False
    #: DAF Phase 10 (13 record 9): a repair's record: root cause, fail-before/pass-after,
    #: regression tests, script digests. None for a new courier.
    record: dict[str, Any] | None = None


def _script_digest(files: dict[str, str]) -> str:
    """The adapter's script digest: its files, by path, in order."""
    h = hashlib.sha256()
    for path in sorted(files):
        h.update(path.encode() + b"\0" + files[path].encode() + b"\0")
    return "sha256:" + h.hexdigest()


def _adapter_files(ws: Workspace, key: str) -> dict[str, str]:
    """The adapter's current files, by path: what the model may replace."""
    found = {}
    directory = ws.repo / ADAPTERS / key
    for file in sorted(directory.glob("*.py")) if directory.is_dir() else []:
        content = ws.read(f"{ADAPTERS}/{key}/{file.name}")
        if content is not None:
            found[f"{ADAPTERS}/{key}/{file.name}"] = content
    for path in guard.test_paths(key):
        test = ws.read(path)
        if test is not None:
            found[path] = test
    return found


#: A task's sample, kept on this machine for the agent: (name, scrubbed answer, content
#: type, its real tracking number or None).
Sample = tuple[str, Any, str, str | None]


def _number_examples(repo: Path, key: str) -> tuple[str, ...]:
    """The invented numbers the adapter declares (Phase 7), read without importing the AI's
    code; an example that could change the migration's SQL (a quote) is dropped."""
    try:
        source = (repo / ADAPTERS / key / "adapter.py").read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError):
        return ()
    return adapter_number_examples(source)


def _browser_worker(ws: Workspace, key: str) -> list[str]:
    """Moves the courier's worker to the browser image when its adapter uses a browser
    (Review_1 part 3d). Returns the changed path, if any."""
    if not guard.uses_browser(ws.read(f"{ADAPTERS}/{key}/adapter.py") or ""):
        return []
    try:
        changed = use_browser_worker(ws.read(COMPOSE) or "", key)
    except ScaffoldError as error:
        raise TaskFailed(f"the adapter uses a browser, but its worker could not be moved: {error}") from None
    if changed is None:
        return []
    ws.write(COMPOSE, changed)
    return [COMPOSE]


#: Errors of a replay that stopped at the courier's sign-in: the replay gives no real login and
#: answers a sign-in request with the kept page, so an adapter that signs in first cannot get
#: past it. Such a page is checked live by the trial run (its number is one of the trial's).
_SIGN_IN_ERRORS = frozenset({"AuthInvalid", "AuthExpired", "SavedSessionLost", "CredentialDenied"})


def _shape_differs(real: Shape, invented: Shape) -> str | None:
    """What differs between what the adapter made of a kept page and of its invented copy:
    outcomes, error classes, fields and status codes. Counts are ``_count_check``'s."""
    if (real.outcome, real.error) != (invented.outcome, invented.error):
        said = [shape.outcome + (f" ({shape.error})" if shape.error else "") for shape in (real, invented)]
        return f"the adapter gives {said[1]} for it, but {said[0]} for the kept page"
    if real.outcome != "events":
        return None
    if real.fields != invented.fields:
        missing, extra = sorted(real.fields - invented.fields), sorted(invented.fields - real.fields)
        parts = [
            f"missing {', '.join(missing)}" if missing else "",
            f"extra {', '.join(extra)}" if extra else "",
        ]
        return "the events have other fields filled: " + "; ".join(part for part in parts if part)
    if real.statuses != invented.statuses:
        return (
            f"the statuses read are {', '.join(sorted(invented.statuses))}, but "
            f"{', '.join(sorted(real.statuses))} for the kept page"
        )
    return None


def guard_method(ws: Workspace, key: str) -> str:
    """How an adapter reaches its site, when the agent did not say."""
    in_browser = guard.uses_browser(ws.read(f"{ADAPTERS}/{key}/adapter.py") or "")
    return "browser" if in_browser else "scrape"


class Repairer:
    def __init__(
        self,
        settings: Settings,
        model: Model,
        sandbox: Sandbox,
        github: GitHub | None = None,
        engine: EngineClient | None = None,
    ) -> None:
        self._settings, self._model, self._sandbox = settings, model, sandbox
        #: Asks people on the agent's behalf (``ask_person``); none: the agent cannot ask.
        self._engine = engine
        #: DAF Phase 10: the agent's root cause, whether the fix read a number the old adapter
        #: failed on, and the adapter's script digest before the repair (13 record 9).
        self._root_cause: dict[str, str] | None = None
        self._fail_fixed = False
        self._before_digest: str | None = None
        self._task: Task | None = None
        self._proven = False
        #: The work as it was when its trial last passed in this task (2026-12-10): the same
        #: files are accepted again without a new trial (no new question to a person), and the
        #: work is never lost to what the agent did after.
        self._passed: PassedWork | None = None
        self._proof_verdict: tuple[str, list[str]] | None = None
        self._answered_without_data = False
        self._first_sent: set[str] = set()
        #: DAF Phase 4: the stopped lookups already finished from this task's trial.
        self._finished_sent: set[str] = set()
        self._early_sent: set[str] = set()
        self._asker: Asker | None = None
        self._deadline: float | None = None
        #: Opens the pull requests; made from the settings when not given (the tests give one).
        self._github = github
        self._used = model.name
        #: What the last trial run found, for the commit message.
        self._trial_note = "not tried"
        #: What the last trial run counted per real number (events), for the shape check.
        self._trial_counts: dict[str, int] = {}
        #: What the shape check found, for the commit message.
        self._shape_note = "no invented fixture"
        #: What the checks that are no longer required found when the work was accepted
        #: (2026-12-09): fixed words for the commit message and the pull request, and the
        #: details for the agent.
        self._notes: list[str] = []
        self._agent_notes: list[str] = []
        #: The last shape check: each invented fixture, its kept page and both their shapes.
        self._shapes: list[tuple[str, LocalPage, Shape, Shape]] = []
        #: The task's courier is a real one, not on this machine (its answers reach fixtures).
        self._real_courier = False
        #: A new courier that needs its login: its trial must see the adapter send it.
        self._login_needed = False
        #: Where the trial run's requests go; set by the tests (None: the courier itself).
        self.trial_transport: httpx.BaseTransport | None = None
        #: How the probe before a timeout repair reaches the courier (tests set a fake).
        self.probe_transport: httpx.BaseTransport | None = None
        #: 2026-12-09: the well-known hosts asked when the courier does not answer (none: not
        #: asked, as in most tests), how they are reached (tests set a fake), and the courier's
        #: hosts of the task being worked on.
        self.references: list[str] | None = None
        self.reference_transport: httpx.BaseTransport | None = None
        self.courier_hosts: list[str] = []
        #: For a new courier: "api", "scrape" or "browser", as the agent said when its work was
        #: accepted, and the login kinds it named (Phase 6).
        self._built_method: str | None = None
        self._built_kinds: list[str] = []
        #: Phase 6: the credential mode the trial runs proved, the last trial's problems, and
        #: the whole link behind the task (``{{link.full}}``; only in memory).
        self._checked_mode: str | None = None
        self._trial_problems: list[str] = []
        self._link: str | None = None
        #: The task whose work has been pushed: a pull request may exist for it (bug fixes 4b).
        self.pushed_task: str | None = None
        #: The model of the task being worked on, metered against its token budget (Review_1
        #: part 3b); its ``usage`` is reported to the Engine when the task ends.
        self.metered: Metered | None = None

    # ------------------------------------------------------------------ the checks

    @property
    def model(self) -> Model:
        return self._model

    def _python(self, ws: Workspace) -> tuple[str, Path]:
        """The interpreter the checks run with, and the directory tree it lives in."""
        venv = Path(self._settings.ai_repair_adapters_venv or ws.repo / "workers" / ".venv")
        python = venv / "bin" / "python"
        if not python.exists():
            raise TaskFailed("the Python environment for the adapter checks is missing")
        return str(python), venv

    def _run(self, ws: Workspace, arguments: list[str], *, writable: bool = False) -> tuple[bool, str]:
        """One check program in the sandbox, in workers/ of the clone."""
        python, _ = self._python(ws)
        done = self._sandbox.run(
            [python, *arguments], repo=ws.repo, cwd=ws.repo / "workers",
            timeout_s=self._settings.ai_repair_sandbox_timeout_s, writable=writable,
        )  # fmt: skip
        return done.ok, done.output

    def _format(self, ws: Workspace, python_files: list[str]) -> None:
        """ruff format and ruff's safe fixes on the adapter's files: mechanical, and neither runs
        the code it changes. Their outcome is never a reason to refuse the work (2026-12-09)."""
        local = [path.removeprefix("workers/") for path in python_files]
        if not local:
            return
        self._run(ws, ["-m", "ruff", "format", "--no-cache", *local], writable=True)
        self._run(ws, ["-m", "ruff", "check", "--no-cache", "--fix", "--exit-zero", *local], writable=True)

    def _complete_package(self, ws: Workspace, key: str) -> list[str]:
        """The package files the worker needs, written when the agent wrote none (2026-12-09:
        how the adapter is structured is the agent's choice; that it can be started is not):
        ``__init__.py`` exporting the adapter class and ``__main__.py`` that runs it. Only the
        class's name (a Python name read from the code) goes into them."""
        name = guard.adapter_class_name(ws.read(f"{ADAPTERS}/{key}/adapter.py") or "", key)
        if name is None:
            return []
        written = []
        init, main = f"{ADAPTERS}/{key}/__init__.py", f"{ADAPTERS}/{key}/__main__.py"
        if ws.read(init) is None:
            exported = f'from .adapter import {name}\n\n__all__ = ["{name}"]\n'
            ws.write(init, f'"""The {key} adapter."""\n\n{exported}')
            written.append(init)
        if ws.read(main) is None:
            ws.write(
                main,
                f'"""Runs the {key} adapter\'s worker: ``python -m adapters.{key}``."""\n\n'
                "from courier_adapter_sdk import run\n\n"
                f"from .adapter import {name}\n\n"
                'if __name__ == "__main__":\n'
                f"    run({name}())\n",
            )
            written.append(main)
        return written

    def _advisory(
        self, ws: Workspace, key: str, python_files: list[str], before: dict[str, str]
    ) -> tuple[str | None, list[str], list[str]]:
        """ruff, mypy and the adapter's own tests, once the work fetched real data: what they
        found is a note, never a reason to refuse an AI-written adapter (2026-12-09).

        Returns (a failure, notes for the agent, notes for the commit). The failure is only for
        an adapter people wrote (``guard.strict_adapters``): its existing tests must keep
        passing. Test files of this work that fail are left out of the commit (put back as they
        were, or removed when new): the deploy gate and CI run every test file that exists, and
        a failing one would hold every courier's deployment. The commit's notes are fixed words
        and counts only (the output may hold the courier's data)."""
        local = [path.removeprefix("workers/") for path in python_files]
        agent: list[str] = []
        commit: list[str] = []
        # An adapter people wrote stays held to ruff, mypy --strict and its tests (CI and the
        # deploy gate hold it so): for it they are failures, as before.
        strict = key in guard.strict_adapters(ws.repo)
        ruff = ["-m", "ruff", "check", "--no-cache", "--output-format", "concise"]
        ok, output = self._run(ws, [*ruff, *local])
        if not ok and strict:
            return f"ruff check failed:\n{output[-5000:]}", agent, commit
        if not ok:
            found = len([line for line in output.splitlines() if re.match(r"\S+:\d+:\d+: ", line)])
            agent.append(f"ruff check (not required) found:\n{output[-1500:]}")
            commit.append(f"ruff check: {found or 'some'} finding(s)")
        tests = [path for path in guard.test_paths(key) if ws.read(path) is not None]
        local_tests = [path.removeprefix("workers/") for path in tests]
        mypy = ["-m", "mypy", "--cache-dir", "/tmp/mypy", "--no-error-summary"]
        ok, output = self._run(ws, [*mypy, f"adapters/{key}", *local_tests])
        if not ok and strict:
            return f"mypy failed:\n{output[-5000:]}", agent, commit
        if not ok:
            found = len([line for line in output.splitlines() if ": error: " in line])
            agent.append(f"mypy --strict (not required) found:\n{output[-1500:]}")
            commit.append(f"mypy --strict: {found or 'some'} error(s)")
        if not tests:
            return None, agent, commit

        def pytest() -> tuple[bool, str]:
            present = [
                path.removeprefix("workers/") for path in guard.test_paths(key) if ws.read(path) is not None
            ]
            if not present:
                return True, ""
            return self._run(ws, ["-m", "pytest", "-q", "-p", "no:cacheprovider", "--no-header", *present])

        ok, output = pytest()
        if ok:
            commit.append("the adapter's tests pass")
            return None, agent, commit
        if strict:
            return f"pytest failed:\n{output[-5000:]}", agent, commit
        changed = set(ws.changed())
        dropped = [path for path in tests if path in changed]
        for path in dropped:
            ws.discard(path, before.get(path))
        ok, _ = pytest()
        if not ok:
            # The tests from before fail too: the courier changed what they were written for.
            # Kept, they would hold every deployment; the pull request shows them removed.
            for path in guard.test_paths(key):
                if ws.read(path) is not None:
                    ws.discard(path, None)
                    dropped.append(path)
        agent.append(
            "The adapter's tests failed (not required); the failing test files are left out of the "
            f"commit:\n{output[-2000:]}"
        )
        commit.append(
            "the adapter's tests failed, so these test files are left out: " + ", ".join(sorted(set(dropped)))
        )
        return None, agent, commit

    def _leak_check(self, ws: Workspace, paths: list[str]) -> str | None:
        """The choke point's check of the work so far, told to the agent: which file and line
        holds which kind of real data, never the value."""
        for path in sorted(set(paths)):
            problem = ws.leak_in(path)
            if problem is not None:
                return (
                    f"Refused: {problem}. The repository is public: invent it (never copy a real "
                    "tracking number, login, person, place, description or text of a kept page)."
                )
        return None

    def _shape_check(
        self, ws: Workspace, key: str, tools: Toolbox, *, repair: bool
    ) -> tuple[str | None, list[str]]:
        """The kept pages, read by the adapter in the sandbox without the network: each one an
        invented fixture imitates, and in a repair each of the task's recorded answers (the
        pages that broke the adapter) also when nothing imitates it. What the adapter read from
        a kept page is real data the commit may not hold (``add_result_strings``): that is why
        this runs before the leak check.

        An adapter that cannot read a kept page (an error or a crash, not a sign-in it may ask
        for) does not fetch the courier's data: that is returned as the failure. Whether an
        invented copy is read alike is only a note (2026-12-09: fixtures and tests are welcome,
        never required)."""
        pairs = [
            (file, tools.local[page]) for file, page in sorted(tools.imitates.items()) if page in tools.local
        ]
        imitated = {page.name for _, page in pairs}
        alone = (
            [page for name, page in sorted(tools.local.items()) if page.sample and name not in imitated]
            if repair
            else []
        )
        self._shapes = []
        self._shape_note = "no invented fixture"
        if not pairs and not alone:
            return None, []
        python, _ = self._python(ws)
        pages: list[Replayed] = []
        for file, page in pairs:
            invented = ws.read(tools.fixtures[file]) or ""
            ext = file.rsplit(".", 1)[-1]
            invented_kind = {"json": "application/json", "html": "text/html", "xml": "application/xml"}.get(
                ext, "text/plain"
            )
            real = page.file.read_text(encoding="utf-8")
            pages += [
                Replayed(real, page.kind, TRACKING_PLACEHOLDER, page.url_path),
                Replayed(invented, invented_kind, tools.invented_numbers.get(file, TRACKING_PLACEHOLDER),
                         page.url_path),
            ]  # fmt: skip
        pages += [
            Replayed(page.file.read_text(encoding="utf-8"), page.kind, TRACKING_PLACEHOLDER, page.url_path)
            for page in alone
        ]
        in_browser = guard.uses_browser(ws.read(f"{ADAPTERS}/{key}/adapter.py") or "")
        trial = Trial(
            self._sandbox, python, lambda: Net(set()), holds=lambda text: False,
            timeout_s=self._settings.ai_repair_sandbox_timeout_s, browser=in_browser,
        )  # fmt: skip
        shapes = trial.replay(ws.repo, key, pages, tools.login_fields)
        self._shapes = [
            (file, page, shapes[2 * i], shapes[2 * i + 1]) for i, (file, page) in enumerate(pairs)
        ]
        kept_alone = list(zip(alone, shapes[2 * len(pairs) :], strict=False))
        for _, _, kept, _ in self._shapes:
            ws.leaks.add_result_strings(kept.strings)
        for _, kept in kept_alone:
            ws.leaks.add_result_strings(kept.strings)

        def unreadable(page: LocalPage, kept: Shape) -> str | None:
            if kept.outcome not in ("error", "crash") or kept.error in _SIGN_IN_ERRORS:
                return None
            detail = f"\n{kept.detail}" if kept.detail else ""
            return (
                f"The adapter cannot read the kept page local:{page.name} itself: it gives "
                f"{kept.outcome} ({kept.error or '?'}) for it. It is a real answer of the courier, "
                f"so the adapter does not fetch its data yet.{detail}"
            )

        for page, kept in [*((page, kept) for _, page, kept, _ in self._shapes), *kept_alone]:
            problem = unreadable(page, kept)
            if problem is not None:
                return problem, []
        notes: list[str] = []
        compared = 0
        for file, page, kept, copy in self._shapes:
            differs = _shape_differs(kept, copy)
            if differs is not None:
                notes.append(
                    f"the invented fixture {file} is not read like the kept page local:{page.name}: {differs}"
                )
            else:
                compared += kept.outcome == "events"
        if self._shapes:
            self._shape_note = (
                f"{compared} of {len(self._shapes)} invented fixture(s) read like the kept pages"
            )
        return None, notes

    def _operator_address(self, key: str, *, existing: bool) -> str:
        """Where the operator points adapter ``key``'s workers, and so its trial run:
        ``<KEY>_BASE_URL`` in this service's environment, else ``AI_REPAIR_TRIAL_BASE_URL``,
        which applies only to an adapter already in the repository (2026-12-09: a test stack's
        demo site address reached a new courier's trial, so SkyKing's correct adapter was tried
        against the demo site and failed). Empty: the adapter's own address."""
        own = os.environ.get(f"{key.upper()}_BASE_URL", "")
        return own or (self._settings.ai_repair_trial_base_url if existing else "")

    def _count_notes(self) -> list[str]:
        """Invented fixtures with another number of events than the trial counted for the kept
        page's number (a note)."""
        notes = []
        for file, page, real, invented in self._shapes:
            if real.outcome != "events":
                continue
            expected = self._trial_counts.get(page.number or "", real.count)
            if invented.count != expected:
                notes.append(
                    f"the invented fixture {file} gives {invented.count} events; the kept page "
                    f"local:{page.name} it imitates has {expected}"
                )
        return notes

    def _agent_until_accepted(
        self,
        ws: Workspace,
        key: str,
        first_message: str,
        hosts: set[str],
        before: dict[str, str],
        samples: list[Sample],
        login: dict[str, str] | None = None,
        origins: set[tuple[str, int | None]] | None = None,
        cases: list[Case] | None = None,
        *,
        ask_method: bool = False,
        domain: str | None = None,
        verify_site: bool = False,
        site_trusted: bool = False,
        doc_hosts: set[str] | None = None,
        public: Sequence[str] = (),
        work: TaskWork | None = None,
    ) -> tuple[str, list[str]]:
        """The agent works in steps until its work passes the checks. Summary and written paths.

        ``samples`` are kept on this machine for the agent (never committed); it must write
        an invented copy of each (``write_fixture``) that a new test reads.

        ``domain`` (Phase 4): the courier's approved registrable domain; the agent and the trial
        may reach any host under it without secrets, and the code may name such hosts.
        ``verify_site``: the site was approved automatically; the trial adds a made-up number
        that must be answered "not found" (the negative control). ``site_trusted``: the operator
        or a platform admin set the site; a passing trial's results for the requesters' numbers
        go to the users at once (2026-12-09).

        ``work`` (DAF Phase 14): a general task instead of a courier. Its trial does the
        requests with the person's examples (``task_trial``) in place of looking numbers up, and
        nothing of the couriers' proof of a site, kinds of number or logins applies."""
        settings = self._settings
        # The address the trial and the workers use may be set by the operator (below).
        operator = self._operator_address(key, existing=bool(before))
        reached = set(hosts) | {host for host, _ in origins_in(operator)}
        # No address known counts as real too: the check then blocks rather than lets through.
        self._real_courier = not reached or any(not _on_this_machine(host) for host in reached)
        code = "\n".join(text for path, text in before.items() if path.startswith(ADAPTERS))
        net = Net(
            hosts,
            origins_in(code) | (origins or set()),
            max_requests=settings.ai_repair_agent_max_requests,
            domain=domain,
            doc_hosts=doc_hosts,
            read_only=work is not None and work.read_only,
        )
        #: The credential mode the trial runs proved (Phase 6), and the last trial's problems.
        self._checked_mode, self._trial_problems = None, []
        #: What the latest trial says about a site the system chose (``_prove``): a verdict
        #: taken only if the agent gives up with it, never from one draft's trial.
        self._proof_verdict, self._answered_without_data = None, False
        accepted: list[str] = []
        self._trial_counts, self._shapes = {}, []
        ws.leaks.add_numbers(case.number for case in cases or [])
        progress = TrialProgress()
        probe = probe_number(cases or []) if ask_method and work is None else None
        examples = work.private if work is not None else []
        if work is not None:
            # What the person approved is in the task's files: public, whatever the site shows.
            ws.leaks.add_public([taskspec.task_json(work.spec), taskspec.service_json(work.spec)])
            ws.leaks.add_result_strings(examples)
        if probe is not None:
            # Real to the courier's eyes as any number sent: never in what is committed.
            ws.leaks.add_numbers([probe])
        # The key and the hosts are in every path and address of the work: no leak in them.
        ws.leaks.add_hosts({key} | reached | {host for host, _ in origins or set()})

        def verify(saved: list[str]) -> str | None:
            """The gate (2026-12-09): the work must fetch the courier's real data and keep the
            security rules; how it is built is the agent's choice. In order: the package files
            the worker needs (written when missing), the formatter, the code rules on every file
            (``guard.check_proposal``: security only), the leak check, the trial run against the
            courier, the leak check again (the trial read more of the courier). Then, never a
            reason to refuse an AI-written adapter, notes: ruff, mypy, the adapter's tests (a
            failing test file is left out of the commit), how fixtures and tests are built."""
            tried_and_passed = [False]
            if tools.keep_passed and self._passed is not None:
                self._restore_passed(ws, key, tools)
            paths = [path for path in ws.changed() if guard.kind_of(path, key)]
            if not paths:
                return nothing_written(key)
            self._complete_package(ws, key)
            paths = [path for path in ws.changed() if guard.kind_of(path, key)]
            present = [path for path in paths if ws.read(path) is not None]
            self._format(ws, present)
            try:
                files = [ProposedFile(path, ws.read(path) or "") for path in present]
                guard.check_proposal(files, key, hosts, before=before, origins=origins, domain=domain)
            except Rejected as error:
                return f"rejected by the code rules: {error}"
            if work is not None:
                sources = [ws.read(path) or "" for path in self._sources(ws, key)]
                if (missing := last_step_missing(work.spec, sources)) is not None:
                    return f"rejected by the code rules: {missing}"
                for path in paths:
                    if ("/tests/" in path or "fixtures" in path) and work.copied_example(ws.read(path) or ""):
                        return (
                            f"rejected by the code rules: {path} holds a value of the person's example. "
                            "Invent other values for tests and fixtures"
                        )
            written = [*paths, *tools.fixtures.values()]
            # Before the leak check: what the adapter reads from a kept page is real data too.
            failed, shape_notes = (
                self._shape_check(ws, key, tools, repair=bool(before)) if work is None else (None, [])
            )
            if failed is None:
                failed = self._leak_check(ws, written)
            if failed is None:
                now = self._work_files(ws, key, tools)
                if self._passed is not None and self._passed.digest == _digest(now):
                    # The very files whose trial passed: not tried again, and no person asked
                    # again (2026-12-10).
                    log.info("trial_reused", adapter=key)
                    self._trial_note = self._passed.trial_note
                else:
                    tools.after_pass = None
                    failed = try_live() if work is None else try_task(work)
                    if failed is None and settings.ai_repair_trial:
                        # Kept as the files stand at the end of these checks (below).
                        tried_and_passed[0] = True
                        result = " and the user has their result" if self._first_sent else ""
                        tools.after_pass = AFTER_PASS.format(result=result)
                    elif failed is not None and self._passed is not None:
                        failed += KEEP_PASSED_NOTE
            if failed is None:
                failed = self._leak_check(ws, written)
            if failed is not None:
                return failed
            new_tests = [file for file, page in tools.imitates.items() if tools.local[page].sample]
            structure = (
                guard.structure_notes(files, key, before=before, fixtures=saved, new_test_fixtures=new_tests)
                if work is None
                else []
            )
            failed, agent_notes, commit_notes = self._advisory(ws, key, present, before)
            if failed is not None:
                return failed
            self._notes = structure + commit_notes + ([self._shape_note] if self._shapes else [])
            self._agent_notes = structure + shape_notes + self._count_notes() + agent_notes
            accepted[:] = [path for path in ws.changed() if guard.kind_of(path, key)]
            if tried_and_passed[0]:
                # After the notes: a failing test file they left out is out of this version too.
                self._passed = PassedWork(self._work_files(ws, key, tools), self._trial_note)
            return None

        def try_task(work: TaskWork) -> str | None:
            """The trial run of a general task (see ``task_trial``)."""
            if not settings.ai_repair_trial:
                self._trial_note = "not tried (switched off)"
                return None
            python, _ = self._python(ws)
            base = operator
            extra = origins_in(base)
            in_browser = guard.uses_browser(ws.read(f"{ADAPTERS}/{key}/adapter.py") or "")
            allowance = settings.ai_repair_trial_max_requests * (4 if in_browser else 1)
            trial = TaskTrial(
                self._sandbox, python,
                lambda: Net(
                    hosts | {host for host, _ in extra}, origins_in(code) | (origins or set()) | extra,
                    max_requests=min(allowance, 200), domain=domain,
                    secret_hosts=hosts | {host for host, _ in extra} | net.secret_hosts,
                ),
                fill=tools.fill, hide=tools.hide, holds=tools.holds_login,
                timeout_s=settings.ai_repair_sandbox_timeout_s,
                transport=self.trial_transport, env={f"{key.upper()}_BASE_URL": base} if base else None,
                browser=in_browser, ask=tools.ask_for_trial, why_not_asked=tools.why_not_asked,
            )  # fmt: skip
            report = trial.run_tasks(ws.repo, key, work, new=not before)
            self._trial_problems = list(report.problems)
            progress.record(report.read, passed=report.ok)
            ws.leaks.add_result_strings(report.strings)
            if report.behind_bot_wall:
                log.warning("bot_wall", adapter=key)
                raise TaskFailed("the website blocks automated visitors", bot_wall=True)
            self._trial_note = report.note() + (
                " (the site could not always be asked)" if report.inconclusive else ""
            )
            log.info("trial_run", adapter=key, ok=report.ok, result=report.note()[:300])
            if report.ok:
                self._fail_fixed = bool(before) and report.read > 0
                return None
            return "The checks pass, but the trial run failed:\n- " + "\n- ".join(report.problems)

        def try_live() -> str | None:
            """The trial run: the adapter looks up real numbers once (see ``trial``)."""
            if not settings.ai_repair_trial:
                self._trial_note = "not tried (switched off)"
                return None
            tried = list(cases or [])
            for number in tools.numbers:
                if all(case.number != number for case in tried):
                    tried.append(Case(number, "agent"))
            if not tried:
                # An adapter that never read the courier is not proposed (bug fixes 2026-12-06:
                # one went into a pull request as "not tried" and failed its first lookup).
                self._trial_note = "not tried (no tracking number to try)"
                return (
                    "The checks pass, but the adapter was never tried against the courier: no "
                    "tracking number is known. Look one up yourself first (a test number from the "
                    "notes, or one shown on the courier's site), then finish again."
                )
            python, _ = self._python(ws)
            # The address the workers use, if the operator points them elsewhere: the trial
            # goes there too. Set by the operator, so it counts as approved.
            variable = f"{key.upper()}_BASE_URL"
            base = operator
            extra = origins_in(base)
            reach, reach_origins = (
                hosts | {host for host, _ in extra},
                origins_in(code) | (origins or set()) | extra,
            )
            # A browser adapter's page asks for its scripts and data too (Review_1 part 3d).
            in_browser = guard.uses_browser(ws.read(f"{ADAPTERS}/{key}/adapter.py") or "")
            allowance = settings.ai_repair_trial_max_requests * (4 if in_browser else 1)
            tried = tried[:4]
            if verify_site or not before:
                # The negative control, for every new courier (2026-12-09): a number of the same
                # shape nobody sent, which the site must answer "not found" (an echo site, or an
                # adapter that reads a "no record" page as an event, answers it with data).
                try:
                    # The same made-up number in every trial of this task (2026-12-09: drawn
                    # anew each time, it hit a real parcel in some trials and not in others,
                    # and a passed build flipped to "a site that answers anything").
                    task_id = self._task.id if self._task is not None else ""
                    invented = invented_like(
                        tried[0].number, [case.number for case in tried] + [probe or ""],
                        seed=f"{task_id}:{tried[0].number}",
                    )  # fmt: skip
                except ValueError:
                    # A number with neither digits nor letters to vary: nothing to make it from.
                    # A chosen site is then never proven (``_prove`` needs the control).
                    log.warning("negative_control_not_made", adapter=key)
                else:
                    known = [case.number for case in tried] + [invented]
                    implausible = implausible_like(tried[0].number, known)
                    ws.leaks.add_numbers([invented, *([implausible] if implausible else [])])
                    tried = with_negative_control(tried, invented, implausible)
            # Secrets go where the agent saw the courier's own page send them (``secret_hosts``,
            # learned in the browser), and to the approved hosts; the domain's other hosts get
            # requests without them.
            trial = Trial(
                self._sandbox, python,
                lambda: Net(
                    reach, reach_origins, max_requests=min(allowance, 200), domain=domain,
                    secret_hosts=reach | net.secret_hosts,
                ),
                fill=tools.fill, hide=tools.hide, holds=tools.holds_login,
                timeout_s=settings.ai_repair_sandbox_timeout_s,
                transport=self.trial_transport, env={variable: base} if base else None,
                browser=in_browser, ask=tools.ask_for_trial, why_not_asked=tools.why_not_asked,
            )  # fmt: skip
            ws.leaks.add_numbers(case.number for case in tried)
            report = trial.run(
                ws.repo, key, tried, tools.login_fields, new=not before, login_needed=self._login_needed
            )
            if (self._proven or progress.passed) and after_a_pass(report):
                log.info("control_doubt_after_proof_ignored", adapter=key)
            self._trial_problems = list(report.problems)
            progress.record(report.read, passed=report.ok)
            # The first result's strings are real data too: never committed (as the report's).
            ws.leaks.add_result_strings(report.strings)
            if report.behind_bot_wall:
                # Not the agent's to get past (Phase 9, A19): the courier is told about plainly.
                log.warning("bot_wall", adapter=key)
                raise TaskFailed("the courier's website blocks automated tracking", bot_wall=True)
            proof_note = self._prove(key, tried, report) if verify_site else None
            self._share_trusted(
                report, cases or [], new=not before, verify_site=verify_site, trusted=site_trusted
            )
            self._trial_counts = dict(report.counts)
            self._trial_note = report.note() + (
                " (the courier could not always be asked)" if report.inconclusive else ""
            )
            log.info("trial_run", adapter=key, ok=report.ok, result=report.note()[:300])
            if report.ok:
                # 12 G6 on real data: the fixed adapter read a number the old one failed on.
                self._fail_fixed = any(expect == "failed" and events > 0 for expect, events in report.found)
                self._finish_lookups(report)
            if report.ok and ask_method:
                return self._check_credential_claim(trial, ws, key, tried, tools, report)
            if report.ok:
                return None
            return (
                "The checks pass, but the trial run against the courier failed:\n- "
                + "\n- ".join(report.problems)
                + (f"\n{proof_note}" if proof_note else "")
                + "\nWhat each number gave: "
                + report.note()
            )

        browser = Browser(net) if settings.ai_repair_agent_browser else None
        tools = Toolbox(
            ws, key, net, verify, browser=browser, login=login, ask_method=ask_method,
            known_numbers=[*(case.number for case in cases or []), *examples],
            task_mode=work is not None,
            asker=self._asker, deadline=self._deadline, real=self._real_courier, link=self._link,
            new_courier=ask_method,
            requester_numbers=[case.number for case in cases or [] if case.expect == "requester"],
            proven=lambda: self._proven, probe=probe, on_data=self._send_early_result,
            advice=lambda: list(self._agent_notes),
            public=[*hosts, *(f"{host}:{port}" for host, port in origins or set()), *(public or ()),
                    *([domain] if domain else [])],
            querier=self._querier(),
            recorder=Recorder(
                recordings_dir(settings.ai_repair_work_dir), key,
                purpose="first_run" if not before else "recovery",
            ),
        )  # fmt: skip
        try:
            for name, body, kind, number in samples:
                tools.keep_local(name, body, kind, number=number, url_path=None, sample=True)
        except BadAction as error:
            tools.close()
            raise TaskFailed(f"the task's sample could not be kept: {error}") from None
        model = self.metered if self.metered is not None else self._model
        agent = Agent(
            model, prompts.AGENT_SYSTEM if work is None else task_prompts.SYSTEM,
            max_steps=settings.ai_repair_agent_max_steps,
            ceiling=settings.ai_repair_agent_step_ceiling, improving=progress.improving,
            only_lint_left=lambda: tools.only_lint_left,
            go_on=work.go_on if work is not None else None,
        )  # fmt: skip
        if work is None:
            task_text = prompts.agent_task(first_message, hosts, browser=browser is not None, domain=domain)
        else:
            about = task_prompts.reach(tuple(hosts), browser=browser is not None)
            task_text = f"{first_message}\n\n{about}"
        if tools.login_fields:
            task_text += "\n\n" + LOGIN_NOTE.format(fields=", ".join(tools.login_fields))
        if self._asker is not None:
            task_text += "\n\n" + (ASK_NOTE if work is None else task_prompts.ASK_NOTE)
        if self._real_courier:
            task_text += "\n\n" + (REAL_COURIER_NOTE if work is None else task_prompts.PEOPLE_NOTE)
        if probe is not None:
            task_text += "\n\n" + NOT_FOUND_PROBE_NOTE.format(number=probe)
        task_text += kind_note(cases or [])
        if operator and not {host for host, _ in origins_in(operator)} <= set(hosts):
            task_text += "\n\n" + TRIAL_ADDRESS_NOTE.format(
                address=operator, variable=f"{key.upper()}_BASE_URL"
            )
        try:
            summary = agent.run(
                tools.hide(task_text), tools, label=key, brief=tools.hide(prompts.brief(task_text))
            )
        except AgentGaveUp as error:
            kept = self._kept_passed(ws, key, tools, error)
            if kept is not None:
                summary = kept
            else:
                failed = self._gave_up(error, verify_site=verify_site, ask_method=ask_method)
                if failed.plain and tools.stalled is not None:
                    # The same failure several checks in a row (2026-12-09: one build ran its
                    # trial 18 times into "the adapter could not be run", 1.1M tokens).
                    log.warning("build_stalled", adapter=key, stalled=tools.stalled, steps=agent.steps)
                    failed.stalled = tools.stalled
                elif not progress.passed and failed.plain and str(error).startswith("not finished after"):
                    # No trial passed in this build: how its checks last failed, so that the
                    # Engine does not start a third build that ends the same way (2026-12-09).
                    failed.stalled = stalled_kind(tools.last_check)
                raise failed from None
        finally:
            self._used = agent.used
            self._root_cause = tools.root_cause
            self._built_method = tools.method
            self._built_kinds = list(tools.credential_kinds)
            # The task's real end: a run that passed a trial once and then gave up, or stopped
            # for a login, is not a successful recording.
            ended_well = sys.exc_info()[0] is None and progress.passed and not tools.stopped_short()
            recorded = self._close_recording(tools, agent, passed=ended_well)
            tools.close()
        if tools.needs_login is not None:
            log.warning("needs_login", adapter=key, kinds=tools.needs_login, steps=agent.steps)
            raise TaskFailed("the courier needs a login", needs_login=list(tools.needs_login))
        if tools.needs_host is not None:
            log.warning("needs_host", adapter=key, host=tools.needs_host, steps=agent.steps)
            raise TaskFailed(
                "the courier is reached on a host outside its domain", needs_host=tools.needs_host
            )
        if tools.no_tracking is not None:
            log.warning("no_online_tracking", adapter=key, steps=agent.steps)
            if work is not None:
                # Shown to the person who asked, as it is.
                raise TaskFailed(tools.no_tracking, no_online_tracking="agent")
            raise TaskFailed(
                f"the courier has no online tracking: {tools.no_tracking}", no_online_tracking="agent"
            )
        if tools.login_refused is not None:
            log.warning("login_refused", adapter=key, steps=agent.steps)
            raise TaskFailed(
                f"the courier refused the stored login: {tools.login_refused}", login_refused=True
            )
        log.info("agent_finished", adapter=key, steps=agent.steps, model=self._used)
        if recorded is not None and work is None:
            self._write_script(ws, key, tools, model, recorded)
        # The model's words go into the commit message and the pull request: a login it read
        # (or was steered into writing) is hidden there too (bug fixes 6a), a number masked,
        # and a summary holding other real data is not used at all (the choke point would
        # refuse the whole work for it).
        # A NUL would end the commit message early (or the Git call itself), and stands for the
        # commit's id in the pull request's body (COMMIT_SLOT).
        summary = ws.leaks.mask(tools.hide(tools.invent(summary))).replace("\x00", "")
        held = ws.leaks.find(summary)
        if held is not None:
            summary = f"(the model's summary is not shown: it held {held})"
        return summary, [*accepted, *tools.fixtures.values()]

    def _work_files(self, ws: Workspace, key: str, tools: Toolbox) -> dict[str, str | None]:
        """The adapter's changed files and the invented fixtures, as they are now: ``None`` for
        one removed (a deletion is part of the version, and of its digest)."""
        paths = {path for path in ws.changed() if guard.kind_of(path, key)} | set(tools.fixtures.values())
        return {path: ws.read(path) for path in sorted(paths)}

    def _sources(self, ws: Workspace, key: str) -> list[str]:
        """The adapter's Python files as they are now."""
        folder = ws.repo / ADAPTERS / key
        return [f"{ADAPTERS}/{key}/{file.name}" for file in sorted(folder.glob("*.py")) if file.is_file()]

    def _restore_passed(self, ws: Workspace, key: str, tools: Toolbox) -> None:
        """Puts the work back as it was when its trial passed (``_passed``). A file changed
        since that the passing version had left alone goes back to the last commit's content
        (removed only when it is new): a repair's existing file is never deleted (review of
        2026-12-10). Files of the passing version are written back, or removed if it had."""
        assert self._passed is not None
        kept = self._passed.files
        for path in self._work_files(ws, key, tools):
            if path not in kept:
                ws.discard(path, ws.committed(path))
        for path, text in kept.items():
            ws.discard(path, text)
        log.info("passed_version_restored", adapter=key, files=len(kept))

    def _kept_passed(self, ws: Workspace, key: str, tools: Toolbox, error: AgentGaveUp) -> str | None:
        """When the agent gives up (out of steps, stalled, a person who never answers) after
        a version of its work passed the trial: that version, restored and checked again (its
        trial not repeated), so the work is never lost (2026-12-10). The summary, or None."""
        if self._passed is None:
            return None
        tools.keep_passed = True
        try:
            problem = tools.verify_now()
        finally:
            tools.keep_passed = False
        if problem is not None:
            log.warning("passed_version_not_kept", adapter=key, problem=problem.splitlines()[0][:200])
            return None
        log.info("passed_version_kept", adapter=key, reason=str(error).split(":", 1)[0][:80])
        if tools.method is None:
            tools.method = tools.method_from_code()
        return "the version of the adapter that passed its trial (the agent stopped working on it after)"

    def _gave_up(self, error: AgentGaveUp, *, verify_site: bool, ask_method: bool) -> TaskFailed:
        """What the agent giving up means. For a site the system chose that is not proven:
        the verdict of the agent's last trial, never of an earlier draft's (review of Phase 9:
        a half-written adapter's "not found", or an empty template read as an event, decided
        about the site). A site that was never asked, or answered only inconclusively (slow,
        down), is no verdict: an ordinary failed try, and its host is not given up."""
        if verify_site and not self._proven:
            verdict = self._proof_verdict
            if verdict is not None:
                word, numbers = verdict
                return TaskFailed(
                    f"the chosen site was not proven ({word.replace('_', ' ')}): {error}",
                    proof=word,
                    proof_numbers=numbers or None,
                )
            if self._answered_without_data:
                return TaskFailed(
                    f"the chosen site was not proven (no events for the requester's number): {error}",
                    proof="no_events",
                )
        if ask_method and any(p.startswith(NO_DATA_FOR_NUMBER) for p in self._trial_problems):
            # Phase 6: the user's number never gave data; "not found" is not enough.
            return TaskFailed("no tracking data for the user's number")
        return TaskFailed(str(error))

    def _prove(self, key: str, tried: list[Case], report: Report) -> str | None:
        """The proof of a site the system chose (Phase 9, 1.4), from one trial run. Returns a
        note for the agent when the trial speaks against the site, and keeps it as the verdict
        (``_proof_verdict``) taken only if the agent gives up with it: one draft's bug (a wrong
        form field, an empty template read as an event) must never decide about the site
        (review of Phase 9), so the agent gets the same feedback as for any trial problem.

        1. A requester's number gave events and the made-up number was "not found" both times:
           proven; the first result is sent to the Engine at once (the user sees it).
        2. The made-up number gave data (first or last ask): ``site_answers_anything``.
        3. Every requester's number was "not found": ``number_unknown``.
        4. The requester's numbers were asked and answered (never inconclusive, never a crash)
           without events: ``no_events`` if the agent gives up.
        Anything else (errors, crashes, an unreachable courier) is no verdict on the site."""
        requester = [case.number for case in tried if case.expect == "requester"]
        outcomes = [report.requester_outcomes.get(number) for number in requester]
        found = [
            number
            for number in requester
            if report.requester_outcomes.get(number) == "events" and report.counts.get(number, 0) >= 1
        ]
        self._proof_verdict = None
        self._answered_without_data = False
        if report.control_data:
            log.info("proof_doubt", adapter=key, proof="site_answers_anything")
            self._proof_verdict = ("site_answers_anything", [])
            return CONTROL_DATA_NOTE
        # A made-up number answered "not found" (review of 2026-12-10): one that met a code or
        # a CAPTCHA, or got another shipment's data, is no doubt about the site, but no proof
        # either. Without a proof the site stays unproven: no result goes to the users early,
        # and the pull request waits for the owner, as for any unproven site.
        controlled = report.controls_passed >= 1
        if found and controlled and not report.site_unverified:
            if not self._proven:
                self._proven = True
                log.info("site_proven", adapter=key)
            self._send_first_results(report, set(found))
            return None
        if requester and not report.site_unverified and all(o == "not_found" for o in outcomes):
            log.info("proof_doubt", adapter=key, proof="number_unknown")
            self._proof_verdict = ("number_unknown", requester)
            return NUMBER_UNKNOWN_NOTE
        # Each requester's number answered (an error, a crash or a slow courier is no answer).
        self._answered_without_data = bool(requester) and all(o in ("not_found", "events") for o in outcomes)
        return None

    @staticmethod
    def offline(task: Task, repairer: Repairer) -> bool:
        """Whether a failed build or repair failed only because this machine is offline: the
        courier's hosts (when known) and the reference hosts all unanswered (2026-12-09)."""
        try:
            return _offline(repairer)
        except Exception as error:  # never turns a failure into a crash
            log.warning("offline_check_failed", task=task.id, error=type(error).__name__)
            return False

    #: Recordings kept on this machine (the newest).
    KEPT_RECORDINGS = 50

    def _close_recording(self, tools: Toolbox, agent: Agent, *, passed: bool) -> Path | None:
        """DAF Phase 6 (M13): writes the run's recording bundle on this machine and logs its
        G1 result (never a value). A refused bundle (a value survived) is not written. Never
        fatal: a lost recording never fails the task (it runs while the task ends). The bundle's
        folder when the courier's lifecycle now waits for its script-writer (DAF Phase 12)."""
        try:
            return self._write_recording(tools, agent, passed=passed)
        except Exception as error:
            log.warning("recording_failed", error=type(error).__name__)
            return None

    #: The script-writer's session: at most this many steps, and only with this long left.
    WRITER_STEPS = 25
    WRITER_NEEDS_S = 10 * 60
    #: Its own limit, and what is left of the task's time after it (to publish the work).
    WRITER_LIMIT_S = 15 * 60
    WRITER_LEAVES_S = 5 * 60
    #: What a trial leaves behind, put back when the writer's version is dropped.
    _TRIAL_STATE = (
        "_trial_note", "_trial_counts", "_trial_problems", "_checked_mode", "_proof_verdict",
        "_answered_without_data", "_notes", "_agent_notes", "_shapes", "_shape_note", "_fail_fixed",
    )  # fmt: skip

    def _write_script(self, ws: Workspace, key: str, tools: Toolbox, model: Model, folder: Path) -> None:
        """DAF Phase 12 (12 §5): the script-writer's session over the recording just made. It ties
        the recording to the adapter; a change it makes is kept only when it passes the same
        checks and trial as any other, and is never made when the trial would have to ask a
        person again. Whatever goes wrong here, the version whose trial passed is handed in."""
        passed = self._passed
        if passed is None:
            return
        if self._deadline is not None and self._deadline - time.monotonic() < self.WRITER_NEEDS_S:
            log.info("script_writer_skipped", adapter=key, reason="no_time")
            return
        writer: WriterTools | None = None
        before = _digest(self._work_files(ws, key, tools))
        kept = {name: shallow_copy(getattr(self, name)) for name in self._TRIAL_STATE}
        try:
            stop_at = time.monotonic() + self.WRITER_LIMIT_S
            if self._deadline is not None:
                stop_at = min(stop_at, self._deadline - self.WRITER_LEAVES_S)
            writer = WriterTools(
                ws, key, folder, tools.hide, writable=not tools.people_asked, stop_at=stop_at
            )
            agent = Agent(model, writer.system(), max_steps=self.WRITER_STEPS)
            try:
                agent.run(f"Courier task: {key}. Start with the recording.", writer, label=f"{key}:script")
            except AgentGaveUp as error:
                log.warning("script_writer_gave_up", adapter=key, reason=str(error)[:120])
            log.info("script_writer_finished", adapter=key, steps=agent.steps)
        except Exception as error:  # the task's work is proven: nothing here may lose it
            log.warning("script_writer_failed", adapter=key, error=type(error).__name__)
        try:
            if _digest(self._work_files(ws, key, tools)) != before:
                self._keep_or_drop(ws, key, tools, passed, kept)
        finally:
            if writer is not None:
                self._report_script(writer, folder)

    def _keep_or_drop(
        self, ws: Workspace, key: str, tools: Toolbox, passed: PassedWork, kept: dict[str, Any]
    ) -> None:
        """The script-writer changed the adapter: checked and tried like any version, and put
        back as it was unless everything passes, or when no time is left to try it."""
        # What its trial reads is known only to that trial: dropped with the version.
        leaks: dict[str, Any] | None = None
        problem: str | None
        try:
            leaks = deepcopy(vars(ws.leaks))
            if self._deadline is not None and self._deadline - time.monotonic() < self.WRITER_LEAVES_S:
                problem = "no time left to try it"
            else:
                problem = tools.verify_now()
        except Exception as error:
            problem = type(error).__name__
        if problem is None:
            log.info("script_writer_version_kept", adapter=key)
            if self._built_method is not None:
                self._built_method = tools.method_from_code(self._built_method)
            return
        log.warning("script_writer_version_dropped", adapter=key, problem=problem.splitlines()[0][:120])
        self._passed = passed
        self._restore_passed(ws, key, tools)
        if leaks is not None:
            vars(ws.leaks).clear()
            vars(ws.leaks).update(leaks)
        for name, value in kept.items():
            setattr(self, name, value)

    def _report_script(self, writer: WriterTools, folder: Path) -> None:
        """Keeps the coverage map beside the bundle and tells the Engine its counts, checked
        against the adapter as it is handed in. Never fatal."""
        try:
            if writer.coverage is not None:
                writer.coverage = writer.check()
                writer.write_notes()
            report = writer.report()
            if report is None or self._engine is None or self._task is None:
                return
            complete = self._engine.synthesis(self._task, folder.name, report)
            log.info("script_reported", rec=folder.name, complete=complete, steps=report["stepsMapped"],
                     actions=report["actionsMapped"], suspected=len(report["suspected"]))  # fmt: skip
        except Exception as error:
            log.warning("script_not_reported", rec=folder.name, error=type(error).__name__)
        finally:
            writer.close()

    def _write_recording(self, tools: Toolbox, agent: Agent, *, passed: bool) -> Path | None:
        recorder = tools.recorder
        if recorder is None:
            return None
        waits: Path | None = None
        # Counted here, from the model supplier's answers (never the model's own word): the
        # metered model's usage when the task has one, else the steps alone.
        usage: dict[str, Any] = {"steps": agent.steps, "model": str(agent.used)[:80]}
        if self.metered is not None:
            usage["input_tokens"] = int(self.metered.usage.input_tokens)
            usage["output_tokens"] = int(self.metered.usage.output_tokens)
        # Values learned after the last browser action (a late capture or answer) too.
        recorder.deny = tools.deny_values()
        try:
            bundle = recorder.close(outcome="success" if passed else "failure", usage=usage)
        except RecordingRefused as error:
            log.warning("recording_refused", rec=recorder.rec_id, error=str(error)[:200])
            return None
        except Exception as error:  # a disk problem never fails the task
            log.warning("recording_not_written", rec=recorder.rec_id, error=type(error).__name__)
            return None
        failed = [c["name"] for c in bundle["g1"]["criteria"] if not c["pass"]]
        log.info("recording_written", rec=recorder.rec_id, g1=bundle["g1"]["passed"], failed=failed,
                 actions=bundle["counts"]["actions"])  # fmt: skip
        task = self._task
        if self._engine is not None and task is not None:
            try:
                answer = self._engine.recording(task, bundle)
            except EngineUnavailable as error:
                log.warning("recording_not_reported", rec=recorder.rec_id, error=str(error)[:200])
            else:
                if answer is not None:
                    log.info("recording_reported", rec=recorder.rec_id, state=answer.get("state"))
                    if passed and answer.get("state") in (
                        "synthesising", "exploring", "offline_replay",
                    ):  # fmt: skip
                        waits = recorder.root / recorder.rec_id
        try:
            folders = sorted(recorder.root.glob("rec_*"), key=lambda p: p.stat().st_mtime)
            for old in folders[: max(0, len(folders) - self.KEPT_RECORDINGS)]:
                shutil.rmtree(old, ignore_errors=True)
        except OSError:
            pass
        return waits

    def _send_early_result(self, number: str, body: str, content_type: str) -> None:
        """An early first result (2026-12-09): the agent's own request, or the page's request to
        the courier's data source, answered with scans for a requester's number while the site
        was explored. Read by fixed rules (``early``); sent once per number, through the Engine's
        first-result route marked early. Only for a new courier (never a repair of a live one),
        never once a trial's own result went, never shown to the model. Failures are logged."""
        task = self._task
        if self._engine is None or task is None or task.kind != "new_provider":
            return
        if number in self._early_sent or number in self._first_sent:
            return
        events = early.events_from_answer(body, content_type, number)
        if not events:
            return
        self._early_sent.add(number)
        try:
            if self._engine.first_result(task, number, {"events": events}, early=True):
                log.info("early_result_sent", task=task.id, events=len(events))
        except Exception as error:  # a lost early result only means the user waits longer
            log.warning("early_result_not_sent", task=task.id, error=type(error).__name__)

    def _share_trusted(
        self, report: Report, cases: list[Case], *, new: bool, verify_site: bool, trusted: bool
    ) -> None:
        """A new courier at a site the operator or a platform admin set (2026-12-09): nothing to
        prove, so a passing trial's results for the requesters' numbers go to the users at once,
        before the merge. Only the Engine's numbers (``cases``), never the agent's own; never
        for a site the system chose (``_prove`` decides there) or a repair."""
        if not trusted or verify_site or not new or not report.ok:
            return
        self._send_first_results(report, {case.number for case in cases if case.expect == "requester"})

    def _finish_lookups(self, report: Report) -> None:
        """DAF Phase 4 (M9): a repair's candidate fix passed its trial; what it read for the
        "failed" numbers finishes the courier's stopped lookups among them, before the fix
        ships. The Engine checks each checkpoint (the run still stopped for the agent, the
        handoff open, finishing allowed) and ignores the rest. Once per number; never shown
        to the model; failures logged, never fatal (the handoff is then followed up)."""
        task = self._task
        if self._engine is None or task is None or task.kind != "repair":
            return
        numbers = [number for number in report.finished_results if number not in self._finished_sent][:10]
        if not numbers:
            return
        results: list[dict[str, Any]] = [
            {
                "tracking_number": number,
                "events": report.finished_results[number].get("events") or [],
                "shipment": report.finished_results[number].get("shipment"),
            }
            for number in numbers
        ]
        self._finished_sent.update(numbers)
        try:
            finished = self._engine.finished_lookups(task, results)
            if finished:
                log.info("lookups_finished", task=task.id, finished=finished)
        except Exception as error:  # an unfinished lookup is followed up, then escalated
            log.warning("lookups_not_finished", task=task.id, error=type(error).__name__)

    def _send_first_results(self, report: Report, requester: set[str]) -> None:
        """Each requester's first result, once, to the Engine (failures logged, never fatal).
        Only the numbers the Engine sent as the requester's: never the made-up one or one the
        agent found. Never shown to the model or written anywhere here."""
        task = self._task
        if self._engine is None or task is None:
            return
        for number, result in report.first_results.items():
            if number in self._first_sent or number not in requester:
                continue
            self._first_sent.add(number)
            try:
                if self._engine.first_result(task, number, result):
                    # No number or data in the log: the task's id and how many events only.
                    log.info("first_result_sent", task=task.id, events=len(result.get("events") or []))
            except Exception as error:  # a lost first result only means the user waits longer
                log.warning("first_result_not_sent", task=task.id, error=type(error).__name__)

    def _check_credential_claim(
        self, trial: Trial, ws: Workspace, key: str, tried: list[Case], tools: Toolbox, report: Report
    ) -> str | None:
        """Phase 6: the login run passed; whether the courier answers without a login is
        proved by a second run without it (same numbers, no negative control), never taken
        from the agent's word. The agent's claim must be what the runs show."""
        login_ok = report.found_for_requester
        # With no login stored, the first run was already the run without a login (a public
        # courier built from just a name and a number): its result is the bare result.
        bare_ok = login_ok
        if tools.login_fields:
            cases = [case for case in tried if case.expect != "absent"]
            bare = trial.run(ws.repo, key, cases, [], new=False, login_needed=False)
            bare_ok = bare.found_for_requester
            ws.leaks.add_result_strings(bare.strings)
        checked = credential_mode_of(
            login_ok=login_ok, bare_ok=bare_ok, login_stored=bool(tools.login_fields)
        )
        if checked is None:
            return f"{NO_DATA_FOR_NUMBER}: no number a user is waiting for gave tracking events"
        # What the runs show is recorded, whatever the agent claimed (2026-12-09: a wrong claim
        # is no reason to refuse working code).
        self._checked_mode = checked
        claimed = tools.claimed_credential
        if claimed is not None and claimed != checked:
            log.info("credential_claim_corrected", adapter=key, claimed=claimed, checked=checked)
        return None

    # ------------------------------------------------------------------ the two kinds of task

    def _querier(self) -> Callable[[str, dict[str, Any]], dict[str, Any]] | None:
        """A repair's read-only query capability (DAF Phase 10); None for any other task."""
        task, engine = self._task, self._engine
        if task is None or engine is None or task.kind != "repair":
            return None
        return lambda preset, args: engine.query(task, preset, args)

    def _repair_record(self, ws: Workspace, task: Task, paths: list[str]) -> dict[str, Any]:
        """The repair record the Engine writes (03 §9.3, 13 record 9). A cause the agent did not
        give is unknown and unproven; "proven" needs the failure fixed on real data."""
        key = task.adapter_key
        cause = dict(self._root_cause or {})
        if not cause:
            cause = {"category": "unknown", "statement": "The agent gave no root cause.",
                     "confidence": "unproven", "unprovenBecause": "no_time"}  # fmt: skip
        if cause.get("confidence") == "proven" and not self._fail_fixed:
            cause["confidence"] = "probable"
        after = _adapter_files(ws, key)
        record: dict[str, Any] = {
            "rootCause": cause,
            "failBeforePassAfter": self._fail_fixed,
            "regressionTests": sorted({p for p in paths if p.startswith("workers/tests/")})[:20],
            "scriptDigestAfter": _script_digest(
                {p: t for p, t in after.items() if p.startswith(f"{ADAPTERS}/{key}/")}
            ),
            # Published only after the checks and the trial passed.
            "suiteResult": "pass",
        }
        if self._before_digest:
            record["scriptDigestBefore"] = self._before_digest
        return record

    def _repair(
        self, ws: Workspace, task: Task, login: dict[str, str] | None = None
    ) -> tuple[str, list[str], str]:
        key = task.adapter_key
        before = _adapter_files(ws, key)
        if isinstance(task.request.get("task"), dict):
            return self._repair_task(ws, task, before)
        self._before_digest = _script_digest(
            {p: t for p, t in before.items() if p.startswith(f"{ADAPTERS}/{key}/")}
        )
        if f"{ADAPTERS}/{key}/adapter.py" not in before:
            raise TaskFailed(f"the repository has no adapter '{key}'")
        if not task.samples:
            raise TaskFailed("the task came without an answer to repair from")
        hosts = set().union(
            *(guard.hosts_in(text) for path, text in before.items() if path.startswith(ADAPTERS))
        )
        self.courier_hosts = sorted(hosts)
        failures, samples = [], list[Sample]()
        signals: list[tuple[str, str, str]] = []
        # Only timeouts (A17): first ask whether the courier's site answers at all. One that
        # does not is down or blocking us; the adapter is not what is wrong.
        if all(sample.body is None and (sample.signal or "timeout") == "timeout" for sample in task.samples):
            operator = self._operator_address(key, existing=True)
            targets = sorted({host for host, _ in origins_in(operator)} or hosts)
            if targets and not probe(targets, transport=self.probe_transport):
                if self.references and outage.internet_down(
                    self.references, transport=self.reference_transport
                ):
                    # Not the courier: nothing answers (2026-12-09). Its breaker stays shut.
                    raise TaskFailed(
                        "the courier and the reference hosts could not be reached",
                        network_unreachable=True,
                    )
                log.warning("courier_unreachable", adapter=key)
                raise TaskFailed("the courier could not be reached", courier_unreachable=True)
        for sample in task.samples:
            if sample.body is None:
                # A timeout or a sign-in that kept ending (Phase 6): no answer to keep.
                signals.append(
                    (
                        sample.error_class,
                        sample.signal or "timeout",
                        scrub(sample.error_message, sample.tracking_number),
                    )
                )
                continue
            # Kept on this machine for the agent, never committed (the repository is public).
            name, scrubbed = f"unreadable_{sample.id[-12:]}", scrub(sample.body, sample.tracking_number)
            samples.append((name, scrubbed, sample.content_type, sample.tracking_number))
            failures.append(
                (name, sample.error_class, scrub(sample.error_message, sample.tracking_number),
                 prompts.as_text(scrubbed))
            )  # fmt: skip
        # Tests of this adapter kept in a shared file are shown, so they are not lost from view.
        context = {}
        for file in sorted((ws.repo / TESTS).glob("test_*.py")):
            content = ws.read(f"{TESTS}/{file.name}") or ""
            if f"adapters.{key}" in content and f"{TESTS}/{file.name}" not in before:
                context[f"{TESTS}/{file.name}"] = content
        # The courier's domain as a platform admin approved it (the Engine reads it from its row):
        # only when it is a company's own and the code's hosts are under it.
        domain_value = task.request.get("domain")
        domain = (
            domain_value if isinstance(domain_value, str) and psl.acceptable_domain(domain_value) else None
        )
        if domain is not None and not any(psl.under(host, domain) for host in hosts):
            domain = None
        versions = {f"unreadable_{sample.id[-12:]}": sample.adapter_version for sample in task.samples}
        message = prompts.repair(
            key, before, context, failures, hosts, domain=domain, signals=signals,
            versions=versions, running_version=task.adapter_version,
            handoffs=[(h.code, h.wake, json.dumps(h.brief) if h.brief else "") for h in task.handoffs],
        )  # fmt: skip
        cases = [
            Case(n.tracking_number, n.expect, n.events, number_type=n.number_type) for n in task.trial_numbers
        ]
        for sample in task.samples:
            if all(case.number != sample.tracking_number for case in cases):
                # The adapter failed on it: it must now read it or say not found (Phase 8.5).
                cases.append(Case(sample.tracking_number, "failed"))
        summary, paths = self._agent_until_accepted(
            ws, key, message, hosts, before, samples, login, cases=cases, domain=domain
        )
        version = guard.adapter_version(ws.read(f"{ADAPTERS}/{key}/adapter.py") or "") or "?"
        moved = _browser_worker(ws, key)
        return summary, [*paths, *moved], f"AI repair: {key} adapter {version}"

    def _new_provider(
        self, ws: Workspace, task: Task, login: dict[str, str] | None = None
    ) -> tuple[str, list[str], str]:
        try:
            spec = ProviderSpec.from_request(task.request)
            if spec.code != task.adapter_key:
                raise ScaffoldError("the request does not match the task")
            scaffolded = scaffold(ws.repo, spec)
        except ScaffoldError as error:
            raise TaskFailed(f"the provider could not be set up: {error}") from None
        self._login_needed = spec.needs_credential and not spec.login_optional
        required = spec.credential_mode == "required" or (
            not spec.credential_mode and spec.needs_credential and not spec.login_optional
        )
        if required and not login and self._settings.ai_repair_trial:
            # Its adapter signs in with the stored login, and its trial run with it too: without
            # one, every step would be spent in vain (bug fixes 2026-12-06: 40 steps).
            raise TaskFailed(LOGIN_MISSING, login_missing=True)
        key = spec.code
        sample: tuple[str, str] | None = None
        samples: list[Sample] = []
        if spec.sample:
            try:
                body: Any = json.loads(spec.sample)
                kind = "application/json"
            except ValueError:
                body, kind = spec.sample, "text/html" if "<" in spec.sample[:2000] else "text/plain"
            # The trial numbers are the ones the person who added the courier knows: the sample
            # is likely the answer for one of them (bug fixes 9, M13). Kept on this machine for
            # the agent, never committed.
            scrubbed = scrub_all(body, (n.tracking_number for n in task.trial_numbers))
            samples = [("sample", scrubbed, kind, None)]
            sample = ("sample", prompts.as_text(scrubbed))
        reference = {**_adapter_files(ws, _REFERENCE)}
        for path in _SHARED:
            reference[path] = ws.read(path) or ""
        message = prompts.new_provider(
            key, spec.name, spec.method, spec.hosts, spec.needs_credential, spec.notes, sample, reference,
            tracking_url=spec.tracking_url, login_optional=spec.login_optional, domain=spec.domain,
            review_notes=spec.review_notes,
        )  # fmt: skip
        if login:
            message += "\n\n" + prompts.LOGIN_BUILD_START.replace("<key>", key)
        # The exact tracking address (host and port) is reachable even on this machine, but
        # only when written as a local address (IP, localhost): the Engine's API refuses those,
        # so only its operator (a row in the database) can set one. See Net.allowed.
        # From the address's authority only: the whole text could name another origin in its
        # query (5a).
        origin = tracking_origin(spec.tracking_url)
        origins = {origin} if origin is not None else set()
        # A site the system chose is proved with the requesters' numbers (Phase 9); at a site
        # the operator or a platform admin set they are the requesters' too, and their trial
        # results go to the users at once (2026-12-09). Both the task's numbers and the spec
        # must say so: a site found by a search is never trusted without its proof.
        cases = waiting_cases(task, spec)
        summary, paths = self._agent_until_accepted(
            ws,
            key,
            message,
            set(spec.hosts),
            {},
            samples,
            login,
            origins,
            cases,
            ask_method=True,
            domain=spec.domain,
            verify_site=spec.verify_site,
            site_trusted=spec.site_trusted,
            doc_hosts=set(spec.doc_hosts),
            # Never hidden piece by piece (a password holding the courier's name, 2026-12-10).
            public=[spec.name, spec.tracking_url or "", spec.domain or ""],
        )
        # How the courier is tracked is what the adapter does, whatever was said when it was
        # added (usually nothing): the migration records it.
        method = self._built_method or spec.method
        try:
            # What the trial proved (Phase 6), not what the agent said: no trial (switched off)
            # keeps what the Engine knew.
            write_migration(
                ws.repo,
                scaffolded[-1],
                replace(
                    spec,
                    method=method,
                    credential_mode=self._checked_mode or spec.credential_mode,
                    credential_kinds=tuple(self._built_kinds),
                    number_examples=_number_examples(ws.repo, key),
                ),
            )
        except ScaffoldError as error:
            raise TaskFailed(f"the provider could not be set up: {error}") from None
        self._built_method = method
        _browser_worker(ws, key)
        return summary, [*paths, *scaffolded], f"AI: new adapter for {spec.name} ({key})"

    # ------------------------------------------------------------------ general tasks

    @staticmethod
    def _is_task(task: Task) -> bool:
        return task.kind == "new_task" or isinstance(task.request.get("task"), dict)

    def _work(self, task: Task, request: dict[str, Any]) -> TaskWork:
        """What was approved, and the person's examples, from the Engine's message. Checked
        again: it ends up in files."""
        try:
            spec = taskspec.parse(request.get("spec"))
        except taskspec.BadSpec as error:
            raise TaskFailed(f"the approved task cannot be read: {error}") from None
        if spec.id != task.adapter_key:
            raise TaskFailed("the request does not match the task")
        cases = cases_of(spec, request.get("examples"))
        if not cases:
            raise TaskFailed("the request came without an example to try it with")
        engine = self._engine

        files: dict[str, tuple[str, bytes]] = {}
        for case in cases:
            asked = spec.request(case.request)
            for given in asked.file_inputs if asked is not None else ():
                file = case.inputs.get(given)
                if engine is None or not isinstance(file, str) or file in files:
                    continue
                found = engine.example_file(task, file)
                if found is None:
                    raise TaskFailed("the file given as an example was deleted; ask for the task again")
                files[file] = found

        def check(name: str, result: dict[str, Any], given: list[dict[str, Any]]) -> list[str] | None:
            return [] if engine is None else engine.trial_result(task, name, result, given)

        return TaskWork(spec, cases, check, lambda: self._withdrawn(task), files)

    def _withdrawn(self, task: Task) -> bool:
        return self._engine is not None and self._is_task(task) and self._engine.withdrawn(task)

    def take_back(self, task: Task) -> None:
        """Closes the pull request of a task whose person withdrew it while it was proposed."""
        if not self._withdrawn(task):
            return
        prefix = f"{self._settings.ai_repair_branch_prefix}{task.id}-"
        try:
            opened = self.github().open_from(prefix)
            if opened is not None:
                self.github().close_pull_request(opened.number)
                self.github().delete_branch(opened.head)
                log.info("withdrawn_pull_request_closed", task=task.id, pull_request=opened.url)
        except GitHubError as error:
            log.warning("withdrawn_pull_request_not_closed", task=task.id, reason=str(error)[:200])

    def _new_task(self, ws: Workspace, task: Task) -> tuple[str, list[str], str]:
        work = self._work(task, task.request)
        spec, key = work.spec, work.spec.id
        try:
            scaffolded = taskspec.scaffold_task(ws.repo, spec)
        except ScaffoldError as error:
            raise TaskFailed(f"the task could not be set up: {error}") from None
        self.courier_hosts = list(spec.hosts)
        summary, paths = self._agent_until_accepted(
            ws, key, task_prompts.new_task(work), set(spec.hosts), {}, [], ask_method=True,
            domain=taskspec.provider_spec(spec).topology_domain, public=[spec.title], work=work,
        )  # fmt: skip
        method = self._built_method or guard_method(ws, key)
        taskspec.write_method(ws.repo, spec, method)
        _browser_worker(ws, key)
        return summary, [*paths, *scaffolded], f"AI: new task {spec.title} ({key})"

    def _repair_task(self, ws: Workspace, task: Task, before: dict[str, str]) -> tuple[str, list[str], str]:
        request = task.request["task"]
        work = self._work(task, request)
        key = task.adapter_key
        if f"{ADAPTERS}/{key}/adapter.py" not in before:
            raise TaskFailed(f"the repository has no adapter '{key}'")
        self._before_digest = _script_digest(
            {p: t for p, t in before.items() if p.startswith(f"{ADAPTERS}/{key}/")}
        )
        self.courier_hosts = list(work.spec.hosts)
        raw = request.get("failures")
        failures = [
            (str(one.get("class"))[:40], int(one.get("runs") or 0))
            for one in (raw if isinstance(raw, list) else [])
            if isinstance(one, dict)
        ]
        summary, paths = self._agent_until_accepted(
            ws, key, task_prompts.repair(work, before, failures), set(work.spec.hosts), before, [],
            domain=taskspec.provider_spec(work.spec).topology_domain, public=[work.spec.title], work=work,
        )  # fmt: skip
        version = guard.adapter_version(ws.read(f"{ADAPTERS}/{key}/adapter.py") or "") or "?"
        return summary, [*paths, *_browser_worker(ws, key)], f"AI repair: {key} adapter {version}"

    # ------------------------------------------------------------------ entry

    def github(self) -> GitHub:
        if self._github is None:
            settings = self._settings
            self._github = GitHub(
                settings.ai_repair_github_repo,
                settings.ai_repair_github_token.get_secret_value(),
                api_url=settings.ai_repair_github_api_url,
            )
        return self._github

    def _notes_text(self, ws: Workspace) -> str:
        """What the checks that are no longer required found (``_notes``), as lines for the
        commit message and the pull request; a note that holds any of the task's real data is
        left out (the choke point would refuse the whole work for it)."""
        notes = [note for note in self._notes if ws.leaks.find(note) is None]
        if not notes:
            return ""
        return "Notes for the review (not required for the work to be accepted):\n" + "".join(
            f"- {note}\n" for note in notes[:12]
        )

    def _pull_request_body(self, task: Task, summary: str, notes: str = "") -> str:
        """The pull request's text, with ``COMMIT_SLOT`` where the commit's id goes: it is
        checked at the choke point before the commit exists."""
        # The model's words are shown as plain text: in a code block GitHub renders no
        # mention (which would notify someone), link or image (which would load from outside).
        fence = "`" * max(3, 1 + max((len(run) for run in re.findall(r"`+", summary)), default=0))
        quoted = f"{fence}text\n{summary}\n{fence}"
        return (
            "**Written by an AI model; review the diff before merging.**\n\n"
            "The model read web pages and API answers while it worked. Those are not "
            "trusted, so anything below may have been steered by them: judge the code, not the "
            "description. Nothing reaches this device until this pull request is merged; then "
            "the automatic update checks it again (deploy gate, the adapter's tests in a sandbox) "
            "before deploying. Any fixtures are invented; the real answers never left the "
            "service's machine.\n\n"
            f"- task: `{task.id}` ({task.kind}, adapter `{task.adapter_key}`)\n"
            f"- commit: `{COMMIT_SLOT}`\n"
            f"- model: {self._used}\n"
            f"- tried live before proposing: {self._trial_note}\n\n"
            + (
                "This is a new task somebody asked for and approved: `tasks/` says what it promises. Read "
                "what it may do for everybody who uses this system before merging.\n\n"
                if task.kind == "new_task"
                else ""
            )
            + (f"{notes}\n" if notes else "")
            + "The model's own summary (untrusted):\n\n"
            + f"{quoted}\n"
        )

    def _propose(self, ws: Workspace, task: Task) -> str:
        """Pushes the commit to the branch it was cleared for and opens a pull request for it,
        with the title and body cleared with it (checked once more first). Returns the pull
        request's address."""
        settings = self._settings
        cleared = ws.check_cleared()
        branch, title, body = cleared.branch, cleared.title, cleared.body
        # From here a pull request may exist: a stop must not report the task failed, or the
        # pull request is never reported. Left claimed, the next claim finds it (bug fixes 4b).
        self.pushed_task = task.id
        ws.push(branch)
        try:
            pull = self._open_pull_request(branch, settings.ai_repair_push_branch, title, body)
        except GitHubError as error:
            # GitHub may have opened it before the answer was lost (a timeout): then it is
            # reported, not left without a task (bug fixes 4b).
            known_absent = False
            with contextlib.suppress(GitHubError):
                opened = self.github().open_from(branch)
                if opened is not None:
                    return opened.url
                known_absent = True
            # No pull request for it: the branch would stay on GitHub with nobody to review
            # it (bug fixes 9, L39). Only when GitHub said so: if it could not be asked, a
            # pull request may exist, and deleting its branch would close it.
            left = "it is still there"
            if known_absent:
                try:
                    ws.delete_branch(branch)
                    left = "the branch was deleted again"
                except GitError as failed:  # its text never holds the token
                    log.warning(
                        "pushed_branch_not_deleted", task=task.id, branch=branch, error=str(failed)[:300]
                    )
            raise TaskFailed(
                f"the work was pushed to {branch}, but no pull request could be opened: {error}; {left}"
            ) from None
        return pull.url

    #: Tries at opening a pull request when GitHub could not be reached, and the pause between
    #: them: one network drop left pushed work without a pull request (2026-12-07), and a
    #: person then merged its branch by hand, past the review flow.
    PULL_REQUEST_TRIES = 3
    pull_request_wait_s = 15.0

    def _open_pull_request(self, branch: str, base: str, title: str, body: str) -> PullRequest:
        """Opens the pull request, trying again while GitHub cannot be reached. Before each new
        try it asks whether the last one was opened after all (the answer may have been lost),
        so it never opens two."""
        for attempt in range(self.PULL_REQUEST_TRIES):
            try:
                return self.github().open_pull_request(head=branch, base=base, title=title, body=body)
            except GitHubError as error:
                if error.status is not None or attempt == self.PULL_REQUEST_TRIES - 1:
                    raise
            time.sleep(self.pull_request_wait_s)
            with contextlib.suppress(GitHubError):
                opened = self.github().open_from(branch)
                if opened is not None:
                    return opened
        raise AssertionError("unreachable")  # pragma: no cover

    def earlier_proposal(self, task: Task) -> Published | None:
        """The pull request an earlier claim of this task opened, if the Engine never heard of
        it (the service stopped, or the Engine was unreachable, after it was opened). The task
        is then reported with it instead of being done a second time (bug fixes 2, item 9).
        Raises ``TaskFailed`` when a person already closed that pull request without merging,
        or when GitHub cannot be asked (doing the work again could open a second one)."""
        if task.attempts <= 1 or self._settings.ai_repair_dry_run:
            return None
        prefix = f"{self._settings.ai_repair_branch_prefix}{task.id}-"
        try:
            github = self.github()
            pull = github.open_from(prefix) or next(iter(github.closed_merged(prefix)), None)
            if pull is None and github.closed_unmerged(prefix):
                raise TaskFailed(
                    "a pull request of an earlier attempt at this task was closed without being merged"
                )
        except GitHubError as error:
            raise TaskFailed(f"GitHub could not be asked about earlier work on this task: {error}") from None
        if pull is None:
            return None
        if not pull.sha:
            # Its commit is what the Engine checks every later report against (bug fixes 3b).
            raise TaskFailed(f"GitHub did not say which commit the earlier pull request proposes: {pull.url}")
        log.info("earlier_pull_request_found", task=task.id, pull_request=pull.url)
        summary = f"Proposed by an earlier attempt at this task.\n\nPull request: {pull.url}"
        return Published(pull.sha, summary, [], pushed=True, pull_request=pull.url)

    def process(
        self, task: Task, *, login: dict[str, str] | None = None, link: str | None = None
    ) -> Published:
        """Does one task. Raises ``TaskFailed`` (or a model / Git error) when it cannot be done.
        ``link`` (Phase 6): the whole link behind the task, filled into ``{{link.full}}``."""
        self.pushed_task = None
        self._link = link
        #: Phase 9: the task (its first results go to the Engine), whether its chosen site was
        #: proven, and which first results were sent.
        self._task = task
        self._proven = False
        self._passed = None
        self._proof_verdict, self._answered_without_data = None, False
        self._first_sent = set()
        self._early_sent = set()
        self._finished_sent = set()
        self._root_cause = None
        self._fail_fixed = False
        self._before_digest = None
        requested_hosts = task.request.get("hosts") if task.kind == "new_provider" else None
        self.courier_hosts = (
            [str(h) for h in requested_hosts if isinstance(h, str)][:5]
            if isinstance(requested_hosts, list)
            else []
        )
        self._asker = TaskQuestions(self._engine, task) if self._engine is not None else None
        self._deadline = time.monotonic() + TASK_DEADLINE_S
        self.metered = Metered(self._model, task.token_budget)
        if not guard.valid_key(task.adapter_key):
            raise TaskFailed("the task names an adapter key that is not valid")
        if task.adapter_key in guard.PROTECTED:
            raise TaskFailed(f"the '{task.adapter_key}' adapter is maintained by people, not by the AI")
        earlier = self.earlier_proposal(task)
        if earlier is not None:
            return earlier
        settings = self._settings
        ws = Workspace(
            settings.repo_url(),
            settings.ai_repair_push_branch,
            settings.ai_repair_work_dir,
            token=settings.ai_repair_github_token.get_secret_value(),
            name=settings.ai_repair_git_name,
            email=settings.ai_repair_git_email,
        )
        stage = "clone"
        try:
            base = ws.clone()
            stage = "the agent's work"
            self._trial_note, self._built_method, self._real_courier = "not tried", None, False
            self._shape_note, self._shapes = "no invented fixture", []
            self._notes, self._agent_notes = [], []
            self._login_needed = False
            self._checked_mode, self._built_kinds, self._trial_problems = None, [], []
            log.info("task_started", task=task.id, kind=task.kind, adapter=task.adapter_key, base=base[:12])
            if task.kind == "repair":
                summary, paths, title = self._repair(ws, task, login)
            elif task.kind == "new_provider":
                summary, paths, title = self._new_provider(ws, task, login)
            elif task.kind == "new_task":
                summary, paths, title = self._new_task(ws, task)
            else:
                raise TaskFailed(f"unknown kind of task '{task.kind}'")
            site = "site" if self._is_task(task) else "courier"
            message = (
                f"{title}\n\n{summary}\n\n"
                + (
                    f"Tracked through its {'API' if self._built_method == 'api' else 'website'} "
                    "(found out by the AI; nobody had to say).\n"
                    if task.kind == "new_provider" and self._built_method
                    else ""
                )
                + f"Tried live before publishing: {self._trial_note}\n"
                + self._notes_text(ws)
                + f"\nWritten by the AI model {self._used} and proposed by the repair service in a "
                "pull request, after the code rules, the leak check and the trial run against the "
                f"{site} passed.\n\nRepair-Task: {task.id}"
            )
            if task.kind == "new_provider":
                paths = _migration_numbered_after_base(ws, task, paths, settings.ai_repair_branch_prefix)
            # Made before the commit, so the choke point checks them with it; a dry run too.
            branch = f"{settings.ai_repair_branch_prefix}{task.id}-{int(time.time())}"
            body = self._pull_request_body(task, summary, self._notes_text(ws))
            log.info("work_accepted", task=task.id, adapter=task.adapter_key, files=len(set(paths)))
            stage = "commit"
            sha = ws.commit(sorted(set(paths)), message, branch=branch, title=title, body=body)
            record = self._repair_record(ws, task, paths) if task.kind == "repair" else None
            if settings.ai_repair_dry_run:
                log.info("dry_run_not_pushed", task=task.id, commit=sha[:12], paths=paths)
                return Published(
                    sha, summary, sorted(set(paths)), pushed=False, proven=self._proven, record=record
                )
            if self._withdrawn(task):
                raise TaskGone
            stage = "push and pull request"
            url = self._propose(ws, task)
            log.info("pull_request_opened", task=task.id, commit=sha[:12], pull_request=url)
            summary = f"{summary}\n\nPull request: {url}"
            return Published(
                sha, summary, sorted(set(paths)), pushed=True, pull_request=url, proven=self._proven,
                record=record,
            )  # fmt: skip
        except TaskGone:
            raise TaskFailed("the request was withdrawn while its adapter was being built") from None
        except GitError as error:
            # Said in the log (2026-12-09: a build that passed and opened no pull request left
            # no trace of why): the stage and the error's text, which never holds the token.
            log.warning("publish_failed", task=task.id, stage=stage, error=str(error)[:500])
            raise TaskFailed(str(error)) from None
        except ModelError as error:
            # Stopped by the cap with less left than a whole build needs: not the courier's
            # try. A task that had that much and spent it all counts, or a courier whose builds
            # always run out would take the whole day's cap every day.
            short = (task.token_budget or 0) < ENOUGH_FOR_A_BUILD
            raise TaskFailed(
                f"the AI model could not be used: {error}",
                token_cap=isinstance(error, BudgetUsedUp) and short,
            ) from None
        except Rejected as error:
            raise TaskFailed(f"the result broke a rule after formatting: {error}") from None
        finally:
            ws.remove()


def _offline(repairer: Repairer) -> bool:
    """Whether the courier's hosts and the reference hosts all leave the machine unanswered."""
    references = repairer.references or list(outage.DEFAULT_REFERENCES)
    hosts = [h for h in repairer.courier_hosts if h and "/" not in h and ":" not in h]
    if hosts and probe(hosts, transport=repairer.probe_transport):
        return False
    return outage.internet_down(references, transport=repairer.reference_transport)


#: How long the probe before a timeout repair waits for each answer (A17).
PROBE_TIMEOUT_S = 30.0


def probe(hosts: list[str], *, transport: httpx.BaseTransport | None = None) -> bool:
    """Whether the courier's site answers at all (Phase 9, A17): one GET of the start page of
    each of at most two of its hosts, through the fence. Any HTTP answer counts (an error page
    is an answer); only no answer at all is "unreachable". A host the fence does not let the
    probe reach (one on this machine, say) cannot tell: then the repair goes on as before."""
    asked = False
    for host in hosts[:2]:
        url = f"https://{host}/"
        net = Net({host}, max_requests=1, pause_s=0)
        try:
            net.spend(url)
        except NetRefused:
            continue
        asked = True
        try:
            with (
                httpx.Client(
                    transport=transport or checked_transport(net),
                    timeout=PROBE_TIMEOUT_S,
                    follow_redirects=False,
                ) as client,
                client.stream("GET", url, headers={"User-Agent": "courier-tracking-probe"}),
            ):
                return True
        except httpx.HTTPError:
            continue
    return not asked


_NEW_MIGRATION = re.compile(r"engine/migrations/(\d{4})_(provider_[a-z][a-z0-9_]{0,49}\.sql)")


def _migration_numbered_after_base(
    ws: Workspace, task: Task, paths: list[str], prefix: str = ""
) -> list[str]:
    """The paths, with the new courier's migration numbered after every migration on the base
    branch as it is now. Another pull request merged while this one was built may have taken
    the number (2026-12-07: demoshield got 0048, which demonova had just taken), and so may a
    pull request of this service still open (``prefix``: its branches); two migrations with one
    number are refused by the update's checks, so the work would be wasted. Two tasks finishing
    in the same seconds can still meet; the update's check stays the last guard."""
    ours = [(path, match) for path in paths if (match := _NEW_MIGRATION.fullmatch(path))]
    if len(ours) != 1:
        return paths
    path, match = ours[0]
    there = [
        int(name[:4])
        for name in ws.files_on_base_now("engine/migrations", open_prefix=prefix)
        if name[:4].isdigit()
    ]
    if not there or int(match.group(1)) > max(there):
        return paths
    moved = f"engine/migrations/{max(there) + 1:04d}_{match.group(2)}"
    ws.rename(path, moved)
    log.info("migration_renumbered", task=task.id, was=path, now=moved)
    return [moved if p == path else p for p in paths]
