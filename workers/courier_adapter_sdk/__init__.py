"""Courier Adapter SDK: the worker runtime and message contracts for courier adapters."""

from . import dates
from .base import Adapter, Answer, TrackingResult, TrackRequest
from .context import JobContext, TaskFile, csv_file
from .contracts import Location, RawResponse, ShipmentDetails, TrackingEvent, Weight
from .credentials import CredentialDenied, Secret
from .errors import (
    AdapterError,
    AuthExpired,
    AuthInvalid,
    Blocked,
    NetworkConnectError,
    NetworkTimeout,
    NothingFound,
    NotPossible,
    ParseError,
    ProviderServerError,
    RateLimited,
    SavedSessionLost,
    SchemaDrift,
    ShipmentNotFound,
    WrongShipment,
)
from .interventions import (
    Field,
    NeedsHuman,
    captcha_required,
    details_required,
    login_required,
    otp_required,
    relogin_required,
    session_required,
)
from .runner import run
from .saved_logins import SavedLogin
from .sessions import RELOGIN_KEY
from .tasks import TaskAdapter, TaskRequest
from .transport import Step, StopCondition, csv_equal, json_equal

__all__ = [
    "RELOGIN_KEY",
    "Adapter",
    "AdapterError",
    "Answer",
    "AuthExpired",
    "AuthInvalid",
    "Blocked",
    "CredentialDenied",
    "Field",
    "JobContext",
    "Location",
    "NeedsHuman",
    "NetworkConnectError",
    "NetworkTimeout",
    "NotPossible",
    "NothingFound",
    "ParseError",
    "ProviderServerError",
    "RateLimited",
    "RawResponse",
    "SavedLogin",
    "SavedSessionLost",
    "SchemaDrift",
    "Secret",
    "ShipmentDetails",
    "ShipmentNotFound",
    "Step",
    "StopCondition",
    "TaskAdapter",
    "TaskFile",
    "TaskRequest",
    "TrackRequest",
    "TrackingEvent",
    "TrackingResult",
    "Weight",
    "WrongShipment",
    "captcha_required",
    "csv_equal",
    "csv_file",
    "dates",
    "details_required",
    "json_equal",
    "login_required",
    "otp_required",
    "relogin_required",
    "run",
    "session_required",
]
