"""DAF Phase 3: the sign-out and cleanup result (M6), and the sanitised network journal (M7)."""

from __future__ import annotations

import asyncio
from typing import Any, ClassVar

import httpx
import pytest

from courier_adapter_sdk import Adapter, JobContext, ProviderServerError, TrackingResult, TrackRequest
from courier_adapter_sdk.evidence import MASK, MAX_ENTRIES, CleanupResult, NetworkJournal, line
from courier_adapter_sdk.worker import Worker

from .conftest import FakeDelivery, FakePublisher, job_message, make_settings, schema_errors, until
from .test_worker_interventions import GatedAdapter, Rig, resume_message

NUMBER = "SECRET-NUMBER-1"


class SignsOut(Adapter):
    """Reads the courier once; its sign-out says ``said`` (or raises, or hangs)."""

    key: ClassVar[str] = "dummy"
    version: ClassVar[str] = "0.1.0"

    def __init__(self, said: Any = "logout_verified", *, fail: Exception | None = None, hang: bool = False):
        self.said, self.fail, self.hang = said, fail, hang
        self.logouts = 0
        self.client_open_at_logout: bool | None = None
        self.started = asyncio.Event()

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        self.client = ctx.http(transport=httpx.MockTransport(lambda r: httpx.Response(502, text="down")))
        await self.client.get(f"https://courier.example/track/{NUMBER}?awb={NUMBER}&key=k")
        self.started.set()
        if self.hang:
            await asyncio.Event().wait()
        raise ProviderServerError("HTTP 502")

    async def logout(self, ctx: JobContext) -> Any:
        self.logouts += 1
        self.client_open_at_logout = not self.client.is_closed
        if self.fail is not None:
            raise self.fail
        if self.said == "slow":
            await asyncio.sleep(60)
        return self.said


async def result_of(adapter: Adapter, **settings: Any) -> dict[str, Any]:
    publisher = FakePublisher()
    worker = Worker(adapter, make_settings(**settings), publisher)
    await worker.submit(FakeDelivery(job_message(NUMBER)))
    await publisher.wait_for_results(1)
    (result,) = publisher.results
    assert schema_errors(result) == []
    payload: dict[str, Any] = result["payload"]
    return payload


@pytest.mark.parametrize(
    ("said", "fail", "expected"),
    [
        ("logout_verified", None, "logout_verified"),
        ("external_expiry", None, "external_expiry"),
        (None, None, "resource_closed"),
        ("signed_out", None, "unknown"),
        ("resource_closed", None, "unknown"),
        (None, RuntimeError("logout page broke"), "unknown"),
    ],
)
async def test_the_result_says_how_the_cleanup_ended(
    said: Any, fail: Exception | None, expected: str
) -> None:
    adapter = SignsOut(said, fail=fail)
    payload = await result_of(adapter)
    assert payload["metrics"]["cleanup"] == expected
    assert adapter.logouts == 1
    assert adapter.client_open_at_logout, "the sign-out runs before the job's clients close"
    assert adapter.client.is_closed


async def test_a_slow_sign_out_is_bounded_and_unknown() -> None:
    payload = await result_of(SignsOut("slow"), worker_cleanup_timeout_s=0.05)
    assert payload["metrics"]["cleanup"] == "unknown"


class NoSignOut(Adapter):
    key: ClassVar[str] = "dummy"
    version: ClassVar[str] = "0.1.0"

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        raise ProviderServerError("HTTP 502")


async def test_an_adapter_without_a_sign_out_closes_its_resources() -> None:
    payload = await result_of(NoSignOut())
    assert payload["metrics"]["cleanup"] == "resource_closed"
    assert "network" not in payload["metrics"] or payload["metrics"]["network"] is None


async def test_a_failure_carries_a_sanitised_journal() -> None:
    payload = await result_of(SignsOut())
    (entry,) = payload["metrics"]["network"]
    assert entry == {"method": "GET", "url": f"https://courier.example/track/{MASK}", "status": 502}
    text = str(payload["metrics"])
    assert NUMBER not in text
    assert "key=" not in text
    # The v1 lines name no query parameter; journal v2 names fields (never their values).
    assert "awb" not in str(payload["metrics"]["network"])
    v2 = {f["name"]: f for line in payload["metrics"]["journal"] for f in line.get("fields", [])}
    assert v2["awb"]["fp"] == payload["metrics"]["run_params"]["tracking_number"]


async def test_a_paused_lookup_is_not_signed_out() -> None:
    adapter = GatedAdapter()
    signed_out: list[int] = []

    async def logout(ctx: JobContext) -> CleanupResult | None:
        signed_out.append(1)
        return "logout_verified"

    adapter.logout = logout  # type: ignore[method-assign]
    rig = Rig(adapter)
    await rig.deliver(job_message())
    assert len(rig.challenges) == 1
    assert signed_out == [], "the session waits for the person's answer"


async def test_a_lookup_whose_adapter_never_ran_is_not_signed_out() -> None:
    adapter = GatedAdapter()
    signed_out: list[int] = []

    async def logout(ctx: JobContext) -> CleanupResult | None:
        signed_out.append(1)
        return "logout_verified"

    adapter.logout = logout  # type: ignore[method-assign]
    rig = Rig(adapter)
    track = job_message()
    await rig.deliver(resume_message(track, "00000000-0000-7000-8000-000000000000"))
    (result,) = rig.results
    assert result["outcome"] == "FAILURE", "the saved session is gone"
    assert signed_out == []
    assert result["metrics"]["cleanup"] == "resource_closed"


async def test_shutdown_signs_a_live_session_out_once() -> None:
    adapter = SignsOut(hang=True)
    publisher = FakePublisher()
    worker = Worker(adapter, make_settings(), publisher)
    await worker.submit(FakeDelivery(job_message(NUMBER)))
    await asyncio.wait_for(adapter.started.wait(), 5)
    await worker.drain(0.01)  # what SIGTERM does: the job is cancelled
    await until(lambda: adapter.client.is_closed)
    assert adapter.logouts == 1
    assert publisher.results == []


# ----------------------------------------------------------------------------- the journal


@pytest.mark.parametrize(
    ("url", "expected"),
    [
        ("https://c.example/track?awb=123", "https://c.example/track"),
        ("https://c.example/track/AB123CD#frag", f"https://c.example/track/{MASK}"),
        ("https://c.example/u/john@example.com/x", f"https://c.example/u/{MASK}/x"),
        ("https://c.example/t/" + "a" * 30, f"https://c.example/t/{MASK}"),
        ("https://c.example/t/a%20b", f"https://c.example/t/{MASK}"),
        ("https://c.example/t;jsessionid=abc", f"https://c.example/{MASK}"),
        ("HTTPS://C.Example/Track", "https://c.example/Track"),
        ("https://user:pw@c.example/t", "https://c.example/t"),
        ("https://c.example", "https://c.example/"),
    ],
)
def test_a_journal_line_keeps_no_value(url: str, expected: str) -> None:
    entry = line("get", url, 200)
    assert entry == {"method": "GET", "url": expected, "status": 200}


@pytest.mark.parametrize(
    "url", ["file:///etc/passwd", "data:text/plain,x", "javascript:alert(1)", "not a url", ""]
)
def test_only_web_addresses_are_journalled(url: str) -> None:
    assert line("GET", url, 200) is None


def test_odd_methods_and_statuses_are_not_kept_as_given() -> None:
    assert line("TRACE", "https://c.example/", 99) == {"method": "OTHER", "url": "https://c.example/"}


def test_the_journal_keeps_the_newest_lines() -> None:
    journal = NetworkJournal()
    for i in range(MAX_ENTRIES + 7):
        journal.note("GET", f"https://c.example/p{'abcdefghijklmnopqrstuvwxyz'[i % 26]}", 200)
    lines = journal.lines()
    assert len(lines) == MAX_ENTRIES
    assert lines[-1]["url"] == f"https://c.example/p{'abcdefghijklmnopqrstuvwxyz'[(MAX_ENTRIES + 6) % 26]}"


def test_the_journal_never_raises() -> None:
    journal = NetworkJournal()
    journal.note(None, object(), "x")  # type: ignore[arg-type]
    assert journal.lines() == []
