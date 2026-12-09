from __future__ import annotations

import json

import pytest

from ai_repair.scrub import scrub, scrub_all, scrub_text


def test_the_tracking_number_emails_and_phone_numbers_are_replaced() -> None:
    page = "<td>LR99887</td><p>Call +91 98765 43210 or 9876543210, mail Ravi.K@sbtl.co.in (lr99887)</p>"
    cleaned = scrub(page, "LR99887")
    assert cleaned == (
        "<td>TRACKING0001</td><p>Call 9000000000 or 9000000000, mail person@example.com (TRACKING0001)</p>"
    )


def test_json_stays_json_and_other_numbers_are_left_alone() -> None:
    body = {"awb": "1234567890123", "scans": [{"contact": "a@b.in", "pin": 641604, "ref": "AB9876543210"}]}
    cleaned = scrub(body, "1234567890123")
    assert cleaned == {
        "awb": "TRACKING0001",
        "scans": [{"contact": "person@example.com", "pin": 641604, "ref": "AB9876543210"}],
    }
    assert "1234567890123" not in json.dumps(cleaned)


def test_a_very_short_tracking_number_is_not_used_as_a_pattern() -> None:
    assert scrub("status 12 of 12", "12") == "status 12 of 12"


# ---------------------------------------------------- bug fixes 7c: names and street addresses


def test_labelled_names_and_addresses_in_a_page_are_replaced() -> None:
    page = (
        "<table><tr><td>Consignee Name</td><td>Ravi Kumar</td></tr>"
        "<tr><th>Delivery Address</th><td><b>12, 4th Cross, Indiranagar</b></td></tr></table>"
        "<p>Received by: Lakshmi S</p><dl><dt>Shipper</dt><dd>Anand Traders</dd></dl>"
        "<span>Signed by:</span> <span>R. Kumar</span>"
    )
    assert scrub(page) == (
        "<table><tr><td>Consignee Name</td><td>Person Name</td></tr>"
        "<tr><th>Delivery Address</th><td><b>1 Example Street</b></td></tr></table>"
        "<p>Received by: Person Name</p><dl><dt>Shipper</dt><dd>Person Name</dd></dl>"
        "<span>Signed by:</span> <span>Person Name</span>"
    )


def test_what_only_looks_like_a_label_is_left_alone() -> None:
    page = (
        # A header row of labels; the people are in the rows below (not recognized).
        "<tr><th>Shipper</th><th>Consignee</th><th>Address</th></tr>"
        # A status that names no one, and labels with nothing to hide.
        "<td>Delivered to consignee</td><td>Receiver: -</td><p>Address: NA</p>"
        # A word that only contains a label.
        "<td>Consignee-wise report</td><td>Senders</td><td>Dispatched</td>"
    )
    assert scrub(page) == page


def test_plain_text_lines_are_scrubbed_up_to_their_end() -> None:
    text = "Status: Delivered\nReceived by: Meena R\nDelivered to: Gate security\nRemarks: none"
    assert scrub(text) == (
        "Status: Delivered\nReceived by: Person Name\nDelivered to: Person Name\nRemarks: none"
    )


def test_person_and_address_fields_in_json_are_replaced() -> None:
    body = {
        "awb": "AB123",
        "consignee_name": "Ravi Kumar",
        "address": "12 MG Road",
        "receiver": {"name": "Lakshmi", "address_line1": "Flat 4B", "city": "Chennai", "pincode": 600001},
        "Delivery-Address": "Plot 7, Sector 5",
        "events": [
            {"status": "Delivered", "name": "Delivered", "address": "Chennai Hub", "received_by": "Meena"},
        ],
        "hub": {"name": "Chennai Hub", "address": "Guindy"},
        "email_address": "x",
        "ip_address": "10.0.0.1",
    }
    assert scrub(body) == {
        "awb": "AB123",
        "consignee_name": "Person Name",
        "address": "1 Example Street",
        "receiver": {
            "name": "Person Name",
            "address_line1": "1 Example Street",
            "city": "Chennai",
            "pincode": 600001,
        },
        "Delivery-Address": "1 Example Street",
        # In an event, a "name" is a status and a bare "address" is the hub's.
        "events": [
            {
                "status": "Delivered",
                "name": "Delivered",
                "address": "Chennai Hub",
                "received_by": "Person Name",
            },
        ],
        "hub": {"name": "Chennai Hub", "address": "Guindy"},
        "email_address": "x",
        "ip_address": "10.0.0.1",
    }


def test_a_hostile_page_takes_no_long_to_scrub() -> None:
    import time

    page = ("Consignee: " + "a" * 150 + " ") * 2000 + "<td>Receiver</td>" * 5000 + "Address:" * 20000
    started = time.monotonic()
    scrub(page)
    assert time.monotonic() - started < 2.0


def test_html_inside_json_text_never_breaks_the_document_or_loses_fields() -> None:
    assert scrub({"a": "<td>Receiver</td><td>Ravi"}) == {"a": "<td>Receiver</td><td>Person Name"}
    assert scrub({"a": "<td>Receiver</td><td>Ravi", "b": "x<y"}) == {
        "a": "<td>Receiver</td><td>Person Name",
        "b": "x<y",
    }
    # A name after a line break inside a text of the document is found too.
    assert scrub({"note": "Delivered.\nReceived by: Ravi"}) == {
        "note": "Delivered.\nReceived by: Person Name"
    }


def test_more_ways_a_page_labels_a_name() -> None:
    page = (
        "<p>Receiver Name - Ravi</p>"
        "<span>Recipient</span>: <span>Anand</span>"
        '<td>Address:</td><td><a href="/x">12 MG Road</a></td>'
        "\n    Received by: Meena\n"
    )
    assert scrub(page) == (
        "<p>Receiver Name - Person Name</p>"
        "<span>Recipient</span>: <span>Person Name</span>"
        '<td>Address:</td><td><a href="/x">1 Example Street</a></td>'
        "\n    Received by: Person Name\n"
    )


def test_a_header_row_of_cells_is_left_alone() -> None:
    row = (
        "<tr><td>Address</td><td>Pincode</td><td>Received By</td><td>Date</td>"
        "<td>Shipper</td><td>Origin</td></tr>"
    )
    assert scrub(row) == row


def test_pages_made_to_be_slow_are_scrubbed_in_time() -> None:
    import time

    for page in (
        "Address:<td \n" * 30_000,  # tags never closed
        (">Address: x" + " " * 1000 + "y") * 400,  # long runs of spaces after a value
        "<td>Receiver</td>" * 20_000 + "Consignee:" * 40_000,
        "a" * 1_000_000,  # a long run of an e-mail address's characters, without "@"
        "a." * 500_000,
    ):
        started = time.monotonic()
        scrub(page)
        assert time.monotonic() - started < 2.0, page[:30]


def test_the_tracking_number_next_to_a_label_stays_its_placeholder() -> None:
    assert (
        scrub("<td>Consignee</td><td>AB123456</td>", "AB123456") == "<td>Consignee</td><td>TRACKING0001</td>"
    )


# ------------------------------------------------- bug fixes 9: numbers and more phone forms


def test_a_tracking_number_or_phone_sent_as_a_json_number_is_replaced() -> None:
    body = {
        "awb": 1234567890123,
        "padded": 12345678,
        "mobile": 9876543210,
        "with_code": 919876543210,
        "as_float": 9876543210.0,
        "scans": [{"pin": 641604, "weight": 1.5, "pieces": 2, "at": 1733300000000, "ok": True}],
    }
    cleaned = scrub(body, "1234567890123")
    assert cleaned["awb"] == "TRACKING0001"
    assert cleaned["mobile"] == 9000000000
    assert isinstance(cleaned["mobile"], int)
    assert cleaned["with_code"] == 9000000000
    assert cleaned["as_float"] == 9000000000.0
    assert isinstance(cleaned["as_float"], float)
    # Neighbours: a pin code, a weight, a count, a time stamp and a flag stay as they are.
    assert cleaned["scans"] == body["scans"]
    assert cleaned["padded"] == 12345678
    assert scrub({"awb": 12345678}, "0012345678") == {"awb": "TRACKING0001"}
    assert json.loads(json.dumps(cleaned)) == cleaned


def test_true_and_false_are_never_taken_for_numbers() -> None:
    assert scrub({"a": True, "b": False}, "1") == {"a": True, "b": False}


def test_more_ways_to_write_an_indian_phone_number() -> None:
    for phone in (
        "022-12345678",
        "011 2345 6789",
        "0422-2345678",
        "04652-234567",
        "+91 22 1234 5678",
        "+91 987-654-3210",
        "987 654 3210",
        "98 76 54 32 10",
        "9876 543 210",
        "+91 98765 43210",
        "09876543210",
    ):
        assert scrub(f"Call {phone} now", None) == "Call 9000000000 now", phone


def test_dates_amounts_and_tracking_numbers_are_not_taken_for_phones() -> None:
    text = (
        "Booked 04-12-2024 09:30:00, delivered 2024-12-05 18:45. Amount Rs. 1,234.50 or 98765.00. "
        "AWB 1234567890123, ref AB9876543210, pin 641604, weight 12.5 kg, pieces 3 of 10, "
        "order 2024120412, invoice 0001234567, 2 2 2 2 2"
    )
    assert scrub(text, None) == text


def test_a_long_page_of_almost_phone_numbers_is_scrubbed_in_time() -> None:
    import time

    for page in ("9 " * 500_000, "0-" * 500_000, "+91 98-7" * 200_000, "98 76 54 32 1x" * 100_000):
        started = time.monotonic()
        scrub(page)
        assert time.monotonic() - started < 2.0, page[:20]


def test_every_number_of_a_task_is_replaced_one_inside_another_whole() -> None:
    body = {"a": "AB1234567", "b": "x AB12345 y", "c": 98123456, "d": "keep 641604"}
    assert scrub_all(body, ["AB12345", None, "AB1234567", "98123456", " "]) == {
        "a": "TRACKING0001",
        "b": "x TRACKING0001 y",
        "c": "TRACKING0001",
        "d": "keep 641604",
    }
    # Without any number it is the plain scrub.
    assert scrub_all("Call 9876543210 about AB12345", []) == "Call 9000000000 about AB12345"


def test_a_tracking_number_shaped_like_a_phone_is_still_the_tracking_placeholder() -> None:
    # Review of bug fixes 9: with two known numbers, the first pass's phone rule took a
    # 10-digit AWB before its own pass could.
    body = {"awb": "9876543210", "n": 9876543210, "t": "Shipment 9876543210 delivered, call 98111 22233"}
    for numbers in (
        ["9876543210", "ABCD12345678901"],
        ["9876543210", "8876543210"],
        ["8876543210", "9876543210"],
    ):
        assert scrub_all(body, numbers) == {
            "awb": "TRACKING0001",
            "n": "TRACKING0001",
            "t": "Shipment TRACKING0001 delivered, call 9000000000",
        }, numbers


def test_a_tracking_number_with_leading_zeros_leaves_small_numbers_alone() -> None:
    assert scrub({"w": 9, "count": 1234}, "0009") == {"w": 9, "count": 1234}
    assert scrub({"w": 1234}, "0001234") == {"w": 1234}
    # A long one still matches without its zeros.
    assert scrub({"awb": 12345678}, "0012345678") == {"awb": "TRACKING0001"}


def test_more_phone_groupings_are_scrubbed() -> None:
    for phone in ("+91 98 765 43210", "98 765 43210", "0-22-1234-5678"):
        assert scrub_text(f"call {phone} now") == "call 9000000000 now", phone
    # Ordinary numbers stay.
    for text in ("weight 12.5 kg", "AWB 1234567890123", "on 04-12-2026 at 10:15", "Rs 4,500"):
        assert scrub_text(text) == text


def test_a_sample_holding_ind_67101_a_in_three_encodings_is_scrubbed_in_all() -> None:
    page = (
        '<a href="/t?n=IND%2067101%2FA">IND 67101/A</a> <a href="/t?n=IND+67101%2Fa">x</a> '
        "<b>IND-67101-A</b> &lt;IND 67101/A&gt;"
    )
    cleaned = scrub(page, "IND 67101/A")
    assert "67101" not in cleaned, cleaned
    assert cleaned.count("TRACKING0001") == 5, cleaned


@pytest.mark.parametrize("number", ["#12345678", "12345678/", "(AB1234567)"])
def test_a_number_with_symbols_around_one_part_is_scrubbed_bare_too(number: str) -> None:
    """Review of Phase 7.3: the page shows the number without its "#" or brackets, and the
    bare number went to the model's prompt."""
    core = "".join(ch for ch in number if ch.isalnum())
    cleaned = scrub_text(f"Shipment {core} is in transit; ref {number}", number)
    assert core not in cleaned, cleaned
    assert cleaned.count("TRACKING0001") == 2, cleaned
    # A longer number holding it is another number.
    assert scrub_text(f"Shipment 1{core}1", number) == f"Shipment 1{core}1"


# Phase 9, A15: numbers of any country, and a column of people in a table.
def test_international_phone_numbers_are_scrubbed() -> None:
    text = "Call +44 20 7946 0958 or +1 415 555 0100, ref 1234567."
    scrubbed = scrub_text(text)
    assert "7946" not in scrubbed
    assert "415 555" not in scrubbed
    assert scrubbed.count("9000000000") == 2
    assert "ref 1234567" in scrubbed


def test_a_receiver_column_is_blanked_in_every_row() -> None:
    page = (
        "<table><tr><th>Date</th><th>Status</th><th>Receiver</th></tr>"
        "<tr><td>25-11-2026</td><td>Delivered</td><td>Ravi Kumar</td></tr>"
        "<tr><td>24-11-2026</td><td>Out for delivery</td><td><b>Anita S</b></td></tr>"
        "<tr><td>23-11-2026</td><td>Booked</td><td>-</td></tr></table>"
    )
    scrubbed = scrub_text(page)
    assert "Ravi" not in scrubbed
    assert "Anita" not in scrubbed
    assert scrubbed.count("Person Name") == 2
    # The other columns and the header stay as they were.
    assert "<th>Receiver</th>" in scrubbed
    assert "Out for delivery" in scrubbed
    assert "<td>-</td>" in scrubbed


def test_a_pod_name_column_is_blanked_and_a_table_without_one_is_left_alone() -> None:
    page = "<table><tr><th>POD Name</th></tr><tr><td>Priya</td></tr></table>"
    assert "Priya" not in scrub_text(page)
    plain = "<table><tr><th>Hub</th></tr><tr><td>Chennai Hub</td></tr></table>"
    assert scrub_text(plain) == plain


def test_a_huge_table_is_read_fast() -> None:
    import time

    page = "<table><tr><th>Receiver</th></tr>" + "<tr><td>Name</td></tr>" * 50_000 + "</table>"
    started = time.perf_counter()
    scrubbed = scrub_text(page)
    assert time.perf_counter() - started < 5
    # At most 200 rows of a table are looked at.
    assert scrubbed.count("Person Name") <= 200
