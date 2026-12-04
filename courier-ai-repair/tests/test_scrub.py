from __future__ import annotations

import json

from ai_repair.scrub import scrub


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
