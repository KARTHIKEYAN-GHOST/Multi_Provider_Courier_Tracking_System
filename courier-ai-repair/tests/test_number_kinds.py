"""Fixes from the owner's live test of 2026-12-10. Every number here is invented.

Delhivery tracks an LRN (a lorry receipt number) apart from an AWB, and the build looked the
user's LRN up as an AWB 80 times before it gave up. The kind the user gave ("319823622 (LRN)")
now reaches the agent's task and the trial, which hands it to the adapter as
``request.number_type``; the trial never says a person is waiting.
"""

from __future__ import annotations

from pathlib import Path

import httpx

from ai_repair.engine import EngineClient
from ai_repair.sandbox import Bubblewrap
from ai_repair.service import NUMBER_KIND_NOTE, kind_note, kind_words, waiting_cases
from ai_repair.trial import Case

from .test_trial import trial

ADAPTER = '''"""Finds a number only when it comes as an LR and nobody waits (a trial)."""

from __future__ import annotations

from typing import ClassVar

from courier_adapter_sdk import (Adapter, JobContext, RawResponse, ShipmentNotFound, TrackingResult,
                                 TrackRequest)
from courier_adapter_sdk.dates import undated_event


class KindCheckAdapter(Adapter):
    key: ClassVar[str] = "kindcheck"

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        if request.number_type != "LR" or request.person_waiting:
            raise ShipmentNotFound()
        return TrackingResult(RawResponse(content_type="application/json", body={"kind": "LR"}),
                              [undated_event("Booked")])
'''


def test_the_trial_hands_the_numbers_kind_to_the_adapter(sandbox: Bubblewrap, source: Path) -> None:
    package = source / "courier-adapters" / "adapters" / "kindcheck"
    package.mkdir()
    (package / "__init__.py").write_text("")
    (package / "adapter.py").write_text(ADAPTER)
    report = trial(sandbox, lambda request: httpx.Response(404)).run(
        source, "kindcheck", [Case("319823622", "any", number_type="LR"), Case("319823623", "any")], [],
        new=True,
    )  # fmt: skip
    note = report.note()
    assert "trial number 1: 1 event" in note, note
    assert "trial number 2: not found" in note, note


def test_the_kind_is_read_from_the_task_and_odd_values_are_dropped() -> None:
    task = EngineClient._task(
        {
            "id": "t1", "claim_token": "c1", "kind": "new_provider", "adapter_key": "delhivery",
            "trial_numbers": [
                {"tracking_number": "319823622", "expect": "requester", "events": 0, "number_type": "LR"},
                {"tracking_number": "319823623", "expect": "requester", "events": 0, "number_type": "lr; rm"},
                {"tracking_number": "319823624", "expect": "requester", "events": 0},
            ],
        }
    )  # fmt: skip
    assert [n.number_type for n in task.trial_numbers] == ["LR", None, None]


def test_the_agent_is_told_the_kind_and_where_to_look_for_it() -> None:
    note = NUMBER_KIND_NOTE.format(kinds=kind_words("LR"))
    assert "LR (lorry receipt; sites also call it LRN" in note
    assert "request.number_type" in note
    assert kind_words("ODD") == "ODD"
    # What the task gets: the note, only when a user gave a kind.
    told = kind_note([Case("319823622", "requester", number_type="LR"), Case("X1", "requester")])
    assert told == "\n\n" + note
    assert kind_note([Case("X1", "requester")]) == ""


def test_waiting_cases_keep_the_kind() -> None:
    task = EngineClient._task(
        {
            "id": "t1", "claim_token": "c1", "kind": "new_provider", "adapter_key": "delhivery",
            "trial_numbers": [{"tracking_number": "319823622", "expect": "requester", "number_type": "LR"}],
        }
    )  # fmt: skip

    class Spec:
        verify_site = True
        site_trusted = False

    (case,) = waiting_cases(task, Spec())  # type: ignore[arg-type]
    assert (case.number, case.expect, case.number_type) == ("319823622", "requester", "LR")
