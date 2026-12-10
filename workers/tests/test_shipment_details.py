"""Review_1 part 3c: a lookup reports the ETA, origin, destination and weight it read."""

from __future__ import annotations

from datetime import UTC, datetime
from typing import Any, ClassVar

import pydantic
import pytest

from courier_adapter_sdk import (
    Adapter,
    JobContext,
    Location,
    RawResponse,
    ShipmentDetails,
    TrackingEvent,
    TrackingResult,
    TrackRequest,
    Weight,
)
from courier_adapter_sdk.contracts import JobResult, utc_now

from .test_bug_fixes_6b import login_context
from .test_evidence import result_of


class Detailed(Adapter):
    key: ClassVar[str] = "dummy"
    version: ClassVar[str] = "0.1.0"

    def __init__(self, details: Any) -> None:
        self.details = details

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        event = TrackingEvent(raw_status="Booked", occurred_at=utc_now())
        return TrackingResult(RawResponse(content_type="text/plain", body="ok"), [event], self.details)


async def test_the_details_go_with_a_success() -> None:
    details = ShipmentDetails(
        eta=datetime(2026, 11, 27, tzinfo=UTC),
        origin=Location(city="Chennai", country="IN"),
        destination=Location(city="Pune", postal_code="411001"),
        weight=Weight(value=1.25, unit="kg"),
    )
    payload = await result_of(Detailed(details))  # checked against the JSON schema too
    assert payload["outcome"] == "SUCCESS"
    shipment = payload["shipment"]
    assert shipment["eta"] == "2026-11-27T00:00:00.000000Z"
    assert shipment["origin"]["city"] == "Chennai"
    assert shipment["destination"]["postal_code"] == "411001"
    assert shipment["weight"] == {"value": 1.25, "unit": "kg"}


async def test_an_adapter_without_details_sends_none() -> None:
    payload = await result_of(Detailed(None))
    assert payload["outcome"] == "SUCCESS"
    assert payload.get("shipment") is None


async def test_details_given_as_a_document_are_read_and_bad_ones_fail_the_lookup() -> None:
    payload = await result_of(Detailed({"weight": {"value": 900, "unit": "g"}}))
    assert payload["shipment"]["weight"] == {"value": 900.0, "unit": "g"}
    payload = await result_of(Detailed({"weight": {"value": 2, "unit": "stone"}}))
    assert (payload["outcome"], payload["error"]["class"]) == ("FAILURE", "INTERNAL")
    assert "shipment" in payload["error"]["message"]


@pytest.mark.parametrize(
    "weight", [{"value": 0, "unit": "kg"}, {"value": -1, "unit": "kg"}, {"value": 2e6, "unit": "g"}]
)
def test_a_weight_out_of_range_is_refused(weight: dict[str, Any]) -> None:
    with pytest.raises(pydantic.ValidationError):
        Weight.model_validate(weight)


def test_only_a_success_describes_the_shipment() -> None:
    base = {
        "job_id": "019355a0-1c2d-7e3f-8a4b-5c6d7e8f9a01",
        "attempt": 1,
        "execution_id": "019355a0-9999-7000-8000-0000000000e1",
        "delivery_count": 0,
        "worker_id": "w",
        "adapter_key": "dummy",
        "adapter_version": "0.1.0",
        "started_at": "2026-11-24T10:00:00Z",
        "finished_at": "2026-11-24T10:00:01Z",
        "outcome": "NOT_FOUND",
        "shipment": {"eta": "2026-11-27T00:00:00Z"},
    }
    with pytest.raises(pydantic.ValidationError, match="only SUCCESS"):
        JobResult.model_validate(base)


async def test_the_login_is_hidden_in_the_places_of_the_details() -> None:
    ctx = await login_context(email="ops@acme.example")
    details = ShipmentDetails(
        origin=Location(raw="Booked at ops@acme.example"), destination=Location(city="Pune")
    )
    hidden = ctx.without_login_in_shipment(details)
    assert hidden.origin.raw == "Booked at [login]"
    assert hidden.destination.city == "Pune"
    assert ctx.without_login_in_shipment(None) is None
