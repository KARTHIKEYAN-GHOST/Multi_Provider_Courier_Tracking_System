"""Errors an adapter raises to tell the Engine what went wrong.

The class decides how the Engine reacts: retryable failures are retried with back-off up to
the provider's attempt limit, the rest fail the job at once. An adapter should raise the most
specific class it can; anything else it raises is reported as ``INTERNAL``.
"""

from __future__ import annotations

import httpx
import pydantic

from .contracts import ErrorClass, ErrorInfo

_MAX_MESSAGE = 2000


class AdapterError(Exception):
    """Base class. ``error_class`` and ``retryable`` are fixed per subclass."""

    error_class: ErrorClass = ErrorClass.UNKNOWN
    retryable: bool = False

    def __init__(self, message: str = "", *, retry_after_ms: int | None = None) -> None:
        super().__init__(message)
        self.message = message or self.__class__.__name__
        self.retry_after_ms = retry_after_ms

    def to_info(self) -> ErrorInfo:
        return ErrorInfo(
            error_class=self.error_class,
            message=self.message[:_MAX_MESSAGE],
            retryable=self.retryable,
            retry_after_ms=self.retry_after_ms,
        )


class NetworkTimeout(AdapterError):
    """The provider did not answer in time."""

    error_class = ErrorClass.NETWORK_TIMEOUT
    retryable = True


class NetworkConnectError(AdapterError):
    """The provider could not be reached."""

    error_class = ErrorClass.NETWORK_CONNECT
    retryable = True


class ProviderServerError(AdapterError):
    """The provider answered with a 5xx status."""

    error_class = ErrorClass.HTTP_5XX
    retryable = True


class RateLimited(AdapterError):
    """The provider asked us to slow down. Pass ``retry_after_ms`` when it said for how long."""

    error_class = ErrorClass.RATE_LIMITED
    retryable = True


class Blocked(AdapterError):
    """The provider refused us (bot detection, IP ban). Retrying at once will not help."""

    error_class = ErrorClass.BLOCKED
    retryable = False


class AuthInvalid(AdapterError):
    error_class = ErrorClass.AUTH_INVALID
    retryable = False


class AuthExpired(AdapterError):
    error_class = ErrorClass.AUTH_EXPIRED
    retryable = False


class ParseError(AdapterError):
    """The response could not be understood."""

    error_class = ErrorClass.PARSE_ERROR
    retryable = False


class WrongShipment(ParseError):
    """The answer is about another shipment than the one asked for. Still a parse error (a
    repair looks at it if it keeps happening), but the answer is never sent with it: it holds
    somebody else's shipment (review of bug fixes 9)."""


class SchemaDrift(AdapterError):
    """The response no longer has the structure the adapter was written for."""

    error_class = ErrorClass.SCHEMA_DRIFT
    retryable = False


class SavedSessionLost(AdapterError):
    """The session saved while waiting for a human answer is gone (expired, or the session
    store lost it). The Engine starts the lookup again, which leads to a fresh challenge."""

    error_class = ErrorClass.SESSION_LOST
    retryable = True


class NotPossible(AdapterError):
    """What was asked cannot be done (the shop sells at most 100 of one item, the account may
    not see that report). Never retried. The message is shown to the person who asked: write
    the reason in plain words, as a whole sentence."""

    error_class = ErrorClass.NOT_POSSIBLE
    retryable = False


class ShipmentNotFound(Exception):
    """The provider does not know the tracking number. This is an answer, not a failure."""


class NothingFound(ShipmentNotFound):
    """A general task's word for it: the site has nothing for these inputs."""


def describe(error: BaseException) -> ErrorInfo:
    """Turns whatever an adapter raised into the error section of a ``job.result``."""
    if isinstance(error, AdapterError):
        return error.to_info()
    # Network failures of the HTTP client, so adapters need not catch and re-raise them.
    # Only the kind of failure is reported: the exception text can contain the URL.
    if isinstance(error, httpx.TimeoutException):
        return NetworkTimeout(f"the provider did not answer in time ({type(error).__name__})").to_info()
    if isinstance(error, httpx.TransportError):
        return NetworkConnectError(f"the provider could not be reached ({type(error).__name__})").to_info()
    # The browser's (Review_1 part 3d), told by module: playwright is only in the browser image.
    if type(error).__module__.startswith("playwright"):
        text = str(error)
        loading = text.startswith(("Page.goto", "Page.reload", "Page.wait_for_load_state", "Frame.goto"))
        if type(error).__name__ == "TimeoutError" and loading:
            return NetworkTimeout("the provider's page did not load in time (browser)").to_info()
        if "net::ERR_" in text:
            return NetworkConnectError("the provider's page could not be reached (browser)").to_info()
    if isinstance(error, pydantic.ValidationError):
        # What the adapter read did not fit a tracking result (a place of 300 characters, a
        # broken character): the same answer fails the same way on every try, so it is not
        # retried, and the answer goes with it for a repair (bug fixes 6b: it was retried as
        # INTERNAL until the tries ran out, without the answer). Only the fields are named:
        # the values are the provider's content.
        fields = sorted({".".join(map(str, item["loc"])) for item in error.errors()})[:5]
        return ParseError(
            f"the provider's answer does not fit a tracking result ({', '.join(fields)})"[:500]
        ).to_info()
    if isinstance(error, TimeoutError):
        return ErrorInfo(
            error_class=ErrorClass.ADAPTER_TIMEOUT,
            message="the adapter did not finish within its execution budget",
            retryable=True,
        )
    # An unexpected exception is a bug in the adapter. The message is sent without the
    # exception text, which could contain provider content; the full error goes to the log.
    return ErrorInfo(
        error_class=ErrorClass.INTERNAL,
        message=f"unexpected {type(error).__name__} in adapter",
        retryable=True,
    )
