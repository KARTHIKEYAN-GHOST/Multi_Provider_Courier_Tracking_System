"""Bug fixes 7a: a page that lists the newest scan first keeps the real order of two scans of
one minute (the parsers sorted by time only, which kept the page's reversed order)."""

from __future__ import annotations

from adapters.demosite.parser import parse_tracking_page


def _row(when: str, status: str) -> str:
    return (
        f'<tr><td class="when">{when}</td><td class="status">{status}</td>'
        '<td class="note"></td><td class="place">Chennai</td></tr>'
    )


def test_scans_of_one_minute_on_a_newest_first_page_keep_their_real_order() -> None:
    newest_first = (
        '<table id="history"><tbody>'
        + _row("02 Dec 2026, 18:00 IST", "Delivered")
        + _row("02 Dec 2026, 09:00 IST", "Out for delivery")
        + _row("02 Dec 2026, 09:00 IST", "Arrived at hub")
        + "</tbody></table>"
    )
    statuses = [event.raw_status for event in parse_tracking_page(newest_first)]
    assert statuses == ["Arrived at hub", "Out for delivery", "Delivered"]


def test_an_oldest_first_page_is_kept_as_it_is() -> None:
    oldest_first = (
        '<table id="history"><tbody>'
        + _row("02 Dec 2026, 09:00 IST", "Arrived at hub")
        + _row("02 Dec 2026, 09:00 IST", "Out for delivery")
        + _row("02 Dec 2026, 18:00 IST", "Delivered")
        + "</tbody></table>"
    )
    statuses = [event.raw_status for event in parse_tracking_page(oldest_first)]
    assert statuses == ["Arrived at hub", "Out for delivery", "Delivered"]
