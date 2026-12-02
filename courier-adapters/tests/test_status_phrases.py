"""Status wording as Indian couriers write it, and what status_code makes of it.

A list every change to adapters/india.py must pass (bug fixes 3). It holds the wording a fix
is about and the wording next to it: an in-progress or negated form of a final status must
never come out final. RETURNED and DELIVERED stop all lookups of a shipment, so when in doubt
the text is passed on as written, for a person to map.
"""

from __future__ import annotations

import pytest

from adapters.india import status_code

FINAL_RETURN = [
    "Returned to shipper",
    "RETURNED TO SENDER",
    "Shipment returned to the consignor",
    "Returned back to seller",
    "Returned to shipper successfully",
    "Returned to shipper on 26-11-2026 10:15",
    "Delivery failed, returned to shipper",
    "RTO Delivered",
    "RTO delivered on 26 Nov 2026",
    "Return to origin delivered",
    "Returned to origin - delivered",
    "RTO delivered to shipper",
    "RTO - Delivered",
    "Return delivered",
    "Return completed",
    "Return received by shipper",
    "Delivered back to the consignor",
    "R.T.O. Delivered",
    "RTS Delivered",
    "Returned to shipper - delivered",
    "Shipment has been returned to shipper",
    "Undelivered - returned to shipper",
]

RETURN_NOT_ENDED = [
    # The process, not its end.
    "Return to origin initiated",
    "Return To Origin",
    "Return to origin - in transit",
    "Return to shipper in progress",
    "Return to sender pending",
    "Return to seller scheduled",
    "RTO initiated",
    "RTO in transit",
    "RTO out for delivery",
    "RTO - Intransit",
    "RTO marked",
    "Return requested by consignee",
    "Return approved",
    "Return pickup scheduled",
    # "Origin" is often the origin hub, with the parcel still on its way back.
    "Returned to Origin",
    "Delivery failed, returned to origin",
    "Delivered to origin",
    "Delivered to Origin Hub",
    "Returned to origin DC",
    "Returned to origin Mumbai_HB",
    # A step on the way back, after the ended form.
    "Returned to origin - OFD",
    "Returned to origin - dispatched to Mumbai",
    "Returned to origin - arrived at Delhi DC",
    "Returned to shipper - arrived at Delhi DC",
    "Returned to shipper - received at Delhi gateway",
    "Returned to shipper - forwarded",
    "Returned to sender - in scan",
    "Returned to shipper - RTO Intransit",
    "Returned to shipper - awaiting delivery to shipper",
    "Returned to shipper. Shipment will be delivered to shipper soon",
    "Returned to shipper - on hold",
    "RTO delivered to hub",
    # A place on the way back.
    "Shipment returned to origin hub",
    "Returned to origin facility",
    "Returned to Origin Branch",
    "Returned to hub",
    "Return delivered to hub",
    "Delivered back to shipper hub",
    # Still to come, or only in part.
    "Will be returned to shipper",
    "Shipment to be returned to shipper",
    "Being returned to shipper",
    "Scheduled to be returned to shipper",
    "Expected to be returned to shipper on 12 Mar",
    "If not delivered in 3 days, will be returned to shipper",
    "Will be RTO delivered",
    "Partially returned to shipper",
    "1 of 2 pieces returned to shipper",
    "Returned to shipper at Mumbai",
    # Negated, failed or cancelled.
    "Return not delivered to shipper",
    "RTO not yet delivered to shipper",
    "Return to origin not completed",
    "Return to shipper failed",
    "Shipment not returned to shipper",
    "Could not be returned to origin",
    "RTO delivery attempted",
    "Returned to shipper - cancelled",
    "Returned to shipper, reattempt requested",
]

NOT_DELIVERED_YET = [
    "Will be delivered tomorrow",
    "Partially delivered",
    "1 of 2 pieces delivered",
    "Delivered to courier partner",
    "Delivered to 3PL",
    "Delivered to seller",
    "Partly delivered",
    "2/3 pieces delivered",
    "Delivered (1/2)",
    "Shipment delivered at Delhi hub",
    "Delivered to senders address",
    "Mis-delivered",
    "Delivered to wrong address",
    "Delivered to incorrect consignee",
    "Delivered to Delivery Centre",
    "Delivered to destination branch",
    "Delivered to post office",
    "Delivered to India Post",
    "Delivered to connecting carrier",
    "Delivered to co-loader",
    "Delivered to franchisee",
]

OTHER = [
    ("Delivered to hub", "Delivered to hub"),
    ("Delivered to Delhi DC", "Delivered to Delhi DC"),
    ("Delivered", "delivered"),
    ("Delivered to consignee at office", "delivered"),
    ("Delivered 12/11", "delivered"),
    ("Delivered on 25/11/2026 10:15", "delivered"),
    ("Shipment Delivered - 26/11/2026 14:02 IST", "delivered"),
    ("Delivered to Mr Sharma, Station Road", "delivered"),
    ("Shipment delivered to consignee", "delivered"),
    ("Could not be delivered", "undelivered"),
    ("Delivery attempted - customer not available", "undelivered"),
    ("Not yet delivered", "in-transit"),
    ("Out for delivery", "out-for-delivery"),
    ("Arrived at Salem hub", "in-transit"),
    ("In transit", "in-transit"),
    ("Picked up", "picked-up"),
    ("Shipment booked", "booked"),
]


@pytest.mark.parametrize("text", FINAL_RETURN)
def test_a_return_that_ended_is_returned(text: str) -> None:
    assert status_code(text) == "returned"


@pytest.mark.parametrize("text", RETURN_NOT_ENDED)
def test_a_return_that_has_not_ended_is_never_final(text: str) -> None:
    code = status_code(text)
    assert code not in ("returned", "delivered"), text
    assert code == text, "passed on as written, for a person to map"


@pytest.mark.parametrize(("text", "code"), OTHER)
def test_the_other_codes_are_unchanged(text: str, code: str) -> None:
    assert status_code(text) == code


@pytest.mark.parametrize("text", NOT_DELIVERED_YET)
def test_a_delivery_not_done_or_not_to_the_recipient_is_never_final(text: str) -> None:
    assert status_code(text) == text
