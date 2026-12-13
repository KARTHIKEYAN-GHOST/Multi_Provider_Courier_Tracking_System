"""The transport ladder's runtime contract (DAF Phase 7, M15; spec 14 §2, §3, §5, §6.2).

A step may have several implementations of one contract: the browser one (always kept
working) and a cheaper rung (``hybrid:tap``, ``hybrid:inpage``, ``direct``). Which one runs is
the Engine's decision (``Plan``: the kill switch, the step's state, the owner's probe budget);
the worker only follows it and reports what happened (``Attempt``, sent with the result):

- ``browser`` / ``keepalive_browser``: the browser implementation only.
- ``shadow`` (probe): the browser implementation produces and validates the real result first;
  then the candidate runs once (never retried), its result is compared and DISCARDED.
- ``primary``: the candidate runs; a failed precheck sends nothing and uses the browser. A
  candidate that fails or does not validate falls back to the browser only when the step is
  read-only and sequence-neutral; otherwise the lookup is ambiguous (``Ambiguous``), never
  retried.

A stop condition (a login, error or expired page, an unexpected status, a security notice, a
failed session check) is reported (``Attempt.stop``): the Engine trips the kill switch, which
only a person resets.
"""

from __future__ import annotations

import hashlib
import json
import re
import time
from collections.abc import Awaitable, Callable
from dataclasses import asdict, dataclass, field
from typing import Any, Literal

from .contracts import ErrorClass
from .errors import AdapterError

Mode = Literal["browser", "keepalive_browser", "shadow", "primary", "tap_compare"]
STOPS = frozenset(
    {
        "login_page",
        "error_page",
        "unexpected_status",
        "session_check_failed",
        "new_anti_automation",
        "security_notice",
    }
)


class Ambiguous(AdapterError):
    """The candidate failed on a step that is not read-only and sequence-neutral: whether the
    courier acted is unknown, so the lookup is not retried (spec 02 §5)."""

    error_class = ErrorClass.INTERNAL
    retryable = False

    def __init__(self, message: str, attempt: Attempt | None = None) -> None:
        super().__init__(message)
        #: What the step did: reported even though the lookup fails (the Engine trips the
        #: switch or demotes the step on it).
        self.attempt = attempt


class StopCondition(Exception):
    """Raised by a candidate (or its validator) that saw a stop condition (one of ``STOPS``)."""

    def __init__(self, kind: str) -> None:
        super().__init__(kind)
        self.kind = kind if kind in STOPS else "unexpected_status"


@dataclass(frozen=True)
class Plan:
    """The Engine's decision for one step of this lookup."""

    stage: str
    step: str
    mode: Mode = "browser"
    transport: str = "browser"
    endpoint_id: str | None = None
    budget_id: str | None = None
    read_only: bool = True
    sequence_neutral: bool = False
    budget_ms: int = 3000

    @staticmethod
    def browser(stage: str, step: str) -> Plan:
        return Plan(stage, step)


@dataclass
class Attempt:
    """What one step did (``metrics.transport``; values-free)."""

    stage: str
    step: str
    transport: str
    mode: str
    endpoint_id: str | None = None
    budget_id: str | None = None
    precheck_ok: bool = True
    sent: bool = False
    dur_ms: int = 0
    equivalence: str | None = None
    equal: bool | None = None
    session_after: str = "unknown"
    outcome: str = "skipped"
    fallback_reason: str | None = None
    stop: str | None = None
    variant: str | None = None

    def wire(self) -> dict[str, Any]:
        return asdict(self)


@dataclass
class Step[R]:
    """One step's implementations. ``validate`` is the step's own positive evidence (raises or
    returns False when the result is not acceptable); ``equal`` the declared equivalence."""

    browser: Callable[[], Awaitable[R]]
    candidate: Callable[[], Awaitable[R]] | None = None
    precheck: Callable[[], bool] = lambda: True
    validate: Callable[[R], bool] = lambda result: True
    equal: Callable[[R, R], bool] = field(default_factory=lambda: byte_equal)
    equivalence: str = "byte"
    session_alive: Callable[[], Awaitable[bool]] | None = None
    #: What kind of result this was (path variant: "found", "not_found"), for the promotion rule.
    variant: Callable[[R], str | None] = lambda result: None


def _ms(started: float) -> int:
    return min(int((time.monotonic() - started) * 1000), 3_600_000)


def _variant(step: Step[Any], result: Any) -> str | None:
    """The result's kind (for the promotion rule): a short lowercase word, or None."""
    try:
        kind = step.variant(result)
    except Exception:
        return None
    if isinstance(kind, str):
        kind = kind.strip().lower().replace("-", "_").replace(" ", "_")
        if re.fullmatch(r"[a-z_]{1,20}", kind):
            return kind
    return None


async def run_step[R](plan: Plan, step: Step[R]) -> tuple[R, Attempt]:
    """Runs the step as the plan says; returns the result to use and what happened."""
    attempt = Attempt(plan.stage, plan.step, plan.transport, plan.mode, plan.endpoint_id, plan.budget_id)
    if plan.mode in ("browser", "keepalive_browser") or step.candidate is None:
        result = await step.browser()
        attempt.transport, attempt.outcome = "browser", "ok"
        attempt.variant = _variant(step, result)
        return result, attempt
    if plan.mode in ("shadow", "tap_compare"):
        real = await step.browser()
        if not step.validate(real):
            # The real path failed: no probe in a run already in exception (spec 14 §5).
            attempt.outcome = "skipped"
            return real, attempt
        attempt.variant = _variant(step, real)
        if not _precheck(step):
            attempt.precheck_ok, attempt.fallback_reason = False, "precheck"
            return real, attempt
        started = time.monotonic()
        attempt.sent = True
        try:
            probe = await step.candidate()
            attempt.dur_ms = _ms(started)
            attempt.equivalence = step.equivalence
            attempt.equal = bool(step.validate(probe) and step.equal(real, probe))
            attempt.outcome = "equal" if attempt.equal else "mismatch"
        except StopCondition as stop:
            attempt.dur_ms, attempt.outcome, attempt.stop = _ms(started), "failed", stop.kind
        except Exception:
            attempt.dur_ms, attempt.outcome = _ms(started), "failed"
        await _session(step, attempt)
        return real, attempt  # the probe's result is never delivered
    # primary
    if not _precheck(step):
        attempt.precheck_ok, attempt.fallback_reason = False, "precheck"
        result = await step.browser()
        attempt.transport, attempt.mode, attempt.outcome = "browser", "fallback", "ok"
        attempt.variant = _variant(step, result)
        return result, attempt
    started = time.monotonic()
    attempt.sent = True
    reason: str
    try:
        result = await step.candidate()
        attempt.dur_ms = _ms(started)
        if step.validate(result):
            attempt.outcome = "ok"
            attempt.variant = _variant(step, result)
            return result, attempt
        reason = "invalid"
    except StopCondition as stop:
        attempt.dur_ms, attempt.outcome, attempt.stop = _ms(started), "failed", stop.kind
        await _session(step, attempt)
        raise Ambiguous(f"stop condition on {plan.stage}.{plan.step}: {stop.kind}", attempt) from None
    except TimeoutError:
        attempt.dur_ms, reason = _ms(started), "timeout"
    except Exception:
        attempt.dur_ms, reason = _ms(started), "invalid"
    attempt.outcome, attempt.fallback_reason = "failed", reason
    if plan.read_only and plan.sequence_neutral:
        result = await step.browser()
        attempt.transport, attempt.mode = "browser", "fallback"
        attempt.variant = _variant(step, result)
        return result, attempt
    raise Ambiguous(
        f"{plan.stage}.{plan.step}: the {plan.transport} call failed ({reason}) "
        "on a step that is not safe to repeat",
        attempt,
    )


def _precheck(step: Step[Any]) -> bool:
    try:
        return bool(step.precheck())
    except Exception:
        return False


async def _session(step: Step[Any], attempt: Attempt) -> None:
    if step.session_alive is None:
        return
    try:
        alive = await step.session_alive()
    except Exception:
        alive = False
    attempt.session_after = "alive" if alive else "expired"
    if not alive and attempt.stop is None:
        attempt.stop = "session_check_failed"


# ----------------------------------------------------------------------------- equivalence (§6.2)


def _bytes(value: Any) -> bytes:
    if isinstance(value, bytes):
        return value
    if isinstance(value, str):
        return value.encode()
    return json.dumps(value, sort_keys=True, default=str).encode()


def byte_equal(a: Any, b: Any) -> bool:
    """sha256 equal."""
    return hashlib.sha256(_bytes(a)).digest() == hashlib.sha256(_bytes(b)).digest()


def events_equal(a: Any, b: Any) -> bool:
    """Tracking results: the same (time, status, place, description) events, in order, and the
    same shipment status; other fields (a generation time, ordering keys) are ignored."""

    def get(item: Any, name: str) -> Any:
        return item.get(name) if isinstance(item, dict) else getattr(item, name, None)

    def key(result: Any) -> tuple[Any, ...]:
        rows = [
            (
                str(get(e, "occurred_at")),
                get(e, "raw_status"),
                get(e, "raw_location"),
                get(e, "raw_description"),
            )
            for e in get(result, "events") or []
        ]
        return (tuple(rows), get(result, "status"))

    return key(a) == key(b)


_STAMP = re.compile(r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}(:\d{2})?(\.\d+)?Z?|\d{1,2}:\d{2}(:\d{2})?")


def text_equal(a: str, b: str) -> bool:
    """Text equal after masking timestamps (the PDF rule's text half)."""
    return _STAMP.sub("<t>", a).split() == _STAMP.sub("<t>", b).split()


def tap_equal(a: Any, b: Any) -> bool:
    """A tapped figure equals the browser's to the last digit."""
    return str(a).strip() == str(b).strip()
