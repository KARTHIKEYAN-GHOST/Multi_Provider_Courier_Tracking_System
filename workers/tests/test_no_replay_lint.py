"""The no-replay lint (DAF v3 M3): reloads and going back to the current address are refused."""

from __future__ import annotations

import pytest

from no_replay_lint import main, problems


@pytest.mark.parametrize(
    "source",
    [
        "await page.reload()",
        "await ctx.page.reload(wait_until='load')",
        "await page.goto(page.url)",
        "await page.goto(url=page.url)",
        "await page.goto(page.url + '#again')",
        "here = page.url\nawait page.goto(here)",
        "here = page.url\nagain = here\nawait page.goto(f'{again}?x=1')",
        "await page.go_back()",
        "await getattr(page, 'reload')()",
        "await page.evaluate('() => location.reload()')",
        "async def f(page):\n    here = page.url\n    await page.goto(here)",
    ],
)
def test_a_replay_is_refused(source: str) -> None:
    assert len(problems(source, "a.py")) == 1


@pytest.mark.parametrize(
    "source",
    [
        "await page.goto('https://track.example.com/')",
        "await page.goto(BASE + '/track')",
        "seen = page.url\nawait page.goto(START)",
        "await page.click('#submit')",
        "import importlib\nimportlib.reload(module)",
        # A name given the address in another function is another name.
        "def a(page):\n    here = page.url\n\nasync def b(page, here):\n    await page.goto(here)",
    ],
)
def test_a_fresh_start_is_allowed(source: str) -> None:
    assert problems(source, "a.py") == []


def test_the_adapters_in_the_repository_pass() -> None:
    assert main([]) == 0
