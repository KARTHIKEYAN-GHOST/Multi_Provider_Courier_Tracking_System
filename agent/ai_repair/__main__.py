"""Run the repair service: ``uv run python -m ai_repair`` (``--once`` for a single task)."""

from __future__ import annotations

import contextlib
import signal
import sys
import time
from collections.abc import Callable
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

import structlog

from . import outage
from .config import Settings
from .discover import DiscoveryFailed, Finder, NetworkUnreachable, NoOnlineTracking
from .engine import AwaitingReview, DraftGone, EngineClient, EngineUnavailable, Task
from .github import GitHub, GitHubError, Reviewed
from .llm import BudgetUsedUp, Metered, Model, ModelError, Usage, build_model
from .mapper import propose_mappings
from .sandbox import Bubblewrap, SandboxUnavailable, browser_roots, keep_to_itself, python_roots
from .service import Repairer, TaskFailed
from .task_draft import DraftFailed, make_draft

log = structlog.get_logger()


def _stop(signum: int, frame: object) -> None:
    raise KeyboardInterrupt


#: Waits before each try to report a published task. Its pull request exists by then; a report
#: the Engine never gets leaves the task to be claimed again, which then finds the pull request
#: (bug fixes 2, item 9).
REPORT_WAITS_S = (0.0, 2.0, 10.0)


def _report_published(
    engine: EngineClient,
    task: Task,
    commit_sha: str,
    summary: str,
    *,
    proven: bool = False,
    record: dict[str, Any] | None = None,
) -> None:
    for wait in REPORT_WAITS_S:
        time.sleep(wait)
        try:
            engine.published(task, commit_sha, summary, proven=proven, record=record)
            return
        except EngineUnavailable as error:
            log.warning("published_not_reported", task=task.id, reason=str(error))
    log.error(
        "published_never_reported", task=task.id, note="the next claim of the task finds its pull request"
    )


def discover_once(engine: EngineClient, task: Task, finder: Finder | None) -> None:
    """Finds the candidate sites of a courier added by its name only (Phase 9). No clone, no
    login, no model: see ``discover``. Runs in a dry run too (it publishes nothing; the Engine
    chooses a site and the build proves it)."""
    try:
        if finder is None:
            raise DiscoveryFailed("finding a courier's site is not set up in this repair service")
        found = finder.find(task)
    except KeyboardInterrupt:
        log.warning("task_interrupted", task=task.id, adapter=task.adapter_key)
        with contextlib.suppress(EngineUnavailable):
            engine.failed(task, "the repair service was stopped while working on this task")
        raise
    except NetworkUnreachable as error:
        # 2026-12-09: the internet could not be reached; the Engine uses no try for it.
        log.warning("network_unreachable", task=task.id, adapter=task.adapter_key, reason=str(error)[:300])
        engine.failed(task, str(error), network_unreachable=True)
        return
    except NoOnlineTracking as error:
        # Phase 7.1: the courier has no online tracking; the Engine tells its users plainly.
        log.warning("no_online_tracking", task=task.id, adapter=task.adapter_key, kind=error.kind)
        engine.failed(task, str(error), no_online_tracking=error.kind)
        return
    except DiscoveryFailed as error:
        log.warning("task_failed", task=task.id, adapter=task.adapter_key, reason=str(error)[:500])
        engine.failed(task, str(error))
        return
    except Exception as error:
        log.error("task_crashed", task=task.id, error=type(error).__name__)
        engine.failed(task, f"unexpected error in the repair service ({type(error).__name__})")
        return
    refused = engine.discovered(task, found.candidates)
    if refused is not None:
        log.warning("task_failed", task=task.id, adapter=task.adapter_key, reason=refused)
        engine.failed(task, refused)


def draft_once(engine: EngineClient, task: Task, model: Model | None) -> None:
    """Drafts a task somebody asked for (DAF Phase 14). No clone, no website, no login: only
    the model. Its tokens are reported before the draft ends the task."""
    metered = Metered(model, task.token_budget) if model is not None else None
    told = Usage()

    def tell() -> None:
        """The tokens used since the last time: the Engine adds up what it is told."""
        if metered is None:
            return
        now = metered.usage
        since = Usage()
        since.add(
            now.input_tokens - told.input_tokens,
            now.output_tokens - told.output_tokens,
            *(
                None if a is None else a - (b or 0)
                for a, b in (
                    (now.cache_read_tokens, told.cache_read_tokens),
                    (now.cache_write_tokens, told.cache_write_tokens),
                )
            ),
        )
        told.add(since.input_tokens, since.output_tokens, since.cache_read_tokens, since.cache_write_tokens)
        _send_usage(engine, metered, since, task)

    class Drafting:
        """The Engine, told the tokens before each draft: once one is taken the task has ended."""

        def draft(self, of: Task, body: dict[str, Any]) -> str | None:
            tell()
            return engine.draft(of, body)

    try:
        if metered is None:
            raise DraftFailed("drafting a task is not set up in this repair service")
        make_draft(Drafting(), metered, task)
        log.info("task_drafted", task=task.id)
    except KeyboardInterrupt:
        log.warning("task_interrupted", task=task.id, adapter=task.adapter_key)
        tell()
        with contextlib.suppress(EngineUnavailable):
            engine.failed(task, "the repair service was stopped while working on this task")
        raise
    except DraftGone:
        log.info("draft_not_wanted", task=task.id)
    except EngineUnavailable:
        raise
    except Exception as error:
        known = isinstance(error, (DraftFailed, ModelError))
        reason = str(error) if known else f"unexpected error in the repair service ({type(error).__name__})"
        log.warning("task_failed", task=task.id, adapter=task.adapter_key, reason=reason[:500])
        tell()
        engine.failed(task, reason, token_cap=isinstance(error, BudgetUsedUp))


def _report_usage(engine: EngineClient, repairer: Repairer, task: Task) -> None:
    """The tokens the task used, before its result (Review_1 part 3b): once the result is in,
    the task is no longer running and the Engine takes no usage for it. A usage that cannot be
    reported is logged and the result is reported anyway."""
    metered = getattr(repairer, "metered", None)
    if metered is not None:
        _send_usage(engine, metered, metered.usage, task)


def _send_usage(engine: EngineClient, metered: Metered, usage: Usage, task: Task) -> None:
    try:
        engine.usage(
            task,
            usage.input_tokens,
            usage.output_tokens,
            model=str(getattr(metered, "last_model", metered.name) or "") or None,
            cache_read=usage.cache_read_tokens,
            cache_write=usage.cache_write_tokens,
        )
    except EngineUnavailable as error:
        log.warning("usage_not_reported", task=task.id, reason=str(error)[:200])


#: Says whether a failed build or repair failed only because this machine is offline: the
#: courier's hosts and the reference hosts all unanswered (``Repairer.offline``).
Offline = Callable[[Task, Repairer], bool]


def run_once(
    engine: EngineClient, repairer: Repairer, finder: Finder | None = None, offline: Offline | None = None
) -> bool:
    """Claims and does one task. Returns False when there was none. ``offline`` (the service
    passes ``Repairer.offline``; tests may leave it out): asked before an ordinary failure is
    reported, so that an outage uses no try (2026-12-09)."""
    task = engine.claim()
    if task is None:
        return False
    if task.kind == "discover":
        discover_once(engine, task, finder)
        return True
    if task.kind == "draft_task":
        draft_once(engine, task, getattr(repairer, "model", None))
        return True
    # Only a push for this claim leaves the task claimed when stopped.
    if hasattr(repairer, "pushed_task"):
        repairer.pushed_task = None
    # Another task's tokens are never reported for this one.
    if hasattr(repairer, "metered"):
        repairer.metered = None
    try:
        # The courier's login, if one is stored: the agent may log in with it, through
        # placeholders; it is never shown to the model, written to Git or logged.
        login = engine.login(task)
        # The whole link behind a new courier (Phase 6): never a login, kept only in memory.
        link = engine.link(task) if task.kind == "new_provider" and task.request.get("has_link") else None
        done = repairer.process(task, login=login, link=link)
    except KeyboardInterrupt:
        # Stopped by hand or by the container: hand the task back, so that the adapter's
        # lookups are not held back for a task nobody works on.
        if getattr(repairer, "pushed_task", None) == task.id:
            # Its work may be in a pull request already: left claimed, the next claim of the
            # task finds the pull request and reports it (Repairer.earlier_proposal).
            log.warning("task_interrupted_after_push", task=task.id, adapter=task.adapter_key)
            _report_usage(engine, repairer, task)
            raise
        log.warning("task_interrupted", task=task.id, adapter=task.adapter_key)
        _report_usage(engine, repairer, task)
        with contextlib.suppress(EngineUnavailable):
            engine.failed(task, "the repair service was stopped while working on this task")
        raise
    except TaskFailed as error:
        log.warning("task_failed", task=task.id, adapter=task.adapter_key, reason=str(error)[:500])
        _report_usage(engine, repairer, task)
        if error.plain and offline is not None and offline(task, repairer):
            log.warning("network_unreachable", task=task.id, adapter=task.adapter_key)
            engine.failed(task, f"could not reach the internet: {error}", network_unreachable=True)
            return True
        flags: dict[str, Any] = {}
        if error.network_unreachable:
            flags["network_unreachable"] = True
        if error.stalled:
            flags["stalled"] = error.stalled
        engine.failed(
            task,
            str(error),
            login_refused=error.login_refused,
            login_missing=error.login_missing,
            proof=error.proof,
            proof_numbers=error.proof_numbers,
            site_not_trusted=error.site_not_trusted,
            needs_login=error.needs_login,
            needs_host=error.needs_host,
            no_online_tracking=error.no_online_tracking,
            courier_unreachable=error.courier_unreachable,
            bot_wall=error.bot_wall,
            token_cap=error.token_cap,
            # Only when set: an Engine client from before 2026-12-09 knows no such flag.
            **flags,
        )
    except Exception as error:
        # Reported by kind only: the text of an unexpected error is not known to be harmless.
        log.error("task_crashed", task=task.id, error=type(error).__name__)
        _report_usage(engine, repairer, task)
        if offline is not None and offline(task, repairer):
            engine.failed(
                task, f"could not reach the internet ({type(error).__name__})", network_unreachable=True
            )
            return True
        engine.failed(task, f"unexpected error in the repair service ({type(error).__name__})")
    else:
        _report_usage(engine, repairer, task)
        if done.pushed:
            _report_published(
                engine, task, done.commit_sha, done.summary, proven=done.proven, record=done.record
            )
            if task.kind == "new_task" or "task" in task.request:
                # Withdrawn while it was being proposed: the Engine took no report of it.
                repairer.take_back(task)
        else:
            engine.failed(task, "dry run: checked and committed locally, not pushed", dry_run=True)
    return True


#: A published task GitHub links to no pull request for this long is reported as never linked
#: (bug fixes 6c). A pull request waiting for review is linked, and waits as long as it takes.
NEVER_LINKED_AFTER = timedelta(days=3)


def report_reviewed_pull_requests(
    engine: EngineClient, github: GitHub, base: str, branch_prefix: str, now: datetime | None = None
) -> int:
    """Tells the Engine what a person did with the pull request of each task it lists as
    awaiting review: merged (bug fixes 2, item 4: held lookups start again once the fix is
    deployed, and a new courier whose adapter is not deployed in time is marked failed), or
    closed without merging (S4: the task failed, and a courier being built for it stops
    waiting).

    GitHub is asked about each task's own commit (bug fixes 3b), not about the last pages of
    closed pull requests, so a merge is never missed however many pull requests close
    meanwhile; one closed without merging is found from the task's own branch, which GitHub
    does not list by commit. Only a pull request from this repository's own branch counts,
    and the Engine accepts a report only for the task's published commit. When GitHub itself
    fails, the round ends at once rather than waiting out a timeout per task. A task for which
    GitHub finds no pull request at all ``NEVER_LINKED_AFTER`` after it was published (its
    branch deleted, the pull request never opened), by its commit nor open from one of its
    branches, is reported as never linked: it held its
    courier's lookups for good (bug fixes 6c). Returns how many were new to the Engine;
    telling it twice does nothing."""
    now = now or datetime.now(UTC)
    told = 0
    for task in engine.awaiting_review():
        unlinked_for = (now - task.published_at) if task.published_at is not None else None
        try:
            reviewed = github.pull_request_of(task.commit_sha, base)
            if reviewed is None:
                closed = github.closed_from(f"{branch_prefix}{task.id}-", base, task.commit_sha)
                reviewed = Reviewed(closed, "closed") if closed is not None else None
            if reviewed is None and unlinked_for is not None and unlinked_for >= NEVER_LINKED_AFTER:
                # Asked a second way before the task is ended: its commit may no longer be in
                # the pull request (rebased, pushed over) or it may point at another branch.
                still_open = github.open_from_branches(f"{branch_prefix}{task.id}-")
                if still_open is not None:
                    continue
                # Merged after a person rebased it or pushed over the AI's commit, its branch
                # maybe deleted: the work went in. Held, as before; an admin ends the task.
                merged = github.closed_merged(f"{branch_prefix}{task.id}-", pages=4)
                if merged:
                    log.warning("pull_request_merged_without_its_commit", task=task.id,
                                pull_request=merged[0].url)  # fmt: skip
                    continue
        except GitHubError as error:
            if error.about_github:
                raise
            log.warning("pull_request_not_checked", task=task.id, reason=str(error)[:300])
            continue
        if reviewed is None:
            if (
                unlinked_for is not None
                and unlinked_for >= NEVER_LINKED_AFTER
                and engine.never_linked(task.id, task.commit_sha, unlinked_for.days)
            ):
                log.warning("pull_request_never_linked", task=task.id)
                told += 1
            continue
        if reviewed.state == "open":
            if task.withdrawn:
                # The next round sees it closed and tells the Engine.
                try:
                    github.close_pull_request(reviewed.pull.number)
                    log.info("withdrawn_pull_request_closed", task=task.id, pull_request=reviewed.pull.url)
                except GitHubError as error:  # tried again in the next round
                    log.warning("withdrawn_pull_request_not_closed", task=task.id, reason=str(error)[:200])
            continue
        if reviewed.state == "merged":
            new = engine.merged(task.id, task.commit_sha)
        else:
            new = engine.not_merged(
                task.id,
                reviewed.pull.url,
                task.commit_sha,
                review_notes=_review_notes(github, task, reviewed),
            )
        if new:
            log.info("pull_request_" + reviewed.state, task=task.id, pull_request=reviewed.pull.url)
            told += 1
            _delete_branch(github, reviewed.pull.head, f"{branch_prefix}{task.id}-")
    return told


def _review_notes(github: GitHub, task: AwaitingReview, reviewed: Reviewed) -> str:
    """What the owner or a writer said on a new courier's closed pull request (Phase 9, 0b):
    its one rebuild follows it. Empty for a repair, or when GitHub cannot be asked (the courier
    is still rebuilt once, without notes)."""
    if task.kind != "new_provider":
        return ""
    try:
        return github.review_notes(reviewed.pull.number)
    except GitHubError as error:
        log.warning("review_notes_not_read", task=task.id, reason=str(error)[:200])
        return ""


def _delete_branch(github: GitHub, branch: str, own_prefix: str) -> None:
    """Deletes the task's branch once the Engine recorded what became of its pull request (the
    owner's choice, 2026-12-06: they piled up on GitHub, one per pull request). Only a branch
    the service named for this task; a failure only leaves the branch behind."""
    if not branch.startswith(own_prefix):
        return
    try:
        github.delete_branch(branch)
        log.info("branch_deleted", branch=branch)
    except GitHubError as error:
        log.warning("branch_not_deleted", branch=branch, reason=str(error)[:200])


def main() -> int:
    # Before the tokens are read: no other process of this user may read them out of us.
    if not keep_to_itself():
        log.warning("not_protected", reason="the process could not be made non-dumpable")
    settings = Settings()
    missing = settings.missing()
    if missing:
        print(
            "not configured: set " + ", ".join(missing) + settings.missing_hint() + " (see docs/phase-9.md)",
            file=sys.stderr,
        )
        return 2
    venv = Path(settings.ai_repair_adapters_venv) if settings.ai_repair_adapters_venv else None
    if venv is None or not (venv / "bin" / "python").exists():
        print("not configured: AI_REPAIR_ADAPTERS_VENV must point to workers/.venv", file=sys.stderr)
        return 2
    try:
        # The environment and the Python installation it links to are readable in the sandbox.
        # Playwright's browsers too, read-only: the trial of an adapter that uses one (3d).
        sandbox = Bubblewrap(readonly=[*python_roots(venv), *browser_roots()])
    except SandboxUnavailable as error:
        print(f"refusing to start: {error}. Generated code is never run without a sandbox.", file=sys.stderr)
        return 3
    model = build_model(settings)
    if settings.ai_repair_agent_browser:
        try:
            from playwright.sync_api import sync_playwright

            # Started for real: the path Playwright names is the full browser's, which is not
            # what is installed (the headless shell is).
            with sync_playwright() as started:
                started.chromium.launch(headless=True, env={}).close()
            browser_ready = True
        except Exception:
            browser_ready = False
        if not browser_ready:
            print(
                "The agent's browser is not installed; it will work with plain HTTP only. To install it: "
                "cd agent && uv run playwright install chromium-headless-shell",
                file=sys.stderr,
            )
            settings = settings.model_copy(update={"ai_repair_agent_browser": False})
    engine = EngineClient(settings.ai_repair_engine_url, settings.engine_repair_token.get_secret_value())
    # The engine also lets the agent ask a person (a code, a CAPTCHA, a login) while it works.
    repairer = Repairer(settings, model, sandbox, engine=engine)
    references = outage.reference_urls(settings.ai_repair_wikidata_url, settings.ai_repair_github_api_url)
    # A timeout repair whose courier does not answer asks these too: offline is no courier fault.
    repairer.references = references
    # No key is needed (Phase 9): Wikidata, domains made from the name and the keyless search;
    # TAVILY_API_KEY only adds one more search.
    finder = Finder(
        settings.tavily_api_key.get_secret_value(),
        settings.ai_repair_search_url,
        wikidata_url=settings.ai_repair_wikidata_url,
        keyless_url=settings.ai_repair_keyless_search_url,
        references=references,
    )
    log.info(
        "web_search",
        sources=", ".join(
            ["wikidata", "guesses"]
            + (["keyless"] if settings.ai_repair_keyless_search_url.strip() else [])
            + (["tavily"] if settings.tavily_api_key.get_secret_value() else [])
        ),
    )
    once = "--once" in sys.argv[1:]
    log.info(
        "repair_service_started",
        supplier=settings.ai_repair_model_supplier,
        model=settings.model_name(),
        dry_run=settings.ai_repair_dry_run,
        pull_requests_into=settings.ai_repair_push_branch,
    )
    print(
        "The repair service keeps running and waits for tasks; it is silent while there are none. "
        "Stop it with Ctrl+C.",
        file=sys.stderr,
    )
    # "docker stop" sends SIGTERM: treated like Ctrl+C, so a task in work is handed back.
    signal.signal(signal.SIGTERM, _stop)
    try:
        serve(settings, engine, repairer, finder, model, once=once)
    except KeyboardInterrupt:
        return 0
    return 0


def serve(
    settings: Settings,
    engine: EngineClient,
    repairer: Repairer,
    finder: Finder | None,
    model: Model,
    *,
    once: bool = False,
    sleep: Callable[[float], None] = time.sleep,
    work: Callable[[EngineClient, Repairer, Finder | None], bool] | None = None,
) -> None:
    """Claims tasks until stopped. After a task ends the next claim is made at once (Phase
    8.6.7: a person waiting for a new courier is not kept waiting); only when the Engine had
    none does it wait ``ai_repair_poll_s``. ``sleep`` and ``work`` are for the tests."""

    def default_work(engine: EngineClient, repairer: Repairer, finder: Finder | None) -> bool:
        return run_once(engine, repairer, finder, offline=Repairer.offline)

    do = work or default_work
    idle_reported = False
    reviews_checked = 0.0
    mappings_checked = 0.0
    while True:
        try:
            worked = do(engine, repairer, finder)
        except EngineUnavailable as error:
            log.warning("engine_unavailable", reason=str(error))
            worked, idle_reported = False, False
        else:
            if worked:
                idle_reported = False
            elif not idle_reported:
                # Said once, not every minute: the Engine answers, there is just no work.
                log.info("no_task_waiting", engine="reachable", next_check_s=settings.ai_repair_poll_s)
                idle_reported = True
        if (
            not settings.ai_repair_dry_run
            and time.monotonic() - reviews_checked >= settings.ai_repair_review_check_s
        ):
            reviews_checked = time.monotonic()
            try:
                report_reviewed_pull_requests(
                    engine,
                    repairer.github(),
                    settings.ai_repair_push_branch,
                    settings.ai_repair_branch_prefix,
                )
            except (GitHubError, EngineUnavailable) as error:
                log.warning("pull_requests_not_checked", reason=str(error)[:300])
            except (ValueError, KeyError, TypeError, AttributeError) as error:
                # An answer of an unexpected shape: said by kind, and tried again next time.
                log.warning("pull_requests_not_checked", reason=f"unexpected answer ({type(error).__name__})")
        if (
            not worked
            and settings.ai_repair_mapping_check_s > 0
            and time.monotonic() - mappings_checked >= settings.ai_repair_mapping_check_s
        ):
            # Only between tasks: a task's lookups wait for it, a proposal waits for a person.
            mappings_checked = time.monotonic()
            try:
                propose_mappings(engine, model)
            except EngineUnavailable as error:
                log.warning("mappings_not_checked", reason=str(error)[:300])
        if once:
            return
        if not worked:
            sleep(settings.ai_repair_poll_s)


if __name__ == "__main__":
    sys.exit(main())
