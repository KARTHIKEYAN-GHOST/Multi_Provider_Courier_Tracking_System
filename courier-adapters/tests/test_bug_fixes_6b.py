"""Bug fixes 6b: the workers and the adapters, found by the audit after 4c4."""

from __future__ import annotations

import asyncio
import contextlib
import gzip
import json
import time
import tracemalloc
import zlib
from pathlib import Path
from typing import Any, ClassVar

import httpx
import pydantic
import pytest

import courier_adapter_sdk.context as context_module
from adapters.demofreight.parser import parse_tracking_answer as freight
from adapters.demosecure.parser import parse_tracking_page as secure
from adapters.demosite.parser import _location
from adapters.demotrans.parser import parse_tracking_answer as trans
from adapters.demovault.parser import parse_tracking_page as vault
from adapters.tables import history_events
from courier_adapter_sdk import (
    Adapter,
    JobContext,
    ParseError,
    ShipmentNotFound,
    TrackingEvent,
    TrackingResult,
    TrackRequest,
    otp_required,
)
from courier_adapter_sdk.contracts import ErrorClass, JobTrack, Location, RawResponse, new_id, utc_now
from courier_adapter_sdk.credentials import Secret
from courier_adapter_sdk.errors import ProviderServerError, describe
from courier_adapter_sdk.hiding import WITHHELD
from courier_adapter_sdk.http import MAX_RESPONSE_BYTES, new_client
from courier_adapter_sdk.logging import configure_logging, get_logger
from courier_adapter_sdk.sessions import LOGIN_REF_KEY, MAX_SESSION_BYTES, MemorySessionStore, SessionCipher
from courier_adapter_sdk.worker import Worker

from .conftest import FakeDelivery, FakePublisher, job_message, make_settings

FIXTURES = Path(__file__).parent / "fixtures"

# ---------------------------------------------------------------------------- answer size (3)


async def fetch(content: bytes, headers: dict[str, str] | None = None) -> httpx.Response:
    seen: list[httpx.Request] = []

    def courier(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        # A stream, as from the network: with content= httpx unpacks it right here.
        return httpx.Response(200, stream=httpx.ByteStream(content), headers=headers or {})

    async with new_client(transport=httpx.MockTransport(courier)) as client:
        response = await client.get("https://courier.example/track")
    assert seen[0].headers["accept-encoding"] == "gzip, deflate"
    return response


async def test_an_answer_up_to_the_limit_is_read_and_one_byte_more_is_refused() -> None:
    assert len((await fetch(b"x" * MAX_RESPONSE_BYTES)).content) == MAX_RESPONSE_BYTES
    with pytest.raises(ProviderServerError, match="too large"):
        await fetch(b"x" * (MAX_RESPONSE_BYTES + 1))


@pytest.mark.parametrize("coding", ["gzip", "x-gzip", "deflate", "raw-deflate"])
async def test_compressed_answers_are_unpacked(coding: str) -> None:
    page = ("<p>Delivered at Coimbatore</p>" * 1000).encode()
    if coding in ("gzip", "x-gzip"):
        packed = gzip.compress(page)
    elif coding == "deflate":
        packed = zlib.compress(page)
    else:  # "deflate" without the zlib wrapper, as some servers send it
        squeeze = zlib.compressobj(wbits=-zlib.MAX_WBITS)
        packed = squeeze.compress(page) + squeeze.flush()
    response = await fetch(packed, {"content-encoding": coding.replace("raw-", "")})
    assert response.content == page
    assert "content-encoding" not in response.headers


async def test_a_small_answer_that_unpacks_to_gigabytes_is_refused_without_unpacking_it() -> None:
    bomb = gzip.compress(b"\0" * 200_000_000)  # 200 MB of zeros in about 200 KB
    assert len(bomb) < 300_000
    tracemalloc.start()
    try:
        with pytest.raises(ProviderServerError, match="too large"):
            await fetch(bomb, {"content-encoding": "gzip"})
        peak = tracemalloc.get_traced_memory()[1]
    finally:
        tracemalloc.stop()
    assert peak < 20 * MAX_RESPONSE_BYTES, f"{peak} bytes at the peak"


async def test_only_the_encodings_the_sdk_unpacks_are_asked_for(monkeypatch: pytest.MonkeyPatch) -> None:
    # httpx asks for br and zstd itself once their packages are installed.
    monkeypatch.setattr(httpx._client, "ACCEPT_ENCODING", "gzip, deflate, br, zstd")
    assert (await fetch(b"ok")).content == b"ok"  # fetch checks the header sent


async def test_an_answer_marked_identity_is_read_as_it_is() -> None:
    assert (await fetch(b"<p>ok</p>", {"content-encoding": "identity"})).content == b"<p>ok</p>"


@pytest.mark.parametrize("coding", ["br", "zstd", "gzip, gzip", "gzip, br", "BR"])
async def test_an_encoding_not_asked_for_is_refused(coding: str) -> None:
    with pytest.raises(ProviderServerError, match="encoding not asked for"):
        await fetch(b"anything", {"content-encoding": coding})


@pytest.mark.parametrize("coding", ["utf-8", "none", "UTF8", "text/html", "compress", "identity, identity"])
async def test_an_encoding_name_httpx_does_not_know_leaves_the_answer_as_it_is(coding: str) -> None:
    # Real servers send these; httpx reads such answers as they are, and so does the SDK.
    assert (await fetch(b"<p>ok</p>", {"content-encoding": coding})).content == b"<p>ok</p>"


async def test_gzip_named_with_identity_is_unpacked() -> None:
    page = b"<p>ok</p>"
    assert (await fetch(gzip.compress(page), {"content-encoding": "gzip, identity"})).content == page


async def test_an_answer_without_a_body_is_not_refused_for_its_encoding() -> None:
    response = await fetch(b"", {"content-encoding": "br"})
    assert response.content == b""


async def test_a_broken_compressed_answer_is_the_couriers_fault() -> None:
    with pytest.raises(ProviderServerError, match="broken"):
        await fetch(b"\x1f\x8b\x08\x00 not gzip at all", {"content-encoding": "gzip"})


class Pieces(httpx.AsyncByteStream):
    """An answer arriving in several pieces, as from the network."""

    def __init__(self, pieces: list[bytes]) -> None:
        self.pieces = pieces

    async def __aiter__(self) -> Any:
        for piece in self.pieces:
            yield piece


async def fetch_pieces(pieces: list[bytes], coding: str) -> bytes:
    def courier(request: httpx.Request) -> httpx.Response:
        return httpx.Response(200, stream=Pieces(pieces), headers={"content-encoding": coding})

    async with new_client(transport=httpx.MockTransport(courier)) as client:
        return (await client.get("https://courier.example/track")).content


PAGE = ("<p>Delivered at Coimbatore %d</p>" * 3000 % tuple(range(3000))).encode()


@pytest.mark.parametrize("coding", ["gzip", "deflate", "raw-deflate"])
async def test_a_compressed_answer_in_many_pieces_is_unpacked_whole(coding: str) -> None:
    if coding == "gzip":
        packed = gzip.compress(PAGE)
    else:
        squeeze = zlib.compressobj(wbits=zlib.MAX_WBITS if coding == "deflate" else -zlib.MAX_WBITS)
        packed = squeeze.compress(PAGE) + squeeze.flush()
    pieces = [packed[i : i + 997] for i in range(0, len(packed), 997)]
    assert len(pieces) > 3
    assert await fetch_pieces(pieces, coding.replace("raw-", "")) == PAGE


@pytest.mark.parametrize("coding", ["gzip", "deflate"])
async def test_an_answer_broken_after_its_first_piece_is_the_couriers_fault(coding: str) -> None:
    packed = gzip.compress(PAGE) if coding == "gzip" else zlib.compress(PAGE)
    pieces = [packed[:500], b"\xff" * 64 + packed[564:]]
    with pytest.raises(ProviderServerError, match="broken"):
        await asyncio.wait_for(fetch_pieces(pieces, coding), 10)


def raw_deflate(data: bytes) -> bytes:
    squeeze = zlib.compressobj(wbits=-zlib.MAX_WBITS)
    return squeeze.compress(data) + squeeze.flush()


@pytest.mark.parametrize(
    ("pieces", "coding"),
    [
        ([b"\xff" * 16], "deflate"),  # neither wrapped nor raw
        ([raw_deflate(b"<p>Delivered</p>")], "gzip"),  # raw deflate is no gzip
        # Wrapped deflate whose header is cut in two and broken: no raw deflate after the start.
        ([b"\x78", raw_deflate(b"<p>Delivered</p>")], "deflate"),
    ],
)
async def test_what_is_not_the_encoding_named_is_refused(pieces: list[bytes], coding: str) -> None:
    with pytest.raises(ProviderServerError, match="broken"):
        await fetch_pieces(pieces, coding)


async def test_data_after_the_end_of_a_compressed_answer_is_counted_and_dropped() -> None:
    page = gzip.compress(b"<p>ok</p>")
    assert await fetch_pieces([page, b"junk" * 1000], "gzip") == b"<p>ok</p>"
    # 1.5 MB after the end, in many pieces: counted once each, so under the limit.
    assert await fetch_pieces([page] + [b"j" * 1500] * 1000, "gzip") == b"<p>ok</p>"
    with pytest.raises(ProviderServerError, match="too large"):
        await fetch_pieces([page] + [b"j" * 1_000_000] * 3, "gzip")
    with pytest.raises(ProviderServerError, match="too large"):  # also in the same piece
        await fetch_pieces([page + b"j" * (MAX_RESPONSE_BYTES + 10)], "gzip")


async def test_compressed_data_that_unpacks_to_nothing_is_counted_as_it_arrives() -> None:
    empty_block = b"\x00\x00\x00\xff\xff"  # a stored deflate block of no bytes, not the last
    pieces = [b"\x78\x9c"] + [empty_block * 100_000] * 9  # 4.5 MB that unpack to nothing
    with pytest.raises(ProviderServerError, match="too large"):
        await fetch_pieces(pieces, "deflate")


async def test_a_proxy_from_the_environment_has_the_limit_too(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("HTTPS_PROXY", "http://127.0.0.1:9")
    async with new_client() as client:
        mounted = [transport for transport in client._mounts.values() if transport is not None]
    assert mounted
    assert all(type(transport).__name__ == "_SizeLimited" for transport in mounted)


async def test_an_adapters_own_encoding_header_replaces_the_default_in_any_case() -> None:
    seen: list[httpx.Request] = []

    def courier(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return httpx.Response(200, content=b"ok")

    async with new_client(
        transport=httpx.MockTransport(courier), headers={"accept-encoding": "identity"}
    ) as client:
        await client.get("https://courier.example/")
    assert seen[0].headers.get_list("accept-encoding") == ["identity"]


async def test_a_bomb_in_many_pieces_stops_at_the_limit() -> None:
    bomb = gzip.compress(b"\0" * (3 * MAX_RESPONSE_BYTES))
    with pytest.raises(ProviderServerError, match="too large"):
        await fetch_pieces([bomb[i : i + 100] for i in range(0, len(bomb), 100)], "gzip")


# ---------------------------------------------------------------------- slow table pages (4)

HEAD = "<tr><th>Date</th><th>Status</th><th>Location</th></tr>"
ROW = "<tr><td>01/02/2026 10:00</td><td>In transit</td><td>Pune</td></tr>"


@pytest.mark.parametrize(
    "page",
    [
        "<table><tr><th>Date</th><th>Status</th></tr>" * 20_000,  # tables inside tables
        "<table><tr><th>Date</th><th>Status</th></tr><tr><td>" * 20_000,  # ... inside cells
    ],
)
def test_a_page_built_to_be_slow_is_read_quickly(page: str) -> None:
    began = time.monotonic()
    with pytest.raises(Exception, match="history table"):
        history_events(page)
    assert time.monotonic() - began < 5.0  # minutes before; most of the rest is reading the HTML


def test_a_history_table_in_a_page_laid_out_with_tables_is_still_found() -> None:
    page = "<table><tr><td>" * 6 + f"<table>{HEAD}{ROW}{ROW}</table>" + "</td></tr></table>" * 6
    assert len(history_events(page)) == 2


def nested(levels: int) -> str:
    return (
        "<table><tr><td>" * (levels - 1) + f"<table>{HEAD}{ROW}</table>" + "</td></tr></table>" * (levels - 1)
    )


def test_tables_twelve_deep_are_read_and_deeper_ones_are_not() -> None:
    assert len(history_events(nested(12))) == 1
    with pytest.raises(Exception, match="history table"):
        history_events(nested(13))


def test_the_first_thousand_tables_are_read_and_later_ones_are_not() -> None:
    filler = "<table><tr><td>menu</td></tr></table>"
    assert len(history_events(filler * 999 + f"<table>{HEAD}{ROW}</table>")) == 1
    with pytest.raises(Exception, match="history table"):
        history_events(filler * 1000 + f"<table>{HEAD}{ROW}</table>")


def test_rows_whose_end_tags_are_left_out_are_read_quickly_and_each_on_its_own() -> None:
    page = (
        "<table><tr><th>Date</th><th>Status</th></tr>"
        + "<tr><td>01/02/2026 10:00</td><td>In transit" * 20_000
    )
    began = time.monotonic()
    events = history_events(page)
    assert time.monotonic() - began < 5.0  # 46 s before
    assert len(events) == 500
    assert {e.raw_description for e in events} == {"In transit"}


def test_a_table_inside_a_cell_keeps_its_text() -> None:
    cell = "In <!-- a note --><script>var x</script><table><tr><td>transit</td></tr></table>"
    page = f"<table>{HEAD}<tr><td>01/02/2026 10:00</td><td>{cell}</td><td>Pune</td></tr></table>"
    assert [e.raw_description for e in history_events(page)] == ["In transit"]


def test_a_row_outside_any_table_is_ignored() -> None:
    assert len(history_events(f"<tr><td>stray</td></tr><table>{HEAD}{ROW}</table>")) == 1


def test_rows_of_a_table_inside_a_cell_are_not_the_outer_tables() -> None:
    inner = f"<table>{HEAD}{ROW}{ROW}{ROW}</table>"
    page = (
        f"<table>{HEAD}{ROW}<tr><td>02/02/2026 11:00</td><td>Delivered{inner}</td><td>Pune</td></tr></table>"
    )
    assert len(history_events(page)) == 3  # the inner table, the larger one


# ------------------------------------------------------------- events of the same moment (8)


def same_moment_json(path: Path) -> str:
    answer = json.loads(path.read_text())
    answer["events"][1]["at"] = answer["events"][0]["at"]  # "with delivery agent" as delivered
    return json.dumps(answer)


def same_moment_html(path: Path) -> str:
    return path.read_text().replace("13-04-2026 18:41", "14-04-2026 05:41")


@pytest.mark.parametrize(
    ("parse", "page"),
    [
        (trans, lambda: same_moment_json(FIXTURES / "demotrans" / "result_page.json")),
        (freight, lambda: same_moment_json(FIXTURES / "demofreight" / "result_ok.json")),
        (secure, lambda: same_moment_html(FIXTURES / "demosecure" / "result_page.html")),
        (vault, lambda: same_moment_html(FIXTURES / "demovault" / "result_page.html")),
    ],
)
def test_events_of_the_same_moment_keep_their_real_order(parse: Any, page: Any) -> None:
    # The page lists the newest first; delivered came after out for delivery, at the same minute.
    events: list[TrackingEvent] = parse(page())
    assert events[-1].occurred_at == events[-2].occurred_at
    assert "deliver" in (events[-1].raw_description or events[-1].raw_status).lower()
    assert "out" in (events[-2].raw_description or events[-2].raw_status).lower() or (
        "agent" in (events[-2].raw_description or "").lower()
    )


# ---------------------------------------------------- the login on the courier's page (7, 9)

EMAIL, PASSWORD = "Ops@Acme.example.com", "pa ss&<word>42"


class Engine:
    async def resolve(self, credential_ref: str, job_id: str, attempt: int) -> Secret:
        return Secret({"email": EMAIL, "password": PASSWORD, "pin": "20261"})

    async def intervention_response(self, *args: Any) -> str:
        raise AssertionError("not used")


class SignedIn(Adapter):
    """Signs in, and reads a page that shows who is signed in."""

    key: ClassVar[str] = "dummy"
    version: ClassVar[str] = "1.0.0"
    outcome = "found"

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        await ctx.credentials()
        page = (
            f"<p>Signed in as {EMAIL.lower()} ({PASSWORD.replace('&', '&amp;').replace('<', '&lt;')})"
            f" <a href='/logout?u={EMAIL.replace('@', '%40')}'>out</a> 12 parcels on 14-04-20261</p>"
        )

        def courier(request: httpx.Request) -> httpx.Response:
            return httpx.Response(200, text=page, headers={"content-type": "text/html"})

        async with httpx.AsyncClient(transport=httpx.MockTransport(courier)) as client:
            ctx.keep_evidence(await client.get("https://courier.example/"))
        if self.outcome == "unreadable":
            raise ParseError("no history")
        if self.outcome == "not found":
            raise ShipmentNotFound
        if self.outcome == "too long":
            Location(city="x" * 300)
        body = {"account": EMAIL, "html": page}
        return TrackingResult(RawResponse(content_type="application/json", body=body), [])


async def run(adapter: SignedIn) -> dict[str, Any]:
    publisher = FakePublisher()
    worker = Worker(adapter, make_settings(), publisher, resolver=Engine())
    message = job_message()
    message["payload"]["credential_ref"] = "0193f000-0000-7000-8000-000000000001"
    await worker.submit(FakeDelivery(message))
    await worker.drain(10)
    (result,) = publisher.results
    payload: dict[str, Any] = result["payload"]
    return payload


@pytest.mark.parametrize("outcome", ["found", "unreadable", "too long", "not found"])
async def test_the_login_shown_on_the_couriers_page_is_not_reported(outcome: str) -> None:
    adapter = SignedIn()
    adapter.outcome = outcome
    payload = await run(adapter)
    sent = json.dumps(payload["raw_response"])
    for form in (EMAIL, EMAIL.lower(), "Ops%40Acme.example.com", "pa ss&amp;&lt;word>42", PASSWORD):
        assert form.lower() not in sent.lower()
    assert "[login]" in sent
    assert "12 parcels on 14-04-20261" in sent, "a login value under six characters is left alone"


async def test_an_answer_that_does_not_fit_a_tracking_result_is_a_parse_error_with_the_page() -> None:
    adapter = SignedIn()
    adapter.outcome = "too long"
    payload = await run(adapter)
    assert payload["error"]["class"] == "PARSE_ERROR"
    assert payload["error"]["retryable"] is False
    assert "x" * 20 not in payload["error"]["message"], "the provider's content is not in the message"
    assert payload["raw_response"] is not None, "the page goes with it, for a repair"


def test_a_validation_error_is_named_by_its_fields_only() -> None:
    with pytest.raises(pydantic.ValidationError) as caught:
        Location(city="secret-looking-content" * 20)
    info = describe(caught.value)
    assert info.error_class is ErrorClass.PARSE_ERROR
    assert "city" in info.message
    assert "secret-looking-content" not in info.message


def test_a_place_longer_than_the_contract_allows_is_cut_not_a_failure() -> None:
    found = _location("Coimbatore Industrial Estate " * 20 + ", " + "India " * 50)
    assert found is not None
    assert found.city is not None
    assert len(found.city) == 200
    assert found.country is not None
    assert len(found.country) == 200


class Quoting(Adapter):
    """Writes what the page said, login and all, into a challenge or an error message."""

    key: ClassVar[str] = "dummy"
    version: ClassVar[str] = "1.0.0"

    def __init__(self, how: str, length: int) -> None:
        self.how, self.length = how, length

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        secret = await ctx.credentials()
        # Long ones carry only the six-character value: "[login]" makes them longer.
        text = f"Code sent to {secret['email']}. Account ABCDEF." if self.length < 200 else "Account ABCDEF."
        text = "x" * (self.length - len(text)) + text
        if self.how == "challenge":
            raise otp_required(text, {"cookie": "c"}, digits=6)
        raise ParseError(text)


class SixCharacters(Engine):
    async def resolve(self, credential_ref: str, job_id: str, attempt: int) -> Secret:
        return Secret({"email": EMAIL, "user": "abcdef"})


async def run_quoting(adapter: Quoting) -> dict[str, Any]:
    publisher = FakePublisher()
    worker = Worker(
        adapter, make_settings(), publisher, resolver=SixCharacters(), sessions=MemorySessionStore()
    )
    message = job_message()
    message["payload"]["credential_ref"] = "0193f000-0000-7000-8000-000000000001"
    await worker.submit(FakeDelivery(message))
    await worker.drain(10)
    (sent,) = [m for m in publisher.sent if m["type"] != "job.started"]
    return sent


@pytest.mark.parametrize("length", [100, 500])
async def test_the_login_is_not_in_a_challenges_prompt(length: int) -> None:
    sent = await run_quoting(Quoting("challenge", length))
    assert sent["type"] == "job.intervention_required"
    prompt = sent["payload"]["prompt"]
    assert EMAIL.lower() not in prompt.lower()
    assert "abcdef" not in prompt.lower()
    assert "[log" in prompt  # the end of a long one is cut
    assert len(prompt) <= 500, "made longer by the replacement, still within the contract"


class CuttingQuoting(Quoting):
    """Quotes the page cut to ``length``, inside the login's e-mail."""

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        await ctx.credentials()
        text = "x" * (self.length - 9) + " " + EMAIL[:8]
        if self.how == "challenge":
            raise otp_required(text, {"cookie": "c"}, digits=6)
        raise ParseError(text)


@pytest.mark.parametrize(("how", "limit"), [("challenge", 500), ("error", 2000)])
async def test_text_cut_to_its_limit_inside_the_login_is_hidden_and_shorter_text_is_kept(
    how: str, limit: int
) -> None:
    def text_of(sent: dict[str, Any]) -> str:
        return str(sent["payload"]["prompt"] if how == "challenge" else sent["payload"]["error"]["message"])

    at_the_limit = text_of(await run_quoting(CuttingQuoting(how, limit)))
    assert at_the_limit == "x" * (limit - 9) + " [login]"
    shorter = text_of(await run_quoting(CuttingQuoting(how, limit - 1)))
    assert shorter == "x" * (limit - 10) + " " + EMAIL[:8], "not cut: an ordinary last word"


async def test_a_prompt_that_was_too_long_still_fails_the_lookup() -> None:
    sent = await run_quoting(Quoting("challenge", 600))
    assert sent["type"] == "job.result"
    assert sent["payload"]["outcome"] == "FAILURE"


@pytest.mark.parametrize("length", [100, 2000])
async def test_the_login_is_not_in_an_error_message(length: int) -> None:
    sent = await run_quoting(Quoting("error", length))
    message = sent["payload"]["error"]["message"]
    assert sent["payload"]["error"]["class"] == "PARSE_ERROR"
    assert EMAIL.lower() not in message.lower()
    assert "abcdef" not in message.lower()
    assert "[log" in message
    assert len(message) <= 2000


async def login_context(**values: str) -> JobContext:
    class Resolver:
        async def resolve(self, credential_ref: str, job_id: str, attempt: int) -> Secret:
            return Secret(values)

        async def intervention_response(self, *args: Any) -> str:
            raise AssertionError("not used")

    ctx = JobContext(new_id(), 1, new_id(), 0, new_id(), get_logger(), new_id(), Resolver())
    await ctx.credentials()
    ctx.adapter_started = True  # as the worker sets it when it calls the adapter
    return ctx


@pytest.mark.parametrize(
    "written",
    [
        "o'b\"r&i<e>n 1",  # as it is
        "o&#x27;b&quot;r&amp;i&lt;e&gt;n 1",  # HTML, quotes too
        "o'b\"r&amp;i&lt;e&gt;n 1",  # HTML text
        "o'b\"r&amp;i&lt;e>n 1",  # HTML leaving ">" alone
        "o&#39;b&quot;r&amp;i&lt;e>n 1",  # ... with quotes as numbers
        "o%27b%22r%26i%3Ce%3En%201",  # in a URL
        "o%27b%22r%26i%3Ce%3En+1",  # in a form
        "o'b\\\"r&i<e>n 1",  # in JSON text
    ],
)
async def test_each_way_a_page_writes_the_login_is_hidden(written: str) -> None:
    ctx = await login_context(password="o'b\"r&i<e>n 1")
    raw = RawResponse(content_type="text/html", body=f"<p>{written}</p>")
    assert ctx.without_login(raw).body == "<p>[login]</p>"
    assert ctx.hide_login(f"x {written} y", "-") == "x [login] y"


async def test_the_login_is_hidden_in_keys_and_lists_of_a_json_answer() -> None:
    ctx = await login_context(email="ops@acme.example")
    raw = RawResponse(content_type="application/json", body={"ops@acme.example": [1, ["OPS@acme.example"]]})
    assert ctx.without_login(raw).body == {"[login]": [1, ["[login]"]]}


async def test_a_login_value_that_begins_another_is_hidden_whole() -> None:
    ctx = await login_context(user="ops123", email="ops123@acme.example")
    assert ctx.hide_login("as ops123@acme.example and ops123", "-") == "as [login] and [login]"


async def test_without_a_login_nothing_changes() -> None:
    ctx = JobContext(new_id(), 1, new_id(), 0, new_id(), get_logger())
    raw = RawResponse(content_type="text/html", body="<p>ops@acme.example</p>")
    assert ctx.without_login(raw) is raw
    assert ctx.hide_login("ops@acme.example", "-") == "ops@acme.example"


async def test_only_whole_values_are_hidden() -> None:
    ctx = await login_context(user="acme01", password="pass!!")
    text = "acme01 xacme01 acme012 ACME01. pass!!x"
    assert ctx.hide_login(text, "-") == "[login] xacme01 acme012 [login]. [login]x"


async def test_values_under_six_characters_are_left_alone() -> None:
    ctx = await login_context(pin="20261", country="India")
    raw = RawResponse(content_type="application/json", body={"date": "14-04-20261", "place": "Pune, INDIA"})
    assert ctx.without_login(raw) is raw


async def test_the_login_is_hidden_in_the_text_of_events() -> None:
    ctx = await login_context(email="ops@acme.example", user="abcdef")
    place = Location(city="ops@acme.example", raw="x" * 493 + " abcdef")  # 500, the most allowed
    event = TrackingEvent(
        raw_status="Booked by ops@acme.example",
        raw_description="by OPS@acme.example",
        occurred_at=utc_now(),
        location=place,
    )
    (hidden,) = ctx.without_login_in_events([event])
    assert hidden.raw_status == "Booked by [login]"
    assert hidden.raw_description == "by [login]"
    assert hidden.location is not None
    assert hidden.location.city == "[login]"
    assert hidden.location.raw is not None
    assert "abcdef" not in hidden.location.raw
    assert len(hidden.location.raw) == 500, "[login] is longer: cut to the contract's 500"
    TrackingEvent.model_validate(hidden.model_dump())  # still within the contract


class SignsInThenAsks(Adapter):
    """Signs in, asks for a one-time code, and goes on with the saved session."""

    key: ClassVar[str] = "dummy"
    version: ClassVar[str] = "1.0.0"

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        await ctx.credentials()
        raise otp_required("Enter the code.", {"cookie": "c"}, digits=6)

    async def resume(
        self, request: TrackRequest, ctx: JobContext, session: dict[str, Any], response: str | dict[str, str]
    ) -> TrackingResult:
        event = TrackingEvent(
            raw_status="Booked", raw_description=f"Booked by {EMAIL}", occurred_at=utc_now()
        )
        return TrackingResult(
            RawResponse(content_type="text/html", body=f"<p>Signed in as {EMAIL}</p>"), [event]
        )


class Answers(Engine):
    def __init__(self, fail_from: int = 99, fail_only: set[int] | None = None, hang_from: int = 99) -> None:
        self.calls, self.fail_from, self.fail_only, self.hang_from = (
            0,
            fail_from,
            fail_only or set(),
            hang_from,
        )
        #: Which login the Engine says it handed out, by call (the one named, otherwise).
        self.hands_out: dict[int, str] = {}

    async def resolve(self, credential_ref: str, job_id: str, attempt: int) -> Secret:
        self.calls += 1
        if self.calls >= self.hang_from:
            await asyncio.Event().wait()
        if self.calls >= self.fail_from or self.calls in self.fail_only:
            raise ConnectionError("the Engine is not reachable")
        secret = await super().resolve(credential_ref, job_id, attempt)
        return Secret(dict(secret), self.hands_out.get(self.calls, credential_ref))

    async def intervention_response(self, *args: Any) -> str:
        return "123456"


async def resumed(
    engine: Answers,
    adapter: Adapter | None = None,
    credential_ref_on_resume: str | None = "0193f000-0000-7000-8000-000000000001",
    credential_ref_on_track: str | None = "0193f000-0000-7000-8000-000000000001",
) -> dict[str, Any]:
    publisher = FakePublisher()
    adapter = adapter or SignsInThenAsks()
    worker = Worker(adapter, make_settings(), publisher, resolver=engine, sessions=MemorySessionStore())
    track = job_message()
    track["payload"]["credential_ref"] = credential_ref_on_track
    await worker.submit(FakeDelivery(track))
    await worker.drain(10)
    (asked,) = publisher.of("job.intervention_required")
    payload = {
        **track["payload"],
        "intervention_id": new_id(),
        "session_ref": asked["payload"]["session_ref"],
        "credential_ref": credential_ref_on_resume,
    }
    await worker.submit(
        FakeDelivery({**track, "message_id": new_id(), "type": "job.resume", "payload": payload})
    )
    await worker.drain(10)
    (result,) = publisher.results
    answer: dict[str, Any] = result["payload"]
    return answer


async def test_a_resumed_lookup_that_did_not_ask_for_the_login_still_hides_it() -> None:
    engine = Answers()
    answer = await resumed(engine)
    assert answer["outcome"] == "SUCCESS"
    assert engine.calls == 2, "fetched again on resume, to hide it"
    assert EMAIL.lower() not in json.dumps(answer).lower()
    assert answer["raw_response"]["body"] == "<p>Signed in as [login]</p>"
    assert answer["events"][0]["raw_description"] == "Booked by [login]"


async def test_a_page_is_withheld_when_the_login_cannot_be_fetched_to_hide_it() -> None:
    answer = await resumed(Answers(fail_from=2))
    assert answer["outcome"] == "SUCCESS"
    assert answer["raw_response"]["body"] == WITHHELD


async def test_the_traceback_of_an_unexpected_error_is_logged_without_the_login(
    capfd: pytest.CaptureFixture[str],
) -> None:
    class Breaks(SignedIn):
        async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
            await ctx.credentials()
            raise RuntimeError(f"unexpected page for {EMAIL}")

    configure_logging("json")
    payload = await run(Breaks())
    logs = capfd.readouterr().err
    assert payload["error"]["class"] == "INTERNAL"
    assert "adapter_raised_unexpected_error" in logs
    assert "unexpected page for [login]" in logs
    assert EMAIL.lower() not in logs.lower()


async def test_without_the_login_what_the_page_said_is_withheld() -> None:
    class Unreachable(Engine):
        async def resolve(self, credential_ref: str, job_id: str, attempt: int) -> Secret:
            raise ConnectionError("the Engine is not reachable")

    reference = new_id()
    ctx = JobContext(new_id(), 1, new_id(), 0, new_id(), get_logger(), reference, Unreachable())
    ctx.adapter_started, ctx.signed_in_ref = True, reference  # a resume whose session signed in
    await ctx.learn_login()
    assert ctx.hide_login(f"for {EMAIL}", "withheld") == "withheld"
    assert ctx.without_login(RawResponse(content_type="text/html", body=EMAIL)).body == WITHHELD


async def test_a_new_lookup_whose_adapter_did_not_ask_for_the_login_does_not_fetch_it() -> None:
    class NoLogin(SignedIn):
        async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
            return TrackingResult(RawResponse(content_type="text/html", body="<p>ok</p>"), [])

    engine = Answers()
    publisher = FakePublisher()
    worker = Worker(NoLogin(), make_settings(), publisher, resolver=engine)
    message = job_message()
    message["payload"]["credential_ref"] = "0193f000-0000-7000-8000-000000000001"
    await worker.submit(FakeDelivery(message))
    await worker.drain(10)
    assert publisher.results[0]["payload"]["raw_response"]["body"] == "<p>ok</p>"
    assert engine.calls == 0


async def test_a_resume_whose_own_fetch_failed_fetches_the_login_again_to_hide_it() -> None:
    class AsksAndCarriesOn(SignsInThenAsks):
        async def resume(
            self,
            request: TrackRequest,
            ctx: JobContext,
            session: dict[str, Any],
            response: str | dict[str, str],
        ) -> TrackingResult:
            with contextlib.suppress(ConnectionError):
                await ctx.credentials()
            return await super().resume(request, ctx, session, response)

    engine = Answers(fail_only={2})
    answer = await resumed(engine, AsksAndCarriesOn())
    assert engine.calls == 3
    assert answer["raw_response"]["body"] == "<p>Signed in as [login]</p>"


async def test_a_login_that_hangs_is_given_up_and_the_page_withheld(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(context_module, "LEARN_LOGIN_TIMEOUT_S", 0.1)
    answer = await resumed(Answers(hang_from=2))
    assert answer["raw_response"]["body"] == WITHHELD


@pytest.mark.parametrize("now", [None, "0193f000-0000-7000-8000-000000000002"])
async def test_a_login_changed_while_the_lookup_waited_withholds_the_page(now: str | None) -> None:
    answer = await resumed(Answers(), credential_ref_on_resume=now)
    assert answer["raw_response"]["body"] == WITHHELD
    assert EMAIL.lower() not in json.dumps(answer["raw_response"]).lower()


async def test_keys_made_the_same_by_hiding_keep_both_values() -> None:
    ctx = await login_context(email="ops@acme.example")
    body = {"[login] (2)": 0, "ops@acme.example": 1, "OPS@acme.example": 2, "Ops@acme.example": 3}
    raw = RawResponse(content_type="application/json", body=body)
    assert ctx.without_login(raw).body == {"[login] (2)": 0, "[login]": 1, "[login] (3)": 2, "[login] (4)": 3}


async def test_a_resume_whose_adapter_got_the_login_does_not_fetch_it_again() -> None:
    class Asks(SignsInThenAsks):
        async def resume(
            self,
            request: TrackRequest,
            ctx: JobContext,
            session: dict[str, Any],
            response: str | dict[str, str],
        ) -> TrackingResult:
            assert session == {"cookie": "c"}, (
                "the session as the adapter saved it, without the worker's entry"
            )
            await ctx.credentials()
            return await super().resume(request, ctx, session, response)

    engine = Answers()
    answer = await resumed(engine, Asks())
    assert engine.calls == 2, "once on each run of the adapter"
    assert answer["raw_response"]["body"] == "<p>Signed in as [login]</p>"


async def test_a_login_added_while_the_lookup_waited_is_hidden_not_withheld() -> None:
    class SignsInOnResume(SignsInThenAsks):
        async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
            raise otp_required("Enter the code.", {"cookie": "c"}, digits=6)

        async def resume(
            self,
            request: TrackRequest,
            ctx: JobContext,
            session: dict[str, Any],
            response: str | dict[str, str],
        ) -> TrackingResult:
            assert session == {"cookie": "c"}, "the session as the adapter saved it"
            await ctx.credentials()
            return await super().resume(request, ctx, session, response)

    answer = await resumed(Answers(), SignsInOnResume(), credential_ref_on_track=None)
    assert answer["raw_response"]["body"] == "<p>Signed in as [login]</p>"


class AsksTwice(SignsInThenAsks):
    """Signs in, asks for a code, and after the first answer asks for another one."""

    async def resume(
        self, request: TrackRequest, ctx: JobContext, session: dict[str, Any], response: str | dict[str, str]
    ) -> TrackingResult:
        if session.get("step") is None:
            raise otp_required("Enter the second code.", {"cookie": "c", "step": 2}, digits=6)
        return await super().resume(request, ctx, session, response)


async def test_a_second_challenge_keeps_the_login_the_session_signed_in_with() -> None:
    publisher = FakePublisher()
    store = MemorySessionStore()
    worker = Worker(AsksTwice(), make_settings(), publisher, resolver=Answers(), sessions=store)
    first, second = "0193f000-0000-7000-8000-000000000001", "0193f000-0000-7000-8000-000000000002"
    track = job_message()
    track["payload"]["credential_ref"] = first
    await worker.submit(FakeDelivery(track))
    await worker.drain(10)
    for _ in range(2):  # the login was replaced while the first code was asked for
        asked = publisher.of("job.intervention_required")[-1]
        payload = {
            **track["payload"],
            "intervention_id": new_id(),
            "session_ref": asked["payload"]["session_ref"],
            "credential_ref": second,
        }
        await worker.submit(
            FakeDelivery({**track, "message_id": new_id(), "type": "job.resume", "payload": payload})
        )
        await worker.drain(10)
    (result,) = publisher.results
    assert result["payload"]["raw_response"]["body"] == WITHHELD, "still signed in with the first login"


async def test_a_login_replaced_after_the_answer_was_sent_withholds_the_page() -> None:
    engine = Answers()
    engine.hands_out[2] = "0193f000-0000-7000-8000-000000000002"  # the Engine hands out the new one
    answer = await resumed(engine)
    assert answer["raw_response"]["body"] == WITHHELD


async def test_a_password_that_is_an_ordinary_word_is_not_searched_for() -> None:
    ctx = await login_context(username="opsteam", password="Delivered", pin="Shipment")
    text = "Shipment delivered to consignee; signed in as OpsTeam"
    assert ctx.hide_login(text, "-") == "Shipment delivered to consignee; signed in as [login]"


async def test_a_login_cut_short_at_the_end_is_hidden_too() -> None:
    ctx = await login_context(email="ravi.kumar@example.com")
    # A message at its limit may have been cut there; one under it was not.
    assert ctx.hide_login("x" * 1990 + " ravi.kuma", "-", limit=2000) == "x" * 1990 + " [login]"
    assert ctx.hide_login("x" * 1989 + " ravi.kuma", "-", limit=2000) == "x" * 1989 + " ravi.kuma"
    assert ctx.hide_login("x ravi.kuma", "-") == "x ravi.kuma", "no limit: never cut"
    raw = RawResponse(content_type="text/html", body="<p>Signed in as ravi.kumar%40exa")
    assert ctx.without_login(raw).body == "<p>Signed in as [login]"
    # Not inside another word, and not in a document's own strings (those are not cut).
    assert ctx.hide_login("supravi.kuma", "-", limit=12) == "supravi.kuma"
    assert ctx.hide_login("x ravi.", "-", limit=7) == "x ravi.", "five characters are not taken for a login"
    starts_with_a_sign = await login_context(password="!secret99")
    assert starts_with_a_sign.hide_login("code=x!secre", "-", limit=12) == "code=x[login]", (
        "a sign needs no space before it"
    )
    document = RawResponse(content_type="application/json", body={"a": "ravi.kuma"})
    assert ctx.without_login(document).body == {"a": "ravi.kuma"}


async def test_a_last_word_that_only_begins_like_the_login_is_kept_where_nothing_was_cut() -> None:
    ctx = await login_context(email="deliveries@acme.example")
    assert ctx.hide_login("Your shipment: no deliveries", "-", limit=500) == "Your shipment: no deliveries"
    assert ctx.hide_login("Your shipment: no deliveries", "-") == "Your shipment: no deliveries"


def _event(**text: str | None) -> TrackingEvent:
    where = Location(city=text.pop("city", None), raw=text.pop("raw", None))
    return TrackingEvent(
        occurred_at=utc_now(), raw_status=text.pop("raw_status", "x") or "x", location=where, **text
    )


async def test_event_text_cut_to_its_limit_by_the_adapter_hides_the_login_cut_there() -> None:
    ctx = await login_context(email="ravi.kumar@example.com")
    city = "c" * 190 + " ravi.kuma"  # demosite cuts places to 200 characters
    place = "p" * 490 + " ravi.kuma"
    [event] = ctx.without_login_in_events([_event(city=city, raw=place, raw_status="s" * 190 + " ravi.kuma")])
    assert event.location is not None
    assert event.location.city == "c" * 190 + " [login]"
    assert event.location.raw == "p" * 490 + " [login]"
    assert event.raw_status == "s" * 190 + " [login]"
    [kept] = ctx.without_login_in_events(
        [_event(city="c" * 189 + " ravi.kuma", raw_description="no ravi.kuma")]
    )
    assert kept.location is not None
    assert kept.location.city == "c" * 189 + " ravi.kuma"
    assert kept.raw_description == "no ravi.kuma"


async def test_evidence_hides_a_login_at_its_end_only_if_it_was_cut() -> None:
    ctx = await login_context(email="ravi.kumar@example.com")
    ctx.keep_evidence(httpx.Response(200, text="<p>no ravi.kuma", headers={"content-type": "text/html"}))
    assert not ctx.evidence_cut
    evidence = ctx.evidence_without_login()
    assert evidence is not None
    assert evidence.body == "<p>no ravi.kuma"
    long_page = "x" * (context_module.MAX_EVIDENCE_BYTES - 10) + " ravi.kumar@example.com"
    ctx.keep_evidence(httpx.Response(200, text=long_page, headers={"content-type": "text/html"}))
    assert ctx.evidence_cut
    evidence = ctx.evidence_without_login()
    assert evidence is not None
    assert evidence.body == "x" * (context_module.MAX_EVIDENCE_BYTES - 10) + " [login]"
    ctx.keep_evidence(httpx.Response(200, text="<p>no ravi.kuma", headers={"content-type": "text/html"}))
    assert not ctx.evidence_cut, "a later answer that was not cut"


class _Model(pydantic.BaseModel):
    who: str


@pytest.mark.parametrize(
    ("body", "sent"),
    [
        (b"Signed in as ravi.kumar@example.com", "Signed in as [login]"),
        (("Signed in as ravi.kumar@example.com",), ["Signed in as [login]"]),
        ({"x": frozenset({"ravi.kumar@example.com"})}, {"x": ["[login]"]}),
        (_Model(who="ravi.kumar@example.com"), {"who": "[login]"}),
        ({1: "ravi.kumar@example.com"}, {"1": "[login]"}),
    ],
)
async def test_a_body_of_any_type_is_hidden_as_it_will_be_sent(body: Any, sent: Any) -> None:
    ctx = await login_context(email="ravi.kumar@example.com")
    assert ctx.without_login(RawResponse(content_type="text/plain", body=body)).body == sent


async def test_a_body_that_cannot_be_sent_is_left_to_fail_as_before() -> None:
    ctx = await login_context(email="ravi.kumar@example.com")
    unsendable = object()
    assert ctx.without_login(RawResponse(content_type="text/plain", body=unsendable)).body is unsendable


@pytest.mark.parametrize(
    "written",
    [
        "ravi.kumar&#064;example.com",  # leading zeros
        "ravi.kumar&#x0040;example.com",
        "ravi&period;kumar&commat;example&period;com",  # named entities
        "ravi.kumar&#64;example&#x2e;com",  # mixed
        "ravi.kumar\\u0040example.com",  # JSON text
        "&#114;&#97;&#118;&#105;.kumar@example.com",  # letters as entities
        "RAVI.KUMAR&#X40;EXAMPLE.COM",
    ],
)
async def test_every_spelling_of_each_character_is_hidden(written: str) -> None:
    ctx = await login_context(email="ravi.kumar@example.com")
    assert ctx.hide_login(f"as {written}.", "-") == "as [login]."


@pytest.mark.parametrize(
    "written", ["ren\\u00e9.dupont", "ren%C3%A9.dupont", "ren&eacute;.dupont", "René.Dupont"]
)
async def test_a_letter_outside_ascii_is_hidden_in_every_spelling(written: str) -> None:
    ctx = await login_context(user="rené.dupont")
    assert ctx.hide_login(f"as {written}.", "-") == "as [login]."


async def test_a_slash_escaped_in_json_text_is_hidden() -> None:
    ctx = await login_context(user="ops/team-7")
    assert ctx.hide_login('{"by": "ops\\/team-7"}', "-") == '{"by": "[login]"}'


async def test_the_mailbox_of_an_address_is_hidden_unless_it_is_a_word() -> None:
    ctx = await login_context(email="ravi.kumar@example.com")
    assert ctx.hide_login("Signed in as Ravi.Kumar", "-") == "Signed in as [login]"
    word = await login_context(email="shipping@acme.example")
    assert word.hide_login("Shipping label created", "-") == "Shipping label created"
    assert word.hide_login("by shipping@acme.example", "-") == "by [login]"
    short = await login_context(email="ravi.k@acme.example", user="r.k@ab.example")
    assert short.hide_login("ravi.k and r.k", "-") == "[login] and r.k", "under six characters: kept"


async def test_cloudflares_protection_inside_json_text_is_hidden() -> None:
    ctx = await login_context(email="ravi.kumar@example.com")
    key = 0x21
    protected = (bytes([key]) + bytes(b ^ key for b in b"ravi.kumar@example.com")).hex()
    assert ctx.hide_login(f'data-cfemail=\\"{protected}\\"', "-") == 'data-cfemail=\\"[login]\\"'


async def test_numeric_entities_and_cloudflares_protection_are_hidden() -> None:
    ctx = await login_context(email="ravi.kumar@example.com")
    assert (
        ctx.hide_login("ravi.kumar&#64;example.com ravi&#x2e;kumar&#x40;example&#x2e;com", "-")
        == "[login] [login]"
    )
    key = 0x5A
    protected = bytes([key]) + bytes(b ^ key for b in b"ravi.kumar@example.com")
    page = f'<a href="/cdn-cgi/l/email-protection#{protected.hex()}"><span data-cfemail="{protected.hex()}">'
    assert (
        ctx.hide_login(page, "-")
        == '<a href="/cdn-cgi/l/email-protection#[login]"><span data-cfemail="[login]">'
    )
    assert ctx.hide_login('data-cfemail="abcde"', "-") == 'data-cfemail="abcde"', "odd: not Cloudflare's"
    other = bytes([key]) + bytes(b ^ key for b in b"someone@else.example")
    assert ctx.hide_login(f'data-cfemail="{other.hex()}"', "-") == f'data-cfemail="{other.hex()}"'


async def test_withheld_evidence_is_not_sent_as_a_sample() -> None:
    class Unreadable(SignsInThenAsks):
        async def resume(
            self,
            request: TrackRequest,
            ctx: JobContext,
            session: dict[str, Any],
            response: str | dict[str, str],
        ) -> TrackingResult:
            async with httpx.AsyncClient(
                transport=httpx.MockTransport(lambda r: httpx.Response(200, text=f"<p>{EMAIL}</p>"))
            ) as client:
                ctx.keep_evidence(await client.get("https://courier.example/"))
            raise ParseError("no history")

    answer = await resumed(Answers(), Unreadable(), credential_ref_on_resume=None)
    assert answer["error"]["class"] == "PARSE_ERROR"
    assert answer.get("raw_response") is None


async def test_errors_from_before_the_adapter_ran_are_reported_as_they_are() -> None:
    ctx = await login_context(email="ops@acme.example")
    ctx.adapter_started = False
    ctx.login_unknown("the login changed while the lookup waited")
    assert ctx.hide_login("the session saved for this lookup has expired or is gone", "-") == (
        "the session saved for this lookup has expired or is gone"
    )


def test_the_login_reference_does_not_count_against_the_sessions_limit() -> None:
    key = "11" * 32
    data = {"page": "x" * (MAX_SESSION_BYTES - 20)}
    SessionCipher(key).seal(new_id(), {**data, LOGIN_REF_KEY: new_id()})
    with pytest.raises(ValueError, match="exceeds"):
        SessionCipher(key).seal(new_id(), {"page": "x" * (MAX_SESSION_BYTES + 200), LOGIN_REF_KEY: new_id()})
    with pytest.raises(ValueError, match="exceeds"):
        SessionCipher(key).seal(new_id(), {"page": "x" * MAX_SESSION_BYTES, "other": new_id()})


def test_a_newest_first_page_of_one_minute_keeps_its_real_order() -> None:
    page = (FIXTURES / "demosecure" / "result_page.html").read_text()
    for stamp in (
        "14-04-2026 05:41",
        "13-04-2026 18:41",
        "13-04-2026 07:41",
        "12-04-2026 20:41",
        "12-04-2026 09:41",
    ):
        page = page.replace(stamp, "14-04-2026 05:41")
    events = secure(page)
    assert "deliver" in (events[-1].raw_description or events[-1].raw_status).lower()


async def test_nothing_is_fetched_when_the_adapter_never_ran() -> None:
    engine = Answers()
    reference = new_id()
    ctx = JobContext(new_id(), 1, new_id(), 0, new_id(), get_logger(), reference, engine)
    ctx.signed_in_ref = reference  # a resume that stopped before the adapter (answer used, session gone)
    await ctx.learn_login()
    assert engine.calls == 0


# Fifth review: matching that cannot run away, phone numbers, ordinary numbers, cut words,
# spellings, untyped answers, the lease, the cleanup log.


@pytest.mark.parametrize(
    ("login", "page"),
    [
        ("user" + "&" * 40 + "zz", ("user" + "&amp;" * 40 + "zy ") * 2000),
        ("&" * 42, "&amp;" * 400_000),
        ("<b>" * 14 + "x", "&lt;b&gt;" * 200_000),
        ('"' * 30 + "ab", "&quot;" * 300_000),
    ],
)
async def test_a_page_that_almost_writes_the_login_is_searched_quickly(login: str, page: str) -> None:
    ctx = await login_context(cookie_name=login)
    started = time.monotonic()
    ctx.hide_login(page, "-")
    assert time.monotonic() - started < 5


@pytest.mark.parametrize(
    ("written", "hidden"),
    [
        ("+919876543210", "+91[login]"),
        ("919876543210", "91[login]"),
        ("09876543210", "0[login]"),
        ("+91 98765 43210", "+91 [login]"),
        ("A9876543210", "A9876543210"),
        ("98765432101", "98765432101"),
    ],
)
async def test_a_phone_number_after_its_country_code_is_hidden(written: str, hidden: str) -> None:
    ctx = await login_context(mobile="9876543210")
    assert ctx.hide_login(f"Signed in as {written}.", "-") == f"Signed in as {hidden}."


async def test_a_number_that_is_not_a_phone_needs_a_whole_word() -> None:
    ctx = await login_context(customer="1234567")
    assert ctx.hide_login("as 91234567 and 1234567", "-") == "as 91234567 and [login]"


async def test_a_password_made_only_of_digits_is_not_searched_for() -> None:
    ctx = await login_context(email="ops.team@acme.example", password="110001", pin="20261204")
    assert ctx.hide_login("Delivered at New Delhi 110001 on 20261204", "-") == (
        "Delivered at New Delhi 110001 on 20261204"
    )
    account = await login_context(account="110001")
    assert account.hide_login("account 110001", "-") == "account [login]", "a name is hidden"


async def test_a_cut_last_word_that_is_an_ordinary_word_is_kept() -> None:
    ctx = await login_context(email="delivery.ops@acme.example", password="Welcome@123")
    assert ctx.hide_login("Status: Delivery", "-", limit=16) == "Status: Delivery"
    assert ctx.hide_login("Status: Welcome", "-", limit=15) == "Status: Welcome"
    assert ctx.hide_login("Status: Welcome@1", "-", limit=17) == "Status: [login]"
    assert ctx.hide_login("Status: delivery.o", "-", limit=18) == "Status: [login]"


@pytest.mark.parametrize(
    "written",
    [
        "ravi.kumar&#64example.com",  # no ";", as browsers read it
        "ravi&#x2ekumar@example.com",  # hex without ";" before a letter that is no hex digit
        "%72avi.kumar@example.com",  # letters in a URL
        "\\u0072avi.kumar@example.com",  # ... and in JSON text
        "&#114avi.kumar@example.com",
    ],
)
async def test_more_spellings_of_each_character_are_hidden(written: str) -> None:
    ctx = await login_context(email="ravi.kumar@example.com")
    assert ctx.hide_login(f"as {written}.", "-") == "as [login]."


async def test_a_digit_after_an_entity_is_not_taken_for_part_of_it() -> None:
    ctx = await login_context(user="ab@1cd.example")
    assert ctx.hide_login("ab&#641cd.example", "-") == "ab&#641cd.example", "U+0281, then cd"
    assert ctx.hide_login("ab&#64;1cd.example", "-") == "[login]"
    # A browser reads "&#x40e" as one character (U+040E), not as "@" and "e".
    ctx = await login_context(user="ravi@example.com")
    assert ctx.hide_login("ravi&#x40example.com", "-") == "ravi&#x40example.com"


async def test_a_login_ending_in_an_ampersand_leaves_no_stray_semicolon() -> None:
    ctx = await login_context(user="ops&team&")
    assert ctx.hide_login("by ops&amp;team&amp; today", "-") == "by [login] today"


async def test_spaces_around_a_stored_value_do_not_hide_it_wrongly() -> None:
    ctx = await login_context(email=" john@x.example ")
    assert ctx.hide_login("Signed in as john@x.example now", "-") == "Signed in as [login] now"


async def test_cloudflares_protection_cut_at_the_end_of_evidence_is_hidden() -> None:
    ctx = await login_context(email="ravi.kumar@example.com")
    key = 0x33
    protected = (bytes([key]) + bytes(b ^ key for b in b"ravi.kumar@exa")).hex()
    assert ctx.hide_login(f'<span data-cfemail="{protected}', "-") == '<span data-cfemail="[login]'
    ctx = await login_context(email="delivery.ops@acme.example")
    word = (bytes([key]) + bytes(b ^ key for b in b"delivery")).hex()  # its start, only letters
    assert ctx.hide_login(f'data-cfemail="{word}', "-") == f'data-cfemail="{word}'
    more = (bytes([key]) + bytes(b ^ key for b in b"delivery.o")).hex()
    assert ctx.hide_login(f'data-cfemail="{more}', "-") == 'data-cfemail="[login]'


class Untyped(SignedIn):
    """Gives its answer as documents, as an adapter without type hints may."""

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        await ctx.credentials()
        raw: Any = {"content_type": "text/html", "body": f"<p>Signed in as {EMAIL}</p>"}
        event: Any = {"occurred_at": utc_now(), "raw_status": f"Booked by {EMAIL}"}
        return TrackingResult(raw, [event])


async def test_an_answer_given_as_documents_is_hidden_and_sent() -> None:
    payload = await run(Untyped())
    assert payload["outcome"] == "SUCCESS"
    assert payload["raw_response"]["body"] == "<p>Signed in as [login]</p>"
    assert payload["events"][0]["raw_status"] == "Booked by [login]"


class Broken(SignedIn):
    """Gives an answer that is no answer, with the login in it."""

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        await ctx.credentials()
        bad: Any = {"body": EMAIL}  # no content type
        return TrackingResult(bad, [{"raw_status": EMAIL}])  # type: ignore[list-item]


class NoEvents(SignedIn):
    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        await ctx.credentials()
        return TrackingResult(RawResponse(content_type="text/html", body=EMAIL), None)  # type: ignore[arg-type]


@pytest.mark.parametrize("adapter", [Broken(), NoEvents()])
async def test_an_answer_that_is_no_answer_fails_the_contract_and_sends_nothing_of_it(
    adapter: SignedIn,
) -> None:
    payload = await run(adapter)
    assert payload["outcome"] == "FAILURE"
    assert payload["error"]["class"] == "INTERNAL"
    assert "message contract" in payload["error"]["message"]
    assert EMAIL.lower() not in json.dumps(payload).lower()


class NumberPrompt(SignedIn):
    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        await ctx.credentials()
        raise otp_required(123, {"cookie": "c"}, digits=6)  # type: ignore[arg-type]


async def test_a_prompt_that_is_not_text_fails_the_lookup_as_before() -> None:
    # Not left unacknowledged by an error in the hiding: it fails where it failed before.
    payload = await run(NumberPrompt())
    assert payload["outcome"] == "FAILURE"


def test_a_lease_for_a_lookup_with_a_login_leaves_time_to_fetch_it() -> None:
    worker = Worker(SignedIn(), make_settings(worker_resume_lease_margin_s=1.0), FakePublisher())
    without = JobTrack.model_validate(job_message(timeout_ms=2000)["payload"])
    with_login = without.model_copy(update={"credential_ref": "0193f000-0000-7000-8000-000000000001"})
    assert worker._lease_lifetime_s(without) == 3.0
    assert worker._lease_lifetime_s(with_login) == 3.0 + context_module.LEARN_LOGIN_TIMEOUT_S


async def test_a_failed_cleanup_is_logged_without_the_login(capfd: pytest.CaptureFixture[str]) -> None:
    class CleansUp(SignedIn):
        async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
            await ctx.credentials()

            async def fail() -> None:
                raise RuntimeError(f"could not sign out {EMAIL}")

            ctx.on_cleanup(fail)
            return TrackingResult(RawResponse(content_type="text/html", body="<p>ok</p>"), [])

    configure_logging("json")
    await run(CleansUp())
    logs = capfd.readouterr().err
    assert "cleanup_failed" in logs
    assert "could not sign out [login]" in logs
    assert EMAIL.lower() not in logs.lower()


# Final review: a Cloudflare value cut inside a byte, phone numbers written in groups, an
# answer that is none, a field named like "shipping".


async def test_cloudflares_protection_cut_inside_a_byte_is_hidden() -> None:
    ctx = await login_context(email="ravi.kumar88@example.com")
    key = 0x5A
    protected = (bytes([key]) + bytes(b ^ key for b in b"ravi.kumar88@ex")).hex()[:-1]
    assert ctx.hide_login(f'<a data-cfemail="{protected}', "-") == '<a data-cfemail="[login]'


@pytest.mark.parametrize("written", ["+91 98765 43210", "98765-43210", "98765 43210", "+91-9876543210"])
async def test_a_phone_number_written_in_groups_is_hidden(written: str) -> None:
    ctx = await login_context(mobile="9876543210")
    assert "[login]" in ctx.hide_login(f"Signed in as {written}.", "-")
    assert "43210" not in ctx.hide_login(f"Signed in as {written}.", "-")


class NoAnswer(SignedIn):
    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        await ctx.credentials()
        return None  # type: ignore[return-value]


async def test_an_adapter_that_answers_nothing_fails_the_contract_as_before() -> None:
    payload = await run(NoAnswer())
    assert payload["outcome"] == "FAILURE"
    assert payload["error"]["retryable"] is False
    assert "message contract" in payload["error"]["message"]


async def test_pin_is_a_word_of_its_own_in_a_field_name() -> None:
    ctx = await login_context(shipping_account="12345678", pin="87654321")
    assert ctx.hide_login("account 12345678, pin 87654321", "-") == "account [login], pin 87654321"
