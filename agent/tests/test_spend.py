"""Review_1 part 3b: the tokens a task uses are counted, capped by its budget and reported."""

from __future__ import annotations

import json
from typing import Any

import httpx
import pytest

from ai_repair.__main__ import run_once
from ai_repair.engine import EngineClient, Task
from ai_repair.llm import BudgetUsedUp, Metered, OpenRouterModel, Usage, _claude_input
from ai_repair.service import TaskFailed

TOKEN = "repair-token-0123456789-0123456789-abcdef"
API_KEY = "sk-or-v1-not-a-real-key"


def answering(usage: dict[str, Any] | None) -> OpenRouterModel:
    def handler(request: httpx.Request) -> httpx.Response:
        body: dict[str, Any] = {"choices": [{"message": {"content": "{}"}}]}
        if usage is not None:
            body["usage"] = usage
        return httpx.Response(200, json=body)

    return OpenRouterModel(API_KEY, "vendor/model-x", transport=httpx.MockTransport(handler))


def test_openrouters_counts_are_added_up_and_odd_ones_ignored() -> None:
    model = answering({"prompt_tokens": 1200, "completion_tokens": 300})
    model.complete("rules", [{"role": "user", "content": "task"}])
    model.complete("rules", [{"role": "user", "content": "task"}])
    assert (model.usage.input_tokens, model.usage.output_tokens) == (2400, 600)
    for odd in (None, {"prompt_tokens": -5, "completion_tokens": "many"}, {"prompt_tokens": True}):
        quiet = answering(odd)
        quiet.complete("rules", [{"role": "user", "content": "task"}])
        assert quiet.usage.total == 0


def test_claudes_input_counts_its_cache_too() -> None:
    assert (
        _claude_input({"input_tokens": 10, "cache_creation_input_tokens": 5, "cache_read_input_tokens": 100})
        == 115
    )
    assert _claude_input({"input_tokens": None, "cache_read_input_tokens": -3}) == 0


def test_a_metered_model_stops_at_its_budget_and_counts_only_its_own_task() -> None:
    model = answering({"prompt_tokens": 600, "completion_tokens": 100})
    model.complete("rules", [{"role": "user", "content": "an earlier task"}])
    metered = Metered(model, 1000)
    metered.complete("rules", [{"role": "user", "content": "task"}])
    assert metered.usage.total == 700, "not the earlier task's"
    metered.complete("rules", [{"role": "user", "content": "task"}])  # 700 < 1000: allowed
    with pytest.raises(BudgetUsedUp, match="token cap") as raised:
        metered.complete("rules", [{"role": "user", "content": "task"}])
    assert not raised.value.retryable
    assert metered.usage.total == 1400
    assert metered.name == "vendor/model-x"
    unlimited = Metered(model, None)
    for _ in range(3):
        unlimited.complete("rules", [{"role": "user", "content": "task"}])
    assert unlimited.usage.total == 2100


def test_a_zero_budget_asks_nothing() -> None:
    asked: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        asked.append(request)
        return httpx.Response(200, json={"choices": [{"message": {"content": "{}"}}]})

    metered = Metered(OpenRouterModel(API_KEY, "m", transport=httpx.MockTransport(handler)), 0)
    with pytest.raises(BudgetUsedUp):
        metered.complete("rules", [])
    assert asked == []


def engine_seeing(seen: list[httpx.Request], status: int = 204) -> EngineClient:
    def handler(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return httpx.Response(status)

    return EngineClient("http://engine:8081", TOKEN, transport=httpx.MockTransport(handler))


def test_the_usage_is_reported_with_the_claim_and_nothing_is_sent_for_none() -> None:
    seen: list[httpx.Request] = []
    engine = engine_seeing(seen)
    task = Task(id="t1", kind="repair", adapter_key="acme", adapter_version=None, attempts=1, request={},
                claim_token="claim-1")  # fmt: skip
    engine.usage(task, 0, 0)
    assert seen == []
    engine.usage(task, 1200, 300)
    (request,) = seen
    assert request.url.path == "/internal/v1/repairs/t1/usage"
    assert request.headers["x-claim-token"] == "claim-1"
    assert json.loads(request.content) == {"input_tokens": 1200, "output_tokens": 300}


def test_the_model_and_cached_tokens_go_with_the_usage_and_never_exceed_the_input() -> None:
    seen: list[httpx.Request] = []
    engine = engine_seeing(seen)
    task = Task(id="t1", kind="repair", adapter_key="acme", adapter_version=None, attempts=1, request={},
                claim_token="claim-1")  # fmt: skip
    engine.usage(task, 1000, 10, model="claude-opus-5-5", cache_read=700, cache_write=200)
    engine.usage(task, 1000, 10, cache_read=900, cache_write=900)
    engine.usage(task, 200_000_000, 10, cache_read=150_000_000, cache_write=None)
    bodies = [json.loads(r.content) for r in seen]
    assert bodies[0] == {"input_tokens": 1000, "output_tokens": 10, "model": "claude-opus-5-5",
                         "cache_read_tokens": 700, "cache_write_tokens": 200}  # fmt: skip
    assert (bodies[1]["cache_read_tokens"], bodies[1]["cache_write_tokens"]) == (900, 100)
    assert bodies[2] == {"input_tokens": 100_000_000, "output_tokens": 10, "cache_read_tokens": 100_000_000}


def test_metered_passes_on_only_this_tasks_cache_counts() -> None:
    class Cached:
        name = "claude-opus-5-5"

        def __init__(self) -> None:
            self.usage = Usage()

        def complete(self, system: str, messages: list[dict[str, str]]) -> str:
            self.usage.add(100, 10, 60, 30)
            return "ok"

    inner = Cached()
    inner.usage.add(5000, 50, 4000, 0)  # an earlier task's
    metered = Metered(inner, None)
    metered.complete("s", [])
    metered.complete("s", [])
    assert (
        metered.usage.input_tokens,
        metered.usage.cache_read_tokens,
        metered.usage.cache_write_tokens,
    ) == (200, 120, 60)


def test_usage_keeps_the_cache_split_only_when_the_supplier_says() -> None:
    usage = Usage()
    usage.add(100, 5)
    assert (usage.cache_read_tokens, usage.cache_write_tokens) == (None, None)
    usage.add(300, 5, 200, 0)
    usage.add(10, 1, True, -4)
    assert (usage.input_tokens, usage.cache_read_tokens, usage.cache_write_tokens) == (410, 200, 0)


def test_the_claims_budget_is_read_and_anything_odd_is_no_cap() -> None:
    def task_with(budget: Any) -> Task:
        return EngineClient._task(
            {"id": "t1", "kind": "repair", "adapter_key": "acme", "attempts": 1, "token_budget": budget}
        )

    assert task_with(600).token_budget == 600
    assert task_with(-3).token_budget == 0
    for odd in (None, "600", True, 1.5):
        assert task_with(odd).token_budget is None


class Engine:
    def __init__(self) -> None:
        self.calls: list[tuple[str, Any]] = []

    def claim(self) -> Task:
        return Task(id="t1", kind="repair", adapter_key="acme", adapter_version=None, attempts=1, request={},
                    token_budget=1000)  # fmt: skip

    def login(self, task: Task) -> None:
        return None

    def usage(self, task: Task, input_tokens: int, output_tokens: int, **_detail: Any) -> None:
        self.calls.append(("usage", (input_tokens, output_tokens)))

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
        self.calls.append(("failed", reason))
        if token_cap:
            self.calls.append(("token_cap", token_cap))


class SpendsItAll:
    """A repairer whose model ran out of the task's budget."""

    def __init__(self) -> None:
        self.metered: Metered | None = None
        self.pushed_task: str | None = None

    def process(self, task: Task, *, login: object = None, link: object = None) -> None:
        self.metered = Metered(answering({"prompt_tokens": 900, "completion_tokens": 200}), task.token_budget)
        self.metered.complete("rules", [])
        try:
            self.metered.complete("rules", [])
        except BudgetUsedUp as error:
            raise TaskFailed(f"the AI model could not be used: {error}", token_cap=True) from None


def test_a_task_that_spent_its_budget_fails_and_its_usage_is_reported_first() -> None:
    engine = Engine()
    run_once(engine, SpendsItAll())  # type: ignore[arg-type]
    assert [call[0] for call in engine.calls] == ["usage", "failed", "token_cap"]
    assert engine.calls[0][1] == (900, 200)
    assert "token cap" in engine.calls[1][1]
    assert engine.calls[2][1] is True, "the Engine is told the cap stopped it, so the try is not counted"


def test_the_engine_is_told_a_token_cap_stopped_the_task_and_nothing_else_is() -> None:
    sent: list[dict[str, Any]] = []
    client = EngineClient("http://engine.example", "t" * 64)
    client._finish = lambda task, body: sent.append(body)  # type: ignore[method-assign]
    task = Engine().claim()
    client.failed(task, "the AI model could not be used: the cap", token_cap=True)
    client.failed(task, "tests did not pass")
    assert sent[0]["token_cap"] is True
    assert "token_cap" not in sent[1], "an ordinary failure never claims the cap stopped it"


def test_an_earlier_tasks_usage_is_never_reported_for_the_next_one() -> None:
    class NoLogin(Engine):
        def login(self, task: Task) -> None:
            raise RuntimeError("the Engine broke")

    repairer = SpendsItAll()
    repairer.metered = Metered(answering(None), None)
    repairer.metered.usage = Usage()
    repairer.metered.usage.add(5000, 5000)
    engine = NoLogin()
    run_once(engine, repairer)  # type: ignore[arg-type]
    assert [call[0] for call in engine.calls] == ["failed"]
