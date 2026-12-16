"""A general task whose site wants a sign-in goes on with the login its organization stored (DAF
Phase 18), asks the person when there is none or it does not do, and never tries a refused one twice."""

from __future__ import annotations

from typing import Any, ClassVar

import httpx
import pytest

from courier_adapter_sdk import JobContext
from courier_adapter_sdk.credentials import (
    CredentialDenied,
    CredentialServiceUnavailable,
    HttpCredentialResolver,
    Secret,
)
from courier_adapter_sdk.interventions import Field, login_required, otp_required
from courier_adapter_sdk.sessions import MemorySessionStore
from courier_adapter_sdk.tasks import TaskAdapter, TaskRequest

from .conftest import FakePublisher
from .test_task_adapter import Person, run_message, work

REF = "0193a1b2-cccc-7000-8000-000000000003"
PASSWORD = "PW-seeded-worker-51d0"
USER = Field("username", "User name", secret=False)
WORD = Field("password", "Password")


class Site(TaskAdapter):
    """Asks for a user name and a password; takes only ``right``."""

    key: ClassVar[str] = "demo_desk"
    version: ClassVar[str] = "1.0.0"
    right = PASSWORD
    fields: tuple[Field, ...] = (USER, WORD)
    then_code = False

    def __init__(self) -> None:
        self.answers: list[Any] = []
        self.sessions: list[Any] = []

    async def run(self, request: TaskRequest, ctx: JobContext) -> Any:
        raise login_required("Sign in.", self.fields, {"page": 1, "pair": (1, 2)})

    async def run_resumed(
        self, request: TaskRequest, ctx: JobContext, session: dict[str, Any], response: Any
    ) -> Any:
        self.answers.append(response)
        self.sessions.append(session)
        if isinstance(response, dict) and response.get("password") != self.right:
            raise login_required("That was not right. Sign in.", self.fields, {"page": 2})
        if self.then_code and isinstance(response, dict):
            raise otp_required("The code it sent.", {"page": 3})
        return {"greeting": f"Hello {PASSWORD}"}


class Engine(Person):
    def __init__(self, login: dict[str, str] | None, answer: Any = "") -> None:
        super().__init__(answer)
        self.login = login
        self.fetched = 0
        self.refused: list[tuple[str, int]] = []

    async def resolve(self, credential_ref: str, job_id: str, attempt: int) -> Secret:
        self.fetched += 1
        if self.login is None:
            raise CredentialDenied("the Engine refused the credential")
        return Secret(self.login, REF)

    async def login_refused(self, job_id: str, attempt: int) -> None:
        self.refused.append((job_id, attempt))


def message(*, login: bool = True, once: bool = False) -> dict[str, Any]:
    job = run_message("summary", {}, once=once)
    job["payload"]["credential_ref"] = REF if login else None
    return job


def asked(publisher: FakePublisher) -> list[Any]:
    return publisher.of("job.intervention_required")


@pytest.mark.parametrize("once", [False, True])
async def test_the_stored_login_answers_the_sign_in(once: bool, capfd: pytest.CaptureFixture[str]) -> None:
    site, engine = Site(), Engine({"username": "shop", "password": PASSWORD, "other": "x"})
    publisher, delivery = await work(message(once=once), adapter=site, person=engine)
    (result,) = publisher.results
    assert result["payload"]["outcome"] == "SUCCESS", result
    # Only what was asked for, as a person's answer would come.
    assert site.answers == [{"username": "shop", "password": PASSWORD}]
    assert site.sessions == [{"page": 1, "pair": [1, 2]}]
    assert asked(publisher) == []
    assert engine.refused == []
    assert delivery.acked
    # The seeded value is in no message and no log line, though the site showed it.
    assert PASSWORD not in str(publisher.sent)
    printed = capfd.readouterr()
    assert PASSWORD not in printed.out + printed.err


async def test_a_refused_login_is_given_once_and_the_person_is_asked() -> None:
    site, engine = Site(), Engine({"username": "shop", "password": "old"})
    store = MemorySessionStore()
    publisher, _ = await work(message(), adapter=site, person=engine, store=store)
    assert len(site.answers) == 1
    assert len(engine.refused) == 1
    (question,) = asked(publisher)
    assert question["payload"]["prompt"] == "That was not right. Sign in."
    # The session is not tied to the refused login: the person's result is not withheld later.
    saved = await store.load(question["payload"]["session_ref"])
    assert saved == {"page": 2}


@pytest.mark.parametrize(
    "login",
    [None, {"email": "a@b.c", "password": PASSWORD}, {"username": "x" * 300, "password": PASSWORD}],
    ids=["gone", "another-name", "too-long"],
)
async def test_a_login_that_does_not_fit_is_not_used(login: dict[str, str] | None) -> None:
    site, engine = Site(), Engine(login)
    publisher, _ = await work(message(), adapter=site, person=engine)
    assert site.answers == []
    assert engine.refused == []
    assert len(asked(publisher)) == 1


async def test_without_a_stored_login_everything_is_as_before() -> None:
    site, engine = Site(), Engine({"username": "shop", "password": PASSWORD})
    publisher, _ = await work(message(login=False), adapter=site, person=engine)
    assert (engine.fetched, len(asked(publisher))) == (0, 1)


async def test_a_sign_in_on_two_pages_is_answered_page_by_page() -> None:
    class TwoPages(Site):
        fields = (USER,)

        async def run_resumed(self, request: Any, ctx: Any, session: Any, response: Any) -> Any:
            self.answers.append(response)
            if "password" not in response:
                raise login_required("The password.", (WORD,), {"page": 2})
            return {"ok": True}

    site, engine = TwoPages(), Engine({"username": "shop", "password": PASSWORD})
    publisher, _ = await work(message(), adapter=site, person=engine)
    assert publisher.results[0]["payload"]["outcome"] == "SUCCESS"
    assert site.answers == [{"username": "shop"}, {"password": PASSWORD}]


async def test_an_adapter_that_fetched_the_login_itself_is_not_given_it_again() -> None:
    class Fetches(Site):
        async def run(self, request: TaskRequest, ctx: JobContext) -> Any:
            await ctx.credentials()
            return await super().run(request, ctx)

    site, engine = Fetches(), Engine({"username": "shop", "password": PASSWORD})
    publisher, _ = await work(message(), adapter=site, person=engine)
    assert (site.answers, len(asked(publisher))) == ([], 1)


def goes_on(first: dict[str, Any], question: Any) -> dict[str, Any]:
    """The message that continues the run after the person's answer."""
    resume = message()
    resume["type"] = "job.resume"
    resume["payload"].update(
        job_id=first["payload"]["job_id"],
        intervention_id=REF,
        session_ref=question["payload"]["session_ref"],
    )
    return resume


async def test_a_code_after_the_stored_login_is_asked_and_the_login_stays_hidden() -> None:
    site, engine = Site(), Engine({"username": "shop", "password": PASSWORD}, answer="1234")
    site.then_code = True
    store = MemorySessionStore()
    first = message()
    publisher, _ = await work(first, adapter=site, person=engine, store=store)
    (question,) = asked(publisher)
    assert question["payload"]["kind"] == "otp"
    publisher, _ = await work(goes_on(first, question), adapter=site, person=engine, store=store)
    (result,) = publisher.results
    assert result["payload"]["outcome"] == "SUCCESS", result
    assert "Hello" in str(result["payload"]["result"])
    assert PASSWORD not in str(publisher.sent)
    # What the worker keeps for itself is not shown to the adapter.
    assert site.sessions[-1] == {"page": 3}


class CodeFirst(Site):
    """Asks a code after every sign-in, and says only then that the password was wrong."""

    async def run_resumed(self, request: Any, ctx: Any, session: Any, response: Any) -> Any:
        self.answers.append(response)
        if isinstance(response, dict):
            raise otp_required("The code it sent.", {"page": 3})
        raise login_required(f"Wrong password for {PASSWORD}. Sign in.", self.fields, {"page": 1})


async def test_a_login_refused_only_after_a_code_is_still_reported() -> None:
    site, engine = CodeFirst(), Engine({"username": "shop", "password": PASSWORD}, answer="1234")
    store = MemorySessionStore()
    first = message()
    publisher, _ = await work(first, adapter=site, person=engine, store=store)
    publisher, _ = await work(goes_on(first, asked(publisher)[0]), adapter=site, person=engine, store=store)
    (question,) = asked(publisher)
    assert question["payload"]["kind"] == "login"
    assert PASSWORD not in str(publisher.sent)
    assert len(engine.refused) == 1
    assert site.answers == [{"username": "shop", "password": PASSWORD}, "1234"]
    assert await store.load(question["payload"]["session_ref"]) == {"page": 1}


async def test_a_run_a_person_signed_in_to_stays_theirs() -> None:
    """Their login, a code, then the sign-in again: the stored login could be another account."""
    site, engine = CodeFirst(), Engine(None, answer={"username": "me", "password": "mine"})
    store = MemorySessionStore()
    first = message()
    publisher, _ = await work(first, adapter=site, person=engine, store=store)
    publisher, _ = await work(goes_on(first, asked(publisher)[0]), adapter=site, person=engine, store=store)
    # Meanwhile an admin stored one that would fit.
    engine.login, engine.answer = {"username": "shop", "password": PASSWORD}, "1234"
    publisher, _ = await work(goes_on(first, asked(publisher)[0]), adapter=site, person=engine, store=store)
    assert len(asked(publisher)) == 1
    assert site.answers == [{"username": "me", "password": "mine"}, "1234"]
    assert engine.refused == []


async def test_a_login_the_adapter_used_itself_is_not_given_after_a_code() -> None:
    class Own(CodeFirst):
        async def run(self, request: TaskRequest, ctx: JobContext) -> Any:
            await ctx.credentials()
            raise otp_required("The code it sent.", {"page": 3})

    site, engine = Own(), Engine({"username": "shop", "password": PASSWORD}, answer="1234")
    store = MemorySessionStore()
    first = message()
    publisher, _ = await work(first, adapter=site, person=engine, store=store)
    publisher, _ = await work(goes_on(first, asked(publisher)[0]), adapter=site, person=engine, store=store)
    assert (site.answers, len(asked(publisher))) == (["1234"], 1)


async def test_looking_for_a_saved_sign_in_first_does_not_count_as_signing_in() -> None:
    class Looks(Site):
        async def run(self, request: TaskRequest, ctx: JobContext) -> Any:
            assert await ctx.saved_login.load() is None
            return await super().run(request, ctx)

    site, engine = Looks(), Engine({"username": "shop", "password": PASSWORD})
    publisher, _ = await work(message(), adapter=site, person=engine)
    assert publisher.results[0]["payload"]["outcome"] == "SUCCESS"


async def test_an_engine_being_restarted_is_asked_again(monkeypatch: pytest.MonkeyPatch) -> None:
    class Restarts(Engine):
        async def resolve(self, credential_ref: str, job_id: str, attempt: int) -> Secret:
            if self.fetched == 0:
                self.fetched = 1
                raise CredentialServiceUnavailable("the Engine is away")
            return await super().resolve(credential_ref, job_id, attempt)

    site, engine = Site(), Restarts({"username": "shop", "password": PASSWORD})
    publisher, _ = await work(message(), adapter=site, person=engine)
    assert publisher.results[0]["payload"]["outcome"] == "SUCCESS"


async def test_a_session_that_cannot_be_saved_fails_the_same_with_a_stored_login() -> None:
    class Odd(Site):
        async def run(self, request: TaskRequest, ctx: JobContext) -> Any:
            raise login_required("Sign in.", self.fields, {"page": object()})

    for login in (True, False):
        engine = Engine({"username": "shop", "password": PASSWORD})
        publisher, _ = await work(message(login=login), adapter=Odd(), person=engine)
        error = publisher.results[0]["payload"]["error"]
        assert error["retryable"] is False
        assert "cannot be saved" in error["message"]


async def test_the_refusal_is_reported_by_the_jobs_numbers_only() -> None:
    sent: list[httpx.Request] = []

    def answer(request: httpx.Request) -> httpx.Response:
        sent.append(request)
        return httpx.Response(200, json={"marked": True})

    resolver = HttpCredentialResolver("http://engine", "t", transport=httpx.MockTransport(answer))
    await resolver.login_refused("job", 2)
    assert sent[0].url.path == "/internal/v1/credentials/refused"
    assert sent[0].content == b'{"job_id":"job","attempt":2}'
    await resolver.aclose()
