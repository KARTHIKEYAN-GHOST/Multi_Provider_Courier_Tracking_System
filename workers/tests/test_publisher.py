"""The publisher's second try on a fresh channel (bug fixes 2, item 7; bug fixes 3)."""

from __future__ import annotations

import asyncio
from types import SimpleNamespace
from typing import Any

import pytest

from courier_adapter_sdk.contracts.result import JOB_RESULT
from courier_adapter_sdk.worker import AmqpPublisher, PublishRefused

ROUTES: Any = SimpleNamespace(
    started_routing_key="job.started.v1",
    result_routing_key="job.result.v1",
    intervention_routing_key="job.intervention_required.v1",
)


class Channel:
    def __init__(self) -> None:
        self.closed = False

    async def close(self) -> None:
        self.closed = True


class Exchange:
    """Fails its first ``failures`` publishes; each waits ``delay_s`` first."""

    def __init__(self, failures: int = 0, delay_s: float = 0.0) -> None:
        self.channel = Channel()
        self.failures, self.delay_s = failures, delay_s
        self.sent: list[bytes] = []

    async def publish(self, message: Any, routing_key: str, **_: Any) -> None:
        await asyncio.sleep(self.delay_s)
        if self.channel.closed:
            raise RuntimeError("channel closed")
        if self.failures:
            self.failures -= 1
            raise RuntimeError("refused")
        self.sent.append(message.body)


class Opener:
    def __init__(self, *exchanges: Exchange) -> None:
        self.left = list(exchanges)
        self.opened: list[Exchange] = []

    async def __call__(self) -> Any:
        exchange = self.left.pop(0)
        self.opened.append(exchange)
        return exchange


async def test_a_failed_publish_goes_out_on_a_fresh_channel_and_the_old_one_is_closed() -> None:
    old, new = Exchange(failures=1), Exchange()
    publisher = AmqpPublisher(old, ROUTES, timeout_s=0.05, reopen=Opener(new))  # type: ignore[arg-type]
    await publisher.publish(JOB_RESULT, b"result", "m1", "c1")
    assert new.sent == [b"result"]
    assert not old.channel.closed, "not while other publishes may still wait on it"
    await asyncio.sleep(1.2)
    assert old.channel.closed, "one channel left open per failed publish adds up"


async def test_a_publish_waiting_on_the_old_channel_is_not_cut_off() -> None:
    # Job Y's publish waits for its confirm on a healthy channel when job X's publish on it
    # fails and X opens a new one: Y's message still goes out (bug fixes 3).
    healthy = Exchange(delay_s=0.2)
    publisher = AmqpPublisher(healthy, ROUTES, timeout_s=0.5, reopen=Opener(Exchange()))  # type: ignore[arg-type]
    waiting = asyncio.create_task(publisher.publish(JOB_RESULT, b"y", "my", "c"))
    await asyncio.sleep(0.01)
    healthy.failures = 1  # X's message is refused on its own (unroutable, say)
    healthy.delay_s = 0.0
    await publisher.publish(JOB_RESULT, b"x", "mx", "c")
    await waiting
    assert healthy.sent == [b"y"]


async def test_jobs_that_fail_together_open_one_channel() -> None:
    old = Exchange(failures=3, delay_s=0.01)
    opener = Opener(Exchange(), Exchange(), Exchange())
    publisher = AmqpPublisher(old, ROUTES, timeout_s=0.05, reopen=opener)  # type: ignore[arg-type]
    await asyncio.gather(*(publisher.publish(JOB_RESULT, f"r{n}".encode(), f"m{n}", "c") for n in range(3)))
    assert len(opener.opened) == 1
    assert sorted(opener.opened[0].sent) == [b"r0", b"r1", b"r2"]


async def test_a_second_refusal_is_reported_as_refused() -> None:
    publisher = AmqpPublisher(Exchange(failures=1), ROUTES, reopen=Opener(Exchange(failures=1)))  # type: ignore[arg-type]
    with pytest.raises(PublishRefused):
        await publisher.publish(JOB_RESULT, b"result", "m1", "c1")
