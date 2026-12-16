# The SDK lives in the workers environment this runs in, not in the service's own.
# mypy: disable-error-code="import-not-found,misc,no-any-return"
"""Runs inside the sandbox: the adapter as written looks up a few real tracking numbers.

This file is executed with the workers environment, in the clone, with no network
and no secrets (see ``sandbox.Bubblewrap.converse``). Every HTTP request of the adapter is
handed to the repair service as a message; the service decides whether it may go out, fills
in the stored login and answers with the courier's response (cookies and login values kept
back). The adapter's login is made of placeholders, so its code never holds a secret.

It uses only the standard library, httpx and the SDK, and prints nothing but its messages:
anything else the adapter writes to stdout goes to stderr.

Usage: python trial_harness.py <adapter key> <JSON: {"numbers": [...], "fields": [...], "replay": bool,
"ask": bool}>

With "ask" (Phase 6), a challenge the adapter raises (a one-time code, a CAPTCHA) is put to a
person through the service, at most three times per run: ``{"request": {"ask": {...}}}`` is
answered with ``{"answer": ...}`` (or nothing, when nobody answered), and the adapter's
``resume`` runs in this same process. The answer lives only in a local variable.

With "task" (DAF Phase 14: {"request": ..., "inputs": {...}, "once": bool}) and "timeout_s", a general
task's adapter does that one request instead: its outcome is "done" with the result it returned, or
"last_step" when it reached ``ctx.point_of_no_return()``, where every trial stops. A file of the
example is asked for with ``{"request": {"file": <id>}}``; one the adapter gives back is sent with
``{"request": {"given": {...}}}`` (DAF Phase 15).

With "replay", the service answers every request from a page kept on this machine, not from
the courier (``Trial.replay``), and the stored login is given as placeholders of any field the
adapter asks for: nothing is sent anywhere, so no field is missing.

For events, the lookup also tells the shape of what the adapter read: which fields it filled,
the status codes, and the strings the courier returned (places, descriptions, unmapped
statuses). The service compares the shapes of a real page and its invented copy, and never
lets those strings be committed.
"""

from __future__ import annotations

import asyncio
import base64
import contextlib
import hashlib
import importlib
import inspect
import json
import os
import sys
import threading
import traceback
from typing import Any

#: One lookup may take this long; a courier slower than that is not the adapter's fault.
LOOKUP_TIMEOUT_S = 60.0
#: The most a requester's first result may be (JSON bytes); a larger one is not sent back.
MAX_RESULT_BYTES = 256 * 1024
#: The most one file of a task may be (the Engine's limit).
MAX_FILE_BYTES = 10 * 1024 * 1024
#: The codes adapters.india.status_code reduces wording to.
STATUS_CODES = frozenset(
    {"in-transit", "undelivered", "out-for-delivery", "delivered", "picked-up", "booked", "returned"}
)


def _status_like(text: str, code_of: Any) -> bool:
    """Whether ``text`` is only wording of a status the codes know ("Delivered", "Out for
    delivery"): such words must be in an invented copy too, so they are no real data."""
    return (
        code_of(text) in STATUS_CODES and len(text.split()) <= 4 and not any(char.isdigit() for char in text)
    )


def shape(result: Any, code_of: Any) -> dict[str, Any]:
    """The shape of a result: filled fields, status codes ("other" when unmapped), and the
    strings the courier returned, each at most 200 characters, at most 500 of them."""
    fields: set[str] = set()
    statuses: list[str] = []
    strings: list[str] = []

    def place(prefix: str, location: Any) -> None:
        if location is None:
            return
        fields.add(prefix)
        for name in ("city", "state", "country", "postal_code", "raw"):
            value = getattr(location, name, None)
            if value:
                fields.add(f"{prefix}.{name}")
                strings.append(str(value))

    for event in result.events:
        code = code_of(event.raw_status)
        if code in STATUS_CODES:
            statuses.append(code)
        else:
            statuses.append("other")
            strings.append(str(event.raw_status))
        if event.raw_description:
            fields.add("raw_description")
            if not _status_like(event.raw_description, code_of):
                strings.append(str(event.raw_description))
        place("location", event.location)
    shipment = getattr(result, "shipment", None)
    if shipment is not None:
        for name in ("eta", "weight"):
            if getattr(shipment, name, None) is not None:
                fields.add(f"shipment.{name}")
        place("shipment.origin", shipment.origin)
        place("shipment.destination", shipment.destination)
    return {"fields": sorted(fields), "statuses": statuses, "strings": [text[:200] for text in strings][:500]}


def main() -> int:
    key, config = sys.argv[1], json.loads(sys.argv[2])
    # The messages go out on a copy of stdout; stdout itself now leads to stderr, so that
    # nothing the adapter prints can pass for a message.
    channel = os.fdopen(os.dup(1), "w", buffering=1)
    os.dup2(2, 1)
    sys.stdout = sys.stderr

    import httpx
    import structlog
    from courier_adapter_sdk.base import Adapter, TrackRequest
    from courier_adapter_sdk.context import JobContext, TaskFile
    from courier_adapter_sdk.credentials import CredentialDenied, Secret
    from courier_adapter_sdk.errors import AdapterError, SchemaDrift, ShipmentNotFound
    from courier_adapter_sdk.interventions import NeedsHuman
    from courier_adapter_sdk.saved_logins import SavedLogin

    structlog.configure(logger_factory=structlog.PrintLoggerFactory(file=sys.stderr))
    fields: list[str] = [str(f) for f in config.get("fields", [])]
    task = config["task"] if isinstance(config.get("task"), dict) else None
    timeout_s = float(config.get("timeout_s") or LOOKUP_TIMEOUT_S)
    replaying = config.get("replay") is True
    #: The requesters' own numbers, whose results come back (Phase 9, 0b); never in a replay.
    results_for = set() if replaying else {str(n) for n in config.get("results_for", [])}
    #: The kind each number was given with ("LR", "AWB" ...; 2026-12-10).
    kinds = config.get("kinds") if isinstance(config.get("kinds"), dict) else {}
    #: Questions this run may still put to a person (Phase 6): at most three.
    asks_left = [3 if config.get("ask") is True and not replaying else 0]
    code_of: Any = str  # an adapter tree without status_code: every status counts as unmapped
    with contextlib.suppress(Exception):
        from adapters.india import status_code

        code_of = status_code
    #: Which number is being looked up: the service judges "the courier was unavailable" by
    #: the answers to that number's own requests (bug fixes 4b).
    current = [0]

    #: One question at a time: a page's requests are asked from a thread while the adapter's
    #: own are asked from the event loop; each answer must go to its own question.
    asking = threading.Lock()

    def ask(request: dict[str, Any]) -> dict[str, Any]:
        with asking:
            return _ask(request)

    def _ask(request: dict[str, Any]) -> dict[str, Any]:
        channel.write(json.dumps({"request": {**request, "case": current[0]}}) + "\n")
        line = sys.stdin.readline()
        if not line:
            raise ConnectionError("the repair service stopped answering")
        answer: dict[str, Any] = json.loads(line)
        return answer

    class Forward(httpx.AsyncBaseTransport):
        async def handle_async_request(self, request: httpx.Request) -> httpx.Response:
            body = await request.aread()
            answer = ask(
                {
                    "method": request.method,
                    "url": str(request.url),
                    "headers": [[k, v] for k, v in request.headers.multi_items()],
                    "body": base64.b64encode(body).decode(),
                }
            )
            if "refused" in answer:
                raise httpx.ConnectError(str(answer["refused"]), request=request)
            return httpx.Response(
                int(answer["status"]),
                headers=[(str(k), str(v)) for k, v in answer["headers"]],
                content=base64.b64decode(answer["body"]),
                request=request,
            )

    class TrialBrowserUnavailable(Exception):
        """The browser could not be started here (not installed, no memory)."""

    class TrialBrowser:
        """A browser for an adapter that uses one (Review_1 part 3d). The sandbox has no
        network: every request a page makes is handed to the service like ``Forward``'s (marked
        as the page's own), and the service answers it. Pictures, media and fonts are not
        fetched: they change no text and would use up the trial's requests."""

        def __init__(self) -> None:
            self._playwright: Any = None
            self._browser: Any = None

        async def new_page(self, timeout_s: float) -> tuple[Any, Any]:
            if self._browser is None:
                try:
                    from playwright.async_api import async_playwright

                    self._playwright = await async_playwright().start()
                    self._browser = await self._playwright.chromium.launch(
                        headless=True,
                        env={},
                        args=["--disable-dev-shm-usage", "--disable-gpu", "--disable-quic"],
                    )
                except Exception as error:
                    # The machine's trouble, not the adapter's: said so (2026-12-09).
                    raise TrialBrowserUnavailable(f"{type(error).__name__}: {str(error)[:300]}") from None
            context = await self._browser.new_context(accept_downloads=False, service_workers="block")
            context.set_default_timeout(timeout_s * 1000)
            await context.route("**/*", self._forward)
            return context, await context.new_page()

        async def _forward(self, route: Any) -> None:
            request = route.request
            if request.resource_type in ("image", "media", "font"):
                await route.abort("blockedbyclient")
                return
            message = {
                "method": request.method,
                "url": request.url,
                "headers": [[k, v] for k, v in (await request.all_headers()).items()],
                "body": base64.b64encode(request.post_data_buffer or b"").decode(),
                "browser": True,
            }
            answer = await asyncio.to_thread(ask, message)
            if "refused" in answer:
                await route.abort("blockedbyclient")
                return
            await route.fulfill(
                status=int(answer["status"]),
                headers={str(k): str(v) for k, v in answer["headers"]},
                body=base64.b64decode(answer["body"]),
            )

        async def close(self) -> None:
            for thing, method in ((self._browser, "close"), (self._playwright, "stop")):
                if thing is not None:
                    with contextlib.suppress(Exception):
                        await getattr(thing, method)()

    trial_browser = TrialBrowser()

    class TrialLogins:
        """Saved logins (Phase 8.3) for this run only, in memory: no Redis in the sandbox. An
        adapter that keeps its sign-in signs in once for all the numbers, as in a worker."""

        def __init__(self) -> None:
            self.kept: dict[str, dict[str, str]] = {}

        async def save_login(self, name: str, data: dict[str, str], ttl_s: int) -> None:
            self.kept[name] = dict(data)

        async def load_login(self, name: str) -> dict[str, Any] | None:
            found = self.kept.get(name)
            return dict(found) if found is not None else None

        async def forget_login(self, name: str) -> None:
            self.kept.pop(name, None)

    trial_logins = TrialLogins()

    async def trial_login_digest() -> str | None:
        # As in a worker: only a stored login's sign-in is kept (none without one).
        return "trial-login" if fields or replaying else None

    class LastStep(BaseException):
        """The adapter reached what cannot be taken back. No ``except Exception`` of its own
        catches it: nothing after it runs."""

    class TrialContext(JobContext):
        def point_of_no_return(self) -> None:
            raise LastStep

        async def read_file(self, file: str) -> Any:
            # The person's example file; the service has it from the Engine (DAF Phase 15).
            answer = await asyncio.to_thread(ask, {"file": str(file)})
            if "data" not in answer:
                raise CredentialDenied("the Engine did not hand over the file: it is not this run's")
            return TaskFile(str(answer["name"]), base64.b64decode(answer["data"]))

        async def _hand_over(self) -> None:
            for file, (name, data, generated) in self._given.items():
                if len(data) > MAX_FILE_BYTES:
                    raise SchemaDrift(f"file {file}: the file is larger than 10 MB")
                content = base64.b64encode(data).decode()
                given = {"artifact": file, "name": str(name), "generated": generated, "data": content}
                await asyncio.to_thread(ask, {"given": given})

        def http(self, **options: Any) -> httpx.AsyncClient:
            # Whatever transport the adapter names, its requests go through the service.
            options["transport"] = Forward()
            return super().http(**options)

        async def credentials(self) -> Secret:
            if replaying:
                return AnyField({})
            if not fields:
                raise CredentialDenied("no login is stored for this courier")
            return Secret({name: "{{login." + name + "}}" for name in fields})

    class AnyField(Secret):
        """A replay's login: a placeholder for whatever field the adapter reads."""

        def __getitem__(self, name: str) -> str:
            return "{{login." + str(name)[:40] + "}}"

    def adapter_class() -> type[Adapter]:
        for name in (f"adapters.{key}", f"adapters.{key}.adapter"):
            try:
                module = importlib.import_module(name)
            except ModuleNotFoundError:
                continue
            for value in vars(module).values():
                if (
                    inspect.isclass(value)
                    and issubclass(value, Adapter)
                    and not inspect.isabstract(value)
                    and getattr(value, "key", None) == key
                ):
                    return value
        raise LookupError(f"no adapter class with key {key!r}")

    def question(challenge: Any) -> dict[str, Any]:
        """What the person is asked: the kind, the adapter's prompt, a CAPTCHA's picture and a
        login's fields. Never the session."""
        asked: dict[str, Any] = {"kind": str(challenge.kind), "prompt": str(challenge.prompt)[:500]}
        image = getattr(challenge, "image", None)
        if image is not None:
            asked["picture"] = {"content_type": str(image.content_type), "data": str(image.data)}
        if challenge.fields:
            asked["fields"] = [
                {"name": f.name, "label": f.label, "secret": f.secret} for f in challenge.fields
            ][:8]
        return asked

    async def outcome_of(call: Any, keep: bool = False) -> tuple[dict[str, Any], Any]:
        """The outcome of one ``track`` or ``resume``, and the challenge it raised, if any.
        ``keep``: a requester's own number (Phase 9, 0b): its events and shipment come back as
        the SDK's contract objects, at most ``MAX_RESULT_BYTES``, for the user to see at once."""
        try:
            result = await asyncio.wait_for(call, timeout_s)
            if task is not None:
                kept = result.result
                if len(json.dumps(kept)) > MAX_RESULT_BYTES:
                    return {"outcome": "error", "class": "ResultTooLarge", "message": ""}, None
                return {"outcome": "done", "result": kept}, None
            found = {"outcome": "events", "events": len(result.events), "shape": shape(result, code_of)}
            if result.events:
                # What identifies these events, as a digest (2026-12-09): a made-up number given
                # the very same events as a real one shows a site that answers anything; other
                # events are another shipment. Only the digest leaves this process.
                marks = sorted(
                    json.dumps(
                        [str(e.occurred_at), str(e.raw_status), str(getattr(e.location, "raw", "") or "")]
                    )
                    for e in result.events
                )
                found["print"] = hashlib.sha256("\n".join(marks).encode()).hexdigest()[:32]
            if keep:
                kept = {
                    "events": [
                        e.model_dump(mode="json", by_alias=True, exclude_none=True) for e in result.events
                    ],
                    "shipment": (
                        result.shipment.model_dump(mode="json", by_alias=True, exclude_none=True)
                        if result.shipment is not None
                        else None
                    ),
                }
                if len(json.dumps(kept)) <= MAX_RESULT_BYTES:
                    found["result"] = kept
                else:
                    found["result_too_large"] = True
            return found, None
        except LastStep:
            return {"outcome": "last_step"}, None
        except ShipmentNotFound:
            return {"outcome": "not_found"}, None
        except NeedsHuman as asked:
            return {"outcome": "person", "kind": str(asked.challenge.kind)}, asked.challenge
        except AdapterError as error:
            return {"outcome": "error", "class": type(error).__name__, "message": str(error)[:300]}, None
        except TimeoutError:
            return {"outcome": "error", "class": "Timeout", "message": "the lookup took too long"}, None
        # As in the worker (courier_adapter_sdk.errors.describe): the HTTP client's own network
        # failures mean the courier could not be reached, not that the adapter is wrong.
        except httpx.TimeoutException as error:
            return {"outcome": "error", "class": "NetworkTimeout", "message": type(error).__name__}, None
        except httpx.TransportError as error:
            return {"outcome": "error", "class": "NetworkConnectError", "message": type(error).__name__}, None
        except Exception as error:
            trace = "".join(traceback.format_exception(error))
            return {
                "outcome": "crash", "class": type(error).__name__,
                "message": str(error)[:300], "trace": trace[-1500:],
            }, None  # fmt: skip

    async def look_up(adapter: Adapter, number: str) -> dict[str, Any]:
        ctx = TrialContext(
            job_id="trial", attempt=1, execution_id="trial", delivery_count=0,
            correlation_id="trial", log=structlog.get_logger().bind(),
            _browser=trial_browser if getattr(adapter, "uses_browser", False) is True else None,
        )  # fmt: skip
        ctx.saved_login = SavedLogin(trial_logins, b"t" * 32, "trial", trial_login_digest, ctx.log)
        # The kind the user said the number is, as a worker sends it (2026-12-10). Never
        # "person_waiting" or "details": the trial checks the basic result, which asks nobody.
        kind = kinds.get(number)
        params: dict[str, Any] = {"number_type": kind} if isinstance(kind, str) else {}
        if task is not None:
            params["task"] = task
        request = TrackRequest(provider_code=key, tracking_number=number, params=params)
        keep = number in results_for
        try:
            outcome, challenge = await outcome_of(adapter.track(request, ctx), keep)
            answered = False
            while challenge is not None and asks_left[0] > 0:
                asks_left[0] -= 1
                reply = await asyncio.to_thread(ask, {"ask": question(challenge)})
                if "answer" not in reply:
                    break
                answered = True
                # Only here, passed straight on: never printed, stored or sent back.
                outcome, challenge = await outcome_of(
                    adapter.resume(request, ctx, challenge.session, reply.pop("answer")), keep
                )
                del reply
            if answered:
                outcome["answered"] = True
            return outcome
        finally:
            await ctx._close(5.0)

    async def run_all() -> list[dict[str, Any]]:
        adapter = adapter_class()()
        await adapter.startup()
        try:
            outcomes = []
            for i, number in enumerate(config.get("numbers", []), 1):
                current[0] = i
                outcomes.append(await look_up(adapter, str(number)))
                # Each lookup's outcome as soon as it ended: a run stopped later (its time up)
                # still says which number it was at (2026-12-09).
                ask({"progress": outcomes[-1]})
            return outcomes
        finally:
            await adapter.shutdown()
            await trial_browser.close()

    try:
        outcomes: Any = asyncio.run(run_all())
    except Exception as error:
        trace = "".join(traceback.format_exception(error))
        outcomes = {"crash": f"{type(error).__name__}: {str(error)[:300]}", "trace": trace[-1500:]}
    channel.write(json.dumps({"result": outcomes}) + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
