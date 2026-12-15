"""Review_1 part 2, the SDK's side: logins a person types, signing in again when the courier
ends a session, and signed-in states kept across lookups (saved logins)."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any, ClassVar

import httpx
import pytest
from pydantic import ValidationError

from adapters.dummy import DummyAdapter
from courier_adapter_sdk import (
    RELOGIN_KEY,
    Adapter,
    AuthExpired,
    Field,
    JobContext,
    ParseError,
    RawResponse,
    Secret,
    TrackingEvent,
    TrackingResult,
    TrackRequest,
    details_required,
    login_required,
    otp_required,
    relogin_required,
    session_required,
)
from courier_adapter_sdk.base import RELOGIN_PROMPT
from courier_adapter_sdk.contracts import InterventionRequiredEnvelope, new_id, utc_now
from courier_adapter_sdk.credentials import CredentialServiceUnavailable, HttpCredentialResolver
from courier_adapter_sdk.saved_logins import login_digest, login_key, login_name
from courier_adapter_sdk.sessions import MemorySessionStore
from courier_adapter_sdk.worker import Worker

from .conftest import FIXTURES, FakeDelivery, FakePublisher, job_message, make_settings, schema_errors

SESSION_KEY = "11" * 32
REF_A, REF_B = "0193f000-0000-7000-8000-00000000000a", "0193f000-0000-7000-8000-00000000000b"
PASSWORD = "Pa55-w0rd-of-org-a"
TYPED = "typed-by-a-person-9f3k"
COOKIE = "signed-in-cookie-7d1e"
SIGN_IN = (Field("username", "User name", secret=False), Field("password", "Password"))


def result() -> TrackingResult:
    event = TrackingEvent(raw_status="In transit", occurred_at=utc_now())
    return TrackingResult(RawResponse(content_type="text/html", body="<p>ok</p>"), [event])


class Engine:
    """Stands in for the Engine's internal API: hands out a login per reference and answers."""

    def __init__(self, answer: str | dict[str, str] = "424242") -> None:
        self.logins = {REF_A: {"username": "org-a", "password": PASSWORD}, REF_B: {"username": "org-b",
                       "password": "other-organization-pw"}}  # fmt: skip
        self.answer = answer
        self.resolved = 0

    async def resolve(self, credential_ref: str, job_id: str, attempt: int) -> Secret:
        self.resolved += 1
        return Secret(self.logins[credential_ref], credential_ref)

    async def intervention_response(
        self,
        intervention_id: str,
        session_ref: str,
        job_id: str,
        attempt: int,
        *,
        execution_id: str | None = None,
    ) -> str | dict[str, str]:
        return self.answer


class Rig:
    def __init__(
        self, adapter: Adapter, engine: Engine | None = None, *, key: str | None = SESSION_KEY
    ) -> None:
        self.adapter, self.engine = adapter, engine or Engine()
        self.publisher = FakePublisher()
        self.store = MemorySessionStore()
        settings = make_settings(worker_session_key=key) if key else make_settings()
        self.worker = Worker(
            adapter, settings, self.publisher, resolver=self.engine, sessions=self.store, logins=self.store
        )

    async def deliver(self, message: dict[str, Any]) -> FakeDelivery:
        delivery = FakeDelivery(message)
        await self.worker.submit(delivery)
        await self.worker.drain(5)
        return delivery

    @property
    def challenges(self) -> list[dict[str, Any]]:
        return [m["payload"] for m in self.publisher.of("job.intervention_required")]

    @property
    def results(self) -> list[dict[str, Any]]:
        return [m["payload"] for m in self.publisher.results]


def track(credential_ref: str | None = None, number: str = "DUMMY-OK-1") -> dict[str, Any]:
    message = job_message(number)
    if credential_ref is not None:
        message["payload"]["credential_ref"] = credential_ref
    return message


def resume_of(message: dict[str, Any], session_ref: str) -> dict[str, Any]:
    payload = {**message["payload"], "intervention_id": new_id(), "session_ref": session_ref}
    return {**message, "message_id": new_id(), "type": "job.resume", "payload": payload}


# ----------------------------------------------------------------------------- fields


def test_a_field_is_checked_where_the_adapter_makes_it() -> None:
    assert Field("otp", "Code") == Field("otp", "Code", secret=True, optional=False, max_length=256)
    for bad in (
        {"name": "User-Name", "label": "x"},
        {"name": "1st", "label": "x"},
        {"name": "a" * 33, "label": "x"},
        {"name": "ok", "label": ""},
        {"name": "ok", "label": "x" * 81},
        {"name": "ok", "label": "x", "max_length": 0},
        {"name": "ok", "label": "x", "max_length": 4097},
        {"name": "ok", "label": "x", "secret": "yes"},
        {"name": "ok", "label": "Pass\nword"},
        {"name": "ok", "label": "Pass\x85word"},
        {"name": "ok", "label": "Pass\u202eword"},
    ):
        with pytest.raises(ValueError, match=r"field|label|max_length|secret"):
            Field(**bad)


@pytest.mark.parametrize("helper", [login_required, relogin_required, session_required])
def test_a_challenge_with_fields_needs_one_to_eight_distinct_ones(helper: Any) -> None:
    raised = helper("Sign in.", SIGN_IN, {"step": 1})
    assert raised.challenge.fields == SIGN_IN
    assert raised.challenge.response_format is None
    with pytest.raises(ValueError, match="unique"):
        helper("x", (Field("a", "A"), Field("a", "B")), {})
    with pytest.raises(ValueError, match="1 to 8"):
        helper("x", (), {})
    with pytest.raises(ValueError, match="1 to 8"):
        helper("x", [Field(f"f{i}", "F") for i in range(9)], {})


def test_details_are_asked_shown_as_typed_and_may_be_skipped() -> None:
    # 2026-12-10: a courier's detailed history behind the customer's mobile number. The Engine
    # gives a question whose every value is shown as typed to the person who asked for the
    # lookup, and an empty answer is a skip: so every field is shown as typed (a password
    # excepted) and optional, whatever the adapter wrote.
    raised = details_required(
        "Delhivery shows the full history after the mobile number given at booking.",
        (Field("mobile", "Mobile number given at booking", max_length=15),),
        {"step": "details"},
    )
    assert raised.challenge.kind == "session"
    (field,) = raised.challenge.fields or ()
    assert (field.name, field.secret, field.optional, field.max_length) == ("mobile", False, True, 15)
    with pytest.raises(ValueError, match="1 to 8"):
        details_required("x", (), {})
    # The customer's sign-in at the courier: the password stays hidden.
    signed = details_required("x", (Field("email", "E-mail"), Field("password", "Password")), {})
    assert [(f.name, f.secret) for f in signed.challenge.fields or ()] == [
        ("email", False),
        ("password", True),
    ]
    named = details_required(
        "x", (Field("shipping_ref", "Ref"), Field("login_password", "Password"), Field("pin", "PIN")), {}
    )
    assert [f.secret for f in named.challenge.fields or ()] == [False, True, True]


def test_a_request_says_its_numbers_kind_and_whether_a_person_waits() -> None:
    from courier_adapter_sdk import TrackRequest

    plain = TrackRequest("delhivery", "319823622")
    assert (plain.number_type, plain.person_waiting) == (None, False)
    asked = TrackRequest("delhivery", "319823622", {"number_type": "LR", "person_waiting": True})
    assert (asked.number_type, asked.person_waiting) == ("LR", True)
    # Only a real True counts: a re-check nobody watches never asks a person.
    odd = TrackRequest("delhivery", "319823622", {"number_type": 5, "person_waiting": "yes", "details": 1})
    assert (odd.number_type, odd.person_waiting, odd.wants_details) == (None, False, False)
    assert TrackRequest("delhivery", "319823622", {"details": True}).wants_details
    assert not asked.wants_details


def test_the_contract_model_follows_the_schema_for_fields() -> None:
    message = json.loads((FIXTURES / "valid" / "job.intervention_required.relogin.json").read_text())
    parsed = InterventionRequiredEnvelope.model_validate(message)
    assert [f.name for f in parsed.payload.fields or []] == ["username", "password", "otp"]
    assert parsed.payload.fields is not None
    assert parsed.payload.fields[1].secret is True, "secret by default"
    resent = json.loads(parsed.to_bytes())
    assert schema_errors(resent) == []
    twice = json.loads(json.dumps(message))
    twice["payload"]["fields"][1]["name"] = "username"
    with pytest.raises(ValidationError, match="unique"):
        InterventionRequiredEnvelope.model_validate(twice)
    odd = json.loads(json.dumps(message))
    odd["payload"]["fields"][0]["colour"] = "red"
    with pytest.raises(ValidationError):
        InterventionRequiredEnvelope.model_validate(odd)


# ----------------------------------------------------------------------------- a login a person types


class AsksForALogin(Adapter):
    key: ClassVar[str] = "dummy"
    version: ClassVar[str] = "1.0.0"

    def __init__(self) -> None:
        self.answers: list[Any] = []
        self.saved_after_typing: list[Any] = []

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        raise login_required("Sign in to continue.", SIGN_IN, {"step": "login"}, expires_in_s=300)

    async def resume(
        self, request: TrackRequest, ctx: JobContext, session: dict[str, Any], response: str | dict[str, str]
    ) -> TrackingResult:
        self.answers.append((session, response))
        # Whatever a person typed is not kept, even if the adapter tries.
        await ctx.saved_login.save({"cookie": COOKIE})
        self.saved_after_typing.append(await ctx.saved_login.load())
        return result()


async def test_a_login_challenge_carries_its_fields_and_resume_gets_the_named_values(
    capfd: pytest.CaptureFixture[str],
) -> None:
    engine = Engine({"username": "someone", "password": TYPED})
    rig = Rig(AsksForALogin(), engine)
    message = track(REF_A)
    await rig.deliver(message)
    (challenge,) = rig.challenges
    assert challenge["kind"] == "login"
    assert challenge["fields"] == [
        {"name": "username", "label": "User name", "secret": False, "optional": False, "max_length": 256},
        {"name": "password", "label": "Password", "secret": True, "optional": False, "max_length": 256},
    ]
    assert "response_format" not in challenge
    assert "image" not in challenge
    assert schema_errors(rig.publisher.of("job.intervention_required")[0]) == []

    await rig.deliver(resume_of(message, challenge["session_ref"]))
    assert rig.results[0]["outcome"] == "SUCCESS"
    assert rig.adapter.answers == [({"step": "login"}, {"username": "someone", "password": TYPED})]  # type: ignore[attr-defined]
    assert rig.adapter.saved_after_typing == [None]  # type: ignore[attr-defined]
    assert rig.store._logins == {}, "a typed login is never kept for other lookups"
    out = capfd.readouterr()
    assert TYPED not in out.out + out.err
    assert TYPED.encode() not in b"".join(rig.publisher.bodies)


class EchoesTheTypedLogin(AsksForALogin):
    """A courier page that shows the user name and the token back, and an adapter that cannot
    read the rest of it."""

    async def resume(
        self, request: TrackRequest, ctx: JobContext, session: dict[str, Any], response: str | dict[str, str]
    ) -> TrackingResult:
        assert isinstance(response, dict)
        page = f"<p>Welcome {response['username']}, session {response['password']}</p>"
        ctx.keep_evidence(httpx.Response(200, text=page, headers={"content-type": "text/html"}))
        raise ParseError(f"no table after 'Welcome {response['username']}'")


async def test_values_a_person_typed_never_leave_in_a_failure() -> None:
    engine = Engine({"username": "typed-user-name-x7", "password": TYPED})
    rig = Rig(EchoesTheTypedLogin(), engine)
    message = track(REF_A)
    await rig.deliver(message)
    (challenge,) = rig.challenges
    await rig.deliver(resume_of(message, challenge["session_ref"]))
    assert rig.results[0]["outcome"] == "FAILURE"
    sent = b"".join(rig.publisher.bodies)
    assert TYPED.encode() not in sent
    assert b"typed-user-name-x7" not in sent


async def test_the_resolver_reads_named_values_and_refuses_odd_ones() -> None:
    def engine(body: Any) -> HttpCredentialResolver:
        return HttpCredentialResolver(
            "http://engine.internal",
            "t",
            transport=httpx.MockTransport(lambda r: httpx.Response(200, json=body)),
        )

    assert await engine({"answer": {"username": "u", "password": TYPED}}).intervention_response(
        "i", "s", "j", 1
    ) == {"username": "u", "password": TYPED}
    assert await engine({"response": "424242"}).intervention_response("i", "s", "j", 1) == "424242"
    # An empty set of values is a skip of a question whose every value is optional
    # (``details_required``, 2026-12-10), no longer an odd answer.
    assert await engine({"answer": {}}).intervention_response("i", "s", "j", 1) == {}
    odd: Any
    for odd in (
        {"answer": {"password": 7}},
        {"answer": [TYPED]},
        {"answer": {"password": TYPED}, "response": "1"},
        {"answer": TYPED},
    ):
        with pytest.raises(CredentialServiceUnavailable) as raised:
            await engine(odd).intervention_response("i", "s", "j", 1)
        assert TYPED not in str(raised.value)


# ----------------------------------------------------------------------------- relogin


class SessionEnds(Adapter):
    key: ClassVar[str] = "dummy"
    version: ClassVar[str] = "1.0.0"
    relogin_fields: ClassVar[tuple[Field, ...]] = SIGN_IN

    def __init__(self) -> None:
        self.resumed: list[Any] = []

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        raise AuthExpired("the courier ended the session")

    async def resume(
        self, request: TrackRequest, ctx: JobContext, session: dict[str, Any], response: str | dict[str, str]
    ) -> TrackingResult:
        self.resumed.append((session, response))
        return result()


async def test_an_ended_session_asks_a_person_to_sign_in_again() -> None:
    engine = Engine({"username": "u", "password": TYPED})
    rig = Rig(SessionEnds(), engine)
    message = track()
    await rig.deliver(message)
    assert rig.results == []
    (challenge,) = rig.challenges
    assert (challenge["kind"], challenge["prompt"]) == ("relogin", RELOGIN_PROMPT)
    assert [f["name"] for f in challenge["fields"]] == ["username", "password"]
    assert schema_errors(rig.publisher.of("job.intervention_required")[0]) == []

    await rig.deliver(resume_of(message, challenge["session_ref"]))
    assert rig.adapter.resumed == [({RELOGIN_KEY: True}, {"username": "u", "password": TYPED})]  # type: ignore[attr-defined]
    assert rig.results[0]["outcome"] == "SUCCESS"


async def test_without_relogin_fields_an_ended_session_fails_as_before() -> None:
    class Plain(SessionEnds):
        relogin_fields: ClassVar[tuple[Field, ...]] = ()

    rig = Rig(Plain())
    await rig.deliver(track())
    assert rig.challenges == []
    assert rig.results[0]["error"]["class"] == "AUTH_EXPIRED"


async def test_otp_and_captcha_challenges_stay_as_they_were() -> None:
    class Otp(SessionEnds):
        async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
            raise otp_required("Enter the code.", {"s": 1}, digits=6)

    rig = Rig(Otp())
    await rig.deliver(track())
    (challenge,) = rig.challenges
    assert "fields" not in challenge
    assert challenge["response_format"] == {"min_length": 6, "max_length": 6, "charset": "digits"}


# ----------------------------------------------------------------------------- saved logins


class KeepsItsLogin(Adapter):
    """Signs in with the stored login unless an earlier lookup's sign-in is saved."""

    key: ClassVar[str] = "dummy"
    version: ClassVar[str] = "1.0.0"
    relogin_fields: ClassVar[tuple[Field, ...]] = SIGN_IN

    def __init__(self) -> None:
        self.sign_ins = 0
        self.expired_cookies: set[str] = set()
        self.loaded: list[dict[str, str] | None] = []

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        saved = await ctx.saved_login.load()
        self.loaded.append(saved)
        if saved is None:
            secret = await ctx.credentials()
            self.sign_ins += 1
            saved = {"cookie": f"{COOKIE}-{secret['username']}-{self.sign_ins}"}
            await ctx.saved_login.save(saved, ttl_s=600)
        if saved["cookie"] in self.expired_cookies:
            raise AuthExpired("the courier no longer knows this session")
        return result()


async def test_a_saved_login_is_used_by_the_next_lookup_with_the_same_login() -> None:
    rig = Rig(KeepsItsLogin())
    await rig.deliver(track(REF_A))
    await rig.deliver(track(REF_A))
    adapter: KeepsItsLogin = rig.adapter  # type: ignore[assignment]
    assert adapter.sign_ins == 1
    assert adapter.loaded == [None, {"cookie": f"{COOKIE}-org-a-1"}]
    assert [r["outcome"] for r in rig.results] == ["SUCCESS", "SUCCESS"]
    assert COOKIE.encode() not in b"".join(rig.publisher.bodies)


async def test_another_organizations_login_never_finds_it() -> None:
    rig = Rig(KeepsItsLogin())
    await rig.deliver(track(REF_A))
    await rig.deliver(track(REF_B))
    adapter: KeepsItsLogin = rig.adapter  # type: ignore[assignment]
    assert adapter.loaded == [None, None]
    assert adapter.sign_ins == 2
    assert len(rig.store._logins) == 2


async def test_a_changed_password_starts_afresh() -> None:
    rig = Rig(KeepsItsLogin())
    await rig.deliver(track(REF_A))
    rig.engine.logins[REF_A] = {**rig.engine.logins[REF_A], "password": "a-new-password"}
    await rig.deliver(track(REF_A))
    assert rig.adapter.loaded == [None, None]  # type: ignore[attr-defined]


async def test_without_a_credential_or_a_session_key_nothing_is_kept(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.delenv("WORKER_SESSION_KEY", raising=False)  # a loaded .env sets one
    rig = Rig(KeepsItsLogin())
    store = MemorySessionStore()
    ctx = JobContext("j", 1, "e", 0, "c", rig.worker.log, None, _logins=store, _login_key=b"k" * 32)
    assert await ctx.saved_login.load() is None
    await ctx.saved_login.save({"cookie": COOKIE})
    assert store._logins == {}
    keyless = Rig(KeepsItsLogin(), key=None)
    await keyless.deliver(track(REF_A))
    await keyless.deliver(track(REF_A))
    assert keyless.adapter.sign_ins == 2  # type: ignore[attr-defined]
    assert keyless.store._logins == {}


async def test_a_saved_login_the_courier_ended_is_forgotten_and_the_lookup_signs_in_afresh() -> None:
    rig = Rig(KeepsItsLogin())
    adapter: KeepsItsLogin = rig.adapter  # type: ignore[assignment]
    await rig.deliver(track(REF_A))
    adapter.expired_cookies.add(f"{COOKIE}-org-a-1")
    await rig.deliver(track(REF_A))
    assert adapter.sign_ins == 2, "the second lookup signed in again in the same execution"
    assert adapter.loaded[1:] == [{"cookie": f"{COOKIE}-org-a-1"}, None]
    assert [r["outcome"] for r in rig.results] == ["SUCCESS", "SUCCESS"]
    assert rig.challenges == []
    assert next(iter(rig.store._logins.values()))[1] == json.dumps({"cookie": f"{COOKIE}-org-a-2"})


async def test_when_signing_in_afresh_does_not_help_a_person_is_asked() -> None:
    rig = Rig(KeepsItsLogin())
    adapter: KeepsItsLogin = rig.adapter  # type: ignore[assignment]
    await rig.deliver(track(REF_A))
    adapter.expired_cookies |= {f"{COOKIE}-org-a-1", f"{COOKIE}-org-a-2"}
    await rig.deliver(track(REF_A))
    (challenge,) = rig.challenges
    assert challenge["kind"] == "relogin"
    assert rig.store._logins == {}, "the login that no longer works is not kept"


def test_the_name_depends_on_the_key_the_reference_and_the_values() -> None:
    key = login_key(SESSION_KEY)
    assert key != bytes.fromhex(SESSION_KEY), "a key of its own, not the encryption key"
    digest = login_digest({"user": "a", "password": PASSWORD})
    assert digest == login_digest({"password": PASSWORD, "user": "a"}), "canonical: order does not count"
    name = login_name(key, REF_A, digest)
    assert len(name) == 64
    assert PASSWORD not in name
    assert REF_A not in name
    assert name != login_name(key, REF_B, digest)
    assert name != login_name(key, REF_A, login_digest({"user": "a", "password": "other"}))
    assert name != login_name(login_key("22" * 32), REF_A, digest)
    # The reference and the digest cannot be shifted into each other.
    assert login_name(key, "ab", "c") != login_name(key, "a", "bc")


async def test_a_saved_login_is_checked_when_saved() -> None:
    rig = Rig(KeepsItsLogin())
    ctx = JobContext(
        "j", 1, "e", 0, "c", rig.worker.log, REF_A, rig.engine, _logins=rig.store, _login_key=b"k" * 32
    )
    with pytest.raises(ValueError, match="ttl_s"):
        await ctx.saved_login.save({"a": "b"}, ttl_s=59)
    with pytest.raises(ValueError, match="ttl_s"):
        await ctx.saved_login.save({"a": "b"}, ttl_s=43_201)
    with pytest.raises(TypeError):
        await ctx.saved_login.save({"a": 1})  # type: ignore[dict-item]
    with pytest.raises(ValueError, match="bytes"):
        await ctx.saved_login.save({"a": "x" * 70_000})
    await ctx.saved_login.save({"a": "b"}, ttl_s=60)
    assert await ctx.saved_login.load() == {"a": "b"}
    await ctx.saved_login.forget()
    assert await ctx.saved_login.load() is None


# ----------------------------------------------------------------------------- the dummy courier


async def test_the_dummy_courier_asks_for_a_login_and_checks_it() -> None:
    engine = Engine({"username": "demo", "password": "wrong"})
    rig = Rig(DummyAdapter(), engine)
    message = track(number="DUMMY-LOGIN-1")
    await rig.deliver(message)
    await rig.deliver(resume_of(message, rig.challenges[0]["session_ref"]))
    assert len(rig.challenges) == 2
    assert rig.challenges[1]["prompt"].startswith("The previous sign-in was not accepted.")
    engine.answer = {"username": "demo", "password": "demo-pass"}
    await rig.deliver(resume_of(message, rig.challenges[1]["session_ref"]))
    assert rig.results[0]["outcome"] == "SUCCESS"


async def test_the_dummy_courier_asks_to_sign_in_again() -> None:
    engine = Engine({"username": "demo", "password": "demo-pass"})
    rig = Rig(DummyAdapter(), engine)
    message = track(number="DUMMY-RELOGIN-1")
    await rig.deliver(message)
    assert rig.challenges[0]["kind"] == "relogin"
    await rig.deliver(resume_of(message, rig.challenges[0]["session_ref"]))
    assert rig.results[0]["outcome"] == "SUCCESS"


def test_the_shared_relogin_fixture_is_still_present() -> None:
    assert Path(FIXTURES / "valid" / "job.intervention_required.relogin.json").is_file()
