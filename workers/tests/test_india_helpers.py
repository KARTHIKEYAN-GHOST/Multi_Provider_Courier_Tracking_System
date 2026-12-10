"""The helpers shared by the Indian courier adapters: local time, status wording, tables."""

from __future__ import annotations

from datetime import UTC, datetime

import pytest

from adapters.india import local_time, place, status_code
from adapters.tables import history_events
from courier_adapter_sdk import ParseError, SchemaDrift, ShipmentNotFound

# 25 November 2026, 14:05 in India is 08:35 UTC.
AFTERNOON = datetime(2026, 11, 25, 8, 35, tzinfo=UTC)


@pytest.mark.parametrize(
    "text",
    [
        "2026-11-25T14:05:00",
        "2026-11-25 14:05:00.328000",
        "25-11-2026 14:05",
        "25/11/2026 14:05:00",
        "25.11.2026 14:05",
        "25-11-2026 02:05 PM",
        "25/11/2026 02:05PM",
        "25 Nov 2026 14:05",
        "25-Nov-2026 14:05",
        "25 Nov 2026, 14:05 IST",
        "25 November 2026 14:05",
        "  25-11-2026   14:05 hrs ",
        "2026-11-25T08:35:00Z",
        "2026-11-25T14:05:00+05:30",
    ],
)
def test_the_usual_indian_notations_are_read_as_ist(text: str) -> None:
    assert local_time(text).replace(microsecond=0) == AFTERNOON


def test_a_date_without_a_time_is_the_start_of_that_day_in_india() -> None:
    assert local_time("25-11-2026") == datetime(2026, 11, 24, 18, 30, tzinfo=UTC)
    assert local_time("03/04/2026") == datetime(2026, 4, 2, 18, 30, tzinfo=UTC), "day first: 3 April"


@pytest.mark.parametrize("value", [None, "", "   ", 20261125])
def test_a_missing_date_is_schema_drift(value: object) -> None:
    with pytest.raises(SchemaDrift):
        local_time(value)


def test_an_unreadable_date_is_a_parse_error_that_does_not_quote_the_value() -> None:
    with pytest.raises(ParseError) as raised:
        local_time("<script>alert(1)</script>")
    assert "script" not in str(raised.value)


@pytest.mark.parametrize(
    ("text", "code"),
    [
        ("Delivered", "delivered"),
        ("Shipment DELIVERED to consignee", "delivered"),
        ("Un-Delivered: door locked", "undelivered"),
        ("Undelivered", "undelivered"),
        ("Not delivered - consignee absent", "undelivered"),
        ("Out for Delivery", "out-for-delivery"),
        ("Out-For-Delivery from Tirupur", "out-for-delivery"),
        ("Booked", "booked"),
        ("Waybill Generated For 3 packages", "booked"),
        ("Picked up from shipper", "picked-up"),
        ("In Transit", "in-transit"),
        ("Arrived at Salem hub", "in-transit"),
        ("Dispatched to Coimbatore", "in-transit"),
        ("Waybill reached final destination", "in-transit"),
        ("Returned to shipper", "returned"),
        ("Delivery failed, returned to shipper", "returned"),
        ("RTO delivered", "returned"),
    ],
)
def test_recognized_wording_becomes_one_of_seven_codes(text: str, code: str) -> None:
    assert status_code(text) == code


@pytest.mark.parametrize(
    ("text", "code"),
    [
        # The review's case: was "delivered", final, and polling stopped.
        ("Shipment could not be delivered", "undelivered"),
        ("Could not be delivered - address incomplete", "undelivered"),
        ("Couldn't be delivered", "undelivered"),
        ("Unable to deliver: consignee not available", "undelivered"),
        ("Failed to deliver", "undelivered"),
        ("Delivery attempted - premises closed", "undelivered"),
        ("Delivery unsuccessful", "undelivered"),
        ("Delivery failed", "undelivered"),
        ("Attempted delivery", "undelivered"),
        ("Undeliverable address", "undelivered"),
        ("Non-delivery report", "undelivered"),
        ("Was not delivered", "undelivered"),
        ("Cannot be delivered today", "undelivered"),
        ("Never delivered", "undelivered"),
        ("Not yet delivered", "in-transit"),
        ("Yet to be delivered", "in-transit"),
        ("Shipment delivered", "delivered"),
        ("Delivered successfully", "delivered"),
        ("RTO delivered to shipper", "returned"),
    ],
)
def test_a_negation_never_reads_as_delivered(text: str, code: str) -> None:
    assert status_code(text) == code


@pytest.mark.parametrize(
    "text",
    ["Shipment not picked up", "Not dispatched", "Booking not confirmed", "Not received at Salem hub"],
)
def test_other_negated_wording_is_left_for_a_person(text: str) -> None:
    assert status_code(text) == text


@pytest.mark.parametrize(
    "text",
    [
        # RETURNED is final (bug fixes 2, item 5): a return that has not ended, or one that
        # did not happen, is left for a person, never read as "returned" or "delivered".
        "RTO initiated",
        "Return requested by consignee",
        "RTO in transit",
        "Returned to hub",
        "Shipment not returned to shipper",
        "Could not be returned to origin",
        "RTO out for delivery",
    ],
)
def test_a_return_that_has_not_ended_is_left_for_a_person(text: str) -> None:
    assert status_code(text) == text


def test_wording_that_is_not_recognized_is_passed_on_for_a_person_to_map() -> None:
    assert status_code("RPS has been closed Successfully") == "RPS has been closed Successfully"
    assert len(status_code("x" * 500)) == 200


def test_a_place_keeps_the_providers_wording() -> None:
    location = place("  Tirupur   Hub ")
    assert location is not None
    assert (location.city, location.country, location.raw) == ("Tirupur Hub", "IN", "Tirupur Hub")
    assert place("") is None
    assert place(None) is None


# ----------------------------------------------------------------------------- history table

PAGE = """
<html><body>
<table><tr><td>Home</td><td>Contact</td></tr></table>
<h3>LR 12345</h3>
<table class="grid">
  <tr><th>Sl</th><th>Date</th><th>Time</th><th>Branch</th><th>Status</th></tr>
  <tr><td>2</td><td>26-11-2026</td><td>10:30</td><td>Chennai</td><td>Delivered</td></tr>
  <tr><td>1</td><td>25-11-2026</td><td>14:05</td><td>Tirupur</td><td>Booked</td></tr>
  <tr><td colspan="5">End of history</td></tr>
</table>
</body></html>
"""


def test_the_table_with_a_date_and_a_status_column_is_read_oldest_first() -> None:
    events = history_events(PAGE)
    assert [(e.raw_status, e.raw_description) for e in events] == [
        ("booked", "Booked"),
        ("delivered", "Delivered"),
    ]
    assert events[0].occurred_at == AFTERNOON, "date and time columns are joined"
    assert events[1].location is not None
    assert events[1].location.city == "Chennai"


def test_a_table_without_a_time_or_place_column_still_yields_events() -> None:
    page = (
        "<table><tr><td>Booking Date</td><td>Remarks</td></tr>"
        "<tr><td>25/11/2026</td><td>In transit</td></tr></table>"
    )
    (event,) = history_events(page)
    assert (event.raw_status, event.location) == ("in-transit", None)


def test_of_several_dated_tables_the_one_with_the_most_rows_is_the_history() -> None:
    # A booking summary with a date and a status sits above the scans (bug fixes 2, item 5).
    page = (
        "<table><tr><th>Booking Date</th><th>Status</th></tr>"
        "<tr><td>24/11/2026</td><td>Booked</td></tr></table>"
        "<table><tr><th>Date</th><th>Activity</th><th>Location</th></tr>"
        "<tr><td>24/11/2026</td><td>Picked up</td><td>Tirupur</td></tr>"
        "<tr><td>25/11/2026</td><td>In transit</td><td>Salem</td></tr>"
        "<tr><td>26/11/2026</td><td>Delivered</td><td>Chennai</td></tr></table>"
    )
    assert [e.raw_status for e in history_events(page)] == ["picked-up", "in-transit", "delivered"]


def test_a_newest_first_page_keeps_the_real_order_of_scans_of_the_same_day() -> None:
    # The page shows only dates, newest first: the delivery of that day comes after the
    # "out for delivery" of the same day, not before it (bug fixes 2, item 5).
    page = (
        "<table><tr><th>Date</th><th>Status</th></tr>"
        "<tr><td>26/11/2026</td><td>Delivered</td></tr>"
        "<tr><td>26/11/2026</td><td>Out for delivery</td></tr>"
        "<tr><td>25/11/2026</td><td>In transit</td></tr></table>"
    )
    assert [e.raw_status for e in history_events(page)] == ["in-transit", "out-for-delivery", "delivered"]


def test_an_unreadable_summary_table_does_not_hide_the_history() -> None:
    page = (
        "<table><tr><th>Expected date</th><th>Status</th></tr>"
        "<tr><td>soon</td><td>Booked</td></tr></table>"
        "<table><tr><th>Date</th><th>Status</th></tr>"
        "<tr><td>25/11/2026</td><td>In transit</td></tr></table>"
    )
    assert [e.raw_status for e in history_events(page)] == ["in-transit"]


def test_a_list_of_holidays_with_unreadable_dates_does_not_fail_the_page() -> None:
    # Its rows read like no scan: it is not the history, readable or not (bug fixes 3).
    holidays = "".join(f"<tr><td>{day}</td><td>Office closed</td></tr>" for day in
                       ("Diwali", "Pongal", "Holi", "Onam", "Christmas"))  # fmt: skip
    page = (
        f"<table><tr><th>Date</th><th>Description</th></tr>{holidays}</table>"
        "<table><tr><th>Date</th><th>Activity</th></tr>"
        "<tr><td>24/11/2026</td><td>Picked up</td></tr>"
        "<tr><td>25/11/2026</td><td>In transit</td></tr>"
        "<tr><td>26/11/2026</td><td>Delivered</td></tr></table>"
    )
    assert [e.raw_status for e in history_events(page)] == ["picked-up", "in-transit", "delivered"]


def test_a_history_whose_dates_all_changed_format_is_not_replaced_by_the_summary() -> None:
    page = (
        "<table><tr><th>Booking Date</th><th>Status</th></tr>"
        "<tr><td>24/11/2026</td><td>Booked</td></tr></table>"
        "<table><tr><th>Date</th><th>Activity</th></tr>"
        "<tr><td>the 25th</td><td>Picked up</td></tr>"
        "<tr><td>the 26th</td><td>In transit</td></tr></table>"
    )
    with pytest.raises(ParseError):
        history_events(page)


def test_a_history_in_wording_no_pattern_knows_wins_over_a_summary() -> None:
    page = (
        "<table><tr><th>Booking Date</th><th>Status</th></tr>"
        "<tr><td>24/11/2026</td><td>Booked</td></tr></table>"
        "<table><tr><th>Date</th><th>Activity</th></tr>"
        "<tr><td>24/11/2026</td><td>Item Bagged</td></tr>"
        "<tr><td>25/11/2026</td><td>Item Received</td></tr>"
        "<tr><td>26/11/2026</td><td>Bag Opened</td></tr></table>"
    )
    assert [e.raw_status for e in history_events(page)] == ["Item Bagged", "Item Received", "Bag Opened"]


def test_a_summary_as_large_as_a_history_with_an_unreadable_row_does_not_hide_it() -> None:
    page = (
        "<table><tr><th>Date</th><th>Status</th></tr>"
        "<tr><td>24/11/2026</td><td>Booked</td></tr><tr><td>24/11/2026</td><td>Picked up</td></tr></table>"
        "<table><tr><th>Date</th><th>Activity</th></tr>"
        "<tr><td>25/11/2026</td><td>In transit</td></tr>"
        "<tr><td>13 Mar 2024 at 11h</td><td>Delivered</td></tr></table>"
    )
    with pytest.raises(ParseError):
        history_events(page)


def test_a_table_of_charges_is_never_the_history() -> None:
    page = (
        "<table><tr><th>Date</th><th>Description</th><th>Amount</th></tr>"
        "<tr><td>24/11/2026</td><td>Booking charges</td><td>120</td></tr>"
        "<tr><td>24/11/2026</td><td>Booking GST</td><td>21.60</td></tr>"
        "<tr><td>24/11/2026</td><td>Booking fuel surcharge</td><td>10</td></tr></table>"
        "<table><tr><th>Date</th><th>Activity</th></tr>"
        "<tr><td>24/11/2026</td><td>Booked</td></tr><tr><td>25/11/2026</td><td>Item Bagged</td></tr></table>"
    )
    assert [e.raw_status for e in history_events(page)] == ["booked", "Item Bagged"]


def test_a_not_found_page_with_a_list_of_holidays_is_not_found() -> None:
    page = (
        "<p>No record found</p><table><tr><th>Date</th><th>Description</th></tr>"
        "<tr><td>Diwali 1st Nov</td><td>Office closed</td></tr></table>"
    )
    with pytest.raises(ShipmentNotFound):
        history_events(page)


def test_a_column_named_in_charge_is_no_money_column() -> None:
    page = (
        "<table><tr><th>Booking Date</th><th>Current Status</th></tr>"
        "<tr><td>25/11/2026</td><td>Delivered</td></tr></table>"
        "<table><tr><th>Date</th><th>Activity</th><th>Branch In-charge</th></tr>"
        "<tr><td>24/11/2026</td><td>Picked up</td><td>Ravi</td></tr>"
        "<tr><td>25/11/2026</td><td>In transit</td><td>Anil</td></tr>"
        "<tr><td>26/11/2026</td><td>Out for delivery</td><td>Suresh</td></tr></table>"
    )
    assert [e.raw_status for e in history_events(page)] == ["picked-up", "in-transit", "out-for-delivery"]


def test_notices_that_mention_transit_do_not_fail_the_page() -> None:
    notices = "".join(
        f"<tr><td>{day}</td><td>{text}</td></tr>"
        for day, text in (
            ("Nov 10th", "Operations at transit hubs affected"),
            ("Nov 12th", "Diwali holiday"),
            ("Nov 14th", "New branch opened"),
            ("Nov 20th", "Office closed"),
        )
    )
    page = (
        f"<table><tr><th>Date</th><th>Remarks</th></tr>{notices}</table>"
        "<table><tr><th>Date</th><th>Activity</th></tr>"
        "<tr><td>24/11/2026</td><td>Picked up</td></tr>"
        "<tr><td>25/11/2026</td><td>In transit</td></tr>"
        "<tr><td>26/11/2026</td><td>Delivered</td></tr></table>"
    )
    assert [e.raw_status for e in history_events(page)] == ["picked-up", "in-transit", "delivered"]


def test_one_row_in_a_new_date_format_does_not_hide_the_history_behind_a_summary() -> None:
    # The history changed one date's format; the one-row summary above it can still be read.
    # Returning the summary alone would lose the scans without a repair (bug fixes 3).
    page = (
        "<table><tr><th>Booking Date</th><th>Status</th></tr>"
        "<tr><td>24/11/2026</td><td>Booked</td></tr></table>"
        "<table><tr><th>Date</th><th>Activity</th></tr>"
        "<tr><td>24/11/2026</td><td>Picked up</td></tr>"
        "<tr><td>25/11/2026</td><td>In transit</td></tr>"
        "<tr><td>the 26th of November</td><td>Out for delivery</td></tr></table>"
    )
    with pytest.raises(ParseError):
        history_events(page)


@pytest.mark.parametrize(
    "message",
    [
        "No Record Found",
        "No data found for this LR",
        "Invalid LR Number",
        "No tracking information available",
    ],
)
def test_a_page_that_says_it_knows_no_such_shipment_means_not_found(message: str) -> None:
    with pytest.raises(ShipmentNotFound):
        history_events(f"<html><body><form></form><p>{message}</p></body></html>")


@pytest.mark.parametrize(
    "page",
    [
        "",
        "<html><body><form><input name='lrno'></form></body></html>",
        "<table><tr><th>From</th><th>To</th></tr><tr><td>Tirupur</td><td>Chennai</td></tr></table>",
        "<table><tr><th>Date</th><th>Status</th></tr></table>",
    ],
    ids=["empty", "form-only", "no-date-column", "header-only"],
)
def test_a_page_without_a_history_table_is_schema_drift_not_a_guess(page: str) -> None:
    with pytest.raises(SchemaDrift):
        history_events(page)


def test_nothing_on_the_page_is_followed_or_executed() -> None:
    page = PAGE.replace("Delivered", "<script>steal()</script><a href='http://evil.example'>Delivered</a>")
    assert history_events(page)[-1].raw_status == "delivered"
