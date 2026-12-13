"""2026-12-09, the owner: "in first time what if the provider needs a otp, captcha or email
password login. It should also be handled like it agent should ask for otp, captcha or email
password if needed to create adapter just like a tracking id given now."

The AI service's side of a FIRST build of a courier behind a login, a one-time code and a
picture check, end to end: the real demo site's portal (``workers/demo_site/portal.py``)
on this machine, the real repair service (clone, code rules, sandboxed checks, the trial run
in the sandbox against the portal, the push), a scripted model in place of the AI, and an
Engine that stands for the requester answering through the CLI (``courier login-for``,
``courier answer``). The Engine's own side is ``engine/tests/first_build_asks_the_requester.rs``.

What it proves: the build pauses for the requester's login when none is stored; with it, the
agent signs in through placeholders, asks the requester for the code the portal texted them
(and, on the CAPTCHA courier, for the picture's digits), the adapter it writes hands the code
to a person in the trial too, the trial passes and the first result reaches the requester;
and the password, the codes and the digits appear nowhere: not in what the model was sent,
not in Git, not in the service's output.
"""

# ruff: noqa: E501  (adapters and pages written as the agent writes them, in strings)

from __future__ import annotations

import json
import re
import sys
import threading
from collections.abc import Callable, Iterator
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

import httpx
import pytest

from ai_repair.config import Settings
from ai_repair.engine import EngineClient, Task, TrialNumber
from ai_repair.guard import ADAPTERS, TESTS
from ai_repair.recording import DRIVER_ACTIONS
from ai_repair.sandbox import Bubblewrap
from ai_repair.service import Repairer, TaskFailed

from .conftest import ROOT, PullRequests, git

sys.path.insert(0, str(ROOT / "workers"))
from demo_site import portal  # type: ignore[import-not-found]
from demo_site.server import make_server  # type: ignore[import-not-found]

EMAIL = "ops@demo-portal.example"
PASSWORD = "Kx7q-P2vL-9wT4-zR8m"
INBOX_KEY = "inbox-key-of-the-requesters-phone"
NUMBER = "PORTAL-OK-1"
PICTURE_NUMBER = "PORTAL-CAPTCHA-1"


def act(name: str, /, **arguments: object) -> str:
    if name in DRIVER_ACTIONS:
        # A recorded run (DAF Phase 6): every browser action says why.
        arguments = {"why": "a scripted step of this test", **arguments}
    return json.dumps({"action": name, **arguments})


@pytest.fixture
def site(monkeypatch: pytest.MonkeyPatch) -> Iterator[str]:
    """The demo site, with the portal's account and the requester's pretend phone."""
    monkeypatch.setenv("DEMO_SITE_PORTAL_EMAIL", EMAIL)
    monkeypatch.setenv("DEMO_SITE_PORTAL_PASSWORD", PASSWORD)
    monkeypatch.setenv("DEMO_SITE_PORTAL_INBOX_KEY", INBOX_KEY)
    # As a real courier: only its own shipments exist. The demo portal answers every
    # PORTAL-OK-<n>, so the made-up number of the trial's negative control (run for every new
    # courier since 2026-12-09) would get data, as from a site that answers anything.
    tracking = portal._tracking
    known = {NUMBER, PICTURE_NUMBER}
    monkeypatch.setattr(
        portal,
        "_tracking",
        lambda number, session: tracking(number if number in known else "unknown", session),
    )
    server = make_server("127.0.0.1", 0)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    yield f"http://127.0.0.1:{server.server_address[1]}"
    server.shutdown()
    server.server_close()


class Requester:
    """The Engine, as far as a build's questions go, with the requester answering them the way
    `courier answer` does: the code from their phone (the portal's inbox), the digits from the
    picture. Every answer given is remembered, to look for it everywhere afterwards."""

    def __init__(self, site: str) -> None:
        self.site = site
        self.questions: dict[str, dict[str, Any]] = {}
        self.answers: list[str] = []
        self.first_results: list[dict[str, Any]] = []

    def __call__(self, request: httpx.Request) -> httpx.Response:
        path = request.url.path
        if path.endswith("/questions"):
            question = json.loads(request.content)
            ident = f"01a25a00-0000-7000-8000-{len(self.questions):012d}"
            self.questions[ident] = question
            expires = (datetime.now(UTC) + timedelta(minutes=15)).isoformat()
            return httpx.Response(201, json={"id": ident, "expires_at": expires})
        if found := re.search(r"/questions/([0-9a-f-]{36})/answer$", path):
            question = self.questions[found.group(1)]
            if question["kind"] == "otp":
                page = httpx.get(f"{self.site}/portal/inbox", params={"key": INBOX_KEY}).text
                answer = re.findall(r'<strong class="otp">(\d{6})</strong>', page)[0]
            else:
                answer = portal.latest_captcha() or ""
            self.answers.append(answer)
            return httpx.Response(200, json={"status": "answered", "response": answer})
        if path.endswith("/first-result"):
            self.first_results.append(json.loads(request.content))
            return httpx.Response(204)
        return httpx.Response(204)


class Agent:
    """The model: the next prepared reply, or one made from what the last step showed."""

    name = "test/scripted"

    def __init__(self, replies: list[str | Callable[[str], str]]) -> None:
        self.replies = replies
        self.asked: list[list[dict[str, str]]] = []

    def complete(self, system: str, messages: list[dict[str, str]]) -> str:
        self.asked.append([dict(m) for m in messages])
        reply = self.replies[min(len(self.asked) - 1, len(self.replies) - 1)]
        return reply(messages[-1]["content"]) if callable(reply) else reply


def task(site: str, code: str, number: str, *, ident: str = "build-1") -> Task:
    request = {
        "code": code, "name": "Demo Portal", "method": None, "hosts": ["127.0.0.1"],
        "tracking_url": f"{site}/portal/track", "needs_credential": False, "site_trusted": True,
        "notes": "A courier portal on this machine: its tracking page is behind its account's sign-in.",
    }  # fmt: skip
    return Task(ident, "new_provider", code, None, 1, request, trial_numbers=[TrialNumber(number, "requester", 0)],
                claim_token="claim-1")  # fmt: skip


def repairer(settings: Settings, model: Agent, sandbox: Bubblewrap, requester: Requester) -> Repairer:
    engine = EngineClient("http://engine.test", "r" * 40, transport=httpx.MockTransport(requester))
    trying = settings.model_copy(update={"ai_repair_trial": True, "ai_repair_agent_max_steps": 30})
    return Repairer(trying, model, sandbox, engine=engine)


# ----------------------------------------------------------------------------- what the agent writes

ADAPTER = '''\
"""Demo Portal: its tracking page, behind an e-mail and password sign-in and a one-time code.

The login comes from ctx.credentials(): "username" (the e-mail) and "password". After the
password the portal texts a code to the account's phone: a person answers it (otp_required).
The client keeps the portal's cookies by itself within a lookup; what resume needs (the code
form's hidden token) is carried in the challenge's session, never a cookie value.
"""

from __future__ import annotations

import os
import re
from typing import Any, ClassVar, Literal

import httpx

from courier_adapter_sdk import (
    Adapter,
    AuthInvalid,
    JobContext,
    RawResponse,
    SavedSessionLost,
    SchemaDrift,
    TrackingResult,
    TrackRequest,
    otp_required,
)
from courier_adapter_sdk.http import check_status

from .parser import parse_page

DEFAULT_BASE_URL = "SITE"
ASK = "Demo Portal sent a 6-digit code to the phone of the account. Enter that code."
_PENDING = re.compile(r'name="pending" value="([0-9a-f]{32})"')


class DemoPortalAdapter(Adapter):
    key: ClassVar[str] = "demoportal"
    version: ClassVar[str] = "0.1.0"
    number_examples: ClassVar[tuple[str, ...]] = ("PORTAL-BOOKED-4",)
    date_order: ClassVar[Literal["DMY", "MDY", "YMD"]] = "DMY"
    timezone: ClassVar[str] = "Asia/Kolkata"

    def __init__(self, base_url: str | None = None, transport: httpx.AsyncBaseTransport | None = None) -> None:
        self.base_url = (base_url or os.environ.get("DEMOPORTAL_BASE_URL") or DEFAULT_BASE_URL).rstrip("/")
        self._transport = transport

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        secret = await ctx.credentials()
        client = ctx.http(transport=self._transport)
        signed = await client.post(
            f"{self.base_url}/portal/login", data={"email": secret["username"], "password": secret["password"]}
        )
        if signed.status_code == 200:
            raise AuthInvalid("the portal refused the stored login")
        if signed.status_code != 303:
            check_status(signed)
            raise SchemaDrift(f"the sign-in answered HTTP {signed.status_code}")
        form = await client.get(f"{self.base_url}/portal/otp")
        pending = _PENDING.search(form.text)
        if form.status_code != 200 or pending is None:
            raise SchemaDrift("the sign-in led to no code form")
        raise otp_required(ASK, {"pending": pending.group(1)}, digits=6, expires_in_s=600)

    async def resume(
        self, request: TrackRequest, ctx: JobContext, session: dict[str, Any], response: str | dict[str, str]
    ) -> TrackingResult:
        pending = session.get("pending")
        if not isinstance(response, str) or not isinstance(pending, str):
            raise SavedSessionLost("the code form was not kept")
        client = ctx.http(transport=self._transport)
        answer = await client.post(f"{self.base_url}/portal/otp", data={"pending": pending, "code": response})
        if answer.status_code == 400:
            raise SavedSessionLost("the portal's code form has expired")
        if answer.status_code == 200:
            raise otp_required("The previous answer was not accepted. " + ASK, session, digits=6)
        if answer.status_code != 303:
            check_status(answer)
            raise SchemaDrift(f"the code form answered HTTP {answer.status_code}")
        page = await client.get(f"{self.base_url}/portal/track", params={"number": request.tracking_number})
        check_status(page)
        if page.status_code != 200:
            raise SchemaDrift(f"the tracking page answered HTTP {page.status_code}")
        ctx.keep_evidence(page)
        events = parse_page(page.text, self)
        return TrackingResult(RawResponse(content_type="text/html", body=page.text), events)
'''

PARSER = '''\
"""Reads a Demo Portal tracking page: a table of scans, newest first. No network here."""

from __future__ import annotations

from typing import Any

from bs4 import BeautifulSoup, Tag

from courier_adapter_sdk import Location, SchemaDrift, ShipmentNotFound, TrackingEvent
from courier_adapter_sdk.dates import event

from ..india import status_code


def parse_page(html: str, adapter: Any) -> list[TrackingEvent]:
    soup = BeautifulSoup(html, "html.parser")
    if soup.select_one("p.no-record") is not None:
        raise ShipmentNotFound()
    table = soup.select_one("table.scans")
    if not isinstance(table, Tag):
        raise SchemaDrift("the page has no table of scans")
    events: list[TrackingEvent] = []
    for row in table.select("tr"):
        at, what, where = (row.select_one(f"td.{name}") for name in ("at", "what", "where"))
        if not (isinstance(at, Tag) and isinstance(what, Tag) and isinstance(where, Tag)):
            raise SchemaDrift("a scan lacks a cell")
        status, place = what.get_text(" ", strip=True), where.get_text(" ", strip=True)
        location = Location(city=place, raw=place) if place else None
        when = at.get_text(" ", strip=True)
        events.append(event(status_code(status), when, adapter=adapter, raw_description=status, location=location))
    if not events:
        raise SchemaDrift("the table of scans is empty")
    return list(reversed(events))
'''

INIT = '''\
"""Demo Portal: tracking behind a sign-in and a one-time code (reading of the page is PROVISIONAL)."""

from .adapter import DemoPortalAdapter

__all__ = ["DemoPortalAdapter"]
'''

MAIN = '''\
"""Run the Demo Portal adapter worker: ``uv run python -m adapters.demoportal``."""

from courier_adapter_sdk import run

from . import DemoPortalAdapter

if __name__ == "__main__":
    run(DemoPortalAdapter())
'''

TEST = '''\
"""Demo Portal adapter: an invented page, the not-found page, the sign-in and its code."""

from __future__ import annotations

from pathlib import Path

import httpx
import pytest

from adapters.demoportal import DemoPortalAdapter
from adapters.demoportal.parser import parse_page
from courier_adapter_sdk import AuthInvalid, NeedsHuman, ShipmentNotFound, TrackRequest

from .adapter_support import job_ctx, run_track

PAGE = (Path(__file__).parent / "fixtures" / "demoportal" / "delivered.html").read_text()
LOGIN = {"username": "someone@example.com", "password": "made-up-password"}
FORM = '<form><input type="hidden" name="pending" value="' + "a" * 32 + '"></form>'


def test_the_invented_page_gives_its_five_scans_oldest_first() -> None:
    events = parse_page(PAGE, DemoPortalAdapter())
    assert [e.raw_status for e in events] == ["booked", "picked-up", "in-transit", "out-for-delivery", "delivered"]
    assert events[0].location is not None


def test_the_not_found_page_means_not_found() -> None:
    with pytest.raises(ShipmentNotFound):
        parse_page("<p class='no-record'>No consignment.</p>", DemoPortalAdapter())


async def test_after_the_password_a_person_is_asked_for_the_code() -> None:
    def site(request: httpx.Request) -> httpx.Response:
        if request.url.path == "/portal/login":
            return httpx.Response(303, headers={"location": "/portal/otp"})
        return httpx.Response(200, text=FORM)

    with pytest.raises(NeedsHuman) as asked:
        await run_track(DemoPortalAdapter(transport=httpx.MockTransport(site)), "TRACKING0001", LOGIN)
    assert asked.value.challenge.kind == "otp"
    assert asked.value.challenge.session == {"pending": "a" * 32}


async def test_a_refused_password_is_auth_invalid() -> None:
    page = "<p class='login-error'>Invalid email or password.</p>"
    adapter = DemoPortalAdapter(transport=httpx.MockTransport(lambda r: httpx.Response(200, text=page)))
    with pytest.raises(AuthInvalid):
        await run_track(adapter, "TRACKING0001", LOGIN)


async def test_the_code_opens_the_session_and_the_page_is_read() -> None:
    def site(request: httpx.Request) -> httpx.Response:
        if request.url.path == "/portal/otp":
            return httpx.Response(303, headers={"location": "/portal/track"})
        return httpx.Response(200, text=PAGE)

    ctx = job_ctx(LOGIN)
    try:
        result = await DemoPortalAdapter(transport=httpx.MockTransport(site)).resume(
            TrackRequest("demoportal", "TRACKING0001"), ctx, {"pending": "a" * 32}, "000000"
        )
    finally:
        await ctx._close(1.0)
    assert len(result.events) == 5
'''

#: The invented copy of the kept page: its structure, other dates and places.
INVENTED = """\
<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Consignment TRACKING0001 | Demo Portal Couriers</title></head>
<body>
<header class="bar"><b>Demo Portal Couriers</b> <span class="account">Signed in</span></header>
<main class="content">
<section class="consignment" data-number="TRACKING0001">
  <h2>Consignment TRACKING0001</h2>
  <p>Times are India Standard Time, newest first.</p>
  <table class="scans">
    <tr><td class="at">14/03/2026 18:20</td><td class="what">Delivered</td><td class="where">Erode</td></tr>
    <tr><td class="at">14/03/2026 07:20</td><td class="what">Out for delivery</td><td class="where">Erode</td></tr>
    <tr><td class="at">13/03/2026 20:20</td><td class="what">In transit</td><td class="where">Madurai</td></tr>
    <tr><td class="at">13/03/2026 09:20</td><td class="what">Picked up</td><td class="where">Salem</td></tr>
    <tr><td class="at">12/03/2026 22:20</td><td class="what">Booked</td><td class="where">Salem</td></tr>
  </table>
</section>
</main>
<footer class="foot">Account holders only. For testing.</footer>
</body>
</html>
"""


def written(site: str) -> list[str]:
    base = f"{ADAPTERS}/demoportal"
    files = {
        f"{base}/__init__.py": INIT,
        f"{base}/__main__.py": MAIN,
        f"{base}/parser.py": PARSER,
        f"{base}/adapter.py": ADAPTER.replace('"SITE"', json.dumps(site)),
        f"{TESTS}/test_demoportal_adapter.py": TEST,
    }
    return [act("write_file", path=path, content=content) for path, content in files.items()]


def everything_said(model: Agent, remote: Path, branch: str | None, output: str) -> str:
    """What left the service: the model's prompts, the pushed work, the service's output."""
    text = json.dumps(model.asked) + output
    if branch is not None:
        # What the service pushed: its commit's message and changes, without their hashes (an
        # index line's hex digits); the repository it started from holds numbers of its own.
        patch = git(remote, "log", "-p", "--format=%B", f"main..{branch}")
        text += "\n".join(line for line in patch.splitlines() if not line.startswith("index "))
    return text


# ----------------------------------------------------------------------------- the tests


def test_without_a_stored_login_the_first_build_waits_for_the_requesters_login(
    site: str, settings: Settings, sandbox: Bubblewrap
) -> None:
    requester = Requester(site)
    model = Agent([
        act("http", method="GET", url=f"{site}/portal/track?number={NUMBER}", follow=True,
            note="the tracking page sends to /portal/login: an e-mail and a password"),
        act("needs_login", kinds=["username", "password"], why="the portal shows tracking only after its sign-in"),
    ])  # fmt: skip
    with pytest.raises(TaskFailed) as failed:
        repairer(settings, model, sandbox, requester).process(task(site, "demoportal", NUMBER))
    assert failed.value.needs_login == ["password", "username"]
    assert "Email" in model.asked[1][-1]["content"], "the agent saw the sign-in form"
    assert requester.questions == {}, "nobody is asked before a login exists"


def test_with_the_requesters_login_the_build_asks_them_for_the_code_and_passes_its_trial(
    site: str,
    settings: Settings,
    sandbox: Bubblewrap,
    remote: Path,
    pull_requests: PullRequests,
    capfd: pytest.CaptureFixture[str],
) -> None:
    requester = Requester(site)
    model = Agent([
        act("http", method="POST", url=f"{site}/portal/login", follow=True,
            form={"email": "{{login.username}}", "password": "{{login.password}}"},
            note="POST /portal/login email+password, then a 6-digit code at /portal/otp"),
        act("ask_person", kind="otp", prompt="Demo Portal sent a 6-digit code to the phone of your account. Enter it."),
        act("http", method="POST", url=f"{site}/portal/otp", follow=True,
            form={"code": "{{answer.code}}", "next": f"/portal/track?number={NUMBER}"}),
        act("save_page", name="result_page", source="http", tracking_number=NUMBER),
        act("write_fixture", name="delivered", ext="html", content=INVENTED, imitates="result_page"),
        *written(site),
        act("finish", summary="signs in, hands the texted code to a person, reads the table of scans",
            method="scrape", credential="required", credential_kinds=["username", "password"]),
    ])  # fmt: skip
    login = {"username": EMAIL, "password": PASSWORD}
    done = repairer(settings, model, sandbox, requester).process(
        task(site, "demoportal", NUMBER), login=login
    )

    assert done.pushed, done
    # The requester was asked for the code twice: while the agent looked at the portal, and by
    # the adapter itself in the trial (a new sign-in texts a new code).
    kinds = [question["kind"] for question in requester.questions.values()]
    assert kinds == ["otp", "otp"], requester.questions
    asked = next(iter(requester.questions.values()))
    assert asked["prompt"].startswith("Demo Portal sent a 6-digit code")
    # The agent wrote the placeholder, never the code.
    told = model.asked[2][-1]["content"]
    assert "{{answer.code}}" in told
    # The trial read the requester's number: the first result reached them.
    assert requester.first_results, "the first result was sent"
    first = requester.first_results[-1]
    assert first["tracking_number"] == NUMBER
    assert [e["raw_status"] for e in first["events"]][-1] == "delivered"
    branch = str(pull_requests.opened[0]["head"])
    message = git(remote, "log", "-1", "--format=%B", branch)
    assert "Tried live before publishing" in message
    # Nowhere: the password, the codes the requester gave.
    secrets = [PASSWORD, *requester.answers]
    assert len(requester.answers) == 2
    said = everything_said(model, remote, branch, "".join(capfd.readouterr()))
    for secret in secrets:
        assert not re.search(rf"(?<![\w-]){re.escape(secret)}(?![\w-])", said), (
            "an answer or the password left"
        )
    assert not any(settings.ai_repair_work_dir.iterdir()), "the clone and the kept pages are gone"


CAPTCHA_ADAPTER = '''\
"""Demo Portal (picture check): its public tracking page asks for the digits of a picture first.

Nobody can read the picture but a person: the adapter hands it over (captcha_required) and
goes on in resume with their answer.
"""

from __future__ import annotations

import os
import re
from typing import Any, ClassVar, Literal

import httpx

from courier_adapter_sdk import (
    Adapter,
    JobContext,
    RawResponse,
    SavedSessionLost,
    SchemaDrift,
    TrackingResult,
    TrackRequest,
    captcha_required,
)
from courier_adapter_sdk.http import check_status

from .parser import parse_page

DEFAULT_BASE_URL = "SITE"
_TOKEN = re.compile(r'name="token" value="([0-9a-f]{32})"')


class DemoPortalPicAdapter(Adapter):
    key: ClassVar[str] = "demoportalpic"
    version: ClassVar[str] = "0.1.0"
    number_examples: ClassVar[tuple[str, ...]] = ("PORTAL-BOOKED-4",)
    date_order: ClassVar[Literal["DMY", "MDY", "YMD"]] = "DMY"
    timezone: ClassVar[str] = "Asia/Kolkata"

    def __init__(self, base_url: str | None = None, transport: httpx.AsyncBaseTransport | None = None) -> None:
        self.base_url = (base_url or os.environ.get("DEMOPORTALPIC_BASE_URL") or DEFAULT_BASE_URL).rstrip("/")
        self._transport = transport

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        client = ctx.http(transport=self._transport)
        page = await client.get(f"{self.base_url}/portal/track", params={"number": request.tracking_number})
        return await self._answer(page, ctx, retry=False)

    async def resume(
        self, request: TrackRequest, ctx: JobContext, session: dict[str, Any], response: str | dict[str, str]
    ) -> TrackingResult:
        token = session.get("token")
        if not isinstance(response, str) or not isinstance(token, str):
            raise SavedSessionLost("the picture check was not kept")
        client = ctx.http(transport=self._transport)
        page = await client.post(f"{self.base_url}/portal/verify", data={"token": token, "answer": response})
        if page.status_code == 400:
            raise SavedSessionLost("the picture check has expired")
        return await self._answer(page, ctx, retry=True)

    async def _answer(self, page: httpx.Response, ctx: JobContext, *, retry: bool) -> TrackingResult:
        check_status(page)
        if page.status_code != 200:
            raise SchemaDrift(f"the tracking page answered HTTP {page.status_code}")
        token = _TOKEN.search(page.text)
        if token is not None:
            client = ctx.http(transport=self._transport)
            picture = await client.get(f"{self.base_url}/portal/captcha/{token.group(1)}.png")
            check_status(picture)
            again = "The previous answer was not accepted. " if retry else ""
            raise captcha_required(
                again + "Type the 5 digits shown in the picture.",
                {"token": token.group(1)},
                image=picture.content,
                content_type="image/png",
                min_length=5,
                max_length=5,
                charset="digits",
                expires_in_s=600,
            )
        ctx.keep_evidence(page)
        events = parse_page(page.text, self)
        return TrackingResult(RawResponse(content_type="text/html", body=page.text), events)
'''

CAPTCHA_TEST = '''\
"""Demo Portal (picture check): an invented page, the not-found page, the picture handed over."""

from __future__ import annotations

from pathlib import Path

import httpx
import pytest

from adapters.demoportalpic import DemoPortalPicAdapter
from adapters.demoportalpic.parser import parse_page
from courier_adapter_sdk import NeedsHuman, ShipmentNotFound

from .adapter_support import run_track

PAGE = (Path(__file__).parent / "fixtures" / "demoportalpic" / "in_transit.html").read_text()
CHECK = '<form><input type="hidden" name="token" value="' + "a" * 32 + '"></form>'


def test_the_invented_page_gives_its_three_scans() -> None:
    events = parse_page(PAGE, DemoPortalPicAdapter())
    assert [e.raw_status for e in events] == ["booked", "picked-up", "in-transit"]


def test_the_not_found_page_means_not_found() -> None:
    with pytest.raises(ShipmentNotFound):
        parse_page("<p class='no-record'>No consignment.</p>", DemoPortalPicAdapter())


async def test_the_picture_check_goes_to_a_person_with_its_picture() -> None:
    def site(request: httpx.Request) -> httpx.Response:
        if request.url.path.endswith(".png"):
            return httpx.Response(200, content=b"\\x89PNG\\r\\n\\x1a\\nfake", headers={"content-type": "image/png"})
        return httpx.Response(200, text=CHECK)

    with pytest.raises(NeedsHuman) as asked:
        await run_track(DemoPortalPicAdapter(transport=httpx.MockTransport(site)), "TRACKING0001")
    assert asked.value.challenge.kind == "captcha"
    assert asked.value.challenge.session == {"token": "a" * 32}
'''

PICTURE_INVENTED = """\
<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Consignment TRACKING0001 | Demo Portal Couriers</title></head>
<body>
<header class="bar"><b>Demo Portal Couriers</b> <a href="/portal/login">Sign in</a></header>
<main class="content">
<section class="consignment" data-number="TRACKING0001">
  <h2>Consignment TRACKING0001</h2>
  <p>Times are India Standard Time, newest first.</p>
  <table class="scans">
    <tr><td class="at">21/05/2026 23:15</td><td class="what">In transit</td><td class="where">Trichy</td></tr>
    <tr><td class="at">21/05/2026 12:15</td><td class="what">Picked up</td><td class="where">Vellore</td></tr>
    <tr><td class="at">21/05/2026 01:15</td><td class="what">Booked</td><td class="where">Vellore</td></tr>
  </table>
</section>
</main>
<footer class="foot">Account holders only. For testing.</footer>
</body>
</html>
"""


def test_a_couriers_picture_check_is_asked_of_the_requester_during_the_build_and_in_the_trial(
    site: str,
    settings: Settings,
    sandbox: Bubblewrap,
    remote: Path,
    pull_requests: PullRequests,
    capfd: pytest.CaptureFixture[str],
) -> None:
    requester = Requester(site)

    def verify(shown: str) -> str:
        # The token is in the page the agent was shown (it is no secret); the answer is not.
        token = re.search(r'name=\\?"token\\?" value=\\?"([0-9a-f]{32})', shown)
        assert token, shown[:2000]
        return act("http", method="POST", url=f"{site}/portal/verify",
                   form={"token": token.group(1), "answer": "{{answer.code}}"})  # fmt: skip

    page_shown: dict[str, str] = {}

    def remember(shown: str) -> str:
        page_shown["page"] = shown
        return act("ask_person", kind="captcha", prompt="Type the 5 digits of the picture check.",
                   selector="img.captcha")  # fmt: skip

    base = f"{ADAPTERS}/demoportalpic"
    files = {
        f"{base}/__init__.py": INIT.replace("DemoPortalAdapter", "DemoPortalPicAdapter"),
        f"{base}/__main__.py": MAIN.replace("DemoPortalAdapter", "DemoPortalPicAdapter").replace(
            "adapters.demoportal", "adapters.demoportalpic"
        ),
        f"{base}/parser.py": PARSER,
        f"{base}/adapter.py": CAPTCHA_ADAPTER.replace('"SITE"', json.dumps(site)),
        f"{TESTS}/test_demoportalpic_adapter.py": CAPTCHA_TEST,
    }
    model = Agent([
        act("http", method="GET", url=f"{site}/portal/track?number={PICTURE_NUMBER}"),
        remember,
        lambda shown: verify(page_shown["page"]),
        act("save_page", name="result_page", source="http", tracking_number=PICTURE_NUMBER),
        act("write_fixture", name="in_transit", ext="html", content=PICTURE_INVENTED, imitates="result_page"),
        *[act("write_file", path=path, content=content) for path, content in files.items()],
        act("finish", summary="hands the picture check to a person, then reads the table of scans",
            method="scrape", credential="none", credential_kinds=[]),
    ])  # fmt: skip
    done = repairer(settings, model, sandbox, requester).process(
        task(site, "demoportalpic", PICTURE_NUMBER, ident="build-2")
    )
    assert done.pushed, done
    kinds = [question["kind"] for question in requester.questions.values()]
    assert kinds == ["captcha", "captcha"], "asked while the agent looked, and in the trial"
    trial_question = list(requester.questions.values())[1]
    assert trial_question.get("image", {}).get("content_type") == "image/png", "the trial shows the picture"
    assert requester.first_results
    assert requester.first_results[-1]["tracking_number"] == PICTURE_NUMBER
    branch = str(pull_requests.opened[0]["head"])
    said = everything_said(model, remote, branch, "".join(capfd.readouterr()))
    for answer in requester.answers:
        assert not re.search(rf"(?<!\d){answer}(?!\d)", said), "the picture's digits left the service"
