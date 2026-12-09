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
import ipaddress
import json
import os
import re
import time
from collections.abc import Callable
from dataclasses import dataclass, replace
from pathlib import Path
from typing import Any

import httpx
import structlog

from . import early, guard, outage, prompts, psl
from .agent import Agent, AgentGaveUp, BadAction, Net, Toolbox
from .agent.browser import Browser
from .agent.net import NetRefused, checked_transport, origins_in
from .agent.tools import ASK_NOTE, LOGIN_NOTE, REAL_COURIER_NOTE, Asker, LocalPage
from .config import Settings
from .engine import EngineClient, Task, TaskQuestions
from .github import GitHub, GitHubError, PullRequest
from .guard import ADAPTERS, TESTS, ProposedFile, Rejected
from .llm import BudgetUsedUp, Metered, Model, ModelError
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
from .trial import (
    NO_DATA_FOR_NUMBER,
    Case,
    Replayed,
    Report,
    Shape,
    Trial,
    credential_mode_of,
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
        Case(n.tracking_number, "requester" if n.expect == "requester" and trusted else "any")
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


def stalled_kind(last_check: str | None) -> str | None:
    """How a build whose steps ran out without a passing trial last failed its checks, as a
    word the Engine knows (2026-12-09): ``no_checks`` (never run), ``nothing_written``, ``lint``
    (ruff, mypy), ``rules`` (the code rules, the leak check, a missing invented copy),
    ``tests`` (pytest) or ``trial``. None when the checks passed last, or for a report not
    recognised (no back-off is taken on a guess)."""
    if last_check is None:
        return "no_checks"
    if last_check == "passed":
        return None
    text = last_check.removeprefix("Not finished, the checks do not pass yet:\n")
    for start, kind in (
        ("Nothing was written yet", "nothing_written"),
        ("ruff check failed", "lint"),
        ("ruff format failed", "lint"),
        ("mypy failed", "lint"),
        ("pytest failed", "tests"),
        ("rejected by the code rules", "rules"),
        ("Refused:", "rules"),
        ("Write an invented copy", "rules"),
        ("The checks pass, but", "trial"),
    ):
        if text.startswith(start):
            return kind
    return None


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
        self._task: Task | None = None
        self._proven = False
        self._proof_verdict: tuple[str, list[str]] | None = None
        self._answered_without_data = False
        self._first_sent: set[str] = set()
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

    def _python(self, ws: Workspace) -> tuple[str, Path]:
        """The interpreter the checks run with, and the directory tree it lives in."""
        venv = Path(self._settings.ai_repair_adapters_venv or ws.repo / "courier-adapters" / ".venv")
        python = venv / "bin" / "python"
        if not python.exists():
            raise TaskFailed("the Python environment for the adapter checks is missing")
        return str(python), venv

    def _checks(self, ws: Workspace, key: str, python_files: list[str]) -> str | None:
        """Runs formatter, linter, type checker and tests. Returns what failed, or ``None``."""
        python, _ = self._python(ws)
        adapters = ws.repo / "courier-adapters"
        local = [path.removeprefix("courier-adapters/") for path in python_files]
        tests = [
            path.removeprefix("courier-adapters/")
            for path in guard.test_paths(key)
            if ws.read(path) is not None
        ]
        timeout = self._settings.ai_repair_sandbox_timeout_s

        def run(arguments: list[str], *, writable: bool = False) -> tuple[bool, str]:
            done = self._sandbox.run(
                [python, *arguments], repo=ws.repo, cwd=adapters, timeout_s=timeout, writable=writable
            )
            return done.ok, done.output

        # Formatting is mechanical; the formatter does not run the code it formats.
        run(["-m", "ruff", "format", "--no-cache", *local], writable=True)
        run(["-m", "ruff", "check", "--no-cache", "--fix", "--select", "I,UP,F401", *local], writable=True)
        steps = [
            ("ruff check", ["-m", "ruff", "check", "--no-cache", "--output-format", "concise", *local]),
            ("mypy", ["-m", "mypy", "--cache-dir", "/tmp/mypy", "--no-error-summary",
                      f"adapters/{key}", *tests]),
            # The adapter's own tests, and the SDK tests every adapter must keep passing.
            ("pytest", ["-m", "pytest", "-q", "-x", "-p", "no:cacheprovider", "--no-header", *tests,
                        "tests/test_evidence.py", "tests/test_contracts.py"]),
        ]  # fmt: skip
        for name, arguments in steps:
            ok, output = run(arguments)
            if not ok:
                return f"{name} failed:\n{output[-5000:]}"
        return None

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

    def _shape_check(self, ws: Workspace, key: str, tools: Toolbox) -> str | None:
        """Each invented fixture read by the adapter as the kept page it imitates is, both
        replayed in the sandbox without the network: the same outcome, the same fields filled
        and the same status codes, and as many events as the page (as the trial counted for
        its number, once it did). Says what differs in counts, field names and codes only."""
        pairs = [
            (file, tools.local[page]) for file, page in sorted(tools.imitates.items()) if page in tools.local
        ]
        if not pairs:
            self._shape_note = "no invented fixture"
            self._shapes = []
            return None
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
        in_browser = guard.uses_browser(ws.read(f"{ADAPTERS}/{key}/adapter.py") or "")
        trial = Trial(
            self._sandbox, python, lambda: Net(set()), holds=lambda text: False,
            timeout_s=self._settings.ai_repair_sandbox_timeout_s, browser=in_browser,
        )  # fmt: skip
        shapes = trial.replay(ws.repo, key, pages, tools.login_fields)
        self._shapes = [
            (file, page, shapes[2 * i], shapes[2 * i + 1]) for i, (file, page) in enumerate(pairs)
        ]
        for _, _, kept, _ in self._shapes:
            ws.leaks.add_result_strings(kept.strings)
        notes: list[str] = []
        for file, page, kept, copy in self._shapes:
            problem = _shape_differs(kept, copy)
            if problem is not None:
                return (
                    f"The invented fixture {file} is not read like the kept page local:{page.name} it "
                    f"imitates: {problem}. Keep the page's structure and give it as many events, with "
                    "the same statuses and fields, all values invented."
                )
            if kept.outcome in ("error", "crash") and kept.error not in _SIGN_IN_ERRORS:
                # Both fail alike: the copy proves nothing, and the repaired adapter has not
                # shown that it reads the recorded answer (a sample is no longer committed).
                return (
                    f"The adapter cannot read the kept page local:{page.name} itself: it gives "
                    f"{kept.outcome} ({kept.error or '?'}) for it, and the same for {file}. Fix the "
                    "adapter so that it reads the kept page (its events, or that the shipment is not "
                    "found), then keep the invented copy's structure like it."
                )
            if kept.outcome != "events":
                notes.append(f"{file}: shape not compared, both {kept.error or kept.outcome}")
        self._shape_note = (
            "; ".join(notes) or f"{len(self._shapes)} invented fixture(s) read like the kept pages"
        )
        return self._count_check()

    def _operator_address(self, key: str, *, existing: bool) -> str:
        """Where the operator points adapter ``key``'s workers, and so its trial run:
        ``<KEY>_BASE_URL`` in this service's environment, else ``AI_REPAIR_TRIAL_BASE_URL``,
        which applies only to an adapter already in the repository (2026-12-09: a test stack's
        demo site address reached a new courier's trial, so SkyKing's correct adapter was tried
        against the demo site and failed). Empty: the adapter's own address."""
        own = os.environ.get(f"{key.upper()}_BASE_URL", "")
        return own or (self._settings.ai_repair_trial_base_url if existing else "")

    def _count_check(self) -> str | None:
        """As many events in each invented fixture as the trial counted for its page's number."""
        for file, page, real, invented in self._shapes:
            if real.outcome != "events":
                continue
            expected = self._trial_counts.get(page.number or "", real.count)
            if invented.count != expected:
                return (
                    f"The invented fixture {file} gives {invented.count} events; the kept page "
                    f"local:{page.name} it imitates has {expected} (as the courier answers now). "
                    "Give it as many events, all values invented."
                )
        return None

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
    ) -> tuple[str, list[str]]:
        """The agent works in steps until its work passes the checks. Summary and written paths.

        ``samples`` are kept on this machine for the agent (never committed); it must write
        an invented copy of each (``write_fixture``) that a new test reads.

        ``domain`` (Phase 4): the courier's approved registrable domain; the agent and the trial
        may reach any host under it without secrets, and the code may name such hosts.
        ``verify_site``: the site was approved automatically; the trial adds a made-up number
        that must be answered "not found" (the negative control). ``site_trusted``: the operator
        or a platform admin set the site; a passing trial's results for the requesters' numbers
        go to the users at once (2026-12-09)."""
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
        probe = probe_number(cases or []) if ask_method else None
        if probe is not None:
            # Real to the courier's eyes as any number sent: never in what is committed.
            ws.leaks.add_numbers([probe])
        # The key and the hosts are in every path and address of the work: no leak in them.
        ws.leaks.add_hosts({key} | reached | {host for host, _ in origins or set()})

        def verify(saved: list[str]) -> str | None:
            """The gate: an invented copy of every kept page, the code rules, the sandboxed
            checks, the shape check, the leak check and the trial run."""
            paths = [path for path in ws.changed() if guard.kind_of(path, key)]
            if not paths:
                return "Nothing was written yet."
            imitated = set(tools.imitates.values())
            missing = [
                name for name in sorted(tools.local) if tools.local[name].sample and name not in imitated
            ]
            if missing or (tools.local and not tools.fixtures):
                name = (missing or sorted(tools.local))[0]
                return (
                    f'Write an invented copy of local:{name} with write_fixture ("imitates": "{name}"), '
                    "and test the adapter against it: the kept page itself is never committed (the "
                    "repository is public)."
                )
            new_tests = [file for file, page in tools.imitates.items() if tools.local[page].sample]
            try:
                files = [ProposedFile(path, ws.read(path) or "") for path in paths]
                guard.check_proposal(
                    files, key, hosts, before=before, fixtures=saved, origins=origins,
                    new_test_fixtures=new_tests, domain=domain,
                )  # fmt: skip
                failed = self._checks(ws, key, paths)
                if failed is None:
                    # The formatter rewrote the files: what is committed is checked once more.
                    final = [ProposedFile(path, ws.read(path) or "") for path in paths]
                    guard.check_proposal(
                        final, key, hosts, before=before, fixtures=saved, origins=origins,
                        new_test_fixtures=new_tests, domain=domain,
                    )  # fmt: skip
            except Rejected as error:
                return f"rejected by the code rules: {error}"
            work = [*paths, *tools.fixtures.values()]
            steps: list[Callable[[], str | None]] = [
                lambda: self._shape_check(ws, key, tools),
                lambda: self._leak_check(ws, work),
                try_live,
                self._count_check,
                # The trial read more of the courier: its places and statuses count too.
                lambda: self._leak_check(ws, work),
            ]
            for step in steps:
                if failed is None:
                    failed = step()
            if failed is None:
                accepted[:] = paths
            return failed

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
            if verify_site:
                # The negative control: a number of the same shape nobody sent, which the site
                # must answer "not found" (an echo site answers anything with data).
                invented = invented_like(tried[0].number, [case.number for case in tried] + [probe or ""])
                ws.leaks.add_numbers([invented])
                tried = with_negative_control(tried, invented)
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
                browser=in_browser, ask=tools.ask_for_trial,
            )  # fmt: skip
            ws.leaks.add_numbers(case.number for case in tried)
            report = trial.run(
                ws.repo, key, tried, tools.login_fields, new=not before, login_needed=self._login_needed
            )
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
            known_numbers=[case.number for case in cases or []],
            asker=self._asker, deadline=self._deadline, real=self._real_courier, link=self._link,
            new_courier=ask_method,
            requester_numbers=[case.number for case in cases or [] if case.expect == "requester"],
            proven=lambda: self._proven, probe=probe, on_data=self._send_early_result,
        )  # fmt: skip
        try:
            for name, body, kind, number in samples:
                tools.keep_local(name, body, kind, number=number, url_path=None, sample=True)
        except BadAction as error:
            tools.close()
            raise TaskFailed(f"the task's sample could not be kept: {error}") from None
        model = self.metered if self.metered is not None else self._model
        agent = Agent(
            model, prompts.AGENT_SYSTEM, max_steps=settings.ai_repair_agent_max_steps,
            ceiling=settings.ai_repair_agent_step_ceiling, improving=progress.improving,
            only_lint_left=lambda: tools.only_lint_left,
        )  # fmt: skip
        task_text = prompts.agent_task(first_message, hosts, browser=browser is not None, domain=domain)
        if tools.login_fields:
            task_text += "\n\n" + LOGIN_NOTE.format(fields=", ".join(tools.login_fields))
        if self._asker is not None:
            task_text += "\n\n" + ASK_NOTE
        if self._real_courier:
            task_text += "\n\n" + REAL_COURIER_NOTE
        if probe is not None:
            task_text += "\n\n" + NOT_FOUND_PROBE_NOTE.format(number=probe)
        if operator and not {host for host, _ in origins_in(operator)} <= set(hosts):
            task_text += "\n\n" + TRIAL_ADDRESS_NOTE.format(
                address=operator, variable=f"{key.upper()}_BASE_URL"
            )
        try:
            summary = agent.run(
                tools.hide(task_text), tools, label=key, brief=tools.hide(prompts.brief(task_text))
            )
        except AgentGaveUp as error:
            failed = self._gave_up(error, verify_site=verify_site, ask_method=ask_method)
            if not progress.passed and failed.plain and str(error).startswith("not finished after"):
                # No trial passed in this build: how its checks last failed, so that the Engine
                # does not start a third build that ends the same way (2026-12-09).
                failed.stalled = stalled_kind(tools.last_check)
            raise failed from None
        finally:
            self._used = agent.used
            self._built_method = tools.method
            self._built_kinds = list(tools.credential_kinds)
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
            raise TaskFailed(
                f"the courier has no online tracking: {tools.no_tracking}", no_online_tracking="agent"
            )
        if tools.login_refused is not None:
            log.warning("login_refused", adapter=key, steps=agent.steps)
            raise TaskFailed(
                f"the courier refused the stored login: {tools.login_refused}", login_refused=True
            )
        log.info("agent_finished", adapter=key, steps=agent.steps, model=self._used)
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
        if found and not report.site_unverified:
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
        self._checked_mode = checked
        claimed = tools.claimed_credential
        if claimed is not None and claimed != checked:
            with_or_without = "without" if bare_ok else "only with"
            return (
                f"The trial shows the courier answers with data {with_or_without} a login: say "
                f'"credential": "{checked}"'
            )
        return None

    # ------------------------------------------------------------------ the two kinds of task

    def _repair(
        self, ws: Workspace, task: Task, login: dict[str, str] | None = None
    ) -> tuple[str, list[str], str]:
        key = task.adapter_key
        before = _adapter_files(ws, key)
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
        )  # fmt: skip
        cases = [Case(n.tracking_number, n.expect, n.events) for n in task.trial_numbers]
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

    def _pull_request_body(self, task: Task, summary: str) -> str:
        """The pull request's text, with ``COMMIT_SLOT`` where the commit's id goes: it is
        checked at the choke point before the commit exists."""
        # The model's words are shown as plain text: in a code block GitHub renders no
        # mention (which would notify someone), link or image (which would load from outside).
        fence = "`" * max(3, 1 + max((len(run) for run in re.findall(r"`+", summary)), default=0))
        quoted = f"{fence}text\n{summary}\n{fence}"
        return (
            "**Written by an AI model; review the diff before merging.**\n\n"
            "The model read courier web pages and API answers while it worked. Those are not "
            "trusted, so anything below may have been steered by them: judge the code, not the "
            "description. Nothing reaches this device until this pull request is merged; then "
            "the automatic update checks it again (deploy gate, the adapter's tests in a sandbox) "
            "before deploying. The fixtures are invented copies of the real answers, which never "
            "left the service's machine.\n\n"
            f"- task: `{task.id}` ({task.kind}, adapter `{task.adapter_key}`)\n"
            f"- commit: `{COMMIT_SLOT}`\n"
            f"- model: {self._used}\n"
            f"- tried live before proposing: {self._trial_note}\n\n"
            "The model's own summary (untrusted):\n\n"
            f"{quoted}\n"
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
        self._proof_verdict, self._answered_without_data = None, False
        self._first_sent = set()
        self._early_sent = set()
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
        try:
            base = ws.clone()
            self._trial_note, self._built_method, self._real_courier = "not tried", None, False
            self._shape_note, self._shapes = "no invented fixture", []
            self._login_needed = False
            self._checked_mode, self._built_kinds, self._trial_problems = None, [], []
            log.info("task_started", task=task.id, kind=task.kind, adapter=task.adapter_key, base=base[:12])
            if task.kind == "repair":
                summary, paths, title = self._repair(ws, task, login)
            elif task.kind == "new_provider":
                summary, paths, title = self._new_provider(ws, task, login)
            else:
                raise TaskFailed(f"unknown kind of task '{task.kind}'")
            message = (
                f"{title}\n\n{summary}\n\n"
                + (
                    f"Tracked through its {'API' if self._built_method == 'api' else 'website'} "
                    "(found out by the AI; nobody had to say).\n"
                    if task.kind == "new_provider" and self._built_method
                    else ""
                )
                + f"Tried live before publishing: {self._trial_note}\n"
                f"Invented fixtures compared with the real answers on the service's machine: "
                f"{self._shape_note}\n\n"
                f"Written by the AI model {self._used} and proposed by the repair service in a "
                f"pull request, after its automatic checks passed "
                f"(code rules, ruff, mypy, the adapter's tests in a sandbox).\n\nRepair-Task: {task.id}"
            )
            if task.kind == "new_provider":
                paths = _migration_numbered_after_base(ws, task, paths, settings.ai_repair_branch_prefix)
            # Made before the commit, so the choke point checks them with it; a dry run too.
            branch = f"{settings.ai_repair_branch_prefix}{task.id}-{int(time.time())}"
            body = self._pull_request_body(task, summary)
            sha = ws.commit(sorted(set(paths)), message, branch=branch, title=title, body=body)
            if settings.ai_repair_dry_run:
                log.info("dry_run_not_pushed", task=task.id, commit=sha[:12], paths=paths)
                return Published(sha, summary, sorted(set(paths)), pushed=False, proven=self._proven)
            url = self._propose(ws, task)
            log.info("pull_request_opened", task=task.id, commit=sha[:12], pull_request=url)
            summary = f"{summary}\n\nPull request: {url}"
            return Published(
                sha, summary, sorted(set(paths)), pushed=True, pull_request=url, proven=self._proven
            )
        except GitError as error:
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


_NEW_MIGRATION = re.compile(r"courier-engine/migrations/(\d{4})_(provider_[a-z][a-z0-9_]{0,49}\.sql)")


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
        for name in ws.files_on_base_now("courier-engine/migrations", open_prefix=prefix)
        if name[:4].isdigit()
    ]
    if not there or int(match.group(1)) > max(there):
        return paths
    moved = f"courier-engine/migrations/{max(there) + 1:04d}_{match.group(2)}"
    ws.rename(path, moved)
    log.info("migration_renumbered", task=task.id, was=path, now=moved)
    return [moved if p == path else p for p in paths]
