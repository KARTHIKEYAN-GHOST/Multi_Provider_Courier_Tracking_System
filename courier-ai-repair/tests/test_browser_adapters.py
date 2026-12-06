"""Review_1 part 3d: adapters that read their courier in a browser: found by the guard, moved to
the browser worker image, and tried live in the sandbox with a browser whose every request the
service answers."""

from __future__ import annotations

from pathlib import Path

import httpx
import pytest

from ai_repair import guard
from ai_repair.agent import Net, Toolbox
from ai_repair.sandbox import Bubblewrap, SandboxUnavailable, browser_roots, python_roots
from ai_repair.scaffold import ProviderSpec, ScaffoldError, scaffold, use_browser_worker
from ai_repair.trial import Case, Trial

from . import test_guard
from .conftest import VENV
from .test_agent import Folder

NUMBER = "ACME-4711-REAL"


def test_a_browser_adapter_is_told_by_its_class_attribute() -> None:
    assert guard.uses_browser("class A(Adapter):\n    uses_browser: ClassVar[bool] = True\n")
    assert guard.uses_browser("class A(Adapter):\n    uses_browser = True\n")
    for source in (
        "class A(Adapter):\n    uses_browser: ClassVar[bool] = False\n",
        "class A(Adapter):\n    uses_browser = 1\n",
        "uses_browser = True\n",
        "class A(Adapter):\n    key = 'a'\n",
        "this is not python (",
    ):
        assert not guard.uses_browser(source), source


BROWSER_ADAPTER = test_guard.GOOD_ADAPTER.replace(
    '    version: ClassVar[str] = "0.1.1"\n',
    '    version: ClassVar[str] = "0.1.1"\n    uses_browser: ClassVar[bool] = True\n',
).replace(
    "        response = await ctx.http().get(base)\n",
    "        page = await ctx.browser()\n        await page.goto(base)\n{step}\n"
    "        response = await ctx.http().get(base)\n",
)


def test_a_browser_adapter_that_keeps_to_its_page_is_accepted() -> None:
    test_guard.check(BROWSER_ADAPTER.format(step='        await page.click("#track")'))


@pytest.mark.parametrize(
    "step",
    [
        # A browser of its own: outside bubblewrap and the worker's fence.
        "        await page.context.browser.browser_type.launch()",
        "        await page._page.context.new_context()",
        "        x = page.context.browser\n        await x.new_context(proxy={'server': 'http://engine:8081'})",
        "        await page.connect_over_cdp('ws://127.0.0.1:9222')",
        # Scripts of its own in the page.
        "        await page.add_init_script('fetch(1)')",
        "        await page.wait_for_function('fetch(1)')",
        "        await page.evaluate('fetch(1)')",
        # The flag set where the service cannot read it.
        "        self.uses_browser = True",
        "        setattr(self, 'uses_browser', True)",
    ],
)
def test_a_browser_adapter_cannot_leave_its_page(step: str) -> None:
    with pytest.raises(guard.Rejected):
        test_guard.check(BROWSER_ADAPTER.format(step=step))


@pytest.mark.parametrize("value", ["not False", "1", "bool(1)"])
def test_the_flag_is_a_literal_true_or_false(value: str) -> None:
    adapter = BROWSER_ADAPTER.format(step="").replace("ClassVar[bool] = True", f"ClassVar[bool] = {value}")
    with pytest.raises(guard.Rejected, match="uses_browser"):
        test_guard.check(adapter)


def test_its_worker_moves_to_the_browser_image_once(source: Path) -> None:
    spec = ProviderSpec.from_request(
        {"code": "scripted", "name": "Scripted", "method": "scrape", "hosts": ["track.scripted.example"]}
    )
    scaffold(source, spec)
    compose = (source / "infrastructure" / "docker-compose.yml").read_text()
    moved = use_browser_worker(compose, "scripted")
    assert moved is not None
    start = moved.index("\n  adapter-scripted:\n")
    block = moved[start : moved.index("\n  # ", start + 1) if "\n  # " in moved[start + 1 :] else None]
    assert "    build: *browser-worker-build\n" in block
    assert "    image: courier-adapter-browser-worker:local\n" in block
    assert "    <<: *browser-worker-hardening\n" in block
    # Only its three lines changed: every other worker keeps the small image.
    before, after = compose.splitlines(), moved.splitlines()
    assert len(before) == len(after)
    assert sum(a != b for a, b in zip(before, after, strict=True)) == 3
    assert use_browser_worker(moved, "scripted") is None
    with pytest.raises(ScaffoldError, match="no worker"):
        use_browser_worker(compose, "nosuchcourier")
    # A worker set up by hand is left to people.
    hand_made = compose.replace(
        "    build: *worker-build\n    image: courier-adapter-worker:local\n    <<: *worker-hardening\n"
        '    command: ["-m", "adapters.scripted"]',
        '    image: someone-elses:1\n    command: ["-m", "adapters.scripted"]',
    )
    assert hand_made != compose
    with pytest.raises(ScaffoldError, match="by hand"):
        use_browser_worker(hand_made, "scripted")


SCRIPTED = '''\
"""A courier whose page fills in its status with a script."""

from __future__ import annotations

from typing import ClassVar

from courier_adapter_sdk import Adapter, JobContext, ParseError, RawResponse, TrackingEvent
from courier_adapter_sdk import TrackingResult, TrackRequest
from courier_adapter_sdk.contracts import utc_now


class ScriptedAdapter(Adapter):
    key: ClassVar[str] = "scripted"
    version: ClassVar[str] = "0.1.0"
    uses_browser: ClassVar[bool] = True

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        page = await ctx.browser()
        await page.goto("http://127.0.0.1:8090/track?number=" + request.tracking_number)
        await page.wait_for_load_state("networkidle")
        html = await page.content()
        ctx.keep_page(html)
        if "Delivered" not in html:
            raise ParseError("the status did not appear")
        event = TrackingEvent(raw_status="Delivered", occurred_at=utc_now())
        return TrackingResult(RawResponse(content_type="text/html", body=html), [event])
'''

PAGE = """<html><body><p id="s">loading</p><script>
fetch('/api/status').then((r) => r.text()).then((t) => { document.getElementById('s').textContent = t; });
fetch('http://tracker.example/hit').catch(() => {});
</script><img src="/logo.png"></body></html>"""


@pytest.fixture
def browser_sandbox() -> Bubblewrap:
    if not (VENV / "bin" / "python").exists() or not browser_roots():
        pytest.skip("no courier-adapters/.venv or no Playwright browser here")
    try:
        import importlib.util

        if importlib.util.find_spec("playwright") is None:
            pytest.skip("playwright is not installed")
        return Bubblewrap(readonly=[*python_roots(VENV), *browser_roots()])
    except SandboxUnavailable as error:
        pytest.skip(f"no sandbox on this machine: {error}")


def test_a_browser_adapter_is_tried_live_with_every_request_answered_outside(
    browser_sandbox: Bubblewrap, source: Path
) -> None:
    folder = source / "courier-adapters" / "adapters" / "scripted"
    folder.mkdir()
    (folder / "__init__.py").write_text("")
    (folder / "adapter.py").write_text(SCRIPTED)
    asked: list[str] = []

    def courier(request: httpx.Request) -> httpx.Response:
        asked.append(request.url.path)
        if request.url.path == "/api/status":
            return httpx.Response(200, text="Delivered")
        if request.url.path == "/track":
            return httpx.Response(200, html=PAGE)
        return httpx.Response(404)

    tools = Toolbox(Folder(Path("/nonexistent")), "x", Net(set()), lambda saved: None)
    trial = Trial(
        browser_sandbox, str(VENV / "bin" / "python"),
        lambda: Net({"127.0.0.1"}, {("127.0.0.1", 8090)}, pause_s=0, max_requests=40),
        fill=tools.fill, hide=tools.hide, holds=tools.holds_login, timeout_s=120,
        transport=httpx.MockTransport(courier), browser=True,
    )  # fmt: skip
    report = trial.run(source, "scripted", [Case(NUMBER)], [], new=True)
    assert report.ok, report.problems
    # The page and its own data call went through the service; the picture was not fetched;
    # the counter on another host was refused without failing the adapter.
    assert asked == ["/track", "/api/status"]
