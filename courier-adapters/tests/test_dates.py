"""Phase 9, A3 + A4: the dates couriers print are read into a UTC time and a precision."""

from __future__ import annotations

import contextlib
import time as clock
from datetime import UTC, datetime
from typing import ClassVar

import pytest

from courier_adapter_sdk import ParseError, TrackingEvent
from courier_adapter_sdk.dates import When, event, read_when, undated_event

NOW = datetime(2027, 1, 2, 10, 0, tzinfo=UTC)


def utc(year: int, month: int, day: int, hour: int = 0, minute: int = 0, second: int = 0) -> datetime:
    return datetime(year, month, day, hour, minute, second, tzinfo=UTC)


@pytest.mark.parametrize(
    ("text", "expected"),
    [
        ("2026-11-25T14:30:00Z", When(utc(2026, 11, 25, 14, 30), "exact")),
        ("2026-11-25 14:30:05", When(utc(2026, 11, 25, 9, 0, 5), "exact")),
        ("2026-11-25", When(utc(2026, 11, 24, 18, 30), "date")),
        ("25-11-2026 14:30", When(utc(2026, 11, 25, 9, 0), "exact")),
        ("25/11/26", When(utc(2026, 11, 24, 18, 30), "date")),
        ("25.11.2026", When(utc(2026, 11, 24, 18, 30), "date")),
        ("25 Nov 2026", When(utc(2026, 11, 24, 18, 30), "date")),
        ("25th Nov", When(utc(2026, 11, 24, 18, 30), "date")),
        ("Nov 25, 2026", When(utc(2026, 11, 24, 18, 30), "date")),
        ("November 25", When(utc(2026, 11, 24, 18, 30), "date")),
        ("25-Nov", When(utc(2026, 11, 24, 18, 30), "date")),
        ("14:30 25-11-2026", When(utc(2026, 11, 25, 9, 0), "exact")),
        ("25 Nov 2026 2:30 PM", When(utc(2026, 11, 25, 9, 0), "exact")),
        ("25 Nov 2026 1430 hrs", When(utc(2026, 11, 25, 9, 0), "exact")),
        ("25 Nov 2026 1430hrs", When(utc(2026, 11, 25, 9, 0), "exact")),
        ("25 Nov 2026 14.30", When(utc(2026, 11, 25, 9, 0), "exact")),
        ("25 Nov 2026 14:30:05", When(utc(2026, 11, 25, 9, 0, 5), "exact")),
        # A relative time is a day only: sites round it differently on each lookup.
        ("2 hours ago", When(utc(2027, 1, 1, 18, 30), "date")),
        ("30 min ago", When(utc(2027, 1, 1, 18, 30), "date")),
        ("3 days ago", When(utc(2026, 12, 29, 18, 30), "date")),
        ("yesterday 10:30", When(utc(2027, 1, 1, 5, 0), "exact")),
        ("today", When(utc(2027, 1, 1, 18, 30), "date")),
        ("1764062400", When(utc(2025, 11, 25, 9, 20), "exact")),
        ("1764062400000", When(utc(2025, 11, 25, 9, 20), "exact")),
        ("25-11-2026 14:30 +0100", When(utc(2026, 11, 25, 13, 30), "exact")),
    ],
)
def test_every_spelling_a_courier_uses_is_read(text: str, expected: When) -> None:
    assert read_when(text, now=NOW) == expected


def test_03_12_is_3_december_day_first_and_12_march_month_first() -> None:
    assert read_when("03/12", order="DMY", now=NOW).at == utc(2026, 12, 2, 18, 30)
    assert read_when("03/12", order="MDY", now=NOW).at == utc(2026, 3, 11, 18, 30)
    assert read_when("2026/03/12", order="DMY", now=NOW).at == utc(2026, 3, 11, 18, 30)


def test_30_dec_read_on_2_january_is_last_year() -> None:
    assert read_when("30 Dec 18:00", now=NOW).at == utc(2026, 12, 30, 12, 30)
    # Two days ahead is still this year's (a courier's clock a little ahead).
    assert read_when("4 Jan", now=NOW).at.year == 2027


def test_a_cet_time_is_not_read_as_ist() -> None:
    assert read_when("25 Nov 2026 14:30 CET", now=NOW).at == utc(2026, 11, 25, 13, 30)
    assert read_when("25 Nov 2026 14:30 IST", now=NOW).at == utc(2026, 11, 25, 9, 0)


def test_z_wins_over_the_adapters_zone() -> None:
    assert read_when("2026-11-25T14:30:00Z", tz="Asia/Kolkata", now=NOW).at == utc(2026, 11, 25, 14, 30)
    assert read_when("2026-11-25 14:30", tz="UTC", now=NOW).at == utc(2026, 11, 25, 14, 30)


def test_1999_and_dates_far_ahead_are_undated() -> None:
    assert read_when("25 Nov 1999", now=NOW) == When(NOW, "none")
    assert read_when("25 Nov 2027", now=NOW) == When(NOW, "none")


@pytest.mark.parametrize("text", ["", "soon", "32/13/2026", "25 Nov 2026 25:99", "31 Feb 2026", "AB12"])
def test_text_that_is_no_date_is_a_parse_error(text: str) -> None:
    with pytest.raises(ParseError):
        read_when(text, now=NOW)


def test_a_10_000_character_date_is_refused_fast() -> None:
    started = clock.perf_counter()
    for hostile in ("1" * 10_000, "25 " * 3_400, "nov " * 2_500):
        with pytest.raises(ParseError):
            read_when(hostile, now=NOW)
    assert clock.perf_counter() - started < 0.5


def test_a_hostile_100_character_text_is_read_fast() -> None:
    started = clock.perf_counter()
    for hostile in ("1-" * 50, "25 nov " * 14, "1:2" * 33, "9" * 99 + "z"):
        with contextlib.suppress(ParseError):
            read_when(hostile, now=NOW)
    assert clock.perf_counter() - started < 0.5


class _Courier:
    date_order: ClassVar[str] = "MDY"
    timezone: ClassVar[str] = "America/New_York"


def test_an_event_is_dated_the_way_the_adapters_courier_writes_dates() -> None:
    made = event("Delivered", "11/25/2026", adapter=_Courier, now=NOW, raw_description="At door")
    assert made.time_precision == "date"
    assert made.occurred_at == utc(2026, 11, 25, 5, 0)
    assert made.raw_description == "At door"


def test_an_undated_event_is_marked_none_and_dated_when_read() -> None:
    made = undated_event("In transit", now=NOW)
    assert (made.time_precision, made.occurred_at) == ("none", NOW)


def test_an_exact_event_is_sent_as_before_and_a_dated_one_says_so() -> None:
    plain = TrackingEvent(raw_status="X", occurred_at=NOW)
    assert "time_precision" not in plain.model_dump(mode="json")
    dated = TrackingEvent(raw_status="X", occurred_at=utc(2026, 11, 24, 18, 30), time_precision="date")
    assert dated.model_dump(mode="json")["time_precision"] == "date"


def test_a_date_only_event_with_seconds_is_refused() -> None:
    with pytest.raises(ValueError, match="whole minute"):
        TrackingEvent(raw_status="X", occurred_at=utc(2026, 11, 24, 18, 30, 5), time_precision="date")


def test_a_relative_time_read_twice_gives_one_event_key() -> None:
    """Review of Phase 9: "2 hours ago" at 10:30 and "4 hours ago" at 12:10 are the same event;
    read to the minute they were two, and each lookup withdrew the other."""
    first = read_when("2 hours ago", now=utc(2027, 1, 2, 5, 0))
    later = read_when("4 hours ago", now=utc(2027, 1, 2, 6, 40))
    assert first == later
    assert first.precision == "date"
