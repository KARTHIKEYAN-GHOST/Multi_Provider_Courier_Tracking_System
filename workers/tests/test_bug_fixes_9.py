"""Bug fixes 9: the adapter workers (SDK and demo couriers).

Each fix has the case the bug broke and a neighbouring case that must keep working.
"""

from __future__ import annotations

import asyncio
import json
from collections import defaultdict
from pathlib import Path
from typing import Any, ClassVar

import httpx
import pytest
from pydantic import ValidationError

from adapters.democargo import parser as democargo_parser
from adapters.democargo.adapter import DemoCargoAdapter
from adapters.demosecure.adapter import DemoSecureAdapter
from adapters.demosecure.parser import parse_tracking_page as demosecure_page
from adapters.demosite import parser as demosite_parser
from adapters.demosite.adapter import DemoSiteAdapter
from adapters.india import local_time, place
from adapters.tables import history_events
from courier_adapter_sdk import (
    Adapter,
    AdapterError,
    AuthExpired,
    JobContext,
    ParseError,
    RawResponse,
    ShipmentNotFound,
    TrackingResult,
    TrackRequest,
    otp_required,
)
from courier_adapter_sdk.context import MAX_EVIDENCE_DEPTH
from courier_adapter_sdk.contracts import ErrorClass, JobStartedEnvelope
from courier_adapter_sdk.http import retry_after_ms
from courier_adapter_sdk.sessions import MAX_SESSION_BYTES, MemorySessionStore, SessionCipher
from courier_adapter_sdk.topology import WorkerRoutes
from courier_adapter_sdk.worker import Worker

from .adapter_support import job_ctx, run_track
from .conftest import FakeDelivery, FakePublisher, job_message, make_settings, schema_errors, until

FIXTURES = Path(__file__).parent / "fixtures"
SECRET = {"api_key": "k-123", "email": "tester@example.com", "password": "correct-horse"}


def fixture(courier: str, name: str) -> str:
    return (FIXTURES / courier / name).read_text(encoding="utf-8")


def depth(value: Any) -> int:
    if isinstance(value, dict):
        return 1 + max((depth(v) for v in value.values()), default=0)
    if isinstance(value, list):
        return 1 + max((depth(v) for v in value), default=0)
    return 0


def nested(levels: int) -> Any:
    body: Any = "deepest"
    for _ in range(levels):
        body = {"a": body}
    return body


class Answering(Adapter):
    """Returns the raw answer it was given, or raises the challenge it was given."""

    key: ClassVar[str] = "dummy"
    version: ClassVar[str] = "0.1.0"

    def __init__(self, raw: Any = None, session: dict[str, Any] | None = None) -> None:
        self.raw, self.session = raw, session

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        if self.session is not None:
            raise otp_required("Enter the code.", self.session, digits=6, expires_in_s=600)
        return TrackingResult(self.raw, [])


async def one_result(adapter: Adapter, **workers: Any) -> tuple[dict[str, Any], FakePublisher]:
    publisher = FakePublisher()
    worker = Worker(adapter, make_settings(), publisher, **workers)
    await worker.submit(FakeDelivery(job_message()))
    await worker.drain(10)
    return publisher.sent[-1], publisher


# ----------------------------------------------------------------------------- M5, L34


@pytest.mark.parametrize(
    ("adapter", "variable"),
    [
        (DemoCargoAdapter, "DEMOCARGO_BASE_URL"),
    ],
)
def test_demo_couriers_default_to_the_demo_site_service_and_the_operator_still_decides(
    adapter: type[Any], variable: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.delenv(variable, raising=False)
    assert adapter().base_url == "http://demo-site:8090", "no Docker address or local test port"
    monkeypatch.setenv(variable, "http://courier.example:9000/")
    assert adapter().base_url == "http://courier.example:9000"


# ----------------------------------------------------------------------------- M6


def test_evidence_deeper_than_the_engine_reads_is_kept_as_text() -> None:
    assert MAX_EVIDENCE_DEPTH == 100
    ctx = job_ctx()
    text = json.dumps(nested(110))
    ctx.keep_evidence(httpx.Response(200, headers={"content-type": "application/json"}, text=text))
    assert ctx.evidence is not None
    assert ctx.evidence.body == text
    ctx.keep_evidence(httpx.Response(200, json=nested(90)))
    assert ctx.evidence.body == nested(90), "a document of 90 levels is still kept as one"


def test_a_success_answer_nested_too_deep_is_sent_as_text() -> None:
    ctx = job_ctx()
    raw = ctx.without_login(RawResponse(content_type="application/json", body=nested(150)))
    assert isinstance(raw.body, str)
    assert json.loads(raw.body) == nested(150), "cut only when too large; this one is whole"
    shallow = ctx.without_login({"content_type": "application/json", "body": nested(50)})
    assert shallow.body == nested(50)


async def test_a_deep_success_answer_reaches_the_engine_readable() -> None:
    result, _ = await one_result(Answering(RawResponse(content_type="application/json", body=nested(300))))
    assert result["payload"]["outcome"] == "SUCCESS"
    assert schema_errors(result) == []
    assert depth(result) < 128, "the Engine refuses JSON nested deeper than 128 levels"
    assert isinstance(result["payload"]["raw_response"]["body"], str)


# ----------------------------------------------------------------------------- L30


async def test_a_null_body_is_sent_as_null_and_nulls_inside_a_body_are_kept() -> None:
    result, _ = await one_result(Answering(RawResponse(content_type="application/json", body=None)))
    assert result["payload"]["raw_response"] == {"content_type": "application/json", "body": None}
    assert schema_errors(result) == []
    body = {"status": None, "events": [None, {"place": None}]}
    result, _ = await one_result(Answering(RawResponse(content_type="application/json", body=body)))
    assert result["payload"]["raw_response"]["body"] == body
    assert "error" not in result["payload"], "absent sections are still left out"


# ----------------------------------------------------------------------------- M7


def _other(page: str, number: str) -> str:
    return page.replace(f'"{number}"', '"OTHER0001"')


@pytest.mark.parametrize(
    ("parse", "page", "number"),
    [
        (demosite_parser.parse_tracking_page, fixture("demosite", "ok.html"), "DEMO-OK-1"),
        (democargo_parser.parse_tracking_page, fixture("democargo", "result_page.html"), "TRACKING0001"),
        (demosecure_page, fixture("demosecure", "result_page.html"), "TRACKING0001"),
    ],
)
def test_a_page_about_another_shipment_is_refused_and_the_right_one_is_read(
    parse: Any, page: str, number: str
) -> None:
    assert f'"{number}"' in page, "the fixture names its shipment"
    with pytest.raises(ParseError, match="another tracking number"):
        parse(_other(page, number), number)
    # Case and spaces do not count; the right page is read as before.
    assert parse(page, f" {number.lower()} ")
    assert parse(page) == parse(page, number), "without a number nothing is checked"


def test_a_page_that_names_no_shipment_is_read_as_before() -> None:
    page = fixture("democargo", "result_page.html").replace('data-number="TRACKING0001"', "")
    assert democargo_parser.parse_tracking_page(page, "SOMETHING-ELSE")


async def test_the_adapter_checks_the_number_it_asked_for() -> None:
    page = fixture("demosite", "ok.html")
    adapter = DemoSiteAdapter(
        base_url="http://127.0.0.1:8090",
        transport=httpx.MockTransport(lambda r: httpx.Response(200, text=page)),
    )
    with pytest.raises(ParseError):
        await run_track(adapter, "DEMO-OK-2")
    assert (await run_track(adapter, "demo-ok-1")).events


# ----------------------------------------------------------------------------- M9


_STRAY_NOT_FOUND = '<template><p class="not-found">No shipment found.</p></template><footer>'


@pytest.mark.parametrize(
    ("parse", "page"),
    [
        (democargo_parser.parse_tracking_page, fixture("democargo", "result_page.html")),
    ],
)
def test_a_not_found_outside_the_shipment_section_does_not_hide_the_history(parse: Any, page: str) -> None:
    assert "<footer>" in page
    assert parse(page.replace("<footer>", _STRAY_NOT_FOUND, 1))


@pytest.mark.parametrize(
    ("parse", "page"),
    [
        (democargo_parser.parse_tracking_page, fixture("democargo", "not_found.html")),
    ],
)
def test_the_sites_own_not_found_page_is_still_not_found(parse: Any, page: str) -> None:
    with pytest.raises(ShipmentNotFound):
        parse(page)


# ----------------------------------------------------------------------------- M10


@pytest.mark.parametrize(
    "location",
    [
        demosite_parser._location,
        democargo_parser._location,
    ],
)
def test_a_place_without_a_comma_is_a_city_and_long_parts_are_cut(location: Any) -> None:
    alone = location("Mumbai")
    assert (alone.city, alone.country, alone.raw) == ("Mumbai", None, "Mumbai")
    both = location("Pune, IN")
    assert (both.city, both.country) == ("Pune", "IN")
    long = location("C" * 300 + ", " + "K" * 300)
    assert (len(long.city), len(long.country), len(long.raw)) == (200, 200, 500)
    assert location("") is None


# ----------------------------------------------------------------------------- M8


class Gated(Adapter):
    key: ClassVar[str] = "dummy"
    version: ClassVar[str] = "0.1.0"

    def __init__(self) -> None:
        self.gates: defaultdict[str, asyncio.Event] = defaultdict(asyncio.Event)
        self.started: list[str] = []

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        self.started.append(request.tracking_number)
        await self.gates[request.tracking_number].wait()
        return TrackingResult(RawResponse(content_type="text/plain", body="ok"), [])


async def test_a_delivery_waiting_for_a_slot_starts_nothing_once_shutdown_began() -> None:
    adapter, publisher = Gated(), FakePublisher()
    worker = Worker(adapter, make_settings(worker_concurrency=1), publisher)
    first, waiting = FakeDelivery(job_message("FIRST")), FakeDelivery(job_message("WAITING"))
    await worker.submit(first)
    feeding = asyncio.create_task(worker.submit(waiting))
    await until(lambda: adapter.started == ["FIRST"])
    for _ in range(5):
        await asyncio.sleep(0)
    assert not feeding.done(), "the second delivery waits for the slot"

    worker.close()
    # Given up at once, while the running job still holds the slot.
    await asyncio.wait_for(feeding, 1)
    draining = asyncio.create_task(worker.drain(5))
    adapter.gates["FIRST"].set()
    await draining
    late = FakeDelivery(job_message("LATE"))
    await worker.submit(late)  # one the consumer still hands over
    for _ in range(20):
        await asyncio.sleep(0)

    assert adapter.started == ["FIRST"], "nothing starts on a closing connection"
    assert first.acked
    assert not waiting.settled, "left for RabbitMQ to hand out again"
    assert not late.settled
    assert worker.running == 0


async def test_a_delivery_given_the_slot_just_before_shutdown_starts_nothing() -> None:
    adapter = Gated()
    worker = Worker(adapter, make_settings(worker_concurrency=1), FakePublisher())
    await worker.submit(FakeDelivery(job_message("FIRST")))
    waiting = FakeDelivery(job_message("WAITING"))
    await until(lambda: adapter.started == ["FIRST"])
    await asyncio.sleep(0.01)
    # Shutdown begins right after the slot went to the waiting delivery, before it resumed:
    # its wait is over, so close() cannot cancel it any more.
    acquire = worker._slots.acquire

    async def acquire_then_shut_down() -> Any:
        got = await acquire()
        asyncio.get_running_loop().call_soon(worker.close)
        return got

    worker._slots.acquire = acquire_then_shut_down  # type: ignore[method-assign]
    feeding = asyncio.create_task(worker.submit(waiting))
    adapter.gates["FIRST"].set()
    await feeding
    await worker.drain(5)
    for _ in range(20):
        await asyncio.sleep(0)
    assert adapter.started == ["FIRST"]
    assert not waiting.settled
    assert worker._slots._value == 1, "the slot it was given is handed back"


async def test_without_shutdown_a_waiting_delivery_runs_when_a_slot_frees() -> None:
    adapter, publisher = Gated(), FakePublisher()
    worker = Worker(adapter, make_settings(worker_concurrency=1), publisher)
    first, second = FakeDelivery(job_message("FIRST")), FakeDelivery(job_message("SECOND"))
    await worker.submit(first)
    feeding = asyncio.create_task(worker.submit(second))
    adapter.gates["FIRST"].set()
    adapter.gates["SECOND"].set()
    await feeding
    await publisher.wait_for_results(2)
    await until(lambda: second.acked)
    assert adapter.started == ["FIRST", "SECOND"]


async def test_cancelling_the_consumer_itself_still_cancels_a_waiting_submit() -> None:
    adapter = Gated()
    worker = Worker(adapter, make_settings(worker_concurrency=1), FakePublisher())
    await worker.submit(FakeDelivery(job_message("FIRST")))
    feeding = asyncio.create_task(worker.submit(FakeDelivery(job_message("SECOND"))))
    await asyncio.sleep(0.01)
    feeding.cancel()
    with pytest.raises(asyncio.CancelledError):
        await feeding
    worker.close()
    await worker.drain(0)


# ----------------------------------------------------------------------------- L20


def _secure_site(track_page: str) -> httpx.MockTransport:
    login = '<form action="/secure/login"><input name="form_token" value="tok12345abcd"></form>'

    def handler(request: httpx.Request) -> httpx.Response:
        if request.url.path == "/secure/login" and request.method == "GET":
            return httpx.Response(200, html=login)
        if request.url.path == "/secure/login":
            return httpx.Response(303, headers={"location": "/secure/track", "set-cookie": "s=1; Path=/"})
        return httpx.Response(200, html=track_page)

    return httpx.MockTransport(handler)


async def test_demosecure_reads_a_sign_in_form_after_signing_in_as_a_lost_session() -> None:
    adapter = DemoSecureAdapter(
        base_url="http://127.0.0.1:18090", transport=_secure_site(fixture("demosecure", "login_refused.html"))
    )
    with pytest.raises(AuthExpired):
        await run_track(adapter, "TRACKING0001", SECRET)
    adapter = DemoSecureAdapter(
        base_url="http://127.0.0.1:18090", transport=_secure_site(fixture("demosecure", "result_page.html"))
    )
    assert (await run_track(adapter, "TRACKING0001", SECRET)).events


# ----------------------------------------------------------------------------- L21


async def test_a_page_answered_404_goes_to_the_parser_and_a_repair() -> None:
    adapter = DemoSiteAdapter(
        base_url="http://127.0.0.1:8090",
        transport=httpx.MockTransport(lambda r: httpx.Response(404, text="<p>Page not found.</p>")),
    )
    with pytest.raises(AdapterError) as raised:
        await run_track(adapter, "DEMO-OK-1")
    assert raised.value.error_class in (ErrorClass.SCHEMA_DRIFT, ErrorClass.PARSE_ERROR)


# ----------------------------------------------------------------------------- L25


def _table(*header: str) -> str:
    cells = "".join(f"<th>{name}</th>" for name in header)
    return (
        f"<table><tr>{cells}</tr>"
        "<tr><td>01-12-2026 10:00</td><td>Booked</td><td>Salem</td></tr>"
        "<tr><td>02-12-2026 10:00</td><td>Delivered</td><td>Chennai</td></tr></table>"
    )


def test_an_activity_date_column_is_the_date_and_the_activity_column_the_status() -> None:
    events = history_events(_table("Activity Date", "Activity", "Location"))
    assert [e.raw_status for e in events] == ["booked", "delivered"]
    events = history_events(_table("Date", "Status", "Location"))
    assert [e.raw_status for e in events] == ["booked", "delivered"]


# ----------------------------------------------------------------------------- L26, L27


@pytest.mark.parametrize(
    ("written", "local"),
    [
        ("12 Sept 2026 10:00", "2026-09-12 10:00:00"),
        ("12-Sept-2026 10:00", "2026-09-12 10:00:00"),
        ("12-09-2026 10:00 HRS", "2026-09-12 10:00:00"),
        ("12 Sep 2026 10:00:05 PM", "2026-09-12 22:00:05"),
        ("12-09-26 10:00:05", "2026-09-12 10:00:05"),
        ("12-09-26 10:00:05 PM", "2026-09-12 22:00:05"),
        ("12-09-26 10:00 AM", "2026-09-12 10:00:00"),
        # Neighbours that were read before.
        ("12 September 2026 10:00", "2026-09-12 10:00:00"),
        ("12 Sep 2026 10:00", "2026-09-12 10:00:00"),
        ("12-09-2026 10:00 hrs", "2026-09-12 10:00:00"),
        ("12-09-2026 10:00 IST", "2026-09-12 10:00:00"),
    ],
)
def test_more_indian_date_forms_are_read(written: str, local: str) -> None:
    from adapters.india import IST

    assert local_time(written).astimezone(IST).strftime("%Y-%m-%d %H:%M:%S") == local


def test_a_month_word_that_is_no_date_is_still_refused() -> None:
    with pytest.raises(ParseError):
        local_time("12 Septx 2026")


@pytest.mark.parametrize(
    ("written", "city"),
    [
        ("Coimbatore, IN", "Coimbatore"),
        ("Coimbatore, India", "Coimbatore"),
        ("Coimbatore,in", "Coimbatore"),
        ("Chennai, Tamil Nadu", "Chennai, Tamil Nadu"),
        ("Indore", "Indore"),
        ("Salem Hub", "Salem Hub"),
    ],
)
def test_the_country_is_not_kept_inside_the_city(written: str, city: str) -> None:
    where = place(written)
    assert where is not None
    assert (where.city, where.country, where.raw) == (city, "IN", written)


# ----------------------------------------------------------------------------- L28


def test_a_retry_after_of_non_ascii_digits_is_ignored_not_a_crash() -> None:
    request = httpx.Request("GET", "https://courier.example/")
    for digits in ("²", "٣", "²³"):
        answer = httpx.Response(429, headers=[(b"Retry-After", digits.encode())], request=request)
        assert answer.headers["Retry-After"] == digits
        assert retry_after_ms(answer) is None
    assert retry_after_ms(httpx.Response(429, headers={"Retry-After": "30"}, request=request)) == 30_000


# ----------------------------------------------------------------------------- L29


class SealingStore(MemorySessionStore):
    """Seals a session as the Redis store does, so its limits apply."""

    async def save(self, session_ref: str, data: dict[str, Any], ttl_s: int) -> None:
        SessionCipher("ab" * 32).seal(session_ref, data)
        await super().save(session_ref, data, ttl_s)


@pytest.mark.parametrize(
    "session",
    [{"cookie": object()}, {"cookie": "x" * (MAX_SESSION_BYTES + 1)}],
    ids=["not-json", "too-large"],
)
async def test_a_session_that_cannot_be_saved_fails_without_a_retry(session: dict[str, Any]) -> None:
    result, publisher = await one_result(Answering(session=session), sessions=SealingStore())
    payload = result["payload"]
    assert (payload["outcome"], payload["error"]["class"]) == ("FAILURE", "INTERNAL")
    assert payload["error"]["retryable"] is False, "each retry sent the person a new code"
    assert publisher.of("job.intervention_required") == []


async def test_a_session_that_fits_still_pauses_for_the_person() -> None:
    result, _ = await one_result(Answering(session={"cookie": "abc"}), sessions=SealingStore())
    assert result["type"] == "job.intervention_required"


# ----------------------------------------------------------------------------- L31


def test_a_worker_id_over_100_characters_is_refused_at_start() -> None:
    with pytest.raises(ValidationError, match="WORKER_ID is 101 characters long"):
        make_settings(worker_id="w" * 101)
    assert make_settings(worker_id="w" * 100).worker_id == "w" * 100
    assert make_settings(worker_id="").worker_id == ""


async def test_a_start_notice_that_does_not_fit_the_contract_does_not_stop_the_job(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def refuse(*args: Any, **kwargs: Any) -> Any:
        raise ValueError("does not fit")

    monkeypatch.setattr(JobStartedEnvelope, "model_validate", refuse)
    result, publisher = await one_result(Answering(RawResponse(content_type="text/plain", body="ok")))
    assert result["payload"]["outcome"] == "SUCCESS"
    assert publisher.of("job.started") == []


# ----------------------------------------------------------------------------- L32


def test_unused_limits_and_counters_are_gone() -> None:
    assert "max_message_bytes" not in WorkerRoutes.__dataclass_fields__
    assert not hasattr(Worker, "free_slots")


def test_a_success_answer_with_a_lone_surrogate_is_sent_as_valid_text() -> None:
    # Review of bug fixes 9: keep_evidence cleaned these, the success answer did not.
    from courier_adapter_sdk.context import _sendable

    for body in ({"status": "In transit \ud83d"}, "In transit \ud83d"):
        sent = _sendable(RawResponse(content_type="application/json", body=body))
        assert json.dumps(sent.body, ensure_ascii=False).encode()  # UTF-8, no error
        assert "?" in json.dumps(sent.body, ensure_ascii=False)
    # Ordinary answers stay as they are.
    plain = RawResponse(content_type="application/json", body={"status": "In transit 🚚", "n": None})
    assert _sendable(plain).body == plain.body
