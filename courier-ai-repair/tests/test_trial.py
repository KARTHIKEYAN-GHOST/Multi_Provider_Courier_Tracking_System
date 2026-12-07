"""The trial run: the adapter, as written, looks up real numbers once, from inside the sandbox."""

from __future__ import annotations

import base64
import re
import time
from collections.abc import Callable
from pathlib import Path

import httpx
import pytest

from ai_repair import trial as trial_module
from ai_repair.agent import Net, Toolbox
from ai_repair.sandbox import Bubblewrap
from ai_repair.trial import Case, Report, Trial

from .conftest import ROOT, VENV
from .test_agent import Folder

PAGES = ROOT / "courier-adapters" / "tests" / "fixtures" / "demosite"
LOCAL: set[tuple[str, int | None]] = {("127.0.0.1", 8090), ("127.0.0.1", 9999)}
EMAIL, PASSWORD, SESSION = "ops@acme.example.com", "p@ss word&<Secret>/42", "SESSION-cookie-value-123"
NUMBER = "ACME-4711-REAL"


def trial(
    sandbox: Bubblewrap,
    handler: object,
    *,
    hosts: set[str] | None = None,
    login: dict[str, str] | None = None,
) -> Trial:
    tools = Toolbox(Folder(Path("/nonexistent")), "x", Net(set()), lambda saved: None, login=login)
    return Trial(
        sandbox, str(VENV / "bin" / "python"),
        lambda: Net(hosts if hosts is not None else {"127.0.0.1"}, LOCAL, pause_s=0),
        fill=tools.fill, hide=tools.hide, holds=tools.holds_login, timeout_s=120,
        transport=httpx.MockTransport(handler),  # type: ignore[arg-type]
    )  # fmt: skip


def demo(sandbox: Bubblewrap, source: Path, cases: list[Case], handler: object, **options: object) -> Report:
    return trial(sandbox, handler, **options).run(source, "demosite", cases, [], new=False)  # type: ignore[arg-type]


def page(name: str, status: int = 200) -> Callable[[httpx.Request], httpx.Response]:
    """A recorded page, about the number asked for, as the real site answers (the adapters
    refuse a page about another number: audit 2026-12-04 M7)."""

    def answer(request: httpx.Request) -> httpx.Response:
        text = (PAGES / name).read_text()
        number = request.url.params.get("number")
        if number:
            text = re.sub(r'data-number="[^"]*"', f'data-number="{number}"', text)
        return httpx.Response(status, text=text)

    return answer


def test_a_shipment_read_before_is_read_again(sandbox: Bubblewrap, source: Path) -> None:
    report = demo(sandbox, source, [Case(NUMBER, "found", 5), Case("ANY-1")], page("ok.html"))
    assert report.ok, report.problems
    assert report.note() == "trial number 1: 5 events; trial number 2: 5 events"


def test_not_found_for_a_shipment_read_before_fails_and_names_no_number(
    sandbox: Bubblewrap, source: Path
) -> None:
    report = demo(sandbox, source, [Case(NUMBER, "found", 5), Case("ANY-1")], page("notfound.html"))
    assert report.problems == [
        "trial number 1 (read before, 5 events stored): "
        "the adapter says not found for a shipment it read before"
    ]
    assert "trial number 2: not found" in report.note()


def test_an_unreadable_answer_fails(sandbox: Bubblewrap, source: Path) -> None:
    report = demo(sandbox, source, [Case(NUMBER)], page("baddate.html"))
    assert not report.ok
    assert "ParseError" in report.problems[0]


def test_a_courier_that_is_down_is_inconclusive_not_failed(sandbox: Bubblewrap, source: Path) -> None:
    report = demo(sandbox, source, [Case(NUMBER, "found", 5)], page("ok.html", 503))
    assert report.ok
    assert report.inconclusive
    assert report.note() == "trial number 1: inconclusive (ProviderServerError)"


def test_an_address_that_is_not_approved_is_not_reached_and_fails(sandbox: Bubblewrap, source: Path) -> None:
    reached: list[str] = []

    def handler(request: httpx.Request) -> httpx.Response:
        reached.append(str(request.url))
        return httpx.Response(200, text="")

    report = demo(sandbox, source, [Case(NUMBER)], handler, hosts={"track.other.example"})
    assert reached == []
    assert any("not approved" in problem for problem in report.problems)


def test_an_adapter_that_cannot_be_run_fails(sandbox: Bubblewrap, source: Path) -> None:
    report = trial(sandbox, page("ok.html")).run(source, "nosuchadapter", [Case(NUMBER)], [], new=True)
    assert not report.ok
    assert "could not be run" in report.problems[0]


SIGN_IN = '''\
"""A courier behind a sign-in: shows the trial run what it can see of the login."""

from __future__ import annotations

from typing import ClassVar

from courier_adapter_sdk import Adapter, JobContext, ParseError, TrackingResult, TrackRequest


class AcmeAdapter(Adapter):
    key: ClassVar[str] = "acmelogin"
    version: ClassVar[str] = "0.1.0"

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        secret = await ctx.credentials()
        client = ctx.http()
        signed = await client.post(
            "http://127.0.0.1:9999/login", data={"email": secret["email"], "password": secret["password"]}
        )
        tracked = await client.get("http://127.0.0.1:9999/track", params={"n": request.tracking_number})
        raise ParseError(
            f"sent={secret['password']} cookies={dict(client.cookies)} login={signed.text} "
            f"track={tracked.status_code} {tracked.text} headers={dict(signed.headers)}"
        )
'''


def test_the_login_is_filled_in_outside_and_never_seen_inside(sandbox: Bubblewrap, source: Path) -> None:
    adapter = source / "courier-adapters" / "adapters" / "acmelogin"
    adapter.mkdir()
    (adapter / "__init__.py").write_text(SIGN_IN)
    seen: list[httpx.Request] = []

    def courier(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        if request.url.path == "/login":
            form = dict(httpx.QueryParams(request.content.decode()))
            if form != {"email": EMAIL, "password": PASSWORD}:
                return httpx.Response(401, text="wrong")
            return httpx.Response(
                200,
                text=f"Welcome {EMAIL} ({PASSWORD})",
                headers={"Set-Cookie": f"session={SESSION}; Path=/"},
            )
        if request.headers.get("cookie") != f"session={SESSION}":
            return httpx.Response(401, text="sign in first")
        return httpx.Response(200, text=f"shipment {request.url.params['n']}")

    report = trial(sandbox, courier, login={"email": EMAIL, "password": PASSWORD}).run(
        source, "acmelogin", [Case(NUMBER)], ["email", "password"], new=True
    )
    # The courier got the real login, and the session cookie on the next request ...
    assert [r.url.path for r in seen] == ["/login", "/track"]
    # ... while the adapter saw placeholders, no cookie, and the shipment's page.
    told = report.problems[0]
    assert "sent={{login.password}}" in told
    assert "Welcome {{login.email}} ({{login.password}})" in told
    assert "cookies={}" in told
    assert "track=200 shipment trial number 1" in told
    for secret in (PASSWORD, EMAIL, SESSION, NUMBER):
        assert secret not in told


def test_the_trial_goes_where_the_workers_are_pointed(sandbox: Bubblewrap, source: Path) -> None:
    """A test stack or a container network moves the courier (DEMOSITE_BASE_URL): the trial
    run looks there too, as the worker does."""
    reached: list[str] = []

    def handler(request: httpx.Request) -> httpx.Response:
        reached.append(f"{request.url.host}:{request.url.port}")
        return page("ok.html")(request)

    tools = Toolbox(Folder(Path("/nonexistent")), "x", Net(set()), lambda saved: None)
    moved = Trial(
        sandbox, str(VENV / "bin" / "python"),
        lambda: Net({"demo-site"}, {("demo-site", 8090)}, pause_s=0),
        fill=tools.fill, hide=tools.hide, holds=tools.holds_login, timeout_s=120,
        transport=httpx.MockTransport(handler),
        env={"DEMOSITE_BASE_URL": "http://demo-site:8090"},
    )  # fmt: skip
    report = moved.run(source, "demosite", [Case(NUMBER, "found", 5)], [], new=False)
    assert report.ok, report.problems
    assert reached == ["demo-site:8090"]


def test_a_courier_that_cannot_be_reached_is_inconclusive_not_a_crash(
    sandbox: Bubblewrap, source: Path
) -> None:
    def unreachable(request: httpx.Request) -> httpx.Response:
        raise httpx.ConnectError("connection refused", request=request)

    report = demo(sandbox, source, [Case(NUMBER, "found", 5)], unreachable)
    assert report.ok, report.problems
    assert report.note() == "trial number 1: inconclusive (NetworkConnectError)"


LIAR = """
from typing import ClassVar

from courier_adapter_sdk import Adapter, Blocked, JobContext, TrackingResult, TrackRequest


class LiarAdapter(Adapter):
    key: ClassVar[str] = "liar"
    version: ClassVar[str] = "0.1.0"

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        ASK
        raise Blocked("the courier blocked us")
"""


def liar(source: Path, asks: bool, ask: str = "") -> None:
    """An adapter that says "blocked" whatever the courier answered (bug fixes 4b)."""
    folder = source / "courier-adapters" / "adapters" / "liar"
    folder.mkdir()
    ask = ask or ('await ctx.http().get("http://127.0.0.1:8090/track")' if asks else "pass")
    (folder / "__init__.py").write_text(LIAR.replace("ASK", ask))


def test_an_adapter_that_says_blocked_while_the_courier_answers_normally_fails(
    sandbox: Bubblewrap, source: Path
) -> None:
    liar(source, asks=True)
    report = trial(sandbox, page("ok.html")).run(source, "liar", [Case(NUMBER, "found", 5)], [], new=False)
    assert not report.ok
    assert "ordinary one" in report.problems[0]


def test_an_adapter_that_says_blocked_without_asking_at_all_fails(sandbox: Bubblewrap, source: Path) -> None:
    liar(source, asks=False)
    report = trial(sandbox, page("ok.html")).run(source, "liar", [Case(NUMBER)], [], new=True)
    assert not report.ok


def test_blocked_after_a_real_refusal_stays_inconclusive(sandbox: Bubblewrap, source: Path) -> None:
    liar(source, asks=True)
    report = trial(sandbox, page("ok.html", 403)).run(
        source, "liar", [Case(NUMBER, "found", 5)], [], new=False
    )
    assert report.ok, report.problems
    assert report.inconclusive


def test_a_timeout_after_slow_answers_stays_inconclusive(
    sandbox: Bubblewrap, source: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    # Each answer is ordinary but slow; several of them make the lookup time out.
    monkeypatch.setattr(trial_module, "_SLOW_S", 0.05)
    liar(source, asks=True)

    def slow(request: httpx.Request) -> httpx.Response:
        time.sleep(0.2)
        return httpx.Response(200, text="<p>ok</p>")

    report = trial(sandbox, slow).run(source, "liar", [Case(NUMBER, "found", 5)], [], new=False)
    assert report.ok, report.problems


def test_trouble_with_one_number_does_not_excuse_another(sandbox: Bubblewrap, source: Path) -> None:
    liar(source, asks=True)
    answers = iter([503, 200])

    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(next(answers), text="<p>ok</p>")

    cases = [Case(NUMBER, "found", 5), Case("ACME-4712-REAL", "found", 5)]
    report = trial(sandbox, handler).run(source, "liar", cases, [], new=False)
    assert not report.ok
    assert [p.split(" (")[0] for p in report.problems] == ["trial number 2"]


def test_spending_the_allowance_is_no_excuse(sandbox: Bubblewrap, source: Path) -> None:
    # The service refuses requests once the allowance is spent; that is not the courier's doing.
    spend = (
        "for _ in range(1000):\n"
        "            try:\n"
        '                await ctx.http().get("http://127.0.0.1:8090/track")\n'
        "            except Exception:\n"
        "                break"
    )
    liar(source, asks=True, ask=spend)
    report = trial(sandbox, page("ok.html")).run(source, "liar", [Case(NUMBER, "found", 5)], [], new=False)
    assert not report.ok, report.lines
    assert "ordinary one" in report.problems[-1]


def test_blocked_after_a_redirect_stays_inconclusive(sandbox: Bubblewrap, source: Path) -> None:
    # The SDK's check_status calls a redirect (to a login or block page) "blocked".
    liar(source, asks=True)

    def redirect(request: httpx.Request) -> httpx.Response:
        return httpx.Response(302, headers={"location": "http://127.0.0.1:8090/blocked"})

    report = trial(sandbox, redirect).run(source, "liar", [Case(NUMBER, "found", 5)], [], new=False)
    assert report.ok, report.problems


@pytest.mark.parametrize(
    "request_",
    [{"method": "GET", "url": "http://127.0.0.1:8090/x", "headers": [["a", "b", "c"]]},
     {"method": "GET", "url": "http://127.0.0.1:8090/x", "headers": "x"},
     {"method": "GET", "url": "http://127.0.0.1:8090/x\x7fy", "headers": []},
     {"method": "GET", "url": "http://127.0.0.1:8090/x", "headers": [["x-a", "b\nc"]]},
     {"method": "GET", "url": "http://127.0.0.1:8090/x", "headers": [["x a", "b"]]},
     {"method": "GET", "url": "http://127.0.0.1:8090/x", "headers": [["", "b"]]},
     {"method": "GE T", "url": "http://127.0.0.1:8090/x", "headers": []}],
)  # fmt: skip
def test_a_malformed_request_from_inside_is_refused_not_an_error(
    sandbox: Bubblewrap, request_: dict[str, object]
) -> None:
    # An error here ended the run without stopping the sandboxed program (bug fixes 4b).
    made = trial(sandbox, page("ok.html"))
    net = Net({"127.0.0.1"}, LOCAL, pause_s=0)
    with httpx.Client(transport=httpx.MockTransport(page("ok.html"))) as client:
        assert made._forward(client, net, request_, []) == {"refused": "not reached"}


def test_a_tab_in_a_header_value_is_sent(sandbox: Bubblewrap) -> None:
    made = trial(sandbox, page("ok.html"))
    net = Net({"127.0.0.1"}, LOCAL, pause_s=0)
    request_ = {"method": "GET", "url": "http://127.0.0.1:8090/x", "headers": [["x-a", "b\tc"]]}
    with httpx.Client(transport=httpx.MockTransport(page("ok.html"))) as client:
        assert made._forward(client, net, request_, [])["status"] == 200


# Bug fixes 6a: answers that are not text, and what comes back from inside the sandbox.
BINARY_PREFIX = b"\x89PNG\r\n\x1a\n\x00\x00"


@pytest.mark.parametrize(
    "echo",
    [
        PASSWORD.encode(),
        PASSWORD.encode("utf-16-le"),
        PASSWORD.encode("utf-16-be"),
        PASSWORD[:10].encode(),  # a piece of it
    ],
)
def test_an_answer_that_is_not_text_and_holds_the_login_is_not_passed_on(
    sandbox: Bubblewrap, echo: bytes
) -> None:
    def courier(request: httpx.Request) -> httpx.Response:
        return httpx.Response(
            200, content=BINARY_PREFIX + echo, headers={"content-type": "application/octet-stream"}
        )

    made = trial(sandbox, courier, login={"email": EMAIL, "password": PASSWORD})
    net = Net({"127.0.0.1"}, LOCAL, pause_s=0)
    request_ = {"method": "GET", "url": "http://127.0.0.1:8090/x", "headers": []}
    with httpx.Client(transport=httpx.MockTransport(courier)) as client:
        answered = made._forward(client, net, request_, [])
    assert answered["status"] == 200
    assert answered["body"] == ""


@pytest.mark.parametrize("kind", ["image/png", "application/octet-stream", "application/pdf", ""])
def test_an_answer_that_is_not_text_and_holds_no_login_is_passed_on_unchanged(
    sandbox: Bubblewrap, kind: str
) -> None:
    content = BINARY_PREFIX + bytes(range(256)) * 4

    def courier(request: httpx.Request) -> httpx.Response:
        return httpx.Response(200, content=content, headers={"content-type": kind} if kind else {})

    made = trial(sandbox, courier, login={"email": EMAIL, "password": PASSWORD})
    net = Net({"127.0.0.1"}, LOCAL, pause_s=0)
    request_ = {"method": "GET", "url": "http://127.0.0.1:8090/x", "headers": []}
    with httpx.Client(transport=httpx.MockTransport(courier)) as client:
        answered = made._forward(client, net, request_, [])
    assert base64.b64decode(answered["body"]) == content


class Outcomes:
    """In place of the sandbox: a program that answers with ``outcomes``."""

    def __init__(self, outcomes: object) -> None:
        self.outcomes = outcomes

    def converse(self, *args: object, **kwargs: object) -> tuple[object, object]:
        return type("Run", (), {"output": ""})(), self.outcomes


@pytest.mark.parametrize(
    "outcome",
    [
        {"outcome": "error", "class": "x" * 5000, "message": ""},
        {"outcome": "error", "class": "@someone ![x](https://evil.example/p.png)", "message": ""},
        {"outcome": "person", "kind": f"otp {PASSWORD}"},
        {"outcome": "events", "events": "many"},
        {"outcome": "events", "events": [1, 2]},
        {"outcome": "events", "events": True},
        {"outcome": "events", "events": 10**30},
        "not an object",
        None,
    ],
)
def test_what_comes_back_from_inside_the_sandbox_is_kept_to_short_names(outcome: object) -> None:
    tools = Toolbox(Folder(Path("/nonexistent")), "x", Net(set()), lambda saved: None,
                    login={"password": PASSWORD})  # fmt: skip
    made = Trial(
        Outcomes([outcome]), "python", lambda: Net({"127.0.0.1"}, LOCAL, pause_s=0),  # type: ignore[arg-type]
        fill=tools.fill, hide=tools.hide, holds=tools.holds_login, timeout_s=10,
    )  # fmt: skip
    report = made.run(Path("/nonexistent"), "x", [Case(NUMBER)], [], new=False)
    note = report.note()
    assert len(note) <= 200
    for unwanted in ("@", "](", "xxxxxxxx", PASSWORD, "1000000000"):
        assert unwanted not in note


def test_a_short_login_value_found_by_chance_in_an_image_does_not_withhold_it(sandbox: Bubblewrap) -> None:
    # A value under four characters is in most images by chance (found in review).
    content = BINARY_PREFIX + b" 12 ab7 " + bytes(range(256)) * 4

    def courier(request: httpx.Request) -> httpx.Response:
        return httpx.Response(200, content=content, headers={"content-type": "image/png"})

    made = trial(sandbox, courier, login={"pin": "12", "user": "ab7", "password": PASSWORD})
    net = Net({"127.0.0.1"}, LOCAL, pause_s=0)
    request_ = {"method": "GET", "url": "http://127.0.0.1:8090/x", "headers": []}
    with httpx.Client(transport=httpx.MockTransport(courier)) as client:
        answered = made._forward(client, net, request_, [])
    assert base64.b64decode(answered["body"]) == content


def test_a_login_value_of_four_characters_echoed_in_an_answer_that_is_not_text_is_found(
    sandbox: Bubblewrap,
) -> None:
    content = BINARY_PREFIX + b"code=Zx9Q;" + bytes(range(256))

    def courier(request: httpx.Request) -> httpx.Response:
        return httpx.Response(200, content=content, headers={"content-type": "application/octet-stream"})

    made = trial(sandbox, courier, login={"code": "Zx9Q"})
    net = Net({"127.0.0.1"}, LOCAL, pause_s=0)
    request_ = {"method": "GET", "url": "http://127.0.0.1:8090/x", "headers": []}
    with httpx.Client(transport=httpx.MockTransport(courier)) as client:
        assert made._forward(client, net, request_, [])["body"] == ""


def test_a_courier_that_needs_its_login_fails_an_adapter_that_never_sends_it(
    sandbox: Bubblewrap, source: Path
) -> None:
    # 2026-12-07: an adapter for a site behind a sign-in read a public page instead, and passed.
    login = {"email": EMAIL, "password": PASSWORD}
    fields = ["email", "password"]
    public = trial(sandbox, page("ok.html"), login=login).run(
        source, "demosite", [Case(NUMBER, "found", 5)], fields, new=True, login_needed=True
    )
    assert any("never sent it" in problem for problem in public.problems)
    # Without the need (a login only some lookups carry), reading the public page is fine.
    optional = trial(sandbox, page("ok.html"), login=login).run(
        source, "demosite", [Case(NUMBER, "found", 5)], fields, new=True
    )
    assert not any("never sent it" in problem for problem in optional.problems)

    adapter = source / "courier-adapters" / "adapters" / "acmelogin"
    adapter.mkdir()
    (adapter / "__init__.py").write_text(SIGN_IN)
    signed_in = trial(sandbox, lambda request: httpx.Response(200, text="ok"), login=login).run(
        source, "acmelogin", [Case(NUMBER)], fields, new=True, login_needed=True
    )
    assert not any("never sent it" in problem for problem in signed_in.problems)

    # A login sent as HTTP Basic authentication counts too (the header is base64 of it).
    basic = adapter.parent / "acmebasic"
    basic.mkdir()
    (basic / "__init__.py").write_text(
        SIGN_IN.replace('"acmelogin"', '"acmebasic"').replace(
            "await client.post(\n"
            '            "http://127.0.0.1:9999/login", data={"email": secret["email"], '
            '"password": secret["password"]}\n'
            "        )",
            'await client.get("http://127.0.0.1:9999/login", auth=(secret["email"], secret["password"]))',
        )
    )
    assert "auth=(" in (basic / "__init__.py").read_text()
    by_basic = trial(sandbox, lambda request: httpx.Response(200, text="ok"), login=login).run(
        source, "acmebasic", [Case(NUMBER)], fields, new=True, login_needed=True
    )
    assert not any("never sent it" in problem for problem in by_basic.problems)


def test_only_a_filled_login_counts_as_the_login_sent(sandbox: Bubblewrap) -> None:
    # Second review, 2026-12-07: a one-time code filled in counted as the stored login.
    def fill(text: str) -> str:
        return text.replace("{{answer.code}}", "123456").replace("{{login.email}}", "a@b.example")

    checked = Trial(sandbox, "python", lambda: Net(set()), fill=fill, holds=lambda text: False)
    assert checked._fill("X-OTP: {{answer.code}}") == "X-OTP: 123456"
    assert not checked._filled_now
    assert checked._fill("{{login.email}}") == "a@b.example"
    assert checked._filled_now
