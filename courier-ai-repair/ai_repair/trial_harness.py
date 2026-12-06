# The SDK lives in the courier-adapters environment this runs in, not in the service's own.
# mypy: disable-error-code="import-not-found,misc,no-any-return"
"""Runs inside the sandbox: the adapter as written looks up a few real tracking numbers.

This file is executed with the courier-adapters environment, in the clone, with no network
and no secrets (see ``sandbox.Bubblewrap.converse``). Every HTTP request of the adapter is
handed to the repair service as a message; the service decides whether it may go out, fills
in the stored login and answers with the courier's response (cookies and login values kept
back). The adapter's login is made of placeholders, so its code never holds a secret.

It uses only the standard library, httpx and the SDK, and prints nothing but its messages:
anything else the adapter writes to stdout goes to stderr.

Usage: python trial_harness.py <adapter key> <JSON: {"numbers": [...], "fields": [...]}>
"""

from __future__ import annotations

import asyncio
import base64
import contextlib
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
    from courier_adapter_sdk.context import JobContext
    from courier_adapter_sdk.credentials import CredentialDenied, Secret
    from courier_adapter_sdk.errors import AdapterError, ShipmentNotFound
    from courier_adapter_sdk.interventions import NeedsHuman

    structlog.configure(logger_factory=structlog.PrintLoggerFactory(file=sys.stderr))
    fields: list[str] = [str(f) for f in config.get("fields", [])]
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
                from playwright.async_api import async_playwright

                self._playwright = await async_playwright().start()
                self._browser = await self._playwright.chromium.launch(
                    headless=True,
                    env={},
                    args=["--disable-dev-shm-usage", "--disable-gpu", "--disable-quic"],
                )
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

    class TrialContext(JobContext):
        def http(self, **options: Any) -> httpx.AsyncClient:
            # Whatever transport the adapter names, its requests go through the service.
            options["transport"] = Forward()
            return super().http(**options)

        async def credentials(self) -> Secret:
            if not fields:
                raise CredentialDenied("no login is stored for this courier")
            return Secret({name: "{{login." + name + "}}" for name in fields})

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

    async def look_up(adapter: Adapter, number: str) -> dict[str, Any]:
        ctx = TrialContext(
            job_id="trial", attempt=1, execution_id="trial", delivery_count=0,
            correlation_id="trial", log=structlog.get_logger().bind(),
            _browser=trial_browser if getattr(adapter, "uses_browser", False) is True else None,
        )  # fmt: skip
        try:
            result = await asyncio.wait_for(
                adapter.track(TrackRequest(provider_code=key, tracking_number=number), ctx), LOOKUP_TIMEOUT_S
            )
            return {"outcome": "events", "events": len(result.events)}
        except ShipmentNotFound:
            return {"outcome": "not_found"}
        except NeedsHuman as asked:
            return {"outcome": "person", "kind": str(asked.challenge.kind)}
        except AdapterError as error:
            return {"outcome": "error", "class": type(error).__name__, "message": str(error)[:300]}
        except TimeoutError:
            return {"outcome": "error", "class": "Timeout", "message": "the lookup took too long"}
        # As in the worker (courier_adapter_sdk.errors.describe): the HTTP client's own network
        # failures mean the courier could not be reached, not that the adapter is wrong.
        except httpx.TimeoutException as error:
            return {"outcome": "error", "class": "NetworkTimeout", "message": type(error).__name__}
        except httpx.TransportError as error:
            return {"outcome": "error", "class": "NetworkConnectError", "message": type(error).__name__}
        except Exception as error:
            trace = "".join(traceback.format_exception(error))
            return {
                "outcome": "crash", "class": type(error).__name__,
                "message": str(error)[:300], "trace": trace[-1500:],
            }  # fmt: skip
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
