"""The Engine client and the OpenRouter client, against recorded exchanges."""

from __future__ import annotations

import json
from pathlib import Path

import httpx
import pytest

from ai_repair.engine import EngineClient, EngineUnavailable, Task
from ai_repair.llm import ModelError, OpenRouterModel

TOKEN = "repair-token-0123456789-0123456789-abcdef"
API_KEY = "sk-or-v1-not-a-real-key"


def test_a_task_is_claimed_with_the_repair_token_and_its_outcome_reported() -> None:
    seen: list[httpx.Request] = []
    task = {
        "id": "t1", "kind": "repair", "adapter_key": "demosite", "adapter_version": "0.1.0", "attempts": 1,
        "request": {}, "claim_token": "claim-1",
        "samples": [{"id": "s1", "adapter_version": "0.1.0", "error_class": "SCHEMA_DRIFT",
                     "error_message": "no table", "tracking_number": "LR1", "content_type": "text/html",
                     "body": "<html/>"}],
    }  # fmt: skip

    def handler(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return httpx.Response(200, json=task) if request.url.path.endswith("/claim") else httpx.Response(204)

    engine = EngineClient("http://engine.internal:8081/", TOKEN, transport=httpx.MockTransport(handler))
    claimed = engine.claim()
    assert claimed is not None
    assert (claimed.adapter_key, claimed.samples[0].body) == ("demosite", "<html/>")
    engine.published(claimed, "abc", "fixed")
    engine.failed(claimed, "x" * 5000)
    assert [r.url.path for r in seen] == [
        "/internal/v1/repairs/claim", "/internal/v1/repairs/t1/result", "/internal/v1/repairs/t1/result",
    ]  # fmt: skip
    assert all(r.headers["authorization"] == f"Bearer {TOKEN}" for r in seen)
    # Bug fixes 2, item 9: the results go with this claim's token; the claim itself does not.
    assert [r.headers.get("x-claim-token") for r in seen] == [None, "claim-1", "claim-1"]
    assert "claim-1" not in repr(claimed), "the token is not shown when a task is printed"
    assert json.loads(seen[1].content) == {"status": "published", "commit_sha": "abc", "summary": "fixed"}
    assert len(json.loads(seen[2].content)["reason"]) == 2000
    assert "login_refused" not in json.loads(seen[2].content)
    assert "dry_run" not in json.loads(seen[2].content)
    engine.failed(claimed, "the courier refused the stored login", login_refused=True)
    assert json.loads(seen[3].content) == {
        "status": "failed", "reason": "the courier refused the stored login", "login_refused": True,
    }  # fmt: skip
    # Bug fixes 2026-12-06: a new courier waits for a login it may use.
    engine.failed(claimed, "the courier needs a login", login_missing=True)
    assert json.loads(seen[-1].content) == {
        "status": "failed", "reason": "the courier needs a login", "login_missing": True,
    }  # fmt: skip
    assert "login_missing" not in json.loads(seen[3].content)
    seen.pop()
    # Audit 2026-12-04 M16: a dry run is told apart from a failed repair.
    engine.failed(claimed, "dry run: checked and committed locally, not pushed", dry_run=True)
    assert json.loads(seen[-1].content)["dry_run"] is True
    seen.pop()
    # Bug fixes 4c2b: the Engine refuses a NUL (422), which left the task unfinished; the
    # text may come from a courier's page or the sandbox.
    engine.published(claimed, "abc", "fixed\x00 it")
    engine.failed(claimed, "page said \x00no")
    assert json.loads(seen[4].content)["summary"] == "fixed it"
    assert json.loads(seen[5].content)["reason"] == "page said no"


def test_a_result_the_engine_no_longer_expects_is_logged_with_the_task_id_only() -> None:
    """Bug fixes 9, L40: a 404 (the claim is gone) is not an error, but an operator sees it."""
    from structlog.testing import capture_logs

    status = 404

    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(status)

    engine = EngineClient("http://engine.internal:8081/", TOKEN, transport=httpx.MockTransport(handler))
    task = Task("t9", "repair", "demosite", None, 1, {}, claim_token="claim-secret")
    with capture_logs() as logs:
        engine.failed(task, "the reason")
    assert logs == [{"event": "result_not_accepted_claim_gone", "task": "t9", "log_level": "warning"}]
    # Neighbour: an accepted result logs nothing; anything else is still an error.
    status = 204
    with capture_logs() as logs:
        engine.published(task, "abc", "fixed")
    assert logs == []
    status = 500
    with pytest.raises(EngineUnavailable):
        engine.failed(task, "x")


def test_no_task_a_refusal_and_an_outage() -> None:
    def client(status: int) -> EngineClient:
        return EngineClient(
            "http://e", TOKEN, transport=httpx.MockTransport(lambda r: httpx.Response(status))
        )

    assert client(204).claim() is None
    for status in (401, 500):
        with pytest.raises(EngineUnavailable) as raised:
            client(status).claim()
        assert TOKEN not in str(raised.value)

    def refuse(request: httpx.Request) -> httpx.Response:
        raise httpx.ConnectError("refused", request=request)

    with pytest.raises(EngineUnavailable, match="ConnectError"):
        EngineClient("http://e", TOKEN, transport=httpx.MockTransport(refuse)).claim()


def test_the_login_of_a_task_is_fetched_by_the_task_id() -> None:
    def handler(request: httpx.Request) -> httpx.Response:
        if request.url.path == "/internal/v1/repairs/t1/login":
            return httpx.Response(200, json={"login": {"email": "a@b.example", "password": "pw", "x": [1]}})
        return httpx.Response(204)

    engine = EngineClient("http://e", TOKEN, transport=httpx.MockTransport(handler))
    task = Task(id="t1", kind="repair", adapter_key="x", adapter_version=None, attempts=1, request={},
                claim_token="claim-1")  # fmt: skip
    assert engine.login(task) == {"email": "a@b.example", "password": "pw"}
    other = Task(id="t2", kind="repair", adapter_key="x", adapter_version=None, attempts=1, request={})
    assert engine.login(other) is None


def test_the_model_is_asked_through_openrouter_and_nothing_about_the_installation_is_sent() -> None:
    seen: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return httpx.Response(200, json={"choices": [{"message": {"content": "{}"}}]})

    model = OpenRouterModel(API_KEY, "vendor/model-x", transport=httpx.MockTransport(handler))
    assert model.complete("rules", [{"role": "user", "content": "task"}]) == "{}"
    (request,) = seen
    assert str(request.url) == "https://openrouter.ai/api/v1/chat/completions"
    assert request.headers["authorization"] == f"Bearer {API_KEY}"
    assert "http-referer" not in request.headers
    assert "x-title" not in request.headers
    body = json.loads(request.content)
    assert body["model"] == "vendor/model-x"
    assert body["messages"] == [{"role": "system", "content": "rules"}, {"role": "user", "content": "task"}]


@pytest.mark.parametrize(
    ("status", "body", "text"),
    [
        (401, {}, "refused the API key"),
        (402, {}, "no credit"),
        (404, {}, "no usable provider"),
        (429, {}, "rate limit"),
        (500, {}, "HTTP 500"),
        (200, {"choices": []}, "no message"),
        (200, {"choices": [{"message": {"content": " "}}]}, "nothing"),
        (
            200,
            {"model": "v/thinker", "choices": [{"finish_reason": "length", "message": {"content": "{"}}]},
            "v/thinker ran out of its output allowance",
        ),
    ],
)
def test_openrouter_problems_are_named_without_the_key(
    status: int, body: dict[str, object], text: str
) -> None:
    model = OpenRouterModel(
        API_KEY,
        "m",
        transport=httpx.MockTransport(lambda r: httpx.Response(status, json=body)),
        retry_wait_s=0,
    )
    with pytest.raises(ModelError, match=text) as raised:
        model.complete("s", [])
    assert API_KEY not in str(raised.value)


def test_a_model_that_cannot_be_told_to_answer_in_json_is_asked_again_without_that() -> None:
    bodies: list[dict[str, object]] = []

    def handler(request: httpx.Request) -> httpx.Response:
        bodies.append(json.loads(request.content))
        if "response_format" in bodies[-1]:
            return httpx.Response(404, json={"error": {"message": "No endpoints found that support JSON"}})
        return httpx.Response(200, json={"choices": [{"message": {"content": "{}"}}]})

    model = OpenRouterModel(API_KEY, "vendor/small:free", transport=httpx.MockTransport(handler))
    assert model.complete("s", []) == "{}"
    assert ["response_format" in body for body in bodies] == [True, False]
    assert ["reasoning" in body for body in bodies] == [True, False]


def test_a_busy_free_model_is_asked_again_a_few_times() -> None:
    answers = [httpx.Response(429), httpx.Response(429), httpx.Response(200, json={"choices": [
        {"message": {"content": "{}"}}]})]  # fmt: skip
    calls = iter(answers)
    model = OpenRouterModel(
        API_KEY, "m", transport=httpx.MockTransport(lambda r: next(calls)), retries=3, retry_wait_s=0
    )
    assert model.complete("s", []) == "{}"
    assert next(calls, None) is None


def test_free_models_are_used_when_none_is_named_best_first_with_fallbacks() -> None:
    from ai_repair.config import Settings

    settings = Settings(_env_file=None)
    names = settings.openrouter_model.split(",")
    assert len(names) == 3
    assert all(name.endswith(":free") for name in names[:2])
    assert names[-1] == "openrouter/free"
    assert "OPENROUTER_MODEL" not in settings.missing()


def test_several_models_are_sent_as_first_choice_and_fallbacks() -> None:
    bodies: list[dict[str, object]] = []

    def handler(request: httpx.Request) -> httpx.Response:
        bodies.append(json.loads(request.content))
        return httpx.Response(200, json={"model": "b/second", "choices": [{"message": {"content": "{}"}}]})

    model = OpenRouterModel(
        API_KEY, "a/first, b/second ,c/third,d/fourth", transport=httpx.MockTransport(handler)
    )
    assert model.complete("s", []) == "{}"
    assert bodies[0]["models"] == ["a/first", "b/second", "c/third"]
    assert "model" not in bodies[0]
    assert (model.name, model.last_model) == ("a/first", "b/second")


def test_a_model_that_no_longer_exists_does_not_stop_the_service() -> None:
    bodies: list[dict[str, object]] = []

    def handler(request: httpx.Request) -> httpx.Response:
        bodies.append(json.loads(request.content))
        if "models" in bodies[-1]:
            return httpx.Response(400, json={"error": {"message": "a/gone is not a valid model ID"}})
        return httpx.Response(200, json={"model": "c/last", "choices": [{"message": {"content": "{}"}}]})

    model = OpenRouterModel(API_KEY, "a/gone,c/last", transport=httpx.MockTransport(handler))
    assert model.complete("s", []) == "{}"
    assert bodies[-1]["model"] == "c/last"
    assert model.last_model == "c/last"


def test_a_setting_passed_empty_counts_as_not_set(monkeypatch: pytest.MonkeyPatch) -> None:
    """Compose passes every listed setting, also those the operator left out."""
    from ai_repair.config import Settings

    monkeypatch.setenv("OPENROUTER_MODEL", "")
    monkeypatch.setenv("AI_REPAIR_AGENT_MAX_STEPS", "")
    settings = Settings(_env_file=None)
    assert settings.openrouter_model.startswith("baidu/")
    assert settings.ai_repair_agent_max_steps == 80


def test_a_task_in_work_is_handed_back_when_the_service_is_stopped() -> None:
    from ai_repair.__main__ import run_once
    from ai_repair.engine import Task

    class Engine:
        def __init__(self) -> None:
            self.reported: list[tuple[str, str]] = []

        def claim(self) -> Task:
            return Task(
                id="t1", kind="repair", adapter_key="demosite", adapter_version=None, attempts=1, request={}
            )

        def failed(
            self,
            task: Task,
            reason: str,
            *,
            needs_login: object = None,
            needs_host: object = None,
            login_refused: bool = False,
            login_missing: bool = False,
            dry_run: bool = False,
            proof: str | None = None,
            proof_numbers: list[str] | None = None,
            site_not_trusted: bool = False,
            no_online_tracking: object = None,
            courier_unreachable: bool = False,
            bot_wall: bool = False,
            token_cap: bool = False,
        ) -> None:
            self.reported.append((task.id, reason))

        def login(self, task: Task) -> None:
            return None

    class Stopped:
        def process(self, task: Task, *, login: object = None, link: object = None) -> None:
            raise KeyboardInterrupt

    engine = Engine()
    with pytest.raises(KeyboardInterrupt):
        run_once(engine, Stopped())  # type: ignore[arg-type]
    assert engine.reported == [("t1", "the repair service was stopped while working on this task")]


def test_the_sandbox_also_works_where_the_kernel_refuses_a_new_proc(tmp_path: Path) -> None:
    """Inside a container /proc cannot be mounted: the sandbox then has none, never the outer one."""
    from ai_repair.sandbox import Bubblewrap, SandboxUnavailable

    try:
        sandbox = Bubblewrap(proc=False)
    except SandboxUnavailable as error:
        pytest.skip(f"no sandbox on this machine: {error}")
    listing = sandbox.run(["/usr/bin/ls", "/proc"], repo=tmp_path, cwd=tmp_path, timeout_s=20)
    assert not listing.ok or listing.output.strip() == ""
    assert sandbox.run(["/usr/bin/true"], repo=tmp_path, cwd=tmp_path, timeout_s=20).ok


def test_a_refused_login_is_reported_as_such() -> None:
    from ai_repair.__main__ import run_once
    from ai_repair.engine import Task
    from ai_repair.service import TaskFailed

    class Engine:
        def __init__(self) -> None:
            self.reported: list[tuple[str, bool, bool]] = []

        def claim(self) -> Task:
            return Task(
                id="t1", kind="new_provider", adapter_key="acme", adapter_version=None, attempts=1, request={}
            )

        def failed(
            self,
            task: Task,
            reason: str,
            *,
            needs_login: object = None,
            needs_host: object = None,
            login_refused: bool = False,
            login_missing: bool = False,
            dry_run: bool = False,
            proof: str | None = None,
            proof_numbers: list[str] | None = None,
            site_not_trusted: bool = False,
            no_online_tracking: object = None,
            courier_unreachable: bool = False,
            bot_wall: bool = False,
            token_cap: bool = False,
        ) -> None:
            self.reported.append((reason, login_refused, login_missing))

        def login(self, task: Task) -> dict[str, str]:
            return {"password": "pw"}

    class Refused:
        def process(self, task: Task, *, login: object = None, link: object = None) -> None:
            raise TaskFailed("the courier refused the stored login: wrong password", login_refused=True)

    class NoLogin:
        def process(self, task: Task, *, login: object = None, link: object = None) -> None:
            raise TaskFailed("the courier needs a login", login_missing=True)

    engine = Engine()
    run_once(engine, Refused())  # type: ignore[arg-type]
    run_once(engine, NoLogin())  # type: ignore[arg-type]
    assert engine.reported == [
        ("the courier refused the stored login: wrong password", True, False),
        ("the courier needs a login", False, True),
    ]


def test_a_published_task_is_reported_again_when_the_engine_does_not_answer(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    # Bug fixes 2, item 9: the pull request exists; a lost report would leave it unknown.
    import ai_repair.__main__ as main
    from ai_repair.service import Published

    monkeypatch.setattr(main, "REPORT_WAITS_S", (0.0, 0.0, 0.0))

    class Engine:
        def __init__(self) -> None:
            self.tries = 0

        def claim(self) -> Task:
            return Task(
                id="t1", kind="repair", adapter_key="demosite", adapter_version=None, attempts=1, request={}
            )

        def login(self, task: Task) -> None:
            return None

        def published(
            self, task: Task, sha: str, summary: str, *, proven: bool = False, record: object = None
        ) -> None:
            self.tries += 1
            if self.tries < 3:
                raise EngineUnavailable("the Engine answered HTTP 502")

    class Done:
        def process(self, task: Task, *, login: object = None, link: object = None) -> Published:
            return Published("abc", "fixed", [], pushed=True, pull_request="https://github.com/o/r/pull/1")

    engine = Engine()
    main.run_once(engine, Done())  # type: ignore[arg-type]
    assert engine.tries == 3


@pytest.mark.parametrize(
    "body",
    ["not json", "[]", "null", '{"kind": "repair"}',
     '{"id": "t", "kind": "repair", "adapter_key": "a", "attempts": null}',
     '{"id": "t", "kind": "repair", "adapter_key": "a", "samples": [1]}'],
)  # fmt: skip
def test_a_claim_answer_that_cannot_be_read_is_an_outage_not_a_crash(body: str) -> None:
    # It ended the service, again at every later claim of the task (bug fixes 4b).
    engine = EngineClient(
        "http://e", TOKEN, transport=httpx.MockTransport(lambda r: httpx.Response(200, text=body))
    )
    with pytest.raises(EngineUnavailable, match="could not be read"):
        engine.claim()


def test_a_task_stopped_after_its_work_was_pushed_is_left_claimed() -> None:
    # A pull request may exist: reported failed, it would never be reported (bug fixes 4b).
    from ai_repair.__main__ import run_once

    class Engine:
        def __init__(self) -> None:
            self.reported: list[str] = []

        def claim(self) -> Task:
            return Task(
                id="t1", kind="repair", adapter_key="demosite", adapter_version=None, attempts=1, request={}
            )

        def failed(
            self,
            task: Task,
            reason: str,
            *,
            needs_login: object = None,
            needs_host: object = None,
            login_refused: bool = False,
            login_missing: bool = False,
            dry_run: bool = False,
            proof: str | None = None,
            proof_numbers: list[str] | None = None,
            site_not_trusted: bool = False,
            no_online_tracking: object = None,
            courier_unreachable: bool = False,
            bot_wall: bool = False,
            token_cap: bool = False,
        ) -> None:
            self.reported.append(reason)

        def login(self, task: Task) -> None:
            return None

    class Pushed:
        pushed_task: str | None = None

        def process(self, task: Task, *, login: object = None, link: object = None) -> None:
            self.pushed_task = task.id
            raise KeyboardInterrupt

    engine = Engine()
    with pytest.raises(KeyboardInterrupt):
        run_once(engine, Pushed())  # type: ignore[arg-type]
    assert engine.reported == []


def test_a_push_of_an_earlier_claim_does_not_keep_a_new_claim() -> None:
    # Stopped while fetching the login on a new claim of the same task: nothing was pushed
    # for this claim, so the task is handed back (bug fixes 4b).
    from ai_repair.__main__ import run_once

    class Engine:
        def __init__(self) -> None:
            self.reported: list[str] = []

        def claim(self) -> Task:
            return Task(
                id="t1", kind="repair", adapter_key="demosite", adapter_version=None, attempts=2, request={}
            )

        def failed(
            self,
            task: Task,
            reason: str,
            *,
            needs_login: object = None,
            needs_host: object = None,
            login_refused: bool = False,
            login_missing: bool = False,
            dry_run: bool = False,
            proof: str | None = None,
            proof_numbers: list[str] | None = None,
            site_not_trusted: bool = False,
            no_online_tracking: object = None,
            courier_unreachable: bool = False,
            bot_wall: bool = False,
            token_cap: bool = False,
        ) -> None:
            self.reported.append(reason)

        def login(self, task: Task) -> None:
            raise KeyboardInterrupt

    class PushedBefore:
        pushed_task: str | None = "t1"

    engine = Engine()
    with pytest.raises(KeyboardInterrupt):
        run_once(engine, PushedBefore())  # type: ignore[arg-type]
    assert engine.reported == ["the repair service was stopped while working on this task"]
