"""The interface every courier adapter implements."""

from __future__ import annotations

from abc import ABC, abstractmethod
from dataclasses import dataclass, field
from typing import Any, ClassVar, Literal

from .context import JobContext
from .contracts import RawResponse, ShipmentDetails, TrackingEvent
from .evidence import CleanupResult
from .interventions import Field

#: What a person answered: one text (a one-time code, a CAPTCHA) or named values (a login, a
#: relogin, a session; the names its ``fields`` gave).
Answer = str | dict[str, str]

RELOGIN_PROMPT = "The courier ended the session. Sign in again to continue this lookup."


@dataclass(frozen=True)
class TrackRequest:
    """What to look up."""

    provider_code: str
    tracking_number: str
    #: Provider-specific, non-secret parameters from the tracking request.
    params: dict[str, Any] = field(default_factory=dict)

    @property
    def number_type(self) -> str | None:
        """The kind of number the user said it is: "LR" (also written LRN, GR or bilty),
        "AWB", "DOCKET", "CONSIGNMENT", "CNOTE", "WAYBILL", ... or None when not said. A
        courier that tracks each kind apart (an AWB on one page, an LRN on another) tries the
        said kind first, then the others."""
        value = self.params.get("number_type")
        return value if isinstance(value, str) and value else None

    @property
    def person_waiting(self) -> bool:
        """Whether a person asked for this lookup and is waiting for it (2026-12-10). False
        for the automatic re-checks, which nobody watches."""
        return self.params.get("person_waiting") is True

    @property
    def wants_details(self) -> bool:
        """Whether the person asked for the more the courier shows after their own details
        (2026-12-10): the mobile number or e-mail given at booking and a code the courier then
        sends there, or their sign-in at the courier. Only then may the adapter ask for them
        (``details_required``, then ``otp_required``), one step at a time. Every other lookup
        returns the basic result, with ``ShipmentDetails(more_details="mobile")`` (or "email",
        "login") where the courier shows more."""
        return self.params.get("details") is True


@dataclass(frozen=True)
class TrackingResult:
    """A successful answer from the provider.

    ``events`` carry the provider's own status wording; adapters never normalize statuses —
    the Engine does that with its mapping table.
    """

    raw_response: RawResponse
    events: list[TrackingEvent]
    #: The ETA, origin, destination and weight, when the courier shows them (Review_1 part
    #: 3c). Never the recipient.
    shipment: ShipmentDetails | None = None
    #: A general task's result (``TaskAdapter``, DAF Phase 13); None for a courier's lookup.
    result: dict[str, Any] | None = None


class Adapter(ABC):
    """One courier integration.

    An adapter only fetches and extracts. It never touches the Engine's database, never
    decides about retries, and is handed no credentials through messages.

    ``track`` must be async and must not block the event loop: several jobs run on one loop,
    so a blocking call would stall all of them. CPU-heavy or blocking work belongs in
    ``asyncio.to_thread``.
    """

    #: True: the adapter reads its courier in a real browser (``ctx.browser()``, Review_1 part
    #: 3d) and runs in a worker of the browser image.
    uses_browser: ClassVar[bool] = False

    #: Matches ``adapters.key`` in the Engine and the routing key ``job.track.v1.<key>``.
    key: ClassVar[str]
    #: Semantic version, reported with every execution.
    version: ClassVar[str]
    #: What a person types to sign in again when the courier ends a session (``AuthExpired``)
    #: and no saved login helps. Empty: the lookup fails with AUTH_EXPIRED instead. When set,
    #: ``resume`` is called with the session ``{RELOGIN_KEY: True}`` and the typed values.
    relogin_fields: ClassVar[tuple[Field, ...]] = ()
    #: The words shown to that person (the adapter's own, never the courier's page).
    relogin_prompt: ClassVar[str] = RELOGIN_PROMPT
    #: Up to five INVENTED numbers in the courier's format (same letters/digits pattern as its
    #: real numbers, other values). A soft check only: the Engine asks the user before sending
    #: a number of another shape, and the user can send it anyway. Empty: no check.
    number_examples: ClassVar[tuple[str, ...]] = ()
    #: How the courier's site writes numeric dates (Phase 9, A3): day first (``DMY``, as in
    #: India), month first (``MDY``) or year first (``YMD``). ``dates.event`` reads by it.
    date_order: ClassVar[Literal["DMY", "MDY", "YMD"]] = "DMY"
    #: The time zone of the times the courier's site shows when they name none (an IANA name).
    timezone: ClassVar[str] = "Asia/Kolkata"

    #: The site's public start page (``https://...``), and CSS selectors of what must be on it for
    #: the adapter to work (DAF Phase 17). After each change of the program, the packages or the
    #: browser the worker opens it once, without a login and without filling anything in, and the
    #: platform's administrators see whether it is still the page this adapter was written for.
    #: Empty: nothing is looked at.
    start_page: ClassVar[str] = ""
    start_page_has: ClassVar[tuple[str, ...]] = ()

    async def startup(self) -> None:  # noqa: B027 - optional hook
        """Open process-wide resources (called once before consuming)."""

    async def shutdown(self) -> None:  # noqa: B027 - optional hook
        """Release process-wide resources (called once after the last job)."""

    async def logout(self, ctx: JobContext) -> CleanupResult | None:
        """Sign the courier session out when a lookup ends (DAF Phase 3, M6). Called at most
        once per job, before the result is reported, also when the worker is stopped; never
        while the session waits for a person's answer. Return ``"logout_verified"`` once the
        courier's page shows the sign-out (poll for it: a slow page is normal),
        ``"external_expiry"`` when the courier had already ended the session, or None when
        nothing was signed out (the default; also for an adapter that keeps a saved sign-in
        for later lookups). It is bounded by the worker's cleanup time; an error or anything
        else counts as ``"unknown"``. The job's clients and pages are still open here."""
        return None

    @abstractmethod
    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        """Look the shipment up.

        Return a ``TrackingResult``; raise ``ShipmentNotFound`` if the provider does not know
        the number; raise an ``AdapterError`` subclass for failures. The call is cancelled if
        it exceeds the job's execution budget.

        If the provider asks for a one-time code or a CAPTCHA, raise ``otp_required(...)`` or
        ``captcha_required(...)`` with the session needed to continue, and implement ``resume``;
        for a login only a person can give, ``login_required(...)`` (or ``session_required``).
        """

    async def resume(
        self, request: TrackRequest, ctx: JobContext, session: dict[str, Any], response: Answer
    ) -> TrackingResult:
        """Continue a lookup that stopped for a human answer.

        ``session`` is what ``track`` handed over; ``response`` is what the user typed: a
        ``str`` for a one-time code or a CAPTCHA, a ``dict`` of the named values for a login,
        a relogin or a session. This may run in another worker process than ``track`` did, so
        nothing may be kept on the adapter between the two. Outcomes are the same as for
        ``track``; if the provider did not accept the answer and asks again, raise a new
        challenge.

        ``response`` is a secret of the user: use it, do not log or store it.
        """
        raise NotImplementedError(f"adapter {self.key!r} raised a challenge but does not implement resume()")
