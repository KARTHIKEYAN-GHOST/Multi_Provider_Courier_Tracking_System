"""Demo Desk: a general task that is no courier (DAF Phase 13). It contacts nobody.

``summary`` counts the words of a text. ``order`` places a pretend order: it asks a person for a
one-time code (123456; anything else is asked again) and cannot be taken back, so it is begun
once. More than 100 of one item is not possible, and the person is told so.
"""

from __future__ import annotations

import hashlib
import hmac
from typing import Any

from courier_adapter_sdk import (
    JobContext,
    NotPossible,
    SchemaDrift,
    TaskAdapter,
    TaskRequest,
    otp_required,
)

MOST = 100
#: A made-up code of a made-up shop.
DEMO_CODE = "123456"


class DemoDeskAdapter(TaskAdapter):
    key = "demo_desk"
    version = "1.0.0"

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
        raise SchemaDrift("this adapter does not know the request")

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
