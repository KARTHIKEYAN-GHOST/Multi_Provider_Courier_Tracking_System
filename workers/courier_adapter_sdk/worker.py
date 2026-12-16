"""The worker runtime: runs an adapter's jobs concurrently and reports to the Engine.

Delivery is at-least-once. The worker never assumes a message arrives exactly once, and it
acknowledges a job message only after its result has been confirmed by the broker.

Concurrency model
    RabbitMQ's prefetch only limits how many unacknowledged messages the broker hands over;
    how they run is decided here. Each delivery takes a slot from a semaphore of size
    ``WORKER_CONCURRENCY`` and runs as its own asyncio task. The consume loop never waits for
    a job, so one slow job cannot hold up the others.

Per-job sequence
    validate → drop if expired → publish ``job.started`` → run the adapter under a timeout →
    publish ``job.result`` (confirmed) → acknowledge.

When the result cannot be published
    The publish is tried once more on a fresh channel. If the broker still refuses it while
    the connection is up, only this job's message is rejected: it goes to the dead-letter
    queue, where the Engine applies its retry policy, and the other running jobs carry on
    (bug fixes 2, item 7). If the connection is gone, the message is left unacknowledged and
    the broker session is ended. RabbitMQ then returns the message and counts the failed
    delivery, so the queue's delivery limit bounds the loop. (An explicit nack-with-requeue
    is NOT counted by RabbitMQ 4 quorum queues and would loop forever; this module never
    uses it.)
"""

from __future__ import annotations

import asyncio
import contextlib
import dataclasses
import functools
import hashlib
import inspect
import json
import os
import secrets
import signal
import time
import traceback
from collections.abc import AsyncIterator, Awaitable, Callable
from dataclasses import dataclass, field
from datetime import datetime, timedelta
from pathlib import Path
from typing import Any, NoReturn, Protocol

import aio_pika
import structlog
from aio_pika.abc import AbstractIncomingMessage
from pydantic import ValidationError

from . import botwall, fence, preflight
from .base import Adapter, TrackingResult, TrackRequest
from .browser import STOP_STEP_S, ContainedBrowser
from .config import WorkerSettings
from .context import LEARN_LOGIN_TIMEOUT_S, MAX_EVIDENCE_BYTES, JobContext, cut_to_encoded_bytes
from .contracts import (
    JOB_INTERVENTION_REQUIRED,
    JOB_RESULT,
    JOB_RESUME,
    JOB_STARTED,
    MAX_MESSAGE_BYTES,
    SCHEMA_VERSION,
    ErrorClass,
    ErrorInfo,
    InterventionRequired,
    InterventionRequiredEnvelope,
    JobResult,
    JobResultEnvelope,
    JobResume,
    JobResumeEnvelope,
    JobStarted,
    JobStartedEnvelope,
    JobTrack,
    JobTrackEnvelope,
    Metrics,
    Outcome,
    RawResponse,
    new_id,
    utc_now,
)
from .credentials import (
    CredentialDenied,
    CredentialResolver,
    CredentialServiceUnavailable,
    HttpCredentialResolver,
)
from .errors import (
    AdapterError,
    AuthExpired,
    Blocked,
    ProviderServerError,
    SavedSessionLost,
    ShipmentNotFound,
    WrongShipment,
    describe,
)
from .interventions import Challenge, NeedsHuman, relogin_required
from .logging import get_logger
from .saved_logins import LoginStore, login_key
from .sessions import (
    BROWSER_STATE_KEY,
    LOGIN_REF_KEY,
    RELOGIN_KEY,
    SIGN_IN_KEY,
    RedisSessionStore,
    SessionStore,
    SessionStoreUnavailable,
)
from .tasks import TaskAdapter, is_once
from .testing import FaultInjection, SimulateCrash, SimulateDuplicateResult, SimulateHang
from .topology import WorkerRoutes, routes_for

#: Exit status used when a test adapter asks the worker to crash.
CRASH_EXIT_CODE = 70
#: A session outlives the challenge's own lifetime by this much, so that an answer given at
#: the last moment can still be used after the resume message waited in the queue.
SESSION_MARGIN_S = 900
#: How long a worker that did not pass its checks waits before the next try; then the last one.
PREFLIGHT_WAITS_S = (2.0, 10.0, 30.0, 60.0, 300.0)
#: How often a report the Engine did not take is sent again, and how often a running worker
#: says that it works, and hears whether its checks are too old (the Engine decides: 7 days).
REPORT_AGAIN_S = 30.0
CHECK_AGAIN_S = 300.0


@functools.cache
def code_digest(adapter: type[Any]) -> str | None:
    """Tells one state of an adapter's files from another, whatever version it says (DAF Phase
    16): its folder's, and those the adapters share. None when they cannot be read."""
    try:
        folder = Path(inspect.getfile(adapter)).resolve().parent
        shared = folder.parent if folder.parent.name == "adapters" else folder
        digest = hashlib.sha256()
        own = folder.rglob("*.py") if shared != folder else folder.glob("*.py")
        for file in sorted({*own, *shared.glob("*.py")}):
            digest.update(
                str(file.relative_to(shared)).encode() + b"\0" + hashlib.sha256(file.read_bytes()).digest()
            )
        return digest.hexdigest()[:16]
    except (OSError, TypeError):
        return None


def _parse_job(body: bytes) -> JobTrackEnvelope | JobResumeEnvelope:
    """Both job messages arrive on one queue; the ``type`` field picks the model. Anything
    that is not a readable ``job.resume`` is validated (and, if wrong, refused) as ``job.track``."""
    try:
        head = json.loads(body)
    except ValueError:
        head = None
    if isinstance(head, dict) and head.get("type") == JOB_RESUME:
        return JobResumeEnvelope.model_validate_json(body)
    return JobTrackEnvelope.model_validate_json(body)


#: A failure's page is cut no shorter than about this to fit a result; shorter, it says too
#: little to repair an adapter from, and the result goes without it.
_SMALLEST_PAGE_BYTES = 2_000


class Delivery(Protocol):
    """One message from the job queue. Deliberately has no ``nack``: see the module docstring."""

    @property
    def body(self) -> bytes: ...

    @property
    def delivery_count(self) -> int:
        """How many times the broker delivered this message before. 0 on the first delivery."""
        ...

    async def ack(self) -> None: ...

    async def reject(self) -> None:
        """Refuse without requeue: the broker dead-letters the message."""
        ...


class EventPublisher(Protocol):
    """Publishes a worker event and returns only when the broker has confirmed it."""

    async def publish(self, message_type: str, body: bytes, message_id: str, correlation_id: str) -> None: ...


class SessionLost(Exception):
    """The broker session must be torn down (a result could not be published)."""


class PublishRefused(Exception):
    """The broker is reachable but refused a message even on a fresh channel. Raised by the
    publisher; the job's own message is handed back (rejected), the session is kept."""


class _HandBack(Exception):
    """This job's outcome could not be reported, but the session is fine: reject only its
    message (the Engine's dead-letter handling retries it)."""


class _LeftToLeaseHolder(Exception):
    """A resume's lease stayed taken for twice its lifetime. A lease ends by itself after one
    lifetime, so another copy of this resume took it after that and is running it now, with
    its own delivery: if it fails, that message is handed back or redelivered as usual, and if
    nothing reports, the Engine's reaper closes the attempt and retries. This copy is
    acknowledged (bug fixes 6b). Ending the broker session for it, as before, cancelled every
    other job of the worker; rejecting it would close the attempt as dead-lettered, and the
    running copy's result would then be thrown away as stale."""


class AnswerAlreadyUsed(AdapterError):
    """This resume's answer was already given to the provider by another execution. A
    one-time code is not submitted twice (a courier may lock the account). The Engine ignores
    this failure while the execution holding the answer may still report (DAF M3); if that one
    is lost, the lookup ends as AMBIGUOUS_LOOKUP and is not retried (bug fixes 2, item 7)."""

    error_class = ErrorClass.SESSION_LOST
    retryable = True


class SessionNotStorable(AdapterError):
    """The session of an adapter's challenge cannot be saved (over the size limit, or not
    JSON). A bug of the adapter that no retry mends: retried, each try asked the courier for a
    new code or CAPTCHA (bug fixes 9)."""

    error_class = ErrorClass.INTERNAL
    retryable = False


class MayHaveBeenDone(AdapterError):
    """A run that cannot be taken back (DAF Phase 13) came back to the queue after it was
    begun: its worker stopped. Nobody can tell how far it got, so it is not begun again."""

    error_class = ErrorClass.UNKNOWN
    retryable = False

    def __init__(self) -> None:
        super().__init__("the program that does this task stopped while it ran, and it is not repeated")


class _AlreadyReported(Exception):
    """This resume's outcome already reached the broker; the delivery is a leftover copy."""


@dataclass(frozen=True)
class _Lease:
    """The right to continue one session. ``owner`` is a secret of this execution."""

    session_ref: str
    owner: str = field(repr=False)


@dataclass
class _Execution:
    """One physical execution of a job message."""

    envelope: JobTrackEnvelope | JobResumeEnvelope
    execution_id: str
    delivery_count: int
    log: structlog.stdlib.BoundLogger


def _hard_exit(code: int) -> NoReturn:
    os._exit(code)


class Worker:
    """Runs deliveries for one adapter. Independent of RabbitMQ: it works on the ``Delivery``
    and ``EventPublisher`` interfaces, which is what makes it testable without a broker."""

    def __init__(
        self,
        adapter: Adapter,
        settings: WorkerSettings,
        publisher: EventPublisher,
        *,
        resolver: CredentialResolver | None = None,
        sessions: SessionStore | None = None,
        logins: LoginStore | None = None,
        exit_process: Callable[[int], NoReturn] = _hard_exit,
        browser: Any = None,
    ) -> None:
        self.adapter = adapter
        self.settings = settings
        self.publisher = publisher
        #: The process's browser (``ContainedBrowser``), for an adapter that uses one.
        self.browser = browser
        self.resolver = resolver
        self.sessions = sessions
        #: Saved logins (``ctx.saved_login``): only with a store and the session key.
        session_key = settings.worker_session_key.get_secret_value() if settings.worker_session_key else ""
        self._logins = logins if session_key else None
        self._login_key = login_key(session_key) if self._logins is not None else None
        self.worker_id = settings.worker_id or f"{adapter.key}-{secrets.token_hex(4)}"
        self.log = get_logger(worker_id=self.worker_id, adapter_key=adapter.key)
        self._slots = asyncio.Semaphore(settings.worker_concurrency)
        self._tasks: set[asyncio.Task[None]] = set()
        #: Deliveries waiting for a slot (see ``submit``).
        self._waiting: set[asyncio.Future[Any]] = set()
        #: Set when shutdown or a reconnect begins: no delivery starts a job after that.
        self._closing = False
        #: When this worker last started a call to the courier, and the lock that spaces the
        #: calls of a rate-limited courier (``_spaced``).
        self._last_call_at: float | None = None
        self._spacing = asyncio.Lock()
        self._exit_process = exit_process
        #: Set when a result could not be published; the session owner must reconnect.
        self.session_lost = asyncio.Event()
        self._producer = f"adapter-{adapter.key}@{adapter.version}"

    # ------------------------------------------------------------------ task handling

    @property
    def running(self) -> int:
        """Number of jobs executing right now."""
        return len(self._tasks)

    async def submit(self, delivery: Delivery) -> None:
        """Starts a job for the delivery as soon as a concurrency slot is free.

        Returns once the job has *started*; it never waits for the job to finish. Once
        shutdown or a reconnect has begun (``close``), a delivery starts no job, also one that
        was waiting for a slot: it is left unacknowledged, and RabbitMQ hands it out again when
        the connection closes. Started on a closing connection, its result could not be
        acknowledged, and the redelivered copy ran the job a second time (bug fixes 9).
        """
        if self._closing:
            return
        waiting = asyncio.ensure_future(self._slots.acquire())
        self._waiting.add(waiting)
        try:
            await waiting
        except asyncio.CancelledError:
            current = asyncio.current_task()
            if not self._closing or (current is not None and current.cancelling()):
                raise  # this call itself was cancelled, not only its wait
            return  # close() gave up on this delivery: it stays unacknowledged
        finally:
            self._waiting.discard(waiting)
        if self._closing:
            self._slots.release()
            return
        task = asyncio.create_task(self._run(delivery))
        self._tasks.add(task)
        task.add_done_callback(self._finished)

    def _finished(self, task: asyncio.Task[None]) -> None:
        self._tasks.discard(task)
        self._slots.release()
        if not task.cancelled() and (error := task.exception()) is not None:
            self.log.error("job_task_crashed", error=repr(error))

    def close(self) -> None:
        """Shutdown or a reconnect has begun: no delivery starts a job from now on. Deliveries
        waiting for a slot are given up at once and stay unacknowledged; RabbitMQ hands them
        out again when the connection closes (bug fixes 9). Call it before ``drain``."""
        self._closing = True
        for waiting in list(self._waiting):
            waiting.cancel()

    async def drain(self, grace_s: float) -> None:
        """Waits up to ``grace_s`` for running jobs, then cancels the rest. Cleanup still runs
        for cancelled jobs; their messages stay unacknowledged and return to the queue.
        After ``close`` it also gives up deliveries that began waiting for a slot since."""
        if self._closing:
            self.close()
        if not self._tasks:
            return
        _, pending = await asyncio.wait(set(self._tasks), timeout=grace_s)
        if pending:
            self.log.warning("cancelling_jobs_after_grace_period", count=len(pending))
            for task in pending:
                task.cancel()
            await asyncio.wait(pending)

    # ------------------------------------------------------------------ one job

    async def _run(self, delivery: Delivery) -> None:
        execution = await self._accept(delivery)
        if execution is None:
            return
        job = execution.envelope.payload
        # The courier's spacing is waited for before job.started: it is queue time, which the
        # Engine's queue deadline covers, not part of the execution's own deadline (review of
        # M18: a long wait after job.started let the reaper start the job a second time).
        await self._spaced(job.min_interval_ms)
        if self._too_late(job, delivery.delivery_count):
            # Waited past the queue deadline: the Engine closes this attempt itself.
            execution.log.info("job_dropped_expired", expires_at=job.expires_at.isoformat())
            await delivery.ack()
            return
        ctx = JobContext(
            job_id=job.job_id,
            attempt=job.attempt,
            execution_id=execution.execution_id,
            delivery_count=execution.delivery_count,
            correlation_id=execution.envelope.correlation_id,
            log=execution.log,
            credential_ref=job.credential_ref,
            acts_once=is_once(job.params),
            _resolver=self.resolver,
            _logins=self._logins,
            _login_key=self._login_key,
            _browser=self.browser,
        )
        adapter = self.adapter
        ctx._logout_hook = lambda: adapter.logout(ctx)
        ctx._adapter_code = code_digest(type(adapter))
        # DAF Phase 7 (M14): the run's own parameter, fingerprinted by the run's key.
        ctx._journal_v2.param("tracking_number", job.tracking_number)
        if getattr(job, "params", None) and job.params.get("details") is True:
            # A lookup for the more behind the customer's own details (2026-12-10): a sign-in
            # it makes is theirs; nothing of it is loaded or kept for other lookups.
            ctx.saved_login.typed_by_a_person()
        # A general task's inputs too (DAF Phase 13), as many as a result may carry.
        for name, value in _scalar_inputs(job.params)[:_MAX_INPUT_PARAMS]:
            ctx._journal_v2.param(name, value)
        once = is_once(job.params)
        lease: _Lease | None = None
        try:
            refused: _Outcome | None = None
            if once and not isinstance(job, JobResume):  # a resume has its lease and used answer
                try:
                    if not await self._begin_once(job, execution.execution_id):
                        if execution.delivery_count == 0 and job.attempt == 1:
                            # A second copy of the message: the first is doing it.
                            execution.log.info("run_already_begun")
                            await delivery.ack()
                            return
                        refused = _Outcome(Outcome.FAILURE, error=describe(MayHaveBeenDone()))
                except AdapterError as error:
                    # Nobody can tell whether it was begun: do not begin it.
                    refused = _Outcome(Outcome.FAILURE, error=describe(error))
            if isinstance(job, JobResume) and self.sessions is not None:
                # Only one execution at a time may continue a session (see _take_lease).
                try:
                    lease = await self._take_lease(execution, job)
                except _AlreadyReported:
                    # Another delivery of this resume finished and its outcome is with the
                    # broker. Nothing is lost by acknowledging this copy.
                    execution.log.info("resume_already_reported")
                    await delivery.ack()
                    return
                except _LeftToLeaseHolder:
                    await delivery.ack()
                    return
                except SessionStoreUnavailable as error:
                    # Without the store nobody can tell who is continuing: do not execute.
                    refused = _Outcome(Outcome.FAILURE, error=describe(error))
            started_at = utc_now()
            clock = time.monotonic()
            await self._publish_started(execution, started_at)
            result = (False, refused) if refused is not None else await self._execute(execution, ctx)
            if result is None:  # a simulated hang: nothing more happens for this job
                return
            duplicate, outcome = result
            if outcome.challenge is None:
                # DAF Phase 3 (M6): the courier session is signed out and the job's resources
                # closed before the result is reported, which says how that ended.
                await ctx._cleanup_before_result(self.settings.worker_cleanup_timeout_s)
            try:
                if outcome.challenge is not None:
                    await self._publish_intervention(execution, started_at, clock, outcome)
                else:
                    await self._publish_result(
                        execution, started_at, clock, outcome, duplicate=duplicate, ctx=ctx
                    )
            except ValidationError as error:
                # What the adapter returned does not fit the message contract (for example more
                # than 1,000 events, or a prompt that is too long). Report that as the outcome:
                # an exception here used to leave the message unacknowledged for good, and
                # enough of them stopped the worker from receiving anything.
                execution.log.error("outcome_breaks_contract", fields=_failed_fields(error))
                if outcome.session_ref is not None and self.sessions is not None:
                    await self.sessions.delete(outcome.session_ref)
                broken = _Outcome(
                    Outcome.FAILURE,
                    error=ErrorInfo(
                        error_class=ErrorClass.INTERNAL,
                        message="the adapter's answer does not fit the message contract: "
                        + _failed_fields(error),
                        retryable=False,
                    ),
                )
                # Without the journal and attempts: nothing of them can break this one too.
                await self._publish_result(
                    execution, started_at, clock, broken, duplicate=False, ctx=ctx, telemetry=False
                )
            if lease is not None:
                await self._mark_reported(execution, lease)
            await delivery.ack()
            if lease is not None and self.sessions is not None:
                # Reported and acknowledged: the session this execution continued is used up.
                await self.sessions.delete(lease.session_ref)
        except _HandBack:
            execution.log.error("job_handed_back", reason="the broker refused its outcome")
            try:
                await delivery.reject()
            except Exception as settle:
                execution.log.error("job_not_settled", error_type=type(settle).__name__)
                self.session_lost.set()
        except SessionLost:
            # Not acknowledged. The session owner drops the connection, RabbitMQ returns the
            # message and counts the failed delivery.
            self.session_lost.set()
        except Exception as error:
            # Anything else unexpected: never leave the message unsettled (it would hold one of
            # the worker's prefetch places for as long as the connection lives). Rejected, it
            # goes to the dead-letter queue, where the Engine applies its retry policy.
            execution.log.error("job_failed_unexpectedly", error_type=type(error).__name__)
            try:
                await delivery.reject()
            except Exception as settle:
                execution.log.error("job_not_settled", error_type=type(settle).__name__)
        finally:
            # Also on errors, cancellation and shutdown: nothing here may keep a lease.
            try:
                if lease is not None:
                    await self._release_lease(execution, lease)
            finally:
                # The run's fingerprint key is wiped (journal v2: unlinkable across runs).
                ctx._journal_v2.close()
                await ctx._cleanup_at_end(self.settings.worker_cleanup_timeout_s)

    # ------------------------------------------------------------------ resume lease

    def _lease_lifetime_s(self, job: JobTrack) -> float:
        """How long a resume lease lasts: the adapter's execution budget (enforced by
        ``asyncio.timeout``, and including loading the session and fetching the answer) plus
        a margin for the start notice, the result and the acknowledgement, and, for a lookup
        with a login, the time the worker may take to fetch it to hide it (bug fixes 6b). An
        execution therefore finishes inside its lease unless the process stalls; a lease that
        outlives its worker is gone after this time at the latest."""
        learning = LEARN_LOGIN_TIMEOUT_S if job.credential_ref is not None else 0.0
        # Plus the sign-out and the closing before the result (DAF Phase 3), each bounded.
        cleanup = 2 * self.settings.worker_cleanup_timeout_s
        return job.timeout_ms / 1000 + learning + cleanup + self.settings.worker_resume_lease_margin_s

    async def _take_lease(self, execution: _Execution, job: JobResume) -> _Lease:
        """Waits for the exclusive right to continue the session of a ``job.resume``.

        RabbitMQ may deliver the same resume to two workers at once. Without this, both
        would load the session, fetch the user's answer and submit it to the provider.

        * Lease free: take it and execute.
        * Lease taken: another execution is running. This one waits, keeping its message
          unacknowledged, and looks again. It ends in one of three ways: the other execution
          reports (this copy is acknowledged), the other execution fails or its worker dies
          (the lease is released or expires and this one executes), or the wait runs out
          (this copy is acknowledged: see ``_LeftToLeaseHolder``).

        Raises ``_AlreadyReported``, ``SessionStoreUnavailable`` or ``_LeftToLeaseHolder``.
        """
        sessions = self.sessions
        assert sessions is not None
        lifetime_s = self._lease_lifetime_s(job)
        # A lease is released or has expired after one lifetime; twice that covers a second
        # execution that took it first.
        give_up = time.monotonic() + 2 * lifetime_s
        waiting = False
        while True:
            if await sessions.was_reported(job.session_ref):
                raise _AlreadyReported
            owner = await sessions.acquire_lease(job.session_ref, lifetime_s)
            if owner is not None:
                lease = _Lease(job.session_ref, owner)
                # The previous holder may have reported between the two calls above.
                try:
                    reported = await sessions.was_reported(job.session_ref)
                except BaseException:
                    await self._release_lease(execution, lease)
                    raise
                if reported:
                    await self._release_lease(execution, lease)
                    raise _AlreadyReported
                if waiting:
                    execution.log.info("resume_lease_taken_after_waiting")
                return lease
            if not waiting:
                waiting = True
                execution.log.info("resume_deferred", reason="another execution is continuing this session")
            if time.monotonic() >= give_up:
                execution.log.error("resume_lease_wait_exhausted", waited_s=round(2 * lifetime_s, 1))
                raise _LeftToLeaseHolder
            await asyncio.sleep(self.settings.worker_resume_lease_poll_s)

    async def _mark_reported(self, execution: _Execution, lease: _Lease) -> None:
        """After the broker confirmed the outcome and before the acknowledgement: a copy of
        this resume that arrives later is recognized instead of being executed again."""
        assert self.sessions is not None
        try:
            await self.sessions.mark_reported(lease.session_ref, self.settings.worker_session_ttl_s)
        except Exception as error:
            # The outcome is reported; only the shortcut for later copies is missing.
            execution.log.warning("resume_not_marked_reported", error_type=type(error).__name__)

    async def _release_lease(self, execution: _Execution, lease: _Lease) -> None:
        """Gives the lease back. Shielded and bounded like job cleanup: a cancelled job still
        releases it, and a store that does not answer cannot hold up shutdown (the lease then
        expires by itself). The owner token is never logged."""
        assert self.sessions is not None
        timeout_s = self.settings.worker_cleanup_timeout_s
        releasing = asyncio.ensure_future(self.sessions.release_lease(lease.session_ref, lease.owner))
        try:
            released = await asyncio.wait_for(asyncio.shield(releasing), timeout_s)
        except asyncio.CancelledError:
            with contextlib.suppress(Exception):
                await asyncio.wait_for(releasing, timeout_s)
            raise
        except Exception as error:
            execution.log.warning("resume_lease_not_released", error_type=type(error).__name__)
            return
        if not released:
            # It expired (or the store was unreachable) before this execution was done.
            execution.log.warning("resume_lease_was_no_longer_held")

    async def _accept(self, delivery: Delivery) -> _Execution | None:
        """Validates the message and decides whether to execute it."""
        if len(delivery.body) > MAX_MESSAGE_BYTES:
            self.log.warning("job_rejected", reason="message exceeds the size limit")
            await delivery.reject()
            return None
        try:
            envelope = _parse_job(delivery.body)
        except ValidationError as error:
            # Field names and rule names only: message content is not copied into the log.
            reasons = sorted({f"{'.'.join(map(str, e['loc']))}: {e['type']}" for e in error.errors()})
            self.log.warning("job_rejected", reason="invalid job message", details=reasons[:10])
            await delivery.reject()
            return None
        job = envelope.payload
        log = self.log.bind(
            correlation_id=envelope.correlation_id,
            job_id=job.job_id,
            attempt=job.attempt,
            delivery_count=delivery.delivery_count,
        )
        if job.adapter_key != self.adapter.key:
            log.warning("job_rejected", reason="message is for another adapter")
            await delivery.reject()
            return None

        # Queue-wait deadline. A FIRST delivery that arrives after expires_at is dropped: the
        # Engine has closed, or is about to close, this attempt. A redelivery is always
        # executed, because an earlier execution may already have told the Engine it started.
        if self._too_late(job, delivery.delivery_count):
            log.info("job_dropped_expired", expires_at=job.expires_at.isoformat())
            await delivery.ack()
            return None

        execution_id = new_id()
        return _Execution(
            envelope, execution_id, delivery.delivery_count, log.bind(execution_id=execution_id)
        )

    def _too_late(self, job: JobTrack, delivery_count: int) -> bool:
        """Whether the Engine has closed, or is about to close, this attempt: see ``_accept``.
        A run that cannot be taken back (DAF Phase 13) is not begun after its deadline on any
        delivery: the user was told it did not run and may have started another."""
        if is_once(job.params) and not isinstance(job, JobResume):
            return utc_now() > job.expires_at
        skew = timedelta(seconds=self.settings.worker_expiry_skew_s)
        return delivery_count == 0 and utc_now() > job.expires_at + skew

    async def _spaced(self, min_interval_ms: int | None) -> None:
        """Waits until ``min_interval_ms`` has passed since this worker last started a call to
        a rate-limited courier (audit 2026-12-04 M18). The Engine publishes each lookup at its
        own slot, but lookups that waited in the queue (the worker was busy or down) arrive
        together and were called back to back. The wait is not part of the job's budget."""
        async with self._spacing:
            loop = asyncio.get_running_loop()
            if min_interval_ms and self._last_call_at is not None:
                wait = self._last_call_at + min_interval_ms / 1000 - loop.time()
                if wait > 0:
                    await asyncio.sleep(wait)
            self._last_call_at = loop.time()

    async def _execute(self, execution: _Execution, ctx: JobContext) -> tuple[bool, _Outcome] | None:
        """Runs the adapter under the job's execution budget and classifies what happened.

        The budget starts now, when execution begins. Time the message spent in the queue or
        waiting for a slot is not deducted.
        """
        job = execution.envelope.payload
        request = TrackRequest(job.provider_code, job.tracking_number, dict(job.params))
        execution.log.info("job_started", timeout_ms=job.timeout_ms)
        duplicate = False
        try:
            try:
                ctx._ends_at = time.monotonic() + job.timeout_ms / 1000
                async with asyncio.timeout(job.timeout_ms / 1000):
                    answer = await self._call_adapter(job, request, ctx)
            except FaultInjection as fault:
                if not self.settings.worker_allow_fault_injection:
                    raise RuntimeError("fault injection is disabled") from fault
                if isinstance(fault, SimulateCrash):
                    execution.log.warning("simulated_crash")
                    self._exit_process(CRASH_EXIT_CODE)
                if isinstance(fault, SimulateHang):
                    execution.log.warning("simulated_hang")
                    await asyncio.Event().wait()  # until shutdown cancels this task
                    return None
                if not isinstance(fault, SimulateDuplicateResult):
                    raise RuntimeError(f"unknown fault {type(fault).__name__}") from fault
                answer, duplicate = fault.result, True
            # The login the adapter used is not reported back with the page (bug fixes 6b).
            await ctx.learn_login()
            if isinstance(answer, TrackingResult):  # anything else fails the contract, as before
                answer = TrackingResult(
                    ctx.without_login(answer.raw_response),
                    ctx.without_login_in_events(answer.events),
                    ctx.without_login_in_shipment(getattr(answer, "shipment", None)),
                    ctx.without_login_in_result(getattr(answer, "result", None)),
                )
            return duplicate, _Outcome(Outcome.SUCCESS, answer=answer)
        except NeedsHuman as pause:
            # The courier session waits for the person's answer: it is not signed out.
            ctx._keep_session = True
            # The prompt is shown to the user, who may not own the login (bug fixes 6b).
            # "[login]" can be longer than what it replaces; only what that adds is cut (a prompt
            # over the contract's 500 characters still fails the job, as before).
            await ctx.learn_login()
            prompt, challenge = pause.challenge.prompt, pause.challenge
            if isinstance(prompt, str):  # anything else fails the contract below, as before
                hidden = ctx.hide_login(prompt, "Enter the answer the courier asks for.", limit=500)
                challenge = dataclasses.replace(challenge, prompt=hidden[: max(len(prompt), 500)])
            try:
                browser_state = await ctx._browser_state_for_pause()
                return False, await self._pause(
                    challenge,
                    ctx.signed_in_ref or ctx.resolved_id,
                    browser_state,
                    self._sign_in_so_far(ctx),
                )
            except asyncio.CancelledError:
                raise
            except Exception as error:
                execution.log.error("challenge_not_saved", error_type=type(error).__name__)
                return False, _Outcome(Outcome.FAILURE, error=describe(error))
        except ShipmentNotFound:
            # The page that said "not found" travels with it: if the adapter misreads a changed
            # page as "not found", that page is what a repair is written against (bug fixes 2,
            # item 11; the contract allows raw_response on NOT_FOUND).
            await ctx.learn_login()
            evidence = ctx.evidence_without_login()
            return False, _Outcome(Outcome.NOT_FOUND, evidence=evidence)
        except asyncio.CancelledError:
            raise
        except Exception as error:
            info = describe(error)
            # The adapter may have quoted the page in its message (bug fixes 6b).
            await ctx.learn_login()
            withheld = (
                f"{info.error_class.value}: message withheld, the login could not be fetched to hide it"
            )
            message = ctx.hide_login(info.message, withheld, limit=2000)
            info = info.model_copy(update={"message": message[:2000]})
            if info.error_class in (ErrorClass.INTERNAL, ErrorClass.UNKNOWN):
                # The traceback holds the exception's text, which may quote the page.
                trace = "".join(traceback.format_exception(error))
                execution.log.error(
                    "adapter_raised_unexpected_error",
                    error_type=type(error).__name__,
                    traceback=ctx.hide_login(trace, "[withheld: the login could not be fetched to hide it]"),
                )
            # An answer the adapter could not read travels with the failure: it is what a
            # repair of the adapter is written against. So does the answer an adapter crashed
            # on (bug fixes 8a): an unexpected exception in its own code while reading it is a
            # bug a repair can fix. Other failures carry nothing.
            # An answer about another shipment is never sent: it is somebody else's.
            unreadable = info.error_class in (ErrorClass.PARSE_ERROR, ErrorClass.SCHEMA_DRIFT)
            unreadable = unreadable and not isinstance(error, WrongShipment)
            evidence = ctx.evidence_without_login() if unreadable or crashed_on_answer(error) else None
            # Phase 6: a block or a server error right after the courier's address moved (a
            # redirect elsewhere, 404, 410) is a moved page, which a repair can fix: it goes with
            # the answer (or a note of the move) and its message says so. No other failure
            # carries anything.
            # A bot wall (Phase 9, A19) is never a moved page: the Engine pauses the courier
            # for it instead of repairing the adapter.
            bot_wall = isinstance(error, Blocked) and info.message.startswith(botwall.PREFIX)
            if isinstance(error, (Blocked, ProviderServerError)) and ctx.last_url_changed and not bot_wall:
                evidence = ctx.evidence_without_login() or ctx.moved_evidence()
                if evidence is not None:
                    info = info.model_copy(update={"message": ("moved: " + info.message)[:2000]})
            return False, _Outcome(Outcome.FAILURE, error=info, evidence=evidence)

    async def _call_adapter(self, job: JobTrack, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        """A new lookup calls ``track``. A resumed one loads the saved session, fetches the
        user's answer from the Engine and calls ``resume``. The answer lives only in this
        call: it is not logged, not stored and not put into any message."""
        if not isinstance(job, JobResume):
            ctx.adapter_started = True
            return await self._with_stored_login(
                self._relogin_if_ended(self.adapter.track(request, ctx), request, ctx, retry=True),
                request,
                ctx,
            )
        if self.sessions is None:
            raise RuntimeError("this worker has no session store; it cannot resume a lookup")
        if self.resolver is None:
            raise CredentialDenied("this worker is not configured to fetch answers from the Engine")
        session = await self.sessions.load(job.session_ref)
        if session is None:
            raise SavedSessionLost("the session saved for this lookup has expired or is gone")
        # The browser's cookies and local storage when it paused (Phase 8.4): restored in the
        # adapter's first ctx.browser(), never shown to the adapter as part of its session.
        ctx._browser_state_in = session.pop(BROWSER_STATE_KEY, None)
        # The session may be signed in with the login the adapter was given before it paused
        # (bug fixes 6b). If the job now names another one (replaced, or none: removed or
        # refused meanwhile), the one to hide is not known. A session saved without a login,
        # or by a worker from before this was recorded, has no entry.
        sign_in = session.pop(SIGN_IN_KEY, None)
        if isinstance(sign_in, dict):
            ctx._login_given = {str(name) for name in sign_in.get("given") or []}
            ctx._person_signed_in = sign_in.get("person") is True
            ctx._adapter_has_login = sign_in.get("own") is True
        if LOGIN_REF_KEY in session:
            ctx.signed_in_ref = str(session.pop(LOGIN_REF_KEY))
            if ctx.signed_in_ref != job.credential_ref:
                ctx.login_unknown("the login changed while the lookup waited")
        if await self.sessions.was_answer_used(job.session_ref):
            raise AnswerAlreadyUsed("an earlier execution already gave this answer to the provider")
        response = await self.resolver.intervention_response(
            job.intervention_id, job.session_ref, job.job_id, job.attempt, execution_id=ctx.execution_id
        )
        if isinstance(response, dict):
            # A login a person typed is never kept for other lookups: it could be anybody's.
            ctx.saved_login.typed_by_a_person()
            # Nor does it leave in evidence, a failure's text or events (a page that echoes
            # the user name, a token): hidden like a stored login.
            ctx._login_hider.add(response)
            ctx._person_signed_in = isinstance(self.adapter, TaskAdapter)
        # Marked before the provider sees the answer: a copy of this resume that runs after
        # an unreported outcome must not submit it again.
        await self.sessions.mark_answer_used(job.session_ref, self.settings.worker_session_ttl_s)
        ctx.adapter_started = True
        return await self._with_stored_login(
            self._relogin_if_ended(
                self.adapter.resume(request, ctx, session, response), request, ctx, retry=False
            ),
            request,
            ctx,
        )

    async def _with_stored_login(
        self, call: Awaitable[TrackingResult], request: TrackRequest, ctx: JobContext
    ) -> TrackingResult:
        """DAF Phase 18: a general task whose site wants a sign-in (``login_required``) goes on
        at once with the login its organization stored, as it would with a person's answer; the
        person is asked when none is stored, when it lacks a value the site wants, or when the
        site asks for the same value again (the login is refused then, also when a code or a
        picture check came in between). Once a person signed in, the run stays theirs: the
        stored login could be another account. Couriers are not
        touched: their adapters fetch the stored login themselves."""
        if not isinstance(self.adapter, TaskAdapter) or ctx.credential_ref is None or ctx._person_signed_in:
            return await call
        while True:
            try:
                return await call
            except NeedsHuman as pause:
                answer = await self._stored_answer(pause.challenge, ctx)
                if answer is None:
                    raise
                session = _as_saved(pause.challenge.session)
            ctx._login_given |= answer.keys()
            if ctx._browser_contexts:
                # As after a pause: the next page goes on where this one stopped.
                ctx._browser_state_in = await ctx._browser_state_for_pause()
            ctx.log.info("stored_login_given", fields=sorted(answer))
            call = self._relogin_if_ended(
                self.adapter.resume(request, ctx, session, answer), request, ctx, retry=False
            )

    async def _stored_answer(self, challenge: Challenge, ctx: JobContext) -> dict[str, str] | None:
        """The stored login's values for this question; None when a person must answer it."""
        if challenge.kind != "login" or not challenge.fields:
            return None
        given = ctx._login_given
        if given & {field.name for field in challenge.fields}:
            ctx.log.warning("stored_login_refused", action="asking the person")
            # Still handed out now, so that the question can be shown without it.
            await ctx.learn_login()
            try:
                await _again_while_away(lambda: self._resolver_refused(ctx))
            except Exception as error:  # the person is asked all the same
                ctx.log.warning("stored_login_refusal_not_reported", error_type=type(error).__name__)
            # The person signs in with a login of their own: the session is not this one's.
            ctx.resolved_id = ctx.signed_in_ref = None
            ctx._login_given = set()
            return None
        if ctx._adapter_has_login:
            return None  # it signed in with it by itself, and that did not do
        fetched = ctx.resolved_id is not None
        try:
            secret = await _again_while_away(ctx._fetch_login)
        except AdapterError as error:
            ctx.log.warning("stored_login_not_available", error_type=type(error).__name__)
            return None
        stored = set(secret)
        answer = {
            field.name: secret[field.name]
            for field in challenge.fields
            if field.name in stored and len(secret[field.name]) <= field.max_length
        }
        if not answer or any(f.name not in answer and not f.optional for f in challenge.fields):
            ctx.log.info("stored_login_does_not_fit", asked=sorted(f.name for f in challenge.fields))
            if not fetched:
                ctx.resolved_id = None
            return None
        return answer

    def _sign_in_so_far(self, ctx: JobContext) -> dict[str, Any] | None:
        """What goes on with a paused run of a general task; nothing for a courier's lookup."""
        if not isinstance(self.adapter, TaskAdapter) or not (
            ctx._login_given or ctx._person_signed_in or ctx._adapter_has_login
        ):
            return None
        return {
            "given": sorted(ctx._login_given),
            "person": ctx._person_signed_in,
            "own": ctx._adapter_has_login,
        }

    async def _resolver_refused(self, ctx: JobContext) -> None:
        tell = getattr(self.resolver, "login_refused", None)
        if tell is not None:
            await tell(ctx.job_id, ctx.attempt)

    async def _relogin_if_ended(
        self, call: Awaitable[TrackingResult], request: TrackRequest, ctx: JobContext, *, retry: bool
    ) -> TrackingResult:
        """The courier ended the session (``AuthExpired``). If the lookup used a saved login, that
        login is forgotten and a new lookup (``retry``) runs ``track`` once more, which signs in
        afresh. If that does not help either, an adapter with ``relogin_fields`` asks a person
        to sign in again (a ``relogin`` challenge); any other fails with AUTH_EXPIRED."""
        try:
            return await call
        except AuthExpired:
            if is_once(request.params):
                # It may be half done: neither begun again nor asked about (DAF Phase 13).
                if ctx.saved_login.used:
                    await self._forget_saved_login(ctx)
                raise
            if not ctx.saved_login.used:
                self._raise_relogin(ctx)
                raise
            await self._forget_saved_login(ctx)
            if not retry:
                self._raise_relogin(ctx)
                raise
        ctx.log.info("saved_login_expired", action="signing in afresh")
        try:
            return await self.adapter.track(request, ctx)
        except AuthExpired:
            # Whatever the fresh sign-in saved does not work either.
            await self._forget_saved_login(ctx)
            self._raise_relogin(ctx)
            raise

    async def _forget_saved_login(self, ctx: JobContext) -> None:
        ctx.saved_login.used = False
        try:
            await ctx.saved_login.forget()
        except Exception as error:  # it expires by itself
            ctx.log.warning("saved_login_not_forgotten", error_type=type(error).__name__)

    def _raise_relogin(self, ctx: JobContext) -> None:
        """Raises a ``relogin`` challenge if the adapter says what to ask; otherwise returns."""
        fields = type(self.adapter).relogin_fields
        if fields:
            raise relogin_required(type(self.adapter).relogin_prompt, fields, {RELOGIN_KEY: True}) from None

    async def _begin_once(self, job: JobTrack, execution_id: str) -> bool:
        """Takes the right to begin a run that cannot be taken back (DAF Phase 13); False when
        an execution of this job, of any attempt, took it before. The Engine's database says
        so: the session store forgets everything when it is restarted."""
        ask = getattr(self.resolver, "begin_run", None)
        if ask is None:
            raise CredentialDenied(
                "this worker has no token for the Engine's internal API; it cannot begin this run safely"
            )
        return bool(await ask(job.job_id, job.attempt, execution_id))

    async def _pause(
        self,
        challenge: Challenge,
        login_ref: str | None,
        browser_state: dict[str, Any] | None = None,
        sign_in: dict[str, Any] | None = None,
    ) -> _Outcome:
        """Saves the adapter's session under a fresh reference. Only then may the Engine be
        told: a challenge whose session was not stored could never be continued. The
        browser's state goes with it (Phase 8.4), sealed like the rest."""
        if self.sessions is None:
            raise RuntimeError("the adapter raised a challenge but this worker has no session store")
        session_ref = new_id()
        ttl_s = self.settings.worker_session_ttl_s
        if challenge.expires_in_s is not None:
            ttl_s = min(ttl_s, challenge.expires_in_s + SESSION_MARGIN_S)
        # Which login the session may be signed in with (a reference, not the secret): the one
        # the adapter was given, or, asked again after a resume, the one it went on with.
        session = challenge.session if login_ref is None else {**challenge.session, LOGIN_REF_KEY: login_ref}
        if isinstance(session, dict) and (BROWSER_STATE_KEY in session or browser_state):
            # Only the worker writes the browser's state: one an adapter put in its session is
            # dropped, so it cannot plant cookies of another site for the resume.
            session = {k: v for k, v in session.items() if k != BROWSER_STATE_KEY}
            if browser_state:
                session[BROWSER_STATE_KEY] = browser_state
        if isinstance(session, dict) and (SIGN_IN_KEY in session or sign_in):
            # The worker's own too (DAF Phase 18): how the run signed in so far.
            session = {k: v for k, v in session.items() if k != SIGN_IN_KEY}
            if sign_in:
                session[SIGN_IN_KEY] = sign_in
        try:
            await self.sessions.save(session_ref, session, ttl_s)
        except (ValueError, TypeError, RecursionError) as error:
            # Too large, or not JSON: every try fails the same way, and each one would have
            # sent the person a new code or CAPTCHA first (bug fixes 9).
            raise SessionNotStorable(
                f"the adapter's session cannot be saved ({type(error).__name__}: too large or not JSON)"
            ) from None
        return _Outcome(None, challenge=challenge, session_ref=session_ref)

    # ------------------------------------------------------------------ messages

    def _identity(self, execution: _Execution, started_at: datetime) -> dict[str, Any]:
        job = execution.envelope.payload
        return {
            "job_id": job.job_id,
            "attempt": job.attempt,
            "execution_id": execution.execution_id,
            "delivery_count": execution.delivery_count,
            "worker_id": self.worker_id,
            "adapter_key": self.adapter.key,
            "adapter_version": self.adapter.version,
            "started_at": started_at,
        }

    def _envelope(self, execution: _Execution, message_type: str) -> dict[str, Any]:
        return {
            "message_id": new_id(),
            "type": message_type,
            "schema_version": SCHEMA_VERSION,
            "occurred_at": utc_now(),
            # The Engine's correlation ID is carried through unchanged.
            "correlation_id": execution.envelope.correlation_id,
            "causation_id": execution.envelope.message_id,
            "producer": self._producer,
        }

    async def _publish_started(self, execution: _Execution, started_at: datetime) -> None:
        try:
            # Built inside: a notice that does not fit the contract is lost like an unsent one,
            # it does not fail the job (bug fixes 9).
            message = JobStartedEnvelope.model_validate(
                {
                    **self._envelope(execution, JOB_STARTED),
                    "payload": JobStarted.model_validate(self._identity(execution, started_at)),
                }
            )
            await self.publisher.publish(
                JOB_STARTED, message.to_bytes(), message.message_id, message.correlation_id
            )
        except Exception as error:
            # job.started is advisory: the result carries everything the Engine needs, so a
            # lost start notice must not stop the job.
            execution.log.warning("job_started_not_published", error=repr(error))

    async def _publish_intervention(
        self, execution: _Execution, started_at: datetime, clock: float, outcome: _Outcome
    ) -> None:
        """Tells the Engine this execution stopped for a human answer. The message carries the
        prompt, the picture (CAPTCHA) and the session *reference* — never the session."""
        challenge = outcome.challenge
        assert challenge is not None
        assert outcome.session_ref is not None
        payload = InterventionRequired(
            **self._identity(execution, started_at),
            finished_at=utc_now(),
            kind=challenge.kind,
            prompt=challenge.prompt,
            session_ref=outcome.session_ref,
            expires_in_s=challenge.expires_in_s,
            response_format=challenge.response_format,
            image=challenge.image,
            fields=[dataclasses.asdict(f) for f in challenge.fields]
            if challenge.fields is not None
            else None,
        )
        message = InterventionRequiredEnvelope.model_validate(
            {**self._envelope(execution, JOB_INTERVENTION_REQUIRED), "payload": payload}
        )
        body = message.to_bytes()
        if len(body) > MAX_MESSAGE_BYTES:
            failure = _Outcome(
                Outcome.FAILURE,
                error=ErrorInfo(
                    error_class=ErrorClass.INTERNAL,
                    message=f"challenge of {len(body)} bytes exceeds the message size limit",
                    retryable=False,
                ),
            )
            execution.log.error("challenge_too_large", size=len(body))
            # If this raises (the failure could not be published) the session stays: the
            # message is redelivered, and whatever is then left expires by itself.
            await self._publish_result(execution, started_at, clock, failure, duplicate=False)
            # Reported: nobody will ever be asked this question, so nobody will resume it.
            if self.sessions is not None:
                await self.sessions.delete(outcome.session_ref)
            return
        try:
            await self.publisher.publish(
                JOB_INTERVENTION_REQUIRED, body, message.message_id, message.correlation_id
            )
        except PublishRefused as error:
            execution.log.error("intervention_not_published", error=repr(error))
            raise _HandBack from error
        except Exception as error:
            execution.log.error("intervention_not_published", error=repr(error))
            raise SessionLost from error
        execution.log.info(
            "job_waiting_for_human",
            kind=challenge.kind,
            session_ref=outcome.session_ref,
            duration_ms=int((time.monotonic() - clock) * 1000),
        )

    async def _publish_result(
        self,
        execution: _Execution,
        started_at: datetime,
        clock: float,
        outcome: _Outcome,
        *,
        duplicate: bool,
        ctx: JobContext | None = None,
        telemetry: bool = True,
    ) -> None:
        duration_ms = int((time.monotonic() - clock) * 1000)
        assert outcome.outcome is not None
        # DAF Phase 3: how the cleanup ended, and where a failed lookup went (evidence.py).
        cleanup = ctx._cleanup_result if ctx is not None else None
        network = (
            ctx._network_journal.lines() or None
            if ctx is not None and outcome.outcome is Outcome.FAILURE
            else None
        )
        payload = JobResult(
            **self._identity(execution, started_at),
            finished_at=utc_now(),
            outcome=outcome.outcome,
            raw_response=outcome.answer.raw_response if outcome.answer else outcome.evidence,
            # Read as a list already (``without_login_in_events``); anything else, None too,
            # fails the contract and is reported so (it raised here, and went to the dead
            # letters to be tried again; bug fixes 6b).
            events=outcome.answer.events if outcome.answer else None,
            shipment=outcome.answer.shipment if outcome.answer else None,
            result=getattr(outcome.answer, "result", None),
            error=outcome.error,
            metrics=Metrics(
                duration_ms=duration_ms,
                cleanup=cleanup,
                network=network,
                **(ctx._telemetry() if ctx is not None and telemetry else {}),
            ),
        )
        message = JobResultEnvelope.model_validate(
            {**self._envelope(execution, JOB_RESULT), "payload": payload}
        )
        body = message.to_bytes()
        if (
            len(body) > MAX_MESSAGE_BYTES
            and payload.raw_response is not None
            and payload.outcome is not Outcome.SUCCESS
        ):
            # A failure's page is what a repair is made from (Review_1 part 3a: dropped, the
            # failure was never counted and the adapter never repaired). It is cut, by halves,
            # until the result fits; only a page that cannot fit at all is dropped below.
            raw = payload.raw_response
            text = (
                raw.body
                if isinstance(raw.body, str)
                else json.dumps(raw.body, ensure_ascii=False, default=str)
            )
            limit = MAX_EVIDENCE_BYTES
            while len(body) > MAX_MESSAGE_BYTES and limit > _SMALLEST_PAGE_BYTES:
                limit = max(limit // 2, _SMALLEST_PAGE_BYTES)
                cut = raw.model_copy(update={"body": cut_to_encoded_bytes(text, limit)})
                payload = payload.model_copy(update={"raw_response": cut})
                message = JobResultEnvelope.model_validate(
                    {**self._envelope(execution, JOB_RESULT), "payload": payload}
                )
                body = message.to_bytes()
            if len(body) <= MAX_MESSAGE_BYTES:
                execution.log.warning("raw_response_cut", limit=limit)
        if len(body) > MAX_MESSAGE_BYTES and payload.raw_response is not None:
            # Too large with the provider's page: the events (or the outcome) matter more than
            # the page (bug fixes 2, item 6). SUCCESS must carry a raw_response, so it gets a
            # short note instead of the page.
            execution.log.warning("raw_response_dropped", size=len(body))
            note = None
            if payload.outcome is Outcome.SUCCESS:
                note = RawResponse(
                    content_type="application/json",
                    body={"omitted": f"the provider's answer made the result {len(body)} bytes, "
                          "over the message size limit; it was not kept"},
                )  # fmt: skip
            payload = payload.model_copy(update={"raw_response": note})
            message = JobResultEnvelope.model_validate(
                {**self._envelope(execution, JOB_RESULT), "payload": payload}
            )
            body = message.to_bytes()
        if len(body) > MAX_MESSAGE_BYTES:
            # Too large even without the page. Report that instead of sending it.
            execution.log.error("result_too_large", size=len(body))
            payload = payload.model_copy(
                update={
                    "outcome": Outcome.FAILURE,
                    "raw_response": None,
                    "events": None,
                    "shipment": None,
                    "result": None,
                    "error": ErrorInfo(
                        error_class=ErrorClass.INTERNAL,
                        message=f"result of {len(body)} bytes exceeds the message size limit",
                        retryable=False,
                    ),
                }
            )
            message = JobResultEnvelope.model_validate(
                {**self._envelope(execution, JOB_RESULT), "payload": payload}
            )
            body = message.to_bytes()
        try:
            for _ in range(2 if duplicate else 1):
                await self.publisher.publish(JOB_RESULT, body, message.message_id, message.correlation_id)
        except PublishRefused as error:
            execution.log.error("job_result_not_published", error=repr(error))
            raise _HandBack from error
        except Exception as error:
            execution.log.error("job_result_not_published", error=repr(error))
            raise SessionLost from error
        execution.log.info(
            "job_finished",
            outcome=payload.outcome.value,
            error_class=payload.error.error_class.value if payload.error else None,
            duration_ms=duration_ms,
        )


#: Beside the number itself; a result carries ten parameters.
_MAX_INPUT_PARAMS = 9


def _as_saved(session: dict[str, Any]) -> dict[str, Any]:
    """The session as it would come back from the session store, for an adapter that goes on
    without a pause (DAF Phase 18): a copy made of plain JSON, without the worker's own entries."""
    try:
        saved = json.loads(json.dumps(session))
    except (ValueError, TypeError, RecursionError) as error:
        raise SessionNotStorable(
            f"the adapter's session cannot be saved ({type(error).__name__}: too large or not JSON)"
        ) from None
    return {k: v for k, v in saved.items() if k not in (BROWSER_STATE_KEY, LOGIN_REF_KEY, SIGN_IN_KEY)}


async def _again_while_away[T](ask: Callable[[], Awaitable[T]]) -> T:
    """Asks the Engine up to three times while it cannot be reached (it is being restarted)."""
    for wait_s in (0.5, 2.0):
        try:
            return await ask()
        except CredentialServiceUnavailable:
            await asyncio.sleep(wait_s)
    return await ask()


def _scalar_inputs(params: dict[str, Any]) -> list[tuple[str, str]]:
    """The texts and numbers a general task was given, by name."""
    task = params.get("task")
    inputs = task.get("inputs") if isinstance(task, dict) else None
    if not isinstance(inputs, dict):
        return []
    return [(k, str(v)) for k, v in inputs.items() if isinstance(v, str | int | float) and v != ""]


def _failed_fields(error: ValidationError) -> str:
    """Where a contract check failed (field paths and the kind of failure), never the values:
    they come from the provider and may hold anything."""
    places = sorted(
        {".".join(str(part) for part in item["loc"]) + f" ({item['type']})" for item in error.errors()}
    )
    return ", ".join(places[:5])[:400]


#: Libraries whose exceptions are the infrastructure's or the courier's failures, not the
#: adapter's: a session that could not be saved after the page was read, or a courier that
#: answered a second request with HTTP 503 (``raise_for_status``), is no bug of the adapter.
_INFRASTRUCTURE_MODULES = (
    "redis",
    "aio_pika",
    "aiormq",
    "pamqp",
    "asyncio",
    "httpx",
    "httpcore",
    "ssl",
    "socket",
)
#: The machine's failures (a socket reset, out of memory, a structure too deep), not the code's.
_MACHINE_ERRORS = (OSError, MemoryError, RecursionError)


def crashed_on_answer(error: BaseException) -> bool:
    """Whether ``error`` is a crash of the adapter's own code: not one of the SDK's errors (an
    address refused by the fence, a login that could not be fetched), not a network failure
    and not the session store's or the broker's."""
    if isinstance(error, (AdapterError, *_MACHINE_ERRORS)):
        return False
    if describe(error).error_class is not ErrorClass.INTERNAL:
        return False
    return type(error).__module__.split(".")[0] not in _INFRASTRUCTURE_MODULES


@dataclass(frozen=True)
class _Outcome:
    #: ``None`` when the execution stopped for a human answer instead of finishing.
    outcome: Outcome | None
    answer: TrackingResult | None = None
    error: ErrorInfo | None = None
    challenge: Challenge | None = None
    session_ref: str | None = None
    #: The provider answer that could not be read, for a failure of that kind.
    evidence: RawResponse | None = None


# ---------------------------------------------------------------------- RabbitMQ transport


class _AmqpDelivery:
    """Adapts an aio-pika message to the ``Delivery`` interface."""

    def __init__(self, message: AbstractIncomingMessage) -> None:
        self._message = message

    @property
    def body(self) -> bytes:
        return self._message.body

    @property
    def delivery_count(self) -> int:
        # Quorum queues report earlier failed deliveries in this header (absent on the first).
        count = self._message.headers.get("x-delivery-count", 0)
        if isinstance(count, int) and count > 0:
            return count
        return 1 if self._message.redelivered else 0

    async def ack(self) -> None:
        await self._message.ack()

    async def reject(self) -> None:
        await self._message.reject(requeue=False)


def broker_user(amqp_url: str) -> str | None:
    """The user name in an AMQP URL (``amqp://user:password@host/vhost``), never the password."""
    from urllib.parse import unquote, urlsplit

    name = urlsplit(amqp_url).username
    return unquote(name) if name else None


async def _close_quietly(exchange: aio_pika.abc.AbstractExchange, after_s: float = 0.0) -> None:
    await asyncio.sleep(after_s)
    channel = getattr(exchange, "channel", None)
    close = getattr(channel, "close", None)
    if close is None:
        return
    with contextlib.suppress(Exception):
        await asyncio.wait_for(close(), 5)


class AmqpPublisher:
    """Publishes worker events on a channel with publisher confirms."""

    def __init__(
        self,
        exchange: aio_pika.abc.AbstractExchange,
        routes: WorkerRoutes,
        timeout_s: float = 10.0,
        user: str | None = None,
        reopen: Callable[[], Awaitable[aio_pika.abc.AbstractExchange]] | None = None,
    ) -> None:
        self._exchange = exchange
        # Opens a fresh publishing channel on the same connection (bug fixes 2, item 7).
        self._reopen = reopen
        # Several jobs whose publishes fail together open one new channel, not one each.
        self._reopening = asyncio.Lock()
        # Old channels waiting to be closed (a reference keeps their task alive).
        self._closing: set[asyncio.Task[None]] = set()
        # The broker account this worker connected with. Every event carries it as user_id;
        # RabbitMQ refuses a message whose user_id is not the connection's own, and the Engine
        # accepts an event only from the account of the adapter the job belongs to.
        self._user = user
        self._keys = {
            JOB_STARTED: routes.started_routing_key,
            JOB_RESULT: routes.result_routing_key,
            JOB_INTERVENTION_REQUIRED: routes.intervention_routing_key,
        }
        self._timeout_s = timeout_s

    async def publish(self, message_type: str, body: bytes, message_id: str, correlation_id: str) -> None:
        message = aio_pika.Message(
            body,
            content_type="application/json",
            delivery_mode=aio_pika.DeliveryMode.PERSISTENT,
            message_id=message_id,
            correlation_id=correlation_id,
            type=message_type,
            user_id=self._user,
        )
        # mandatory + confirms: returns only when the broker has routed and stored the message.
        used = self._exchange
        try:
            await used.publish(message, self._keys[message_type], mandatory=True, timeout=self._timeout_s)
            return
        except Exception as error:
            if self._reopen is None:
                raise
            first = error
        # Once more on a fresh channel: a channel the broker closed (or one stuck after an
        # error) is the usual cause. If the connection is gone, that fails too and the
        # session is rebuilt.
        async with self._reopening:
            if self._exchange is used:
                try:
                    self._exchange = await self._reopen()
                except Exception:
                    raise first from None
                # The old channel is closed, not left open: one per failed publish would add
                # up to the connection's channel limit (bug fixes 3). Not at once: other jobs
                # may still wait for a confirm on it, and a healthy channel closed under them
                # would fail their publish. After the publish timeout each of them is done.
                closing = asyncio.create_task(_close_quietly(used, after_s=self._timeout_s + 1))
                self._closing.add(closing)
                closing.add_done_callback(self._closing.discard)
        try:
            await self._exchange.publish(
                message, self._keys[message_type], mandatory=True, timeout=self._timeout_s
            )
        except Exception as error:
            raise PublishRefused(f"the broker refused the message twice ({type(error).__name__})") from error


class WorkerProcess:
    """Owns the RabbitMQ session for one adapter: connect, consume, reconnect, shut down."""

    def __init__(
        self,
        adapter: Adapter,
        settings: WorkerSettings,
        *,
        exit_process: Callable[[int], NoReturn] = _hard_exit,
    ) -> None:
        self.adapter = adapter
        self.settings = settings
        self.routes = routes_for(adapter.key, settings.topology_path, settings.worker_topology_prefix)
        self.log = get_logger(adapter_key=adapter.key)
        # One resolver (and connection pool) for the whole process, if the worker has a token.
        self.resolver: HttpCredentialResolver | None = None
        if settings.worker_engine_internal_url and settings.worker_token is not None:
            self.resolver = HttpCredentialResolver(
                settings.worker_engine_internal_url, settings.worker_token.get_secret_value()
            )
        # One session store for the whole process, if the adapter may wait for human answers.
        self.sessions: SessionStore | None = None
        store_url = (
            settings.worker_session_store_url.get_secret_value() if settings.worker_session_store_url else ""
        )
        session_key = settings.worker_session_key.get_secret_value() if settings.worker_session_key else ""
        if store_url and session_key:
            self.sessions = RedisSessionStore(
                store_url,
                session_key,
                prefix=f"{settings.worker_topology_prefix}courier:session:{adapter.key}:",
                control_prefix=f"{settings.worker_topology_prefix}courier:resume:{adapter.key}:",
                login_prefix=f"{settings.worker_topology_prefix}courier:login:{adapter.key}:",
            )
        elif store_url or session_key:
            # Half configured: the worker runs, but a lookup that needs a person will fail.
            self.log.warning(
                "session_store_disabled",
                reason="WORKER_SESSION_STORE_URL and WORKER_SESSION_KEY must both be set",
            )
        #: One browser for the whole process, for an adapter that reads its courier in one
        #: (Review_1 part 3d); fenced like the adapter's HTTP clients.
        self.browser: ContainedBrowser | None = None
        # Only a literal True, as the AI repair service reads it (guard.uses_browser).
        if adapter.uses_browser is True:
            installed = fence.installed()
            if installed is None:
                raise RuntimeError("a browser adapter runs only with the fence installed (run())")
            self.browser = ContainedBrowser(installed)
        self._stopping = asyncio.Event()
        self._exit_process = exit_process
        #: Set while a session is consuming. Tests wait on it.
        self.consuming = asyncio.Event()
        #: Who this process is in the Engine's list of checks.
        self._name = settings.worker_id or f"{adapter.key}-{secrets.token_hex(4)}"
        self._environment: preflight.Environment | None = None

    def stop(self) -> None:
        """Begin a graceful shutdown (also what SIGTERM does)."""
        self._stopping.set()

    async def run(self) -> None:
        """Runs until ``stop()``; reconnects with a capped back-off when the session is lost."""
        await self.adapter.startup()
        later: asyncio.Task[None] | None = None
        try:
            look, report = await self._preflight()
            if not self._stopping.is_set():
                later = asyncio.create_task(self._after_preflight(look, report))
            delay = 0.5
            while not self._stopping.is_set():
                began = time.monotonic()
                try:
                    await self._session()
                except Exception as error:
                    self.log.error("broker_session_ended", error=repr(error), retry_in_s=delay)
                if self._stopping.is_set():
                    break
                if time.monotonic() - began > 30:
                    delay = 0.5
                await self._sleep_or_stop(delay)
                delay = min(delay * 2, 15.0)
        finally:
            if later is not None:
                later.cancel()
                await asyncio.gather(later, return_exceptions=True)
            await self.adapter.shutdown()
            if self.browser is not None:
                await self.browser.close()
            if self.resolver is not None:
                await self.resolver.aclose()
            if self.sessions is not None:
                await self.sessions.aclose()
            self.log.info("worker_stopped")

    # -------------------------------------------------------------- preflight (DAF Phase 17)

    async def _tell_engine(self, about: str, body: dict[str, Any]) -> tuple[bool, dict[str, Any]]:
        """Whether the Engine took it (or never will: it is older), and what it said."""
        if self.resolver is None:
            return True, {}
        try:
            return True, await self.resolver.preflight(about, body) or {}
        except Exception as error:
            self.log.warning("preflight_not_reported", about=about, error_type=type(error).__name__)
            return False, {}

    async def _about_this_worker(self) -> dict[str, Any]:
        if self._environment is None:
            self._environment = await asyncio.to_thread(
                preflight.Environment.of, self.adapter, code_digest(type(self.adapter))
            )
        return {"environment": self._environment.wire(), "worker_id": self._name}

    @contextlib.asynccontextmanager
    async def _own_browser(self) -> AsyncIterator[ContainedBrowser | None]:
        """A browser apart from the jobs', started only if it is used and closed after: one that
        hangs is never the one of the next try, and none waits in memory for the first job."""
        installed = fence.installed()
        if self.browser is None or installed is None:
            yield None
            return
        browser = ContainedBrowser(installed)
        try:
            yield browser
        finally:
            await preflight.ended(browser.close(), 3 * STOP_STEP_S)

    async def _checked_once(self) -> tuple[bool, dict[str, Any], dict[str, Any] | None]:
        """One round: which checks, the checks, the report. Whether they passed, what the Engine
        said first, and the report if it could not be handed over."""
        about = await self._about_this_worker()
        _, said = await self._tell_engine("open", about)
        mode: preflight.Mode = "fast" if said.get("mode") == "fast" else "full"
        async with self._own_browser() as browser:
            done = await preflight.check(self.adapter, mode, browser)
        report = {**about, "mode": mode, "suites": [s.wire() for s in done.suites]}
        taken, answer = await self._tell_engine("done", report)
        # The Engine knows which checks must be there; without it, all that ran must have passed.
        passed = done.passed and answer.get("passed") is not False
        log = self.log.info if passed else self.log.error
        log(
            "preflight_passed" if passed else "preflight_failed",
            mode=mode,
            checks={s.name: s.result for s in done.suites},
            why=[s.detail for s in done.suites if s.detail],
        )
        return passed, said, None if taken else report

    async def _preflight(self) -> tuple[bool, dict[str, Any] | None]:
        """Returns once this worker may take work: whether the site is to be looked at, and a
        report still to be handed over. Until then nothing is taken from the queue."""
        waits = iter(PREFLIGHT_WAITS_S)
        wait = 0.0
        said: dict[str, Any] = {}
        report: dict[str, Any] | None = None
        while not self._stopping.is_set():
            checking = asyncio.create_task(self._checked_once())
            stopping = asyncio.create_task(self._stopping.wait())
            await asyncio.wait({checking, stopping}, return_when=asyncio.FIRST_COMPLETED)
            stopping.cancel()
            if not checking.done():  # asked to stop: the checks are not waited for
                checking.cancel()
                await asyncio.gather(checking, return_exceptions=True)
                break
            if (error := checking.exception()) is not None:
                self.log.error("preflight_broken", error_type=type(error).__name__)
                passed = False
            else:
                passed, said, report = checking.result()
            if passed:
                return said.get("look") is True, report
            wait = next(waits, wait)
            await self._sleep_or_stop(wait)
        return False, None

    async def _after_preflight(self, look: bool, report: dict[str, Any] | None) -> None:
        """Beside the work: the report that could not be handed over, the look at the site, and the
        full checks again when the last ones become old. This worker goes on working whatever they
        say; the Engine starts no new run of a task whose newest checks failed."""
        passed, looked = True, False
        while True:
            try:
                while report is not None:
                    await asyncio.sleep(REPORT_AGAIN_S)
                    taken, answer = await self._tell_engine("done", report)
                    if taken:
                        report = None
                        if answer.get("passed") is False:  # something changed meanwhile
                            passed, said, report = await self._checked_once()
                            look = passed and said.get("look") is True
                seen = None
                if look:
                    looked = True
                    async with self._own_browser() as browser:
                        seen = await preflight.look(self.adapter, browser)
                if seen is not None:
                    self.log.info("site_looked_at", result=seen.result, missing=list(seen.missing))
                    about = await self._about_this_worker()
                    await self._tell_engine("look", {**about, "look": seen.wire()})
                look = False
                await asyncio.sleep(CHECK_AGAIN_S)
                if passed:
                    about = await self._about_this_worker()
                    _, said = await self._tell_engine("open", {**about, "working": True})
                    # "failed" is another copy's word: this one has passed.
                    if said.get("trigger") not in ("old", "logins_changed"):
                        # A site that was paused is looked at when it no longer is.
                        look = said.get("look") is True and not looked
                        continue
                passed, said, report = await self._checked_once()
                look = passed and said.get("look") is True
            except Exception as error:
                self.log.warning("preflight_later_failed", error_type=type(error).__name__)
                look = False
                await asyncio.sleep(REPORT_AGAIN_S)

    async def _sleep_or_stop(self, seconds: float) -> None:
        with contextlib.suppress(TimeoutError):
            await asyncio.wait_for(self._stopping.wait(), seconds)

    async def _session(self) -> None:
        connection = await aio_pika.connect(self.settings.worker_amqp_url.get_secret_value(), timeout=10)
        try:

            async def publishing_exchange() -> aio_pika.abc.AbstractExchange:
                channel = await connection.channel(publisher_confirms=True, on_return_raises=True)
                return await channel.get_exchange(self.routes.events_exchange, ensure=False)

            exchange = await publishing_exchange()
            worker = Worker(
                self.adapter,
                self.settings,
                AmqpPublisher(
                    exchange,
                    self.routes,
                    user=broker_user(self.settings.worker_amqp_url.get_secret_value()),
                    reopen=publishing_exchange,
                ),
                resolver=self.resolver,
                sessions=self.sessions,
                logins=self.sessions if isinstance(self.sessions, RedisSessionStore) else None,
                exit_process=self._exit_process,
                browser=self.browser,
            )

            consume_channel = await connection.channel()
            await consume_channel.set_qos(prefetch_count=self.settings.prefetch)
            # Passive lookup: fails if the Engine has not declared the queue yet, and the
            # session is retried. The worker never creates topology.
            queue = await consume_channel.get_queue(self.routes.job_queue, ensure=True)

            async def on_message(message: AbstractIncomingMessage) -> None:
                await worker.submit(_AmqpDelivery(message))

            consumer_tag = await queue.consume(on_message)
            self.consuming.set()
            self.log.info(
                "worker_consuming",
                worker_id=worker.worker_id,
                queue=self.routes.job_queue,
                concurrency=self.settings.worker_concurrency,
                prefetch=self.settings.prefetch,
            )

            waiters: list[asyncio.Future[Any]] = [
                asyncio.ensure_future(self._stopping.wait()),
                asyncio.ensure_future(worker.session_lost.wait()),
                asyncio.ensure_future(connection.closed()),
                # A consume channel the broker closed delivers nothing more: reconnect as for
                # a lost connection (bug fixes 2, item 7).
                asyncio.ensure_future(consume_channel.closed()),
            ]
            await asyncio.wait(waiters, return_when=asyncio.FIRST_COMPLETED)
            for waiter in waiters:
                waiter.cancel()
            self.consuming.clear()

            if consume_channel.is_closed and not self._stopping.is_set():
                self.log.error("consume_channel_closed")
            # From here no delivery starts a job, also not one waiting for a slot: it could
            # not be acknowledged on this connection, and would run again (bug fixes 9).
            worker.close()
            if self._stopping.is_set() and not connection.is_closed and not consume_channel.is_closed:
                # Graceful: stop taking new jobs, let the running ones finish and report.
                await queue.cancel(consumer_tag)
                await worker.drain(self.settings.worker_shutdown_grace_s)
            else:
                # The session is unusable. Running jobs cannot report on it; cancel them
                # (cleanup still runs) and let RabbitMQ redeliver their messages.
                await worker.drain(0)
                if worker.session_lost.is_set():
                    raise SessionLost("a result could not be published")
        finally:
            self.consuming.clear()
            if not connection.is_closed:
                await connection.close()


def install_signal_handlers(process: WorkerProcess) -> None:
    loop = asyncio.get_running_loop()
    for signum in (signal.SIGTERM, signal.SIGINT):
        loop.add_signal_handler(signum, process.stop)
