"""Demo Desk: a general task that is no courier (DAF Phase 13). It contacts nobody.

``summary`` counts the words of a text. ``report`` makes a CSV report from a CSV file of orders
(DAF Phase 15). ``order`` places a pretend order: it asks a person for a
one-time code (123456; anything else is asked again) and cannot be taken back, so it is begun
once. More than 100 of one item is not possible, and the person is told so.
"""

from __future__ import annotations

import hashlib
import hmac
from decimal import Decimal
from typing import Any

from courier_adapter_sdk import (
    JobContext,
    NotPossible,
    SchemaDrift,
    TaskAdapter,
    TaskRequest,
    csv_file,
    otp_required,
)

MOST = 100
REPORT_COLUMNS = ("week_ending", "item", "quantity", "total")
#: A made-up code of a made-up shop.
DEMO_CODE = "123456"


class DemoDeskAdapter(TaskAdapter):
    key = "demo_desk"
    version = "1.1.0"

    async def run(self, request: TaskRequest, ctx: JobContext) -> dict[str, Any]:
        if request.name == "summary":
            text = request.inputs["text"]
            words = text.split()
            return {
                "words": len(words),
                "characters": len(text),
                "longest_word": max(words, key=len, default=""),
            }
        if request.name == "order":
            if request.inputs["quantity"] > MOST:
                raise NotPossible(f"The desk sells at most {MOST} of one item.")
            raise otp_required("Enter the code sent to your phone.", session={"asked": 1})
        if request.name == "report":
            return await self._report(request, ctx)
        raise SchemaDrift("this adapter does not know the request")

    async def _report(self, request: TaskRequest, ctx: JobContext) -> dict[str, Any]:
        """Reads the orders the person gave and gives back a CSV file: one line for each item."""
        given = await ctx.read_file(request.inputs["orders"])
        week = request.inputs["week_ending"]
        rows = given.rows()
        items: dict[str, tuple[int, Decimal]] = {}
        for number, row in enumerate(rows, 2):
            try:
                item = row["item"].strip()
                quantity, price = int(row["quantity"]), Decimal(row["price"])
                if not price.is_finite() or abs(price) > 10**9 or abs(quantity) > 10**9:
                    raise ValueError
            except (KeyError, ValueError, ArithmeticError):
                # The line only: what stands in it is the person's.
                raise NotPossible(
                    f"Line {number} of the orders is not an item, a whole quantity and a price."
                ) from None
            count, total = items.get(item, (0, Decimal(0)))
            items[item] = (count + quantity, total + quantity * price)
        lines = [[week, item, count, f"{total:.2f}"] for item, (count, total) in sorted(items.items())]
        report = csv_file(REPORT_COLUMNS, lines or [[week, "(no orders)", 0, "0.00"]])
        # With no orders there is nothing to report on: the desk makes a page that says so.
        ctx.give_file("report_csv", f"orders-{week}.csv", report, generated=not items)
        total = sum((t for _, t in items.values()), Decimal(0))
        return {"lines": len(rows), "total": float(round(total, 2))}

    async def run_resumed(
        self, request: TaskRequest, ctx: JobContext, session: dict[str, Any], response: Any
    ) -> dict[str, Any]:
        if not isinstance(response, str) or not hmac.compare_digest(response.encode(), DEMO_CODE.encode()):
            raise otp_required("That code was not right. Enter the code again.", session={"asked": 2})
        ctx.point_of_no_return()
        seed = f"{ctx.job_id}:{request.inputs['item']}".encode()
        return {
            "confirmation": "DD-" + hashlib.sha256(seed).hexdigest()[:8].upper(),
            "item": request.inputs["item"],
            "quantity": request.inputs["quantity"],
        }
