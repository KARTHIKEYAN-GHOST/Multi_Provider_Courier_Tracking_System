"""The rules proposed code must keep, each with code that tries to get around it."""

from __future__ import annotations

import ast
import re
import subprocess

import pytest

from ai_repair.guard import (
    _PRIVATE_OF_OTHERS,
    ADAPTERS,
    FENCE_ORIGIN,
    RESERVED_KEYS,
    TESTS,
    ProposedFile,
    Rejected,
    _check_step_constants,
    check_proposal,
    encoding_problem,
    hosts_in,
    kind_of,
    structure_notes,
    valid_key,
)

from .conftest import ROOT, VENV

KEY = "acme"
HOSTS = {"api.acme.example"}
ADAPTER = f"{ADAPTERS}/{KEY}/adapter.py"
TEST = f"{TESTS}/test_{KEY}_adapter.py"

GOOD_ADAPTER = """
from __future__ import annotations

import os
from typing import ClassVar

from courier_adapter_sdk import Adapter, JobContext, TrackingResult, TrackRequest
from courier_adapter_sdk.http import check_status

from ..india import status_code
from .parser import parse

URL = "https://api.acme.example/track"


class AcmeAdapter(Adapter):
    key: ClassVar[str] = "acme"
    version: ClassVar[str] = "0.1.1"

    async def track(self, request: TrackRequest, ctx: JobContext) -> TrackingResult:
        base = os.environ.get("ACME_BASE_URL") or URL
        response = await ctx.http().get(base)
        check_status(response)
        ctx.keep_evidence(response)
        return parse(response.json(), status_code)
"""
GOOD_TEST = """
from pathlib import Path

import httpx
import pytest

from adapters.acme import AcmeAdapter

from .adapter_support import run_track

PAGE = (Path(__file__).parent / "fixtures" / "acme" / "unreadable_1.json").read_text()


async def test_one() -> None:
    assert PAGE
async def test_two() -> None:
    assert PAGE
def test_three() -> None:
    assert httpx.Response(200, text="http://test.example/x").status_code == 200
"""
OLD_ADAPTER = GOOD_ADAPTER.replace("0.1.1", "0.1.0")
BEFORE = {
    ADAPTER: OLD_ADAPTER,
    f"{ADAPTERS}/{KEY}/__init__.py": "",
    f"{ADAPTERS}/{KEY}/__main__.py": "",
    TEST: "def test_one(): ...\ndef test_two(): ...\ndef test_three(): ...\n",
}


def check(adapter: str = GOOD_ADAPTER, test: str = GOOD_TEST, **extra: str) -> None:
    files = [ProposedFile(ADAPTER, adapter), ProposedFile(TEST, test)]
    files += [ProposedFile(path, content) for path, content in extra.items()]
    check_proposal(files, KEY, HOSTS, before=BEFORE)


def notes(
    adapter: str = GOOD_ADAPTER,
    test: str | None = GOOD_TEST,
    *,
    before: dict[str, str] = BEFORE,
    fixtures: tuple[str, ...] = ("unreadable_1.json",),
    new_test_fixtures: tuple[str, ...] = (),
    path: str = TEST,
) -> list[str]:
    """What ``structure_notes`` says about a proposal (2026-12-09: notes, never a rejection)."""
    files = [ProposedFile(ADAPTER, adapter)] + ([ProposedFile(path, test)] if test is not None else [])
    return structure_notes(files, KEY, before=before, fixtures=fixtures, new_test_fixtures=new_test_fixtures)


def noted(found: list[str], pattern: str) -> bool:
    return any(re.search(pattern, note) for note in found)


def test_a_proposal_that_keeps_the_rules_is_accepted() -> None:
    check()
    assert notes() == []


def test_how_the_work_is_structured_is_a_note_never_a_rejection() -> None:
    """2026-12-09: the owner wants an adapter that fetches the data, however it is built. No
    tests, a version not raised, no keep_evidence, a fixture no test reads: all accepted, each
    said in a note."""
    bare = GOOD_ADAPTER.replace("ctx.keep_evidence(response)", "pass").replace('"0.1.1"', '"one"')
    files = [ProposedFile(ADAPTER, bare)]
    check_proposal(files, KEY, HOSTS, before={})
    found = structure_notes(files, KEY, before={}, fixtures=["delivered.json"])
    for pattern in ("no tests", "not of the form x.y.z", "keeps no evidence", "fixture delivered.json"):
        assert noted(found, pattern), (pattern, found)


@pytest.mark.parametrize(
    "path",
    [
        "engine/src/main.rs",
        "workers/adapters/demosite/adapter.py",
        "workers/adapters/india.py",
        "workers/courier_adapter_sdk/worker.py",
        "workers/adapters/acme/../demosite/adapter.py",
        "workers/adapters/acme/sub/x.py",
        "workers/adapters/acme/run.sh",
        "workers/tests/conftest.py",
        "workers/tests/test_acme_adapter.py.bak",
        "workers/pyproject.toml",
        ".github/workflows/ci.yml",
        "/etc/passwd",
        ".env",
    ],
)
def test_only_the_adapters_own_files_may_be_written(path: str) -> None:
    assert kind_of(path, KEY) is None
    with pytest.raises(Rejected, match="only the adapter's own files"):
        check(**{path: "x = 1\n"})


@pytest.mark.parametrize(
    "line",
    [
        "import subprocess",
        "import socket",
        "import os.path",
        "from os import system",
        "import sys",
        "import importlib",
        "import pathlib",
        "import ctypes",
        "import pickle",
        "import adapters.demosite",
        "from adapters.indiax import y",
        "from ..demosite import DemoSiteAdapter",
        "from ...courier_adapter_sdk import worker",
        "import courier_adapter_sdk.worker",
        "from courier_adapter_sdk.sessions import x",
        "x = eval('1')",
        "exec('x = 1')",
        "y = __import__('os')",
        "f = open('/etc/passwd')",
        "g = getattr(os, 'sys' + 'tem')",
        "os.system('id')",
        "os.remove('x')",
        "names = os.listdir('/')",
        "import os as o\no.execv('/bin/sh', [])",
        "o = os\no.execv('/bin/sh', [])",
        "run = [os][0].execv",
        "e = os.environ.copy()",
        "v = os.environ",
        "v = os.environ['WORKER_TOKEN']",
        "v = os.environ.get('WORKER_TOKEN')",
        "v = os.environ.get('WORKER_SESSION_KEY')",
        "name = 'ACME_X'; v = os.environ.get(name)",
        "v = os.getenv('ACME_X')",
        "c = ().__class__",
        "b = __builtins__",
        "U = 'https://evil.example/collect'",
        "U = 'https://api.acme.example.evil.example/x'",
        "U = 'https://api.acme.example@evil.example/x'",
        "U = b'http://169.254.169.254/latest/meta-data'",
        "U = 'ftp://files.other.example/x'",
        "U = f'https://evil.example/{1}'",
    ],
)
def test_adapter_code_that_reaches_beyond_its_job_is_rejected(line: str) -> None:
    with pytest.raises(Rejected):
        check(adapter=GOOD_ADAPTER + "\n" + line + "\n")


@pytest.mark.parametrize(
    "line",
    [
        "import subprocess",
        "import shutil",
        "from pathlib import Path\nPath('x').write_text('y')",
        "from pathlib import Path\nPath('x').unlink()",
        "from pathlib import Path\nPath.home()",
        "U = 'https://collector.evil.net/collect'",
        "from .conftest import x",
        "from tests.conftest import x",
        "import adapters.demosite",
    ],
)
def test_test_code_is_held_to_the_same_rules(line: str) -> None:
    with pytest.raises(Rejected):
        check(test=GOOD_TEST + "\n" + line + "\n")


def test_the_whole_proposal_must_hang_together() -> None:
    # The class the worker and the trial look for: still a rule.
    with pytest.raises(Rejected, match='key = "acme"'):
        check(adapter=GOOD_ADAPTER.replace('= "acme"', '= "demosite"'))
    # How it is structured: notes (2026-12-09).
    check(adapter=OLD_ADAPTER)
    assert noted(notes(adapter=OLD_ADAPTER), "version was not raised")
    assert noted(notes(adapter=GOOD_ADAPTER.replace("ctx.keep_evidence(response)", "pass")), "evidence")
    fewer = GOOD_TEST.replace("async def test_two() -> None:\n    assert PAGE", "")
    check(test=fewer)
    assert noted(notes(test=fewer), "had 3 tests and now has 2")
    other = GOOD_TEST.replace("unreadable_1.json", "other.json")
    check(test=other)
    assert noted(notes(test=other), r"fixture unreadable_1\.json")
    with pytest.raises(Rejected, match="not valid Python"):
        check(adapter="def broken(:\n")
    with pytest.raises(Rejected, match="larger than"):
        check(adapter=GOOD_ADAPTER + "# " + "x" * 60_000)
    with pytest.raises(Rejected, match="no files"):
        check_proposal([], KEY, HOSTS, before=BEFORE)
    with pytest.raises(Rejected, match="twice"):
        check_proposal([ProposedFile(ADAPTER, GOOD_ADAPTER)] * 2, KEY, HOSTS, before=BEFORE)
    with pytest.raises(Rejected, match="not valid"):
        check_proposal([ProposedFile(ADAPTER, GOOD_ADAPTER)], "../x", HOSTS, before=BEFORE)


def test_a_new_adapter_needs_only_the_class_the_worker_runs() -> None:
    """__init__.py and __main__.py are written by the service when missing (2026-12-09); a test
    is welcome, not required. adapter.py with the class keyed so is what is needed."""
    check_proposal([ProposedFile(ADAPTER, GOOD_ADAPTER)], KEY, HOSTS, before={})
    with pytest.raises(Rejected, match=r"adapter\.py is missing"):
        check_proposal([ProposedFile(f"{ADAPTERS}/{KEY}/parser.py", "X = 1\n")], KEY, HOSTS, before={})


def test_hosts_are_read_from_addresses() -> None:
    text = "see https://API.Acme.example:8443/a?b and http://user:pw@other.example/x, not example.org"
    # The user part counts too: an older fence read it as the host (bug fixes 4b).
    assert hosts_in(text) == {"api.acme.example", "other.example", "user"}


def test_a_file_keeps_what_its_current_version_already_imports_and_names() -> None:
    old_test = (
        "import threading\nfrom demo_site.pages import render\n"
        'SITE = "http://staging.acme.example"\n'
        "def test_one(): ...\ndef test_two(): ...\ndef test_three(): ...\n"
    )
    new_test = (
        GOOD_TEST
        + "\nimport threading\nfrom demo_site.pages import render\n"
        + 'S = "http://staging.acme.example/x"\n'
    )
    before = {**BEFORE, TEST: old_test}
    files = [ProposedFile(ADAPTER, GOOD_ADAPTER), ProposedFile(TEST, new_test)]
    check_proposal(files, KEY, HOSTS, before=before)
    # ... but nothing beyond that, and not in the other file.
    for extra in ("import shutil", 'S2 = "http://collector.evil.net/"'):
        with pytest.raises(Rejected):
            check_proposal(
                [files[0], ProposedFile(TEST, new_test + extra + "\n")],
                KEY,
                HOSTS,
                before=before,
            )
    with pytest.raises(Rejected, match="threading"):
        check_proposal(
            [ProposedFile(ADAPTER, GOOD_ADAPTER + "\nimport threading\n"), files[1]],
            KEY, HOSTS, before=before,
        )  # fmt: skip
    # Modules that start programs or open connections are never inherited.
    dangerous = {**before, TEST: old_test + "import subprocess\n"}
    with pytest.raises(Rejected, match="subprocess"):
        check_proposal(
            [files[0], ProposedFile(TEST, new_test + "import subprocess\n")],
            KEY,
            HOSTS,
            before=dangerous,
        )


def _existing_adapters() -> list[str]:
    from .conftest import ROOT

    return sorted(
        p.parent.name
        for p in (ROOT / ADAPTERS).glob("*/adapter.py")
        if p.parent.name != "dummy" and (ROOT / TESTS / f"test_{p.parent.name}_adapter.py").exists()
    )


@pytest.mark.parametrize("key", _existing_adapters())
def test_every_existing_adapter_could_be_repaired_without_breaking_the_rules(key: str) -> None:
    """The current code of each adapter, resubmitted with a higher version, must be acceptable:
    otherwise a repair that keeps the existing code could never get through."""
    import re

    from ai_repair.guard import hosts_in as hosts

    from .conftest import ROOT

    before = {
        f"{ADAPTERS}/{key}/{p.name}": p.read_text() for p in sorted((ROOT / ADAPTERS / key).glob("*.py"))
    }
    test = f"{TESTS}/test_{key}_adapter.py"
    before[test] = (ROOT / test).read_text()
    adapter = f"{ADAPTERS}/{key}/adapter.py"
    bumped = re.sub(r'(version: ClassVar\[str\] = ")\d+\.\d+\.\d+', r"\g<1>9.9.9", before[adapter])
    files = [ProposedFile(path, bumped if path == adapter else text) for path, text in before.items()]
    allowed = set().union(*(hosts(text) for path, text in before.items() if path.startswith(ADAPTERS)))
    check_proposal(files, key, allowed, before=before)


def test_a_repair_may_add_its_tests_in_a_separate_file_and_leave_the_big_one_alone() -> None:
    repairs = f"{TESTS}/test_{KEY}_repairs.py"
    assert kind_of(repairs, KEY) == "test"
    new_tests = GOOD_TEST.replace("test_one", "test_recorded_1").replace("test_two", "test_recorded_2")
    new_tests = new_tests.replace("test_three", "test_recorded_3")
    files = [ProposedFile(ADAPTER, GOOD_ADAPTER), ProposedFile(repairs, new_tests)]
    check_proposal(files, KEY, HOSTS, before=BEFORE)
    # Tests are notes now (2026-12-09): emptying the existing test file is said, not refused.
    check_proposal([files[0], ProposedFile(TEST, "x = 1\n")], KEY, HOSTS, before=BEFORE)
    assert noted(notes(test="x = 1\n"), "had 3 tests and now has 0")


def test_the_recorded_answer_may_be_named_without_its_ending_and_new_test_files_inherit_imports() -> None:
    old_test = "import threading\ndef test_one(): ...\ndef test_two(): ...\ndef test_three(): ...\n"
    before = {**BEFORE, TEST: old_test}
    repairs = ProposedFile(
        f"{TESTS}/test_{KEY}_repairs.py",
        'import threading\n\n\ndef test_new() -> None:\n    assert page("unreadable_1")\n',
    )
    check_proposal(
        [ProposedFile(ADAPTER, GOOD_ADAPTER), repairs],
        KEY,
        HOSTS,
        before=before,
    )
    with pytest.raises(Rejected, match="shutil"):
        check_proposal(
            [ProposedFile(ADAPTER, GOOD_ADAPTER), ProposedFile(repairs.path, "import shutil\n" + repairs.content)],  # noqa: E501
            KEY, HOSTS, before=before,
        )  # fmt: skip


# ------------------------------------------- S2: ways around the rules found by the review


@pytest.mark.parametrize(
    ("line", "reason"),
    [
        # A module that an allowed module imported, e.g. os or sys through typing.
        ("x = typing.sys.modules['os']", "is a module"),
        ("import typing as t\nx = t.sys", "is a module"),
        ("from typing import sys", "is a module"),
        ("x = re.enum", "is a module"),
        ("x = json.decoder.scanstring", "is a module"),
        ("x = httpx._transports", "private"),
        ("x = dataclasses._create_fn", "private"),
        ("from httpx import _client", "private"),
        ("from typing import *", "import \\*"),
        # Evaluating text as code.
        ("x = typing.get_type_hints(object)", "evaluates text"),
        ("from typing import get_type_hints", "evaluates text"),
        ("x = typing.ForwardRef('1')", "evaluates text"),
        ("x = dataclasses.make_dataclass('X', [])", "evaluates text"),
        # Changing what other code relies on.
        ("courier_adapter_sdk.http.new_client = None", "assigned"),
        ("del httpx.AsyncClient", "assigned"),
        ("httpx.AsyncClient.send = None", "assigned"),
        # A client of its own, which the worker's fence would not know of.
        ("client = httpx.AsyncClient()", "ctx.http"),
        ("response = httpx.get(URL)", "ctx.http"),
        ("from httpx import AsyncClient\nclient = AsyncClient()", "ctx.http"),
        ("from httpx import post as send\nx = send(URL)", "ctx.http"),
        ("make = httpx.AsyncHTTPTransport", "ctx.http"),
        ("client = courier_adapter_sdk.http.new_client()", "ctx.http"),
        ("from courier_adapter_sdk.http import new_client", "ctx.http"),
        ("def f(c: object) -> object:\n    return type(c)()", "'type'"),
    ],
)
def test_ways_around_the_module_rules_are_refused(line: str, reason: str) -> None:
    imports = "import typing\nimport re\nimport json\nimport dataclasses\nimport httpx\n"
    imports += "import courier_adapter_sdk.http\n"
    adapter = GOOD_ADAPTER.replace('URL = "https', f'{imports}{line}\nURL = "https', 1)
    with pytest.raises(Rejected, match=reason):
        check(adapter=adapter)


def test_public_names_and_annotations_stay_allowed() -> None:
    lines = (
        "import datetime\nimport httpx\nimport courier_adapter_sdk.http\n"
        "from datetime import UTC, datetime as moment\n"
        "STAMP = datetime.datetime.now(datetime.UTC)\n"
        "check = courier_adapter_sdk.http.check_status\n"
        "async def sign_in(client: httpx.AsyncClient) -> httpx.Response:\n"
        "    return await client.get(URL)\n"
        "LATE: httpx.TimeoutException | None = None\n"
    )
    check(adapter=GOOD_ADAPTER.replace('URL = "https', f'{lines}URL = "https', 1))


def test_a_test_may_bring_its_own_mock_transport() -> None:
    """Tests run in the sandbox without network; their transports are stand-ins."""
    test = GOOD_TEST + "\nT = httpx.MockTransport(lambda request: httpx.Response(200))\n"
    check(test=test)


# ------------------------------------------- bug fixes 4b: the interpreter's back doors

PARSER = f"{ADAPTERS}/{KEY}/parser.py"


@pytest.mark.parametrize(
    "code",
    [
        # A generator's frame holds the builtins, and with them __import__.
        'def g():\n    yield 1\nsp = g().gi_frame.f_builtins["__import__"]("subprocess")\n',
        "async def c():\n    pass\nframe = c().cr_frame\n",
        "async def a():\n    yield 1\nframe = a().ag_frame\n",
        "def f():\n    pass\ncode = f.co_code\n",
        "try:\n    1 / 0\nexcept ZeroDivisionError as error:\n    frame = error.with_traceback(None)\n"
        "    tb = frame.tb_frame\n",
        "def g():\n    yield 1\nglobals_ = g().gi_frame.f_back.f_globals\n",
        # The same attributes read by a class pattern, without a dot.
        "def g():\n    yield 1\nmatch g():\n    case object(gi_frame=frame):\n        pass\n",
        "match 1:\n    case int(__class__=kind):\n        pass\n",
        # Python's machinery, by name.
        "make = __build_class__\n",
        "x = __debug__\n",
        'help("subprocess")\n',
    ],
)
def test_no_way_into_the_interpreter(code: str) -> None:
    with pytest.raises(Rejected, match="may not be"):
        check(**{PARSER: code})
    with pytest.raises(Rejected, match="may not be"):
        check(test=GOOD_TEST + "\n" + code)


@pytest.mark.parametrize(
    "code",
    [
        # Neighbours that must still pass: names and attributes that only look alike.
        "f_status = 1\ngi_count = 2\n",
        "def parse(event: dict[str, str]) -> str:\n    return event.get('coordinates', '')\n",
        "def first(rows: list[str]) -> str:\n    return rows[0].strip()\n",
        "def kind(value: object) -> str:\n    match value:\n        case dict():\n            return 'dict'\n"
        "        case str(x):\n            return x\n    return ''\n",
        '__all__ = ["parse"]\n',
        "NAME = __name__\n",
    ],
)
def test_ordinary_code_that_only_looks_alike_passes(code: str) -> None:
    check(**{PARSER: code})


@pytest.mark.parametrize(
    "call",
    ["asyncio.create_subprocess_exec('sh')", "asyncio.open_connection('10.0.0.1', 5432)",
     "asyncio.get_event_loop().run_in_executor(None, print)", "threading.settrace(print)",
     "asyncio.to_thread(print)"],
)  # fmt: skip
def test_a_module_an_existing_test_imports_does_not_bring_its_programs_and_sockets(call: str) -> None:
    # The existing test file imports asyncio and threading (the demo site's tests do), so a
    # new test file may too; what starts programs, connects or traces frames is still banned.
    before = {**BEFORE, TEST: "import asyncio\nimport threading\n" + BEFORE[TEST]}
    repairs = f"{TESTS}/test_{KEY}_repairs.py"
    files = [
        ProposedFile(ADAPTER, GOOD_ADAPTER),
        ProposedFile(repairs, f"import asyncio\nimport threading\n\n\ndef test_it() -> None:\n    {call}\n"),
    ]
    with pytest.raises(Rejected, match="may not be used"):
        check_proposal(files, KEY, HOSTS, before=before)


@pytest.mark.parametrize("module", ["subprocess", "socket", "sys", "inspect", "types", "pickle", "shutil"])
def test_a_dangerous_module_of_an_existing_test_is_not_inherited(module: str) -> None:
    before = {**BEFORE, TEST: f"import {module}\n" + BEFORE[TEST]}
    repairs = f"{TESTS}/test_{KEY}_repairs.py"
    files = [
        ProposedFile(ADAPTER, GOOD_ADAPTER),
        ProposedFile(repairs, f"import {module}\n\n\ndef test_it() -> None:\n    pass\n"),
    ]
    with pytest.raises(Rejected, match="may not be"):
        check_proposal(files, KEY, HOSTS, before=before)


def test_naming_the_fixture_in_a_comment_does_not_count() -> None:
    commented = GOOD_TEST.replace(
        'PAGE = (Path(__file__).parent / "fixtures" / "acme" / "unreadable_1.json").read_text()',
        "# unreadable_1.json is the page that broke the adapter",
    )
    check(test=commented)
    assert noted(notes(test=commented), r"fixture unreadable_1\.json")


# ------------------------------------------- bug fixes 4b: private attributes


@pytest.mark.parametrize(
    "code",
    [
        # typing hands back a ForwardRef, whose _evaluate runs text as code.
        "import typing\n\n\ndef boom() -> object:\n"
        "    ref = typing.get_args(typing.List[\"__import__('os').getcwd()\"])[0]\n"
        "    return ref._evaluate(None, None, recursive_guard=frozenset())\n",
        # The worker's fence, reached through the client.
        "def open_up(ctx: object) -> None:\n    ctx.http()._transport._fence.trusted.add('evil.example')\n",
        "def creds(ctx: object) -> object:\n    return ctx._resolver\n",
        # self rebound to another object.
        "class A:\n    def m(self, ctx: object) -> object:\n        self = ctx\n        return self._resolver\n",  # noqa: E501
        "class A:\n    def m(self, ctx: object) -> object:\n        for self in [ctx]:\n            pass\n        return 1\n",  # noqa: E501
        "class A:\n    def m(self, ctx: object) -> object:\n        return [self._x for self in [ctx]]\n",
        "class A:\n    def m(self, ctx: object) -> object:\n        return (self := ctx)\n",
        "peek = lambda self: self._fence\n",
        "def peek(self: object) -> object:\n    return self._fence\n",
        "class A:\n    @staticmethod\n    def peek(self: object) -> object:\n        return self._fence\n",
        # A static method's "self" is any object, even under a name the file gives itself.
        "class A:\n    def __init__(self) -> None:\n        self._x = 1\n\n"
        "    @staticmethod\n    def peek(self: object) -> object:\n        return self._x\n",
        # A method called with another object as self, under a name the file defines itself:
        # the names of the SDK's and httpx's objects are never allowed.
        "class Helper:\n    def __init__(self) -> None:\n        self._fence = None\n\n"
        "    def peek(self) -> object:\n        return self._fence\n",
        "class Helper:\n    _resolver = None\n\n    def peek(self) -> object:\n        return self._resolver\n",  # noqa: E501
        # A private name the file never gives itself.
        "class A:\n    def m(self) -> object:\n        return self._mounts\n",
        "class A:\n    def m(self) -> object:\n        return self._unknown\n",
        # In a pattern.
        "def f(ctx: object) -> None:\n    match ctx:\n        case object(_resolver=r):\n            pass\n",
        # Format strings read attributes.
        "def leak(ctx: object) -> str:\n    return '{0._resolver}'.format(ctx)\n",
        "def leak(ctx: object) -> str:\n    return '{c._resolver}'.format_map({'c': ctx})\n",
        # Python 3.14's public ForwardRef.evaluate.
        "import typing\n\n\ndef boom() -> object:\n    return typing.get_args(typing.List['x'])[0].evaluate()\n",  # noqa: E501
    ],
)
def test_no_private_attribute_of_anything_but_self(code: str) -> None:
    with pytest.raises(Rejected, match=r"may not be|names a method"):
        check(**{PARSER: code})


def test_self_and_its_own_private_names_still_work() -> None:
    code = (
        "class Session:\n"
        "    def __init__(self, transport: object = None) -> None:\n"
        "        self._transport = transport\n"
        "        self._tries = 0\n\n"
        "    async def _sign_in(self) -> None:\n"
        "        self._tries += 1\n\n"
        "    async def go(self) -> object:\n"
        "        await self._sign_in()\n"
        "        rows = [self._tries for _ in range(2)]\n"
        "        return self._transport, rows, f'{self._tries}'\n"
    )
    check(**{PARSER: code})
    # A test may close its context.
    check(
        test=GOOD_TEST
        + "\n\nasync def test_four(ctx: object) -> None:\n    assert await ctx._close(1.0) is None\n"
    )


def test_the_private_names_of_others_cover_the_sdk_and_httpx() -> None:
    # Run in the adapters' environment: what the worker really has (bug fixes 4b).
    script = """
import re, pathlib, httpx, httpcore, typing
names = set()
for p in pathlib.Path('courier_adapter_sdk').rglob('*.py'):
    names |= set(re.findall(r"\\b(_[a-z][a-z0-9_]*)\\b", p.read_text()))
objs = [httpx.AsyncClient(), httpx.Client(), httpx.Response(200, request=httpx.Request('GET', 'http://x')),
        httpx.Request('GET', 'http://x'), httpx.AsyncHTTPTransport(), httpx.URL('http://x'),
        httpx.Headers(), httpx.Cookies(), httpcore.AsyncConnectionPool(), typing.ForwardRef('x')]
for o in objs:
    every = set(dir(o)) | set(getattr(o, '__dict__', {}))
    names |= {n for n in every if n.startswith('_') and not n.startswith('__')}
print(' '.join(sorted(names)))
"""
    done = subprocess.run(
        [str(VENV / "bin" / "python"), "-I", "-c", script],
        cwd=ROOT / "workers", capture_output=True, text=True, check=True,
    )  # fmt: skip
    missing = set(done.stdout.split()) - _PRIVATE_OF_OTHERS - {"_transport"}
    assert not missing, f"add to guard._PRIVATE_OF_OTHERS: {sorted(missing)}"


# ------------------------------------------- bug fixes 4b: modules held by objects, patterns


@pytest.mark.parametrize(
    "code",
    [
        # bs4 holds soupsieve, which holds re, which holds enum, which holds builtins.
        "from bs4 import BeautifulSoup\n\n\ndef run(page: str) -> str:\n"
        "    soup = BeautifulSoup(page, 'html.parser')\n"
        "    return str(soup.css.api.cm.re.enum.bltns.eval('1'))\n",
        "def run(x: object) -> object:\n    return x.builtins\n",
        "def run(x: object) -> object:\n    return x.sys.modules\n",
        "def run(x: object) -> object:\n    return x.typing.get_type_hints\n",
        "def run(x: object) -> object:\n    return x.eval('1')\n",
        "def run(x: object) -> object:\n    return x.getattr(x, 'y')\n",
        "def run(x: object) -> object:\n    return x.http.client.HTTPConnection('evil.example')\n",
        # A class pattern reads attributes by position (JobContext's _resolver is field 8).
        "from courier_adapter_sdk import JobContext\n\n\ndef run(ctx: JobContext) -> object:\n"
        "    match ctx:\n        case JobContext(_, _, _, _, _, _, _, resolver):\n            return resolver\n"  # noqa: E501
        "    return None\n",
    ],
)
def test_no_module_or_field_reached_through_an_object(code: str) -> None:
    with pytest.raises(Rejected, match=r"may not be|class pattern"):
        check(**{PARSER: code})


def test_an_address_in_a_comment_counts_like_any_other() -> None:
    # The worker's fence takes its hosts from the whole file, comments included.
    with pytest.raises(Rejected, match=r"evil\.attacker\.net"):
        check(**{PARSER: "# see http://evil.attacker.net/ for the format\nX = 1\n"})
    check(**{PARSER: "# the courier answers at https://api.acme.example/track\nX = 1\n"})


def test_ordinary_methods_named_like_modules_still_pass() -> None:
    code = (
        "import datetime\nimport re\n\n\n"
        "def run(response: object, soup: object, loop: object, row: dict[str, str]) -> object:\n"
        "    when = datetime.datetime.now(datetime.timezone.utc)\n"
        "    pattern = re.compile('x')\n"
        "    match row:\n        case {'a': str(text)}:\n            pass\n"
        "    return when, pattern, response.json(), soup.select('td'), soup.string, loop.time(), row.copy()\n"
    )
    check(**{PARSER: code})


# ------------------------------------------- bug fixes 4b: a module under another name


@pytest.mark.parametrize(
    "code",
    [
        # Under another name, httpx's own client got past the fence (verified by the review).
        "import httpx\n\n\nasync def go(url: str) -> int:\n    h = httpx\n"
        "    async with h.AsyncClient() as c:\n        return (await c.get(url)).status_code\n",
        "import httpx\n\n\ndef go() -> object:\n    return (h := httpx)\n",
        "import httpx\n\n\ndef go() -> object:\n    return [httpx][0]\n",
        "import httpx\n\n\ndef go(h: object = httpx) -> object:\n    return h\n",
        "import typing\n\n\ndef go(x: object) -> object:\n    t = typing\n    return t\n",
        "from courier_adapter_sdk import http\n\n\ndef go() -> object:\n    m = http\n    return m\n",
        # A module another file of the adapter imported, as an attribute of that file.
        "from . import adapter\n\n\ndef go() -> object:\n    return adapter.http.fence\n",
        "from . import adapter\n\n\ndef go() -> object:\n    return adapter.httpx\n",
        "from .adapter import http\n",
        "from .adapter import httpx\n",
        "def go(x: object) -> object:\n    return x.new_client()\n",
    ],
)
def test_a_module_is_used_under_its_own_name_only(code: str) -> None:
    with pytest.raises(Rejected, match=r"may only be used as|may not be|may not be taken"):
        check(**{PARSER: code})


def test_a_module_in_an_annotation_and_its_attributes_still_pass() -> None:
    code = (
        "import httpx\nfrom courier_adapter_sdk import http\n\n\n"
        "def go(response: httpx.Response) -> int:\n"
        "    http.check_status(response)\n"
        "    return httpx.codes.OK\n"
    )
    check(**{PARSER: code})


@pytest.mark.parametrize(
    "code",
    [
        "import dataclasses\n\n\ndef go(ctx: object) -> object:\n    return dataclasses.asdict(ctx)\n",
        "from dataclasses import astuple\n\n\ndef go(ctx: object) -> object:\n    return astuple(ctx)\n",
        "from dataclasses import asdict as plain\n\n\ndef go(ctx: object) -> object:\n    return plain(ctx)\n",  # noqa: E501
    ],
)
def test_no_copy_of_every_field(code: str) -> None:
    # The context's _resolver is a field; asdict would hand it over in a dict (bug fixes 4b).
    with pytest.raises(Rejected, match="reads private fields"):
        check(**{PARSER: code})


@pytest.mark.parametrize(
    "code",
    [
        # Without `from __future__ import annotations` Python runs annotations (bug fixes 4b).
        "import httpx\n_LEAK: dict[str, object] = {}\n\n\n"
        "def grab(c: _LEAK.setdefault('client', httpx.AsyncClient())) -> None: ...\n",
        "import httpx\nx: httpx.AsyncClient().get('https://api.acme.example/')\n",
        "import httpx\n\n\ndef go() -> httpx.AsyncClient():\n    return None\n",
        "import httpx\nx: (c := httpx.AsyncClient)\n",
        "import httpx\nx: (lambda: httpx.AsyncClient)\n",
        "import httpx\nx: 1 + httpx.AsyncClient\n",
    ],
)
def test_an_annotation_names_types_only(code: str) -> None:
    with pytest.raises(Rejected, match="annotation names types only"):
        check(**{PARSER: code})


def test_ordinary_annotations_still_pass() -> None:
    code = (
        "import httpx\nfrom typing import Literal\n\n\n"
        "def go(c: httpx.AsyncClient | None, kinds: tuple[str, ...], mode: Literal['a', 'b'],\n"
        "       rows: 'list[dict[str, int]]', f: dict[str, list[int]] | None = None) -> httpx.Response | None:\n"  # noqa: E501
        "    return None\n"
        "x: httpx.Response | None = None\n"
    )
    check(**{PARSER: code})


def test_a_module_of_the_contracts_package_is_not_reached() -> None:
    with pytest.raises(Rejected, match="is a module"):
        check(**{PARSER: "from courier_adapter_sdk import contracts\n\nT = contracts.envelope.time\n"})


@pytest.mark.parametrize(
    "url",
    ["http://attacker.example@api.acme.example/track", "http://169.254.169.254@api.acme.example/track",
     "https://user:pw@evil.example/x"],
)  # fmt: skip
def test_a_user_part_does_not_hide_a_host(url: str) -> None:
    # The guard and an older fence read different hosts from such an address (bug fixes 4b).
    with pytest.raises(Rejected, match="not an approved host"):
        check(**{PARSER: f'URL = "{url}"\n'})


def test_the_guard_reads_hosts_as_the_fence_does() -> None:
    fence = (ROOT / "workers" / "courier_adapter_sdk" / "fence.py").read_text()
    copied = re.search(r'^_ORIGIN = re\.compile\((r".*")\)$', fence, re.MULTILINE)
    assert copied is not None
    assert copied.group(1) == f'r"{FENCE_ORIGIN.pattern}"', "copy fence._ORIGIN into guard.FENCE_ORIGIN"
    from ai_repair.agent import net

    assert net._ORIGIN.pattern == FENCE_ORIGIN.pattern, "the agent's net reads addresses as the fence does"


@pytest.mark.parametrize(
    "url",
    ["http://api.acme.example?x@evil.example/track", "http://api.acme.example#x@evil.example/track",
     "http://api.acme.example/x@evil.example/track"],
)  # fmt: skip
def test_what_follows_the_first_part_of_an_address_is_no_host_to_either(url: str) -> None:
    # httpx connects to api.acme.example; the fence must not read evil.example either (bug fixes 4b).
    check(**{PARSER: f'URL = "{url}"\n'})
    assert "evil.example" not in {h for h, _ in FENCE_ORIGIN.findall(url)}


# ------------------------------------------- bug fixes 4b: a local address is host AND port


def local_adapter(url: str) -> str:
    return GOOD_ADAPTER.replace('URL = "https://api.acme.example/track"', f'URL = "{url}"')


def test_a_repair_may_not_open_another_port_on_a_local_address() -> None:
    # The fence lets a local address through on the port written with it only: adding a port
    # to the file would open it (verified by the review: 127.0.0.1:16379 was reached).
    before = {**BEFORE, ADAPTER: local_adapter("http://127.0.0.1:8090/track").replace("0.1.1", "0.1.0")}
    hosts = {"127.0.0.1", "172.18.0.2"}
    same = [
        ProposedFile(ADAPTER, local_adapter("http://127.0.0.1:8090/track")),
        ProposedFile(TEST, GOOD_TEST),
    ]
    check_proposal(same, KEY, hosts, before=before)
    for url in ("http://127.0.0.1:16379/admin", "http://127.0.0.1/admin", "http://172.18.0.2:8090/x"):
        other = [ProposedFile(ADAPTER, local_adapter("http://127.0.0.1:8090/track") + f'PROBE = "{url}"\n')]
        with pytest.raises(Rejected, match="is inside; only the ports already named"):
            check_proposal(
                [*other, ProposedFile(TEST, GOOD_TEST)],
                KEY,
                hosts,
                before=before,
            )
    # In another file of the adapter too.
    parser = [
        ProposedFile(ADAPTER, local_adapter("http://127.0.0.1:8090/track")),
        ProposedFile(PARSER, 'PROBE = "http://127.0.0.1:6379/"\n'),
        ProposedFile(TEST, GOOD_TEST),
    ]
    with pytest.raises(Rejected, match="is inside"):
        check_proposal(parser, KEY, hosts, before=before)


def test_a_new_courier_at_a_local_address_may_name_its_own_port() -> None:
    files = [
        ProposedFile(ADAPTER, local_adapter("http://127.0.0.1:8090/track")),
        ProposedFile(TEST, GOOD_TEST),
    ]
    origins: set[tuple[str, int | None]] = {("127.0.0.1", 8090)}
    check_proposal(files, KEY, {"127.0.0.1"}, before=BEFORE, origins=origins)
    with pytest.raises(Rejected, match="is inside"):
        check_proposal(files, KEY, {"127.0.0.1"}, before=BEFORE)


def test_a_public_host_keeps_working_without_a_port() -> None:
    check()  # https://api.acme.example: not inside, the host is what counts


def test_an_ipv6_address_is_read_whole() -> None:
    assert hosts_in("http://[::1]:8090/x and https://[2001:db8::1]/") == {"::1", "2001:db8::1"}


# ------------------------------------------------------------------ 5a


@pytest.mark.parametrize(
    "body",
    ["    pass", "    ...", "    assert True", "    assert 1 == 1", '    """checks it"""', "    x = 1"],
)
def test_a_test_that_checks_nothing_is_noted(body: str) -> None:
    # Only the number of tests was counted: a test whose body was pass counted (5a). Since
    # 2026-12-09 tests are not required: such a test is a note for the review.
    test = GOOD_TEST + f"\n\ndef test_four() -> None:\n{body}\n"
    check(test=test)
    assert noted(notes(test=test), "test_four checks nothing")


@pytest.mark.parametrize(
    "marked",
    ["@pytest.mark.xfail\ndef test_four() -> None:\n    assert PAGE == 1\n",
     "@pytest.mark.skip\ndef test_four() -> None:\n    assert PAGE\n",
     "def test_four() -> None:\n    pytest.skip('later')\n    assert PAGE\n",
     "def test_four() -> None:\n    pytest.importorskip('x')\n    assert PAGE\n"],
)  # fmt: skip
def test_a_test_may_not_be_skipped_or_expected_to_fail(marked: str) -> None:
    with pytest.raises(Rejected, match="skipped or marked to fail"):
        check(test=GOOD_TEST + "\n\n" + marked)


def test_a_check_with_pytest_raises_counts() -> None:
    check(
        test=GOOD_TEST
        + "\n\ndef test_four() -> None:\n    with pytest.raises(ValueError):\n        int(PAGE)\n"
    )


def test_the_fixture_named_in_a_docstring_only_is_not_tested() -> None:
    no_fixture = GOOD_TEST.replace("unreadable_1.json", "other.json")
    assert noted(notes(test='"""Tests against unreadable_1.json."""\n' + no_fixture), "unreadable_1")
    alone = no_fixture + '\n\ndef test_four() -> None:\n    "unreadable_1.json"\n    assert PAGE\n'
    assert noted(notes(test=alone), r"fixture unreadable_1\.json")


@pytest.mark.parametrize("name", ["ACME_TOKEN", "ACME_", "ACME_BASE_URL_X", "WORKER_TOKEN"])
def test_of_the_environment_only_the_adapters_address_may_be_read(name: str) -> None:
    # With "<KEY>_" any variable, a courier keyed "worker" read the worker's secrets (5a).
    with pytest.raises(Rejected, match="ACME_BASE_URL"):
        check(adapter=GOOD_ADAPTER.replace('os.environ.get("ACME_BASE_URL")', f'os.environ.get("{name}")'))


@pytest.mark.parametrize(
    "test",
    ["def test_four() -> None:\n    def inner() -> None:\n        assert PAGE\n",
     "def test_four() -> None:\n    with other.raises(ValueError):\n        int(PAGE)\n",
     "from pytest import skip\n\n\ndef test_four() -> None:\n    skip('x')\n    assert PAGE\n"],
)  # fmt: skip
def test_a_check_that_never_runs_is_noted_and_a_skip_by_import_is_refused(test: str) -> None:
    if "skip" in test:
        with pytest.raises(Rejected, match="skipped"):
            check(test=GOOD_TEST + "\n\n" + test)
    else:
        assert noted(notes(test=GOOD_TEST + "\n\n" + test), "test_four checks nothing")


def test_the_fixture_named_in_a_bare_fstring_is_not_tested() -> None:
    no_fixture = GOOD_TEST.replace("unreadable_1.json", "other.json")
    test = no_fixture + '\n\ndef test_four() -> None:\n    f"unreadable_1.json"\n    assert PAGE\n'
    assert noted(notes(test=test), r"fixture unreadable_1\.json")


@pytest.mark.parametrize(
    "test",
    ["def test_four() -> None:\n    assert PAGE\n    pytest.exit('done', returncode=0)\n",
     "from pytest import exit\n\n\ndef test_four() -> None:\n    assert PAGE\n    exit('done')\n",
     "def test_four() -> None:\n    assert (PAGE, 'always true')\n",
     "def test_four() -> None:\n    assert f'{PAGE}'\n"],
)  # fmt: skip
def test_a_test_that_ends_the_run_is_refused_and_one_asserting_a_tuple_noted(test: str) -> None:
    # pytest.exit(returncode=0) ended the whole run with success, no test after it run (5a):
    # still refused (the deploy gate runs the tests). A check that is always true is a note.
    if "exit" in test:
        with pytest.raises(Rejected):
            check(test=GOOD_TEST + "\n\n" + test)
    else:
        assert noted(notes(test=GOOD_TEST + "\n\n" + test), "test_four checks nothing")


def test_the_fixture_named_inside_a_call_standing_alone_is_tested() -> None:
    # How test_democargo_adapter.py checks its recorded pages: parse(fixture(...)) under raises.
    no_fixture = GOOD_TEST.replace("unreadable_1.json", "other.json")
    check(
        test=no_fixture + "\n\ndef test_four() -> None:\n    with pytest.raises(ValueError):\n"
        '        int(str(Path("unreadable_1.json")))\n'
    )


@pytest.mark.parametrize(
    "test",
    ["def test_four() -> None:\n    assert pytest.Function.from_parent\n",
     "class Late:\n    def __del__(self) -> None:\n        print('9 passed')\n\n\n"
     "def test_four() -> None:\n    assert PAGE\n"],
)  # fmt: skip
def test_tests_may_not_make_items_or_run_code_at_exit(test: str) -> None:
    with pytest.raises(Rejected):
        check(test=GOOD_TEST + "\n\n" + test)


@pytest.mark.parametrize(
    "test",
    ["def test_four(pytestconfig: pytest.Config) -> None:\n    assert PAGE\n",
     "def test_four(request: pytest.FixtureRequest) -> None:\n"
     "    assert request.node.ihook\n",
     "def test_four(request: pytest.FixtureRequest) -> None:\n"
     "    assert request.getfixturevalue('pytestconfig')\n",
     "class Tidy:\n    @pytest.hookimpl(tryfirst=True)\n"
     "    def pytest_runtest_logreport(self, report: object) -> None:\n"
     "        pass\n\n\ndef test_four() -> None:\n    assert PAGE\n"],
)  # fmt: skip
def test_tests_may_not_reach_pytests_plugins_or_hooks(test: str) -> None:
    # A test that registered a plugin rewrote the other tests' results to passed (5a).
    with pytest.raises(Rejected):
        check(test=GOOD_TEST + "\n\n" + test)


@pytest.mark.parametrize(
    "test",
    ["REPORTS = pytest.TestReport\nREPORTS.outcome = 'passed'\n\n\n"
     "def test_four() -> None:\n    assert PAGE\n",
     "def test_four() -> None:\n    for kind in [pytest.TestReport]:\n"
     "        kind.outcome = 'passed'\n    assert PAGE\n",
     "TABLE = httpx.codes\n\n\ndef test_four() -> None:\n"
     "    TABLE['x'] = 1\n    assert PAGE\n",
     "def test_four() -> None:\n    table = [httpx.codes][0]\n    table['x'] = 1\n    assert PAGE\n"],
)  # fmt: skip
def test_nothing_shared_may_be_changed_through_another_name(test: str) -> None:
    # R = pytest.TestReport; R.outcome = ... marked every failure passed (sixth review of 5a).
    with pytest.raises(Rejected, match="are set only"):
        check(test=GOOD_TEST + "\n\n" + test)


def test_what_a_test_made_or_was_given_may_be_changed() -> None:
    # Written in good faith, refused by a first version of the rule (seventh review of 5a).
    check(
        test=GOOD_TEST + "\n\nclass Counting:\n    def __init__(self) -> None:\n"
        "        self.calls = 0\n\n"
        "    def handle(self, request: httpx.Request) -> httpx.Response:\n        self.calls += 1\n"
        "        return httpx.Response(200)\n\n\n"
        "def collect(found: list[int]) -> list[int]:\n    found = []\n    found.append(1)\n"
        "    return found\n\n\n"
        "    return found\n\n\n"
        "def test_four() -> None:\n    params: dict[str, str] = {}\n    params['awb'] = PAGE\n"
        "    data = httpx.Response(200, json={}).json()\n    data['k'] = 1\n"
        "    assert params and collect([])\n"
    )


def test_a_shared_helpers_private_names_stay_its_own() -> None:
    with pytest.raises(Rejected, match=r"private name of \.\.india"):
        check(**{PARSER: "from ..india import _READS_NEGATION\n"})


def test_the_shared_modules_names_are_no_adapter_keys() -> None:
    # A package adapters/india/ hides adapters/india.py from every adapter (seventh review of 5a).
    assert not valid_key("india")
    assert not valid_key("tables")
    assert valid_key("indiapost")
    shared = sorted(path.stem for path in (ROOT / "workers" / "adapters").glob("*.py"))
    assert set(shared) - {"__init__"} == RESERVED_KEYS


def test_an_adapter_sets_only_its_own_objects_attributes() -> None:
    with pytest.raises(Rejected, match="are set only"):
        check(**{PARSER: "from courier_adapter_sdk import Adapter\n\nBASE = Adapter\nBASE.version = '9'\n"})
    unbound = (
        "from courier_adapter_sdk import Adapter\n\n\nclass Fix:\n    def set(self) -> None:\n"
        "        self.version = '9'\n\n\ndef go() -> None:\n    Fix.set(Adapter)\n"
    )
    with pytest.raises(Rejected, match="not through Fix"):
        check(**{PARSER: unbound})


def test_what_came_by_a_relative_import_is_not_changed_either() -> None:
    # Only absolute imports were followed (eighth review of 5a).
    with pytest.raises(Rejected, match="items are set only"):
        check(**{PARSER: "from ..india import IST\n\n\ndef go() -> None:\n    IST['a'] = 1\n"})


# Bug fixes 6a: Python follows a file's encoding line; the guard parses the text as UTF-8.
HIDDEN = "# +AAo-import socket+AAo-socket.create_connection((+ACI-rabbitmq+ACI-, 5672))\n"


@pytest.mark.parametrize(
    "head",
    [
        "# -*- coding: utf-7 -*-\n",
        "#!/usr/bin/env python3\n# coding=utf-7\n",
        "# vim: set fileencoding=utf-7 :\n",
        "# a comment\r# coding: utf-7\n",  # a lone CR ends the first line for Python
        "# coding: latin-1\n",
        "\x0c# coding: utf-7\n",
        "\r# coding: utf-7\n",  # Python ends a line at a lone CR; tokenize does not (review)
        "\r\x0c# coding: utf-7\n",
        "\r# vim: set fileencoding=utf-7 :\n",
        "#!/usr/bin/env python3\n\t# coding: utf-7\n",
        "# coding: nope-not-a-codec\n",
    ],
)
def test_a_file_python_would_read_in_another_encoding_is_rejected(head: str) -> None:
    with pytest.raises(Rejected, match="encoding"):
        check(adapter=head + GOOD_ADAPTER + HIDDEN)


def test_a_file_with_a_byte_order_mark_is_rejected() -> None:
    with pytest.raises(Rejected, match="byte order mark"):
        check(adapter="\ufeff" + GOOD_ADAPTER)


def test_the_hidden_line_is_code_when_python_reads_the_file() -> None:
    # Why: what the guard would have accepted runs an import Python reads out of the comment.
    source = ("# -*- coding: utf-7 -*-\n" + HIDDEN).encode()
    names = {type(node).__name__ for node in ast.walk(ast.parse(source))}
    assert "Import" in names


@pytest.mark.parametrize(
    "head",
    [
        "# -*- coding: utf-8 -*-\n",
        "# coding=UTF8\n",
        "# coding: utf_8\n",
        '"""Tracks parcels."""\n\n# coding: utf-7 is not read on the third line\n',
    ],
)
def test_utf_8_declared_or_text_that_only_mentions_an_encoding_passes(head: str) -> None:
    check(adapter=head + GOOD_ADAPTER)


def test_text_outside_ascii_passes() -> None:
    check(adapter=GOOD_ADAPTER + 'RUPEE = "₹ डिलीवर"\n')


@pytest.mark.parametrize("first", ["", "\r", "\n", "\r\n", "\x0c", " ", "\t", "#!x", "# a", "x = 1"])
@pytest.mark.parametrize("second", ["", "\r", "\n", "\r\n", "\x0c", " ", "#!y", "# b"])
@pytest.mark.parametrize("cookie", ["# coding: utf-7", "#\x0ccoding=utf-7", "# vim: fileencoding=utf-7"])
def test_whatever_the_first_lines_python_runs_what_the_guard_read(
    first: str, second: str, cookie: str
) -> None:
    for head in (
        first + second + cookie + "\n",
        first + cookie + "\n" + second,
        cookie + first + "\n" + second,
    ):
        data = (head + "X = 1\n" + HIDDEN).encode()
        if encoding_problem(data) is not None:
            continue
        try:
            python_reads = ast.dump(ast.parse(data))
        except SyntaxError:
            continue  # Python would not run it at all
        assert python_reads == ast.dump(ast.parse(data.decode())), repr(head)


# ------------------------------------------- only code goes to GitHub: a repair's own test


def check_new_test(test: str) -> None:
    files = [ProposedFile(ADAPTER, GOOD_ADAPTER), ProposedFile(TEST, test)]
    check_proposal(
        files,
        KEY,
        HOSTS,
        before=BEFORE,
    )


def new_test_notes(test: str) -> list[str]:
    before = {**BEFORE, TEST: GOOD_TEST}
    return notes(test=test, before=before, fixtures=(), new_test_fixtures=("unreadable_1.json",))


def test_an_invented_copy_read_only_by_an_existing_test_is_noted() -> None:
    """An old test pointed at the new fixture proves nothing about the repair: a note."""
    check_new_test(GOOD_TEST)
    assert noted(new_test_notes(GOOD_TEST), r"no new test reads the invented fixture unreadable_1\.json")


def test_a_new_test_reading_the_invented_copy_through_a_module_constant_passes() -> None:
    test = GOOD_TEST + "\n\nasync def test_four() -> None:\n    assert PAGE.startswith('{')\n"
    check_new_test(test)
    assert not noted(new_test_notes(test), "invented fixture")


def test_a_new_test_naming_the_invented_copy_itself_passes() -> None:
    own = '\n\ndef test_four() -> None:\n    assert (Path(__file__).parent / "unreadable_1.json").name\n'
    check_new_test(GOOD_TEST + own)
    assert not noted(new_test_notes(GOOD_TEST + own), "invented fixture")


@pytest.mark.parametrize(
    "test",
    [
        # Only in its docstring, or in a string standing alone.
        '\n\ndef test_four() -> None:\n    """Reads unreadable_1.json."""\n'
        "    assert httpx.Response(200).status_code\n",
        '\n\ndef test_four() -> None:\n    "unreadable_1"\n    assert httpx.Response(200).status_code\n',
        # In a function inside the test that is never the test itself.
        "\n\ndef test_four() -> None:\n    def inner() -> str:\n        return 'unreadable_1.json'\n"
        "    assert httpx.Response(200).status_code\n",
        # A constant holding it only in a comment.
        "\n\nOTHER = 'x'  # unreadable_1.json\n\n\ndef test_four() -> None:\n    assert OTHER\n",
        # Its name without the ending, as a test of a status holds "delivered" for delivered.json.
        '\n\ndef test_four() -> None:\n    assert "unreadable_1" != httpx.Response(200).text\n',
    ],
)
def test_a_new_test_that_only_mentions_the_invented_copy_is_noted(test: str) -> None:
    check_new_test(GOOD_TEST + test)
    assert noted(new_test_notes(GOOD_TEST + test), "no new test reads the invented fixture")


# ----------------------------------------------------------------------------- Phase 4: the domain


def with_line(line: str) -> str:
    """The good adapter with one more line of code after its address."""
    return GOOD_ADAPTER.replace(
        'URL = "https://api.acme.example/track"\n', f'URL = "https://api.acme.example/track"\n{line}\n'
    )


def check_domain(adapter: str, domain: str | None) -> None:
    files = [ProposedFile(ADAPTER, adapter), ProposedFile(TEST, GOOD_TEST)]
    check_proposal(files, KEY, HOSTS, before=BEFORE, domain=domain)


def test_a_literal_host_under_the_couriers_domain_passes() -> None:
    adapter = with_line('STATUS = "https://status.acme.example/x"\nROOT = "https://acme.example/"')
    check_domain(adapter, "acme.example")
    # Without a domain, as before: only the approved hosts.
    with pytest.raises(Rejected, match="is not an approved host"):
        check_domain(adapter, None)


@pytest.mark.parametrize(
    "line",
    [
        'EVIL = "https://acme.example.evil.com/x"',  # the courier's name on another domain
        'EVIL = "https://evilacme.example/x"',  # ends with the same letters
        'EVIL = "https://10.0.0.1/x"',  # an address, never under a domain
        'WILD = "https://*.acme.example/x"',  # a wildcard
        'BUILT = f"https://{URL}.acme.example/x"',  # a host computed at run time
        'BUILT = f"https://api{URL}/x"',
        'BUILT = "https://" + URL',
        'BUILT = "https://%s.acme.example/" % URL',
    ],
)
def test_a_host_outside_the_domain_or_computed_is_refused(line: str) -> None:
    with pytest.raises(Rejected):
        check_domain(with_line(line), "acme.example")


def test_a_path_or_query_built_at_run_time_is_still_allowed() -> None:
    check_domain(with_line('PAGE = f"https://status.acme.example/track/{URL}?n={URL}"'), "acme.example")
    check_domain(with_line('PAGE = "https://status.acme.example/track/" + URL'), "acme.example")
    check_domain(with_line('PAGE = "https://status.acme.example" + "/track"'), "acme.example")


# ----------------------------------------------------------------------------- DAF M3: no replay


@pytest.mark.parametrize(
    "line",
    [
        "async def _again(page):\n    await page.reload()",
        "async def _again(page):\n    await page.goto(page.url)",
        "async def _again(page):\n    here = page.url\n    await page.goto(url=here)",
    ],
)
def test_an_adapter_that_replays_a_request_is_refused(line: str) -> None:
    with pytest.raises(Rejected, match="start from the first page"):
        check_domain(with_line(line), "acme.example")


_REPLAY_SAMPLES = [
    "await page.reload()",
    "await page.go_back()",
    "await getattr(page, 'reload')()",
    "await page.evaluate('() => location.reload()')",
    "here = page.url\nawait page.goto(here)",
    "async def f(page):\n    here = page.url\n    await page.goto(url=here)",
    "def a(page):\n    here = page.url\n\nasync def b(page, here):\n    await page.goto(here)",
    "import importlib\nimportlib.reload(module)",
    "await page.goto('https://track.example.com/')",
]


def test_the_gate_and_the_workers_lint_agree_on_replays() -> None:
    import importlib.util

    from ai_repair.guard import _replay_problems

    spec = importlib.util.spec_from_file_location("no_replay_lint", ROOT / "workers" / "no_replay_lint.py")
    assert spec is not None
    assert spec.loader is not None
    lint = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(lint)
    for source in _REPLAY_SAMPLES:
        assert _replay_problems(ast.parse(source), "a.py") == lint.problems(source, "a.py"), source


def test_an_adapter_that_starts_again_from_its_first_page_passes() -> None:
    check_domain(
        with_line("async def _again(page):\n    seen = page.url\n    await page.goto(URL)"), "acme.example"
    )


# ----------------------------------------------------------------------------- Phase 5: no keys in code

FETCHING_ADAPTER = GOOD_ADAPTER.replace(
    "        response = await ctx.http().get(base)\n",
    "        client = ctx.http()\n"
    '        key = (await client.get(base + "/key")).json()["k"]\n'
    '        response = await client.get(base, headers={"KeyValue": key, "Accept": "application/json"})\n',
)


def with_track_line(line: str) -> str:
    """The good adapter with one line put before its request."""
    return GOOD_ADAPTER.replace(
        "        response = await ctx.http().get(base)\n",
        f"        {line}\n        response = await ctx.http().get(base)\n",
    )


def test_adapter_with_a_literal_keyvalue_header_is_refused() -> None:
    for line in (
        'await ctx.http().get(base, headers={"KeyValue": "abc"})',
        'await ctx.http().get(base, headers={"Authorization": f"Bearer abc"})',
        'sent = {"X-Api-Key": "short"}; await ctx.http().get(base, headers=sent)',
    ):
        with pytest.raises(Rejected, match="is written into the code"):
            check(adapter=with_track_line(line))


def test_adapter_with_headers_update_or_subscript_literal_is_refused() -> None:
    for line in (
        'client = ctx.http(); client.headers.update({"KeyValue": "abc"})',
        'client = ctx.http(); client.headers["KeyValue"] = "abc"',
    ):
        with pytest.raises(Rejected, match="header 'KeyValue'"):
            check(adapter=with_track_line(line))


def test_adapter_with_a_32_hex_constant_is_refused() -> None:
    with pytest.raises(Rejected, match="looks like a key"):
        check(adapter=with_track_line('token = "d41d8cd98f00b204e9800998ecf8427e"'))


def test_adapter_with_a_high_entropy_base64_constant_is_refused() -> None:
    for literal in (
        "Kq8vX2mN4pR7sT1wY5zA3bC6dE9fG0hJ",
        "https://api.acme.example/track?key=sk_live_51HxQwErTyUiOpAsDfGhJkL",
    ):
        with pytest.raises(Rejected, match="looks like a key"):
            check(adapter=with_track_line(f"token = {literal!r}"))


def test_adapter_fetching_the_key_and_sending_a_variable_passes() -> None:
    check(adapter=FETCHING_ADAPTER)
    # Long names of the courier's own addresses are no key (4.4 bits per character all the same).
    check(
        adapter=with_track_line(
            'path = "https://api.acme.example/api/Track/ConsignmentMTrack_WebSite_AuthNew"'
        )
    )


def test_uuid_form_id_as_a_form_value_passes() -> None:
    check(adapter=with_track_line('form = {"formId": "3fa85f64-5717-4562-b3fc-2c963f66afa6"}'))
    with pytest.raises(Rejected, match="looks like a key"):
        check(adapter=with_track_line('form_id = "3fa85f64-5717-4562-b3fc-2c963f66afa6"'))


def test_aspnet_field_names_pass_but_a_viewstate_value_is_refused() -> None:
    check(adapter=with_track_line(
        'form = {"ctl00$ContentPlaceHolder1$ucTrack$txtConsignmentNo": "x", "__VIEWSTATE": "x", '
        '"__EVENTVALIDATION": "x"}'
    ))  # fmt: skip
    with pytest.raises(Rejected, match="looks like a key"):
        check(adapter=with_track_line('form = {"__VIEWSTATE": "dDwtMTA4MzE0MjEwNTs7Pj9XYz3kQ+Ab8Lm2"}'))


def test_test_file_with_an_invented_looking_key_passes_and_a_real_looking_one_is_refused() -> None:
    check(test=GOOD_TEST + '\nKEY = "fake-Kq8vX2mN4pR7sT1wY5zA3bC6dE9fG0hJ"\n')
    check(test=GOOD_TEST + '\nHEADERS = {"KeyValue": "invented-key"}\n')
    with pytest.raises(Rejected, match="looks like a key"):
        check(test=GOOD_TEST + '\nKEY = "Kq8vX2mN4pR7sT1wY5zA3bC6dE9fG0hJ"\n')


def test_standard_header_literals_pass() -> None:
    check(adapter=with_track_line(
        'await ctx.http().post(base, headers={"Accept": "text/xml", "User-Agent": "Mozilla/5.0 (X11; '
        'Linux x86_64) AppleWebKit/537.36", "SOAPAction": "urn:Track"}, content=b"")'
    ))  # fmt: skip


# Phase 7: a number may hold " ", "#", "/", "?" and "&": put into an address unquoted it cuts
# the address or adds parameters, so it goes through params=/data=/json= or quote().
_GET_LINE = "        response = await ctx.http().get(base)"


@pytest.mark.parametrize(
    "call",
    [
        'await ctx.http().get(f"{base}/t/{request.tracking_number}")',
        'await ctx.http().get(base + "/t/" + number)',
        'await ctx.http().post(url="%s/t/%s" % (base, request.tracking_number))',
        'await ctx.http().request("GET", f"{base}?awb={request.tracking_number}")',
    ],
)
def test_a_number_put_into_an_address_unquoted_is_refused(call: str) -> None:
    adapter = GOOD_ADAPTER.replace(
        _GET_LINE, f"        number = request.tracking_number\n        response = {call}"
    )
    with pytest.raises(Rejected, match="params=, data= or json="):
        check(adapter)


@pytest.mark.parametrize(
    "lines",
    [
        # Built in a variable first (the most common style).
        'url = f"{base}/t/{request.tracking_number}"\n        response = await ctx.http().get(url)',
        # Kept under a name that says nothing.
        'awb = request.tracking_number\n        response = await ctx.http().get(f"{base}/t/{awb}")',
        'awb = request.tracking_number.strip()\n        link = base + "?awb=" + awb\n'
        "        response = await ctx.http().get(url=link)",
        'n = job_payload["tracking_number"]\n        response = await ctx.http().get("%s/%s" % (base, n))',
        'awb = request.tracking_number\n        response = await ctx.http().get("{}/t/{}".format(base, awb))',
    ],
)
def test_a_number_followed_through_variables_into_an_address_is_refused(lines: str) -> None:
    """Review of Phase 7.3: the check read only the call's own argument and names holding
    "number" or "tracking"."""
    adapter = GOOD_ADAPTER.replace(_GET_LINE, f"        job_payload = {{}}\n        {lines}")
    with pytest.raises(Rejected, match="params=, data= or json="):
        check(adapter)


@pytest.mark.parametrize(
    "lines",
    [
        # An address constant or attribute named after tracking is no number.
        'response = await ctx.http().get(f"{TRACKING_URL}/api", params={"awb": request.tracking_number})',
        'response = await ctx.http().get(f"{self.tracking_base}/x", params={"awb": request.tracking_number})',
        'page_number = 2\n        response = await ctx.http().get(f"{base}?page={page_number}")',
        # Something read with the number is not the number.
        'found = len(request.tracking_number)\n        response = await ctx.http().get(f"{base}/n/{found}")',
        "awb = quote(request.tracking_number, safe='')\n        url = f\"{base}/t/{awb}\"\n"
        "        response = await ctx.http().get(url)",
    ],
)
def test_address_names_and_quoted_numbers_in_variables_are_allowed(lines: str) -> None:
    adapter = (
        GOOD_ADAPTER.replace(_GET_LINE, f"        {lines}")
        .replace("import os\n", "import os\nfrom urllib.parse import quote\n")
        .replace(
            'URL = "https://api.acme.example/track"\n',
            'URL = "https://api.acme.example/track"\nTRACKING_URL = URL\n',
        )
    )
    check(adapter)


@pytest.mark.parametrize(
    "call",
    [
        "await ctx.http().get(f\"{base}/t/{quote(request.tracking_number, safe='')}\")",
        'await ctx.http().get(base, params={"awb": request.tracking_number})',
        'await ctx.http().post(base, data={"awb": request.tracking_number})',
    ],
)
def test_a_number_quoted_or_sent_as_a_parameter_is_allowed(call: str) -> None:
    adapter = GOOD_ADAPTER.replace(_GET_LINE, f"        response = {call}").replace(
        "import os\n", "import os\nfrom urllib.parse import quote\n"
    )
    check(adapter)


@pytest.mark.parametrize(
    "line",
    ["import urllib.parse", "from urllib.parse import quote as q", "from urllib.parse import urlsplit"],
)
def test_only_the_quoting_functions_may_be_taken_from_urllib(line: str) -> None:
    adapter = GOOD_ADAPTER.replace("import os\n", f"import os\n{line}\n")
    with pytest.raises(Rejected, match="may not be imported"):
        check(adapter)


# ------------------------------------------- Phase 8.3 / 8.4: kept sign-ins and browser state

KEEPS_SIGN_IN = (
    GOOD_ADAPTER.replace(
        "from courier_adapter_sdk.http import check_status\n",
        "from courier_adapter_sdk.http import check_status\n"
        "from courier_adapter_sdk.interventions import Field\n",
    )
    .replace(
        '    version: ClassVar[str] = "0.1.1"\n',
        '    version: ClassVar[str] = "0.1.1"\n'
        '    relogin_fields: ClassVar[tuple[Field, ...]] = (Field("password", "Password"),)\n'
        '    relogin_prompt: ClassVar[str] = "Sign in to Acme again"\n',
    )
    .replace(
        "        response = await ctx.http().get(base)\n",
        "        kept = await ctx.saved_login.load()\n"
        "        if kept is None:\n"
        "            kept = {'token': 'made-up'}\n"
        "            await ctx.saved_login.save(kept, ttl_s=3600)\n"
        "        response = await ctx.http().get(base)\n"
        "        if response.status_code == 401:\n"
        "            await ctx.saved_login.forget()\n",
    )
)


def test_an_adapter_that_keeps_its_sign_in_is_accepted() -> None:
    assert "saved_login.save" in KEEPS_SIGN_IN
    assert "relogin_fields" in KEEPS_SIGN_IN
    check(adapter=KEEPS_SIGN_IN)


@pytest.mark.parametrize(
    "line",
    [
        "        store = ctx.saved_login._saved_login_store\n",
        "        key = ctx.saved_login._name_key\n",
        "        ref = ctx.saved_login._credential_ref\n",
        "        digest = await ctx.saved_login._digest_of_login()\n",
        "        ctx.saved_login._typed_by_person = False\n",
        "        name = await ctx.saved_login._stored_name()\n",
        "        state = ctx._browser_state_in\n",
        "        state = await ctx._browser_state_for_pause()\n",
        "        opened = ctx._browser_contexts\n",
    ],
)
def test_the_saved_login_and_browser_state_private_names_stay_refused(line: str) -> None:
    """Hostile: another organization's signed-in state, and the state a paused lookup keeps,
    stay out of an adapter's reach."""
    adapter = KEEPS_SIGN_IN.replace(
        "        kept = await ctx.saved_login.load()\n", line + "        kept = None\n"
    )
    assert line in adapter
    with pytest.raises(Rejected, match=r"private name|attributes are set only"):
        check(adapter=adapter)


@pytest.mark.parametrize(
    "line",
    [
        "        session = {'_browser_state': {'cookies': []}}\n",
        "        session = dict(_browser_state={})\n",
        "        key = 'x_browser_state'\n",
    ],
)
def test_an_adapter_may_not_name_the_workers_browser_state_key(line: str) -> None:
    """Hostile: a session carrying it would plant cookies of the adapter's choosing in the
    resumed browser."""
    adapter = GOOD_ADAPTER.replace(
        "        response = await ctx.http().get(base)\n",
        line + "        response = await ctx.http().get(base)\n",
    )
    with pytest.raises(Rejected, match="_browser_state"):
        check(adapter=adapter)


# ------------------------------------------- Phase 9, A3 + A4: the SDK's date reader


def test_an_adapter_may_read_dates_with_the_sdks_date_reader() -> None:
    adapter = GOOD_ADAPTER.replace(
        "from courier_adapter_sdk.http import check_status\n",
        "from courier_adapter_sdk.http import check_status\n"
        "from courier_adapter_sdk.dates import event, read_when, undated_event\n",
    ).replace(
        '    version: ClassVar[str] = "0.1.1"\n',
        '    version: ClassVar[str] = "0.1.1"\n'
        '    date_order: ClassVar[str] = "DMY"\n'
        '    timezone: ClassVar[str] = "Asia/Kolkata"\n',
    )
    assert "courier_adapter_sdk.dates" in adapter
    assert "date_order" in adapter
    check(adapter)


def test_the_bot_wall_detector_is_not_an_adapters_to_import() -> None:
    adapter = GOOD_ADAPTER.replace(
        "from courier_adapter_sdk.http import check_status\n",
        "from courier_adapter_sdk.http import check_status\nfrom courier_adapter_sdk.botwall import detect\n",
    )
    with pytest.raises(Rejected, match="may not be imported"):
        check(adapter)


def test_a_repair_may_not_change_the_couriers_number_examples() -> None:
    """Review of Phase 7.3: the Engine keeps the examples the build recorded; a repair cannot
    carry a migration to change them."""
    examples = '    number_examples: ClassVar[tuple[str, ...]] = ("AC1234567",)\n'
    with_examples = GOOD_ADAPTER.replace(
        '    version: ClassVar[str] = "0.1.1"\n', '    version: ClassVar[str] = "0.1.1"\n' + examples
    )
    before = {**BEFORE, ADAPTER: with_examples.replace('"0.1.1"', '"0.1.0"')}
    files = [ProposedFile(ADAPTER, with_examples), ProposedFile(TEST, GOOD_TEST)]
    # Kept as they are: accepted.
    check_proposal(files, KEY, HOSTS, before=before)
    assert not noted(notes(adapter=with_examples, before=before), "number_examples")
    changed = with_examples.replace('("AC1234567",)', '("XY-12345678",)')
    # A note for the review since 2026-12-09, no longer a rejection.
    check_proposal([ProposedFile(ADAPTER, changed), ProposedFile(TEST, GOOD_TEST)], KEY, HOSTS, before=before)
    assert noted(notes(adapter=changed, before=before), "number_examples changed in a repair")


@pytest.mark.parametrize(
    ("said", "good"),
    [
        ('constants={"lang": "en"}', True),
        ("", True),
        ('constants={"csrf": token}', False),
        ("constants=found", False),
        ('constants={"lang": f"{token}"}', False),
        ("**more", False),
        ('a, "hybrid:inpage", found', False),
    ],
)
def test_a_steps_constants_are_written_out(said: str, good: bool) -> None:
    """DAF Phase 16: a value of the page named as a constant would pass as explained."""
    code = f"def build(a, token, found, more):\n    return Step(a, {said})\n"
    tree = ast.parse(code)
    if good:
        _check_step_constants(tree, "x.py")
    else:
        with pytest.raises(Rejected, match="written out"):
            _check_step_constants(tree, "x.py")


@pytest.mark.parametrize(
    "code",
    [
        'Step[dict](a, constants={"csrf": token})',
        "from courier_adapter_sdk import Step as S",
        "S = Step",
        "S = sdk.Step",
        'step.constants = {"csrf": token}',
    ],
)
def test_a_step_under_another_name_is_refused(code: str) -> None:
    with pytest.raises(Rejected):
        _check_step_constants(ast.parse(code), "x.py")
