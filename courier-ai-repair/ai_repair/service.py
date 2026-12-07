"""One task from start to finish: clone, let the agent work, check, publish.

The order matters and is the safety design:

 1. a fresh clone of the repository, so nothing local can leak in or be damaged;
 2. the provider's answers are scrubbed before they go anywhere;
 3. the agent works in steps (``agent``): it looks, writes the adapter's files and runs the
    checks; the model is used nowhere else;
 4. ``guard`` checks what it wrote, and the adapter's tests, the linter and the type checker
    run in the sandbox (no network, no secrets). The agent can ask for this as often as
    its steps allow; it cannot skip it;
 5. only what passed is committed, and only the files that belong to the task;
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
from dataclasses import dataclass, replace
from pathlib import Path
from typing import Any

import httpx
import structlog

from . import guard, prompts
from .agent import Agent, AgentGaveUp, Net, Toolbox
from .agent.browser import Browser
from .agent.net import origins_in
from .agent.tools import ASK_NOTE, LOGIN_NOTE, REAL_COURIER_NOTE, Asker
from .config import Settings
from .engine import EngineClient, Task, TaskQuestions
from .github import GitHub, GitHubError, PullRequest
from .guard import ADAPTERS, TESTS, ProposedFile, Rejected
from .llm import Metered, Model, ModelError
from .sandbox import Sandbox
from .scaffold import (
    COMPOSE,
    ProviderSpec,
    ScaffoldError,
    scaffold,
    tracking_origin,
    use_browser_worker,
    write_migration,
)
from .scrub import scrub, scrub_all
from .trial import Case, Trial
from .workspace import GitError, Workspace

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
    its tries: without a stored login the trial run can never pass (bug fixes 2026-12-06)."""

    def __init__(self, reason: str, *, login_refused: bool = False, login_missing: bool = False) -> None:
        super().__init__(reason)
        self.login_refused = login_refused
        self.login_missing = login_missing


@dataclass(frozen=True)
class Published:
    commit_sha: str
    summary: str
    paths: list[str]
    pushed: bool
    #: The pull request that proposes the work (empty in a dry run).
    pull_request: str = ""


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


def _fixture(key: str, name: str, body: Any) -> tuple[str, str]:
    """Path and text of a fixture file for an answer."""
    if isinstance(body, str):
        suffix = "html" if "<" in body[:2000] else "txt"
        return f"{TESTS}/fixtures/{key}/{name}.{suffix}", body if body.endswith("\n") else body + "\n"
    return f"{TESTS}/fixtures/{key}/{name}.json", json.dumps(body, indent=2, ensure_ascii=False) + "\n"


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
        self._asker: Asker | None = None
        self._deadline: float | None = None
        #: Opens the pull requests; made from the settings when not given (the tests give one).
        self._github = github
        self._used = model.name
        #: What the last trial run found, for the commit message.
        self._trial_note = "not tried"
        #: The task's courier is a real one, not on this machine (its answers reach fixtures).
        self._real_courier = False
        #: A new courier that needs its login: its trial must see the adapter send it.
        self._login_needed = False
        #: Where the trial run's requests go; set by the tests (None: the courier itself).
        self.trial_transport: httpx.BaseTransport | None = None
        #: For a new courier: "api" or "scrape", as the agent said when its work was accepted.
        self._built_method: str | None = None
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

    def _agent_until_accepted(
        self,
        ws: Workspace,
        key: str,
        first_message: str,
        hosts: set[str],
        before: dict[str, str],
        fixtures: list[str],
        login: dict[str, str] | None = None,
        origins: set[tuple[str, int | None]] | None = None,
        cases: list[Case] | None = None,
        *,
        ask_method: bool = False,
    ) -> tuple[str, list[str]]:
        """The agent works in steps until its work passes the checks. Summary and written paths."""
        settings = self._settings
        # The address the trial and the workers use may be set by the operator (below).
        operator = os.environ.get(f"{key.upper()}_BASE_URL") or settings.ai_repair_trial_base_url
        reached = set(hosts) | {host for host, _ in origins_in(operator)}
        # No address known counts as real too: the check then blocks rather than lets through.
        self._real_courier = not reached or any(not _on_this_machine(host) for host in reached)
        code = "\n".join(text for path, text in before.items() if path.startswith(ADAPTERS))
        net = Net(
            hosts, origins_in(code) | (origins or set()), max_requests=settings.ai_repair_agent_max_requests
        )
        accepted: list[str] = []

        def verify(saved: list[str]) -> str | None:
            """The gate: the code rules first, then the sandboxed checks."""
            paths = [path for path in ws.changed() if guard.kind_of(path, key)]
            if not paths:
                return "Nothing was written yet."
            required = [*fixtures, *saved]
            try:
                files = [ProposedFile(path, ws.read(path) or "") for path in paths]
                guard.check_proposal(files, key, hosts, before=before, fixtures=required, origins=origins)
                failed = self._checks(ws, key, paths)
                if failed is None:
                    # The formatter rewrote the files: what is committed is checked once more.
                    final = [ProposedFile(path, ws.read(path) or "") for path in paths]
                    guard.check_proposal(final, key, hosts, before=before, fixtures=required, origins=origins)
            except Rejected as error:
                return f"rejected by the code rules: {error}"
            if failed is None:
                failed = try_live()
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
            base = os.environ.get(variable) or settings.ai_repair_trial_base_url
            extra = origins_in(base)
            reach, reach_origins = (
                hosts | {host for host, _ in extra},
                origins_in(code) | (origins or set()) | extra,
            )
            # A browser adapter's page asks for its scripts and data too (Review_1 part 3d).
            in_browser = guard.uses_browser(ws.read(f"{ADAPTERS}/{key}/adapter.py") or "")
            allowance = settings.ai_repair_trial_max_requests * (4 if in_browser else 1)
            trial = Trial(
                self._sandbox, python,
                lambda: Net(reach, reach_origins, max_requests=min(allowance, 200)),
                fill=tools.fill, hide=tools.hide, holds=tools.holds_login,
                timeout_s=settings.ai_repair_sandbox_timeout_s,
                transport=self.trial_transport, env={variable: base} if base else None,
                browser=in_browser,
            )  # fmt: skip
            report = trial.run(
                ws.repo, key, tried[:4], tools.login_fields, new=not before, login_needed=self._login_needed
            )
            self._trial_note = report.note() + (
                " (the courier could not always be asked)" if report.inconclusive else ""
            )
            log.info("trial_run", adapter=key, ok=report.ok, result=report.note()[:300])
            if report.ok:
                return None
            return (
                "The checks pass, but the trial run against the courier failed:\n- "
                + "\n- ".join(report.problems)
                + "\nWhat each number gave: "
                + report.note()
            )

        browser = Browser(net) if settings.ai_repair_agent_browser else None
        tools = Toolbox(
            ws, key, net, verify, browser=browser, login=login, ask_method=ask_method,
            known_numbers=[case.number for case in cases or []],
            asker=self._asker, deadline=self._deadline, real=self._real_courier,
        )  # fmt: skip
        model = self.metered if self.metered is not None else self._model
        agent = Agent(model, prompts.AGENT_SYSTEM, max_steps=settings.ai_repair_agent_max_steps)
        task_text = prompts.agent_task(first_message, hosts, browser=browser is not None)
        if tools.login_fields:
            task_text += "\n\n" + LOGIN_NOTE.format(fields=", ".join(tools.login_fields))
        if self._asker is not None:
            task_text += "\n\n" + ASK_NOTE
        if self._real_courier:
            task_text += "\n\n" + REAL_COURIER_NOTE
        try:
            summary = agent.run(tools.hide(task_text), tools, label=key)
        except AgentGaveUp as error:
            raise TaskFailed(str(error)) from None
        finally:
            self._used = agent.used
            self._built_method = tools.method
            tools.close()
        if tools.login_refused is not None:
            log.warning("login_refused", adapter=key, steps=agent.steps)
            raise TaskFailed(
                f"the courier refused the stored login: {tools.login_refused}", login_refused=True
            )
        log.info("agent_finished", adapter=key, steps=agent.steps, model=self._used)
        # The model's words go into the commit message and the pull request: a login it read
        # (or was steered into writing) is hidden there too (bug fixes 6a).
        return tools.hide(tools.invent(summary)), [*accepted, *tools.fixtures.values()]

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
        failures, fixture_paths, fixture_names = [], [], []
        for sample in task.samples:
            scrubbed = scrub(sample.body, sample.tracking_number)
            path, text = _fixture(key, f"unreadable_{sample.id[-12:]}", scrubbed)
            ws.write(path, text)
            fixture_paths.append(path)
            fixture_names.append(Path(path).name)
            failures.append(
                (Path(path).name, sample.error_class, scrub(sample.error_message, sample.tracking_number),
                 prompts.as_text(text))
            )  # fmt: skip
        # Tests of this adapter kept in a shared file are shown, so they are not lost from view.
        context = {}
        for file in sorted((ws.repo / TESTS).glob("test_*.py")):
            content = ws.read(f"{TESTS}/{file.name}") or ""
            if f"adapters.{key}" in content and f"{TESTS}/{file.name}" not in before:
                context[f"{TESTS}/{file.name}"] = content
        message = prompts.repair(key, before, context, failures, hosts)
        cases = [Case(n.tracking_number, n.expect, n.events) for n in task.trial_numbers]
        for sample in task.samples:
            if all(case.number != sample.tracking_number for case in cases):
                cases.append(Case(sample.tracking_number, "any"))
        summary, paths = self._agent_until_accepted(
            ws, key, message, hosts, before, fixture_names, login, cases=cases
        )
        version = guard.adapter_version(ws.read(f"{ADAPTERS}/{key}/adapter.py") or "") or "?"
        moved = _browser_worker(ws, key)
        return summary, [*paths, *fixture_paths, *moved], f"AI repair: {key} adapter {version}"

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
        if spec.needs_credential and not spec.login_optional and not login and self._settings.ai_repair_trial:
            # Its adapter signs in with the stored login, and its trial run with it too: without
            # one, every step would be spent in vain (bug fixes 2026-12-06: 40 steps).
            raise TaskFailed(LOGIN_MISSING, login_missing=True)
        key = spec.code
        sample, fixture_paths, fixture_names = None, [], []
        if spec.sample:
            try:
                body: Any = json.loads(spec.sample)
            except ValueError:
                body = spec.sample
            # The trial numbers are the ones the person who added the courier knows: the sample
            # is likely the answer for one of them (bug fixes 9, M13).
            path, text = _fixture(
                key, "sample", scrub_all(body, (n.tracking_number for n in task.trial_numbers))
            )
            ws.write(path, text)
            fixture_paths, fixture_names = [path], [Path(path).name]
            sample = (Path(path).name, prompts.as_text(text))
        reference = {**_adapter_files(ws, _REFERENCE)}
        for path in _SHARED:
            reference[path] = ws.read(path) or ""
        message = prompts.new_provider(
            key, spec.name, spec.method, spec.hosts, spec.needs_credential, spec.notes, sample, reference,
            tracking_url=spec.tracking_url, login_optional=spec.login_optional,
        )  # fmt: skip
        # The exact tracking address (host and port) is reachable even on this machine, but
        # only when written as a local address (IP, localhost): the Engine's API refuses those,
        # so only its operator (a row in the database) can set one. See Net.allowed.
        # From the address's authority only: the whole text could name another origin in its
        # query (5a).
        origin = tracking_origin(spec.tracking_url)
        origins = {origin} if origin is not None else set()
        cases = [Case(n.tracking_number, "any") for n in task.trial_numbers]
        summary, paths = self._agent_until_accepted(
            ws, key, message, set(spec.hosts), {}, fixture_names, login, origins, cases, ask_method=True
        )
        # How the courier is tracked is what the adapter does, whatever was said when it was
        # added (usually nothing): the migration records it.
        method = self._built_method or spec.method
        try:
            write_migration(ws.repo, scaffolded[-1], replace(spec, method=method))
        except ScaffoldError as error:
            raise TaskFailed(f"the provider could not be set up: {error}") from None
        self._built_method = method
        _browser_worker(ws, key)
        return summary, [*paths, *fixture_paths, *scaffolded], f"AI: new adapter for {spec.name} ({key})"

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

    def _propose(self, ws: Workspace, task: Task, title: str, summary: str, sha: str) -> str:
        """Pushes the commit to a branch of its own and opens a pull request for it. Returns
        the pull request's address."""
        settings = self._settings
        branch = f"{settings.ai_repair_branch_prefix}{task.id}-{int(time.time())}"
        # From here a pull request may exist: a stop must not report the task failed, or the
        # pull request is never reported. Left claimed, the next claim finds it (bug fixes 4b).
        self.pushed_task = task.id
        ws.push(branch)
        # The model's words are shown as plain text: in a code block GitHub renders no
        # mention (which would notify someone), link or image (which would load from outside).
        fence = "`" * max(3, 1 + max((len(run) for run in re.findall(r"`+", summary)), default=0))
        quoted = f"{fence}text\n{summary}\n{fence}"
        body = (
            "**Written by an AI model; review the diff before merging.**\n\n"
            "The model read courier web pages and API answers while it worked. Those are not "
            "trusted, so anything below may have been steered by them: judge the code, not the "
            "description. Nothing reaches this device until this pull request is merged; then "
            "the automatic update checks it again (deploy gate, the adapter's tests in a sandbox) "
            "before deploying.\n\n"
            f"- task: `{task.id}` ({task.kind}, adapter `{task.adapter_key}`)\n"
            f"- commit: `{sha}`\n"
            f"- model: {self._used}\n"
            f"- tried live before proposing: {self._trial_note}\n\n"
            "The model's own summary (untrusted):\n\n"
            f"{quoted}\n"
        )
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

    def process(self, task: Task, *, login: dict[str, str] | None = None) -> Published:
        """Does one task. Raises ``TaskFailed`` (or a model / Git error) when it cannot be done."""
        self.pushed_task = None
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
            self._login_needed = False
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
                + f"Tried live before publishing: {self._trial_note}\n\n"
                f"Written by the AI model {self._used} and proposed by the repair service in a "
                f"pull request, after its automatic checks passed "
                f"(code rules, ruff, mypy, the adapter's tests in a sandbox).\n\nRepair-Task: {task.id}"
            )
            if task.kind == "new_provider":
                paths = _migration_numbered_after_base(ws, task, paths, settings.ai_repair_branch_prefix)
            sha = ws.commit(sorted(set(paths)), message)
            if settings.ai_repair_dry_run:
                log.info("dry_run_not_pushed", task=task.id, commit=sha[:12], paths=paths)
                return Published(sha, summary, sorted(set(paths)), pushed=False)
            url = self._propose(ws, task, title, summary, sha)
            log.info("pull_request_opened", task=task.id, commit=sha[:12], pull_request=url)
            summary = f"{summary}\n\nPull request: {url}"
            return Published(sha, summary, sorted(set(paths)), pushed=True, pull_request=url)
        except GitError as error:
            raise TaskFailed(str(error)) from None
        except ModelError as error:
            raise TaskFailed(f"the AI model could not be used: {error}") from None
        except Rejected as error:
            raise TaskFailed(f"the result broke a rule after formatting: {error}") from None
        finally:
            ws.remove()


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
