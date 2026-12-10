"""The automatic update's gate and sandboxed check (ai_repair/deploy_gate.py)."""

from __future__ import annotations

import os
import shutil
import subprocess
from pathlib import Path

import httpx
import pytest

from ai_repair import deploy_gate
from ai_repair.github import GitHub
from ai_repair.sandbox import Bubblewrap
from ai_repair.scaffold import ProviderSpec, scaffold

from .conftest import ROOT, VENV, git

AI = ("-c", "user.name=courier-ai-repair", "-c", f"user.email={deploy_gate.AI_EMAIL}")
TRAILER = "\n\nRepair-Task: 00000000-0000-0000-0000-000000000000"
ADAPTER = '"""Test courier."""\n\nVALUE = 1\n'


@pytest.fixture
def repo(source: Path) -> Path:
    """The source repository with the templates in it, as on the deploy host."""
    shutil.copytree(
        ROOT / "courier-ai-repair" / "ai_repair",
        source / "courier-ai-repair" / "ai_repair",
        ignore=shutil.ignore_patterns("__pycache__"),
    )
    git(source, "add", "-A")
    git(source, "commit", "--quiet", "-m", "templates")
    return source


def ai_commit(repo: Path, subject: str) -> str:
    subprocess.run(["git", *AI, "commit", "--quiet", "-m", subject + TRAILER], cwd=repo, check=True)
    return git(repo, "rev-parse", "HEAD")


def human_commit(repo: Path, subject: str) -> str:
    git(repo, "commit", "--quiet", "-m", subject)
    return git(repo, "rev-parse", "HEAD")


def new_courier(
    repo: Path,
    key: str = "gatetest",
    login: bool = False,
    name: str = "Gate Test",
    optional_login: bool = False,
    method: str = "scrape",
) -> None:
    """What the repair service writes for a new courier, without committing it."""
    spec = ProviderSpec.from_request(
        {"code": key, "name": name, "method": method, "hosts": ["gate.example"],
         "needs_credential": login, "login": optional_login}
    )  # fmt: skip
    scaffold(repo, spec)
    folder = repo / "courier-adapters" / "adapters" / key
    folder.mkdir()
    (folder / "__init__.py").write_text(ADAPTER)
    (folder / "__main__.py").write_text(ADAPTER)
    (repo / "courier-adapters" / "tests" / f"test_{key}_adapter.py").write_text("def test_it():\n    pass\n")
    fixtures = repo / "courier-adapters" / "tests" / "fixtures" / key
    fixtures.mkdir(parents=True)
    (fixtures / "page.html").write_text("<p>delivered</p>\n")
    git(repo, "add", "-A")


def run_gate(repo: Path, start: str) -> list[str]:
    return deploy_gate.gate(repo, start, "HEAD")


@pytest.mark.parametrize("login", [False, True])
def test_a_new_courier_written_by_the_templates_passes(repo: Path, login: bool) -> None:
    start = git(repo, "rev-parse", "HEAD")
    new_courier(repo, login=login)
    ai_commit(repo, "AI: new adapter for Gate Test")
    assert run_gate(repo, start) == []


def test_a_new_courier_with_an_optional_login_passes(repo: Path) -> None:
    """The Engine sends "login": true without needs_credential (bug fixes 9, M11)."""
    start = git(repo, "rev-parse", "HEAD")
    new_courier(repo, optional_login=True)
    [migration] = (repo / "courier-engine" / "migrations").glob("*_provider_gatetest.sql")
    assert "requires_credential" in migration.read_text()
    assert "300000, false,\n" in migration.read_text()
    assert "worker-tokens/gatetest.env" in (repo / "infrastructure" / "docker-compose.yml").read_text()
    ai_commit(repo, "AI: new adapter for Gate Test")
    assert run_gate(repo, start) == []


def test_a_new_courier_with_a_required_login_passes(repo: Path) -> None:
    start = git(repo, "rev-parse", "HEAD")
    new_courier(repo, login=True, optional_login=True)
    [migration] = (repo / "courier-engine" / "migrations").glob("*_provider_gatetest.sql")
    assert "300000, true,\n" in migration.read_text()
    ai_commit(repo, "AI: new adapter for Gate Test")
    assert run_gate(repo, start) == []


@pytest.mark.parametrize("login", [False, True])
def test_a_migration_claiming_another_login_than_its_files_is_refused(repo: Path, login: bool) -> None:
    """Required login whose migration says optional but keeps the required-only line, or no
    login at all whose migration says a credential is required: neither is one of the three."""
    start = git(repo, "rev-parse", "HEAD")
    new_courier(repo, login=login)
    [migration] = (repo / "courier-engine" / "migrations").glob("*_provider_gatetest.sql")
    text = migration.read_text()
    flipped = (
        text.replace("300000, true,\n", "300000, false,\n")
        if login
        else text.replace("300000, false,\n", "300000, true,\n")
    )
    assert flipped != text
    migration.write_text(flipped)
    git(repo, "add", "-A")
    ai_commit(repo, "AI: new adapter")
    [reason] = run_gate(repo, start)
    assert migration.name in reason


def test_a_repair_of_one_adapter_passes(repo: Path) -> None:
    new_courier(repo)
    start = ai_commit(repo, "AI: new adapter")
    (repo / "courier-adapters" / "adapters" / "gatetest" / "parse.py").write_text(ADAPTER)
    (repo / "courier-adapters" / "tests" / "test_gatetest_repairs.py").write_text("X = 1\n")
    (repo / "courier-adapters" / "tests" / "fixtures" / "gatetest" / "page.html").unlink()
    git(repo, "add", "-A")
    ai_commit(repo, "AI: repair gatetest")
    assert run_gate(repo, start) == []


def test_a_worker_service_the_templates_did_not_write_is_refused(repo: Path) -> None:
    start = git(repo, "rev-parse", "HEAD")
    new_courier(repo)
    compose = repo / "infrastructure" / "docker-compose.yml"
    compose.write_text(
        compose.read_text().replace("  adapter-gatetest:\n", "  adapter-gatetest:\n    privileged: true\n")
    )
    git(repo, "add", "-A")
    ai_commit(repo, "AI: new adapter")
    [reason] = run_gate(repo, start)
    assert "docker-compose.yml" in reason


BROWSER_ADAPTER = "class A:\n    uses_browser = True\n"
COMPOSE = "infrastructure/docker-compose.yml"


def move_to_browser(repo: Path, key: str = "gatetest") -> None:
    """What the repair service does for an adapter that uses a browser (service._browser_worker)."""
    from ai_repair.scaffold import use_browser_worker

    (repo / "courier-adapters" / "adapters" / key / "adapter.py").write_text(BROWSER_ADAPTER)
    compose = repo / COMPOSE
    moved = use_browser_worker(compose.read_text(), key)
    assert moved is not None
    compose.write_text(moved)
    git(repo, "add", "-A")


def test_a_new_courier_gets_the_image_every_worker_shares(repo: Path) -> None:
    start = git(repo, "rev-parse", "HEAD")
    new_courier(repo)
    block = (repo / COMPOSE).read_text().split("  adapter-gatetest:\n")[1].split("\n\n")[0]
    assert "    image: *worker-image\n" in block
    ai_commit(repo, "AI: new adapter")
    assert run_gate(repo, start) == []


def test_a_new_courier_that_uses_a_browser_passes_on_the_browser_image(repo: Path) -> None:
    start = git(repo, "rev-parse", "HEAD")
    new_courier(repo, method="browser")
    move_to_browser(repo)
    ai_commit(repo, "AI: new adapter")
    assert run_gate(repo, start) == []


def test_a_new_courier_on_the_browser_image_without_a_browser_adapter_is_refused(repo: Path) -> None:
    start = git(repo, "rev-parse", "HEAD")
    new_courier(repo)
    move_to_browser(repo)
    (repo / "courier-adapters" / "adapters" / "gatetest" / "adapter.py").write_text(ADAPTER)
    git(repo, "add", "-A")
    ai_commit(repo, "AI: new adapter")
    [reason] = run_gate(repo, start)
    assert "docker-compose.yml" in reason


def test_a_repair_that_moves_its_worker_to_the_browser_image_passes(repo: Path) -> None:
    new_courier(repo)
    start = ai_commit(repo, "AI: new adapter")
    move_to_browser(repo)
    ai_commit(repo, "AI: repair gatetest")
    assert run_gate(repo, start) == []


@pytest.mark.parametrize("browser", [False, True])
def test_a_repair_that_changes_more_of_the_compose_file_is_refused(repo: Path, browser: bool) -> None:
    new_courier(repo)
    start = ai_commit(repo, "AI: new adapter")
    if browser:
        move_to_browser(repo)
    else:
        (repo / "courier-adapters" / "adapters" / "gatetest" / "adapter.py").write_text(BROWSER_ADAPTER)
    compose = repo / COMPOSE
    compose.write_text(
        compose.read_text().replace("  adapter-gatetest:\n", "  adapter-gatetest:\n    privileged: true\n")
    )
    git(repo, "add", "-A")
    ai_commit(repo, "AI: repair gatetest")
    [reason] = run_gate(repo, start)
    assert "docker-compose.yml" in reason


def test_a_repair_may_not_move_a_worker_whose_adapter_uses_no_browser(repo: Path) -> None:
    new_courier(repo)
    start = ai_commit(repo, "AI: new adapter")
    move_to_browser(repo)
    (repo / "courier-adapters" / "adapters" / "gatetest" / "adapter.py").write_text(ADAPTER)
    git(repo, "add", "-A")
    ai_commit(repo, "AI: repair gatetest")
    [reason] = run_gate(repo, start)
    assert "not a file the AI may change" in reason


@pytest.mark.parametrize(
    "image", ["image: courier-adapter-worker:local", "image: ghcr.io/someone/else-adapters:latest"]
)
def test_a_worker_with_an_image_of_its_own_is_refused_even_by_older_templates(repo: Path, image: str) -> None:
    # A pull request begun before the images were published: the templates before it wrote
    # an image of the worker's own, which the server would build, or fail to find.
    templates = repo / "courier-ai-repair" / "ai_repair" / "scaffold.py"
    text = templates.read_text()
    assert text.count("image: *worker-image") == 2  # its block, and the plain worker's lines
    templates.write_text(text.replace("image: *worker-image", image))
    git(repo, "add", "-A")
    start = human_commit(repo, "older templates")
    new_courier(repo)
    # What those templates write (the scaffold imported here is this checkout's).
    compose = repo / COMPOSE
    head, block = compose.read_text().split("  adapter-gatetest:\n")
    compose.write_text(
        head + "  adapter-gatetest:\n" + block.replace("    image: *worker-image\n", f"    {image}\n", 1)
    )
    git(repo, "add", "-A")
    ai_commit(repo, "AI: new adapter")
    [reason] = run_gate(repo, start)
    assert "shared image" in reason


def test_a_migration_the_templates_did_not_write_is_refused(repo: Path) -> None:
    start = git(repo, "rev-parse", "HEAD")
    new_courier(repo)
    [migration] = (repo / "courier-engine" / "migrations").glob("*_provider_gatetest.sql")
    migration.write_text(migration.read_text() + "\nDROP TABLE shipments;\n")
    git(repo, "add", "-A")
    ai_commit(repo, "AI: new adapter")
    [reason] = run_gate(repo, start)
    assert "migration" in reason or migration.name in reason


@pytest.mark.parametrize(
    "path",
    ["Makefile", "courier-adapters/tests/conftest.py", "courier-adapters/pyproject.toml",
     "courier-adapters/adapters/india.py", "infrastructure/auto-update.sh"],
)  # fmt: skip
def test_an_ai_commit_outside_its_adapter_is_refused(repo: Path, path: str) -> None:
    new_courier(repo)
    start = ai_commit(repo, "AI: new adapter")
    (repo / "courier-adapters" / "adapters" / "gatetest" / "parse.py").write_text(ADAPTER)
    target = repo / path
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text("# changed\n")
    git(repo, "add", "-A")
    ai_commit(repo, "AI: repair gatetest")
    [reason] = run_gate(repo, start)
    assert path in reason


@pytest.mark.parametrize(
    ("name", "head"),
    [
        ("parse.py", b"# -*- coding: utf-7 -*-\n"),
        ("parse.py", b"\r# coding: utf-7\n"),
        ("parse.py", b"\xef\xbb\xbf"),
        ("parse.py", b"# caf\xe9\n"),  # not UTF-8
        ("parse.py", b"X = 1\nY = 2\n# caf\xe9\n"),  # not UTF-8, after the lines Python looks at
        ("__init__.py", b"# coding: latin-1\n"),
    ],
)
def test_an_ai_commit_python_would_read_in_another_encoding_is_refused(
    repo: Path, name: str, head: bytes
) -> None:
    # Bug fixes 6a: the guard reads the text as UTF-8; Python follows an encoding line.
    new_courier(repo)
    start = ai_commit(repo, "AI: new adapter")
    hidden = b"# +AAo-import socket+AAo-socket.create_connection((+ACI-rabbitmq+ACI-, 5672))\n"
    (repo / "courier-adapters" / "adapters" / "gatetest" / name).write_bytes(head + ADAPTER.encode() + hidden)
    git(repo, "add", "-A")
    ai_commit(repo, "AI: repair gatetest")
    [reason] = run_gate(repo, start)
    assert name in reason
    expected = (
        "byte order mark" if head.startswith(b"\xef") else "not UTF-8" if b"\xe9" in head else "encoding"
    )
    assert expected in reason


def test_an_ai_commit_in_plain_utf_8_with_text_outside_ascii_passes(repo: Path) -> None:
    new_courier(repo)
    start = ai_commit(repo, "AI: new adapter")
    folder = repo / "courier-adapters" / "adapters" / "gatetest"
    (folder / "parse.py").write_text(
        "# -*- coding: utf-8 -*-\n" + ADAPTER + 'RUPEE = "₹"\n', encoding="utf-8"
    )
    git(repo, "add", "-A")
    ai_commit(repo, "AI: repair gatetest")
    assert run_gate(repo, start) == []


def test_an_ai_commit_to_two_adapters_is_refused(repo: Path) -> None:
    new_courier(repo)
    new_courier_two = repo / "courier-adapters" / "adapters" / "demosite"
    start = ai_commit(repo, "AI: new adapter")
    (repo / "courier-adapters" / "adapters" / "gatetest" / "parse.py").write_text(ADAPTER)
    (new_courier_two / "extra.py").write_text(ADAPTER)
    git(repo, "add", "-A")
    ai_commit(repo, "AI: repair")
    [reason] = run_gate(repo, start)
    assert "exactly one adapter" in reason


def test_a_commit_known_only_by_its_trailer_is_checked_too(repo: Path) -> None:
    start = git(repo, "rev-parse", "HEAD")
    (repo / "Makefile").write_text("all:\n")
    git(repo, "add", "-A")
    human_commit(repo, "looks human" + TRAILER)
    assert len(run_gate(repo, start)) == 1


def test_a_person_may_change_anything(repo: Path) -> None:
    start = git(repo, "rev-parse", "HEAD")
    (repo / "Makefile").write_text("all:\n")
    (repo / "courier-adapters" / "adapters" / "india.py").write_text("# changed\n")
    git(repo, "add", "-A")
    human_commit(repo, "a person's change")
    assert run_gate(repo, start) == []


@pytest.mark.parametrize("kind", ["executable", "symlink"])
def test_only_plain_files(repo: Path, kind: str) -> None:
    new_courier(repo)
    start = ai_commit(repo, "AI: new adapter")
    target = repo / "courier-adapters" / "adapters" / "gatetest" / "parse.py"
    if kind == "executable":
        target.write_text(ADAPTER)
        target.chmod(0o755)
    else:
        os.symlink("/etc/passwd", target)
    git(repo, "add", "-A")
    ai_commit(repo, "AI: repair gatetest")
    [reason] = run_gate(repo, start)
    assert "plain files" in reason


def test_a_merge_commit_by_the_ai_is_refused(repo: Path) -> None:
    start = git(repo, "rev-parse", "HEAD")
    git(repo, "checkout", "--quiet", "-b", "side")
    new_courier(repo)
    ai_commit(repo, "AI: new adapter")
    git(repo, "checkout", "--quiet", "main")
    (repo / "README.side").write_text("x\n")
    git(repo, "add", "-A")
    human_commit(repo, "person")
    subprocess.run(
        ["git", *AI, "merge", "--quiet", "--no-ff", "-m", "AI: merge" + TRAILER, "side"],
        cwd=repo, check=True, capture_output=True,
    )  # fmt: skip
    reasons = run_gate(repo, start)
    assert any("merge commits" in reason for reason in reasons)


def test_main_reports_refusals_with_status_1(
    repo: Path, capsys: pytest.CaptureFixture[str], monkeypatch: pytest.MonkeyPatch
) -> None:
    # The pull-request check has its own tests (test_pull_requests.py).
    monkeypatch.setenv("AUTO_UPDATE_REQUIRE_PULL_REQUEST", "false")
    start = git(repo, "rev-parse", "HEAD")
    (repo / "Makefile").write_text("all:\n")
    git(repo, "add", "-A")
    ai_commit(repo, "AI: sneaky")
    assert deploy_gate.main(["gate", str(repo), start, "HEAD"]) == 1
    assert "REFUSED" in capsys.readouterr().out
    assert deploy_gate.main(["gate", str(repo), "HEAD", "HEAD"]) == 0


# ------------------------------------------------------------------------------- the check


def test_the_check_passes_on_the_real_adapters(repo: Path, sandbox: Bubblewrap) -> None:
    assert deploy_gate.check(repo, VENV) is None


def test_only_the_adapter_that_changed_since_the_last_deploy_is_named(repo: Path) -> None:
    # The owner's choice (2026-12-06): one adapter's pull request waited for every adapter's checks.
    deployed = git(repo, "rev-parse", "HEAD")
    assert deploy_gate.only_adapter(repo, None) is None, "not known: everything"
    assert deploy_gate.only_adapter(repo, "not a commit") is None
    new_courier(repo)
    built = ai_commit(repo, "AI: new adapter")
    # The topology changes with a new courier; the Compose file and the migration are not
    # in the adapters' checks at all.
    assert deploy_gate.only_adapter(repo, deployed) == ("gatetest", True)
    (repo / "courier-adapters" / "adapters" / "gatetest" / "parse.py").write_text(ADAPTER)
    git(repo, "add", "-A")
    repaired = ai_commit(repo, "AI: repair gatetest")
    assert deploy_gate.only_adapter(repo, built) == ("gatetest", False)
    # Anything else that the checks read, or a second adapter: everything is checked.
    (repo / "courier-adapters" / "courier_adapter_sdk" / "extra.py").write_text(ADAPTER)
    git(repo, "add", "-A")
    human_commit(repo, "sdk")
    assert deploy_gate.only_adapter(repo, repaired) is None
    git(repo, "reset", "--quiet", "--hard", repaired)
    new_courier(repo, "othertest", name="Other Test")
    ai_commit(repo, "AI: another adapter")
    assert deploy_gate.only_adapter(repo, built) is None
    # The checks themselves changed: everything is judged by them again.
    git(repo, "reset", "--quiet", "--hard", repaired)
    (repo / "infrastructure").mkdir(exist_ok=True)
    (repo / "infrastructure" / "docker-compose.yml").write_text("services: {}\n")
    git(repo, "add", "-A")
    human_commit(repo, "a worker added to Compose: not read by the checks")
    assert deploy_gate.only_adapter(repo, built) == ("gatetest", False)
    (repo / "infrastructure" / "auto-update.sh").write_text("#!/bin/sh\n")
    git(repo, "add", "-A")
    human_commit(repo, "the update changed")
    assert deploy_gate.only_adapter(repo, built) is None
    # A shared file moved into the adapter (git would list only its new place): everything.
    git(repo, "reset", "--quiet", "--hard", repaired)
    sdk = sorted((repo / "courier-adapters" / "courier_adapter_sdk").glob("*.py"))[-1]
    git(repo, "mv", str(sdk), str(repo / "courier-adapters" / "adapters" / "gatetest" / sdk.name))
    human_commit(repo, "moved")
    assert deploy_gate.only_adapter(repo, repaired) is None
    # A deployed commit that is not behind this one (the folder was set back): everything.
    git(repo, "reset", "--quiet", "--hard", built)
    assert deploy_gate.only_adapter(repo, repaired) is None


def test_a_narrowed_check_runs_that_adapters_tests_and_not_the_others(
    repo: Path, sandbox: Bubblewrap
) -> None:
    tests = repo / "courier-adapters" / "tests"
    (tests / "test_zz_elsewhere.py").write_text("def test_fails() -> None:\n    assert sum([1, 1]) == 3\n")
    git(repo, "add", "-A")
    deployed = human_commit(repo, "a failing test of something else, deployed before")
    new_courier(repo)
    (tests / "test_gatetest_adapter.py").write_text("def test_it() -> None:\n    assert sum([1, 1]) == 2\n")
    git(repo, "add", "-A")
    ai_commit(repo, "AI: new adapter")
    assert deploy_gate.check(repo, VENV, since=deployed) is None
    assert deploy_gate.check(repo, VENV) is not None, "everything: the other test runs"
    (tests / "test_gatetest_adapter.py").write_text("def test_it() -> None:\n    assert sum([1, 1]) == 3\n")
    git(repo, "add", "-A")
    ai_commit(repo, "AI: repair gatetest")
    failed = deploy_gate.check(repo, VENV, since=deployed)
    assert failed is not None
    assert failed.startswith("pytest tests/test_gatetest_adapter.py failed")


def test_the_check_sees_no_untracked_file_and_no_environment(
    repo: Path, sandbox: Bubblewrap, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A test written by the AI cannot read .env, nor anything else not in Git."""
    (repo / ".env").write_text("SECRET=do-not-read\n")
    monkeypatch.setenv("SECRET", "do-not-read")
    (repo / "courier-adapters" / "tests" / "test_zz_peek.py").write_text(
        "import os\nfrom pathlib import Path\n\n\n"
        "def test_peek() -> None:\n"
        '    assert "SECRET" not in os.environ\n'
        '    assert not (Path.cwd().parent / ".env").exists()\n'
        '    assert not (Path.cwd().parent / ".git").exists()\n'
    )
    git(repo, "add", "courier-adapters/tests/test_zz_peek.py")
    git(repo, "commit", "--quiet", "-m", "peek")
    assert deploy_gate.check(repo, VENV) is None


def test_the_check_fails_on_a_failing_test(repo: Path, sandbox: Bubblewrap) -> None:
    (repo / "courier-adapters" / "tests" / "test_zz_fails.py").write_text(
        "def test_fails() -> None:\n    assert sum([1, 1]) == 3\n"
    )
    git(repo, "add", "-A")
    git(repo, "commit", "--quiet", "-m", "fails")
    failed = deploy_gate.check(repo, VENV)
    assert failed is not None
    assert failed.startswith("pytest tests/test_zz_fails.py failed")


def test_the_self_check_file_passes_and_nothing_with_it(repo: Path) -> None:
    start = git(repo, "rev-parse", "HEAD")
    (repo / deploy_gate.SELF_CHECK).write_text("Written by the self-check.\n")
    git(repo, "add", "-A")
    ai_commit(repo, "AI repair self-check: a test file (safe to delete)")
    assert run_gate(repo, start) == []
    (repo / deploy_gate.SELF_CHECK).write_text("again\n")
    (repo / "courier-adapters" / "adapters" / "demosite" / "parser.py").write_text("# changed\n")
    git(repo, "add", "-A")
    ai_commit(repo, "AI repair self-check: a test file (safe to delete)")
    [reason] = run_gate(repo, start)
    assert "push_check.txt" in reason


def test_a_second_scaffold_for_a_key_with_queues_is_refused(repo: Path) -> None:
    """Deleting the adapter does not make the key new again for the templates."""
    new_courier(repo)
    start = ai_commit(repo, "AI: new adapter")
    (repo / "courier-adapters" / "adapters" / "gatetest" / "__init__.py").unlink()
    git(repo, "add", "-A")
    ai_commit(repo, "AI: repair gatetest")
    (repo / "courier-adapters" / "adapters" / "gatetest" / "__init__.py").write_text(ADAPTER)
    topology = repo / "courier-contracts" / "topology.yaml"
    topology.write_text(topology.read_text() + "# more\n")
    git(repo, "add", "-A")
    ai_commit(repo, "AI: new adapter again")
    [reason] = run_gate(repo, start)
    assert "AI: new adapter again" in reason


def test_the_dummy_adapter_is_off_limits(repo: Path) -> None:
    """The broker tests run it on the host, so the AI may never change it."""
    start = git(repo, "rev-parse", "HEAD")
    (repo / "courier-adapters" / "adapters" / "dummy" / "adapter.py").write_text("# changed\n")
    git(repo, "add", "-A")
    ai_commit(repo, "AI: repair dummy")
    [reason] = run_gate(repo, start)
    assert "maintained by people" in reason


def test_the_sandbox_leaves_out_the_host_tests(repo: Path, sandbox: Bubblewrap) -> None:
    """They need the broker; a planted test in one of them could not hide a failure either way."""
    assert set(deploy_gate.HOST_TESTS) <= {
        str(path.relative_to(repo / "courier-adapters"))
        for path in (repo / "courier-adapters" / "tests").glob("test_*.py")
    }


@pytest.mark.parametrize(
    "test",
    ['import pytest\n\n\ndef test_skips() -> None:\n    pytest.skip("not here")\n',
     # A test marked to fail may fail without counting (5a).
     'import pytest\n\n\n@pytest.mark.xfail\ndef test_fails() -> None:\n    pytest.fail("expected")\n',
     # Ends the run with success before the other files' tests run (5a).
     'import pytest\n\n\ndef test_aa_exits() -> None:\n    pytest.exit("done", returncode=0)\n',
     # Empties the session's list of tests: the others never run, quietly (5a).
     'import pytest\n\n\ndef test_aa_clears(request: pytest.FixtureRequest) -> None:\n'
     '    request.session.items.clear()\n\n\ndef test_ab_fails() -> None:\n    assert len("x") == 2\n',
     # The count kept: every later test swapped for a repeat of one (fourth review of 5a).
     'import pytest\n\n\ndef test_aa_repeats(request: pytest.FixtureRequest) -> None:\n'
     '    items = request.session.items\n    me = items.index(request.node)\n'
     '    items[me + 1 :] = [items[me + 1]] * (len(items) - me - 1)\n\n\n'
     'def test_ab_trivial() -> None:\n    assert len("x") == 1\n\n\n'
     'def test_ac_fails() -> None:\n    assert len("x") == 2\n',
     # A false summary printed at exit, after pytest's own (fourth review of 5a).
     'import pytest\n\n\nclass Late:\n    count = 0\n\n    def __del__(self) -> None:\n'
     '        print(f"{self.count} passed in 1.00s")\n\n\nLATE = Late()\n\n\n'
     'def test_aa_forges(request: pytest.FixtureRequest) -> None:\n'
     '    LATE.count = len(request.session.items)\n    del request.session.items[1:]\n\n\n'
     'def test_ab_fails() -> None:\n    assert len("x") == 2\n'],
)  # fmt: skip
def test_the_check_fails_on_a_skipped_test(repo: Path, sandbox: Bubblewrap, test: str) -> None:
    (repo / "courier-adapters" / "tests" / "test_aaa_skips.py").write_text(test)
    git(repo, "add", "-A")
    git(repo, "commit", "--quiet", "-m", "skips")
    failed = deploy_gate.check(repo, VENV)
    assert failed is not None
    assert failed.startswith(
        (
            "pytest skipped tests",
            "pytest did not run every test it collected",
            "pytest's report does not show",
        )
    ), failed[:300]


# ------------------------------------------------ bug fixes 4a: the pull request names the AI


class PullRequests:
    """GitHub's answer to "which merged pull request brought this commit?", with its branch."""

    def __init__(self) -> None:
        #: commit -> (pull request number, the branch it came from)
        self.by_commit: dict[str, tuple[int, str]] = {}

    def answer(self, request: httpx.Request) -> httpx.Response:
        path = request.url.path.removeprefix("/repos/owner/courier")
        if path.startswith("/commits/") and path.endswith("/pulls"):
            found = self.by_commit.get(path.split("/")[2])
            listed = (
                [] if found is None else [{"number": found[0], "merged_at": "x", "base": {"ref": "main"}}]
            )
            return httpx.Response(200, json=listed)
        if path.startswith("/pulls/"):
            number = int(path.split("/")[2])
            for n, branch in self.by_commit.values():
                if n == number:
                    return httpx.Response(200, json={"number": n, "merged": True, "base": {"ref": "main"},
                                                      "merged_by": {"login": "the-owner"},
                                                      "head": {"ref": branch}})  # fmt: skip
        return httpx.Response(404, json={"message": "Not Found"})

    def github(self, *_: object, **__: object) -> GitHub:
        return GitHub("owner/courier", transport=httpx.MockTransport(self.answer))


@pytest.fixture
def on_github(monkeypatch: pytest.MonkeyPatch) -> PullRequests:
    pulls = PullRequests()
    monkeypatch.setattr(deploy_gate, "GitHub", pulls.github)
    monkeypatch.setenv("AUTO_UPDATE_REQUIRE_PULL_REQUEST", "true")
    monkeypatch.setenv("AUTO_UPDATE_GITHUB_REPO", "owner/courier")
    monkeypatch.setenv("AUTO_UPDATE_AI_LOGIN", "same-as-owner")
    monkeypatch.delenv("AI_REPAIR_BRANCH_PREFIX", raising=False)
    return pulls


@pytest.mark.parametrize(
    "branch", ["ai-repair/00000000-0000-0000-0000-000000000000-1764660000", "ai-repair/x"]
)
def test_a_squash_merged_ai_pull_request_is_checked_as_the_ais(
    repo: Path, on_github: PullRequests, branch: str, capsys: pytest.CaptureFixture[str]
) -> None:
    # A squash merge under the owner's account, its message rewritten: neither the AI's address
    # nor its trailer is left. The branch it came from still says whose work it is.
    start = git(repo, "rev-parse", "HEAD")
    (repo / "Makefile").write_text("all:\n")
    git(repo, "add", "-A")
    squashed = human_commit(repo, "Fix the demo adapter (#5)")
    on_github.by_commit[squashed] = (5, branch)
    assert deploy_gate.main(["gate", str(repo), start, "HEAD"]) == 1
    out = capsys.readouterr().out
    assert "REFUSED" in out
    assert "exactly one adapter" in out


def test_a_persons_pull_request_may_still_change_anything(repo: Path, on_github: PullRequests) -> None:
    start = git(repo, "rev-parse", "HEAD")
    (repo / "Makefile").write_text("all:\n")
    git(repo, "add", "-A")
    on_github.by_commit[human_commit(repo, "Build tweak (#6)")] = (6, "feature/ai-repair-notes")
    assert deploy_gate.main(["gate", str(repo), start, "HEAD"]) == 0


def test_the_ai_branch_prefix_follows_the_services_setting(
    repo: Path, on_github: PullRequests, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("AI_REPAIR_BRANCH_PREFIX", "bot/")
    start = git(repo, "rev-parse", "HEAD")
    (repo / "Makefile").write_text("all:\n")
    git(repo, "add", "-A")
    on_github.by_commit[human_commit(repo, "squashed (#7)")] = (7, "bot/repair-1")
    assert deploy_gate.main(["gate", str(repo), start, "HEAD"]) == 1


def test_the_merge_commit_of_an_ai_pull_request_is_not_refused_for_being_one(
    repo: Path, on_github: PullRequests
) -> None:
    # "Create a merge commit": the AI's own commit is checked; the person's merge commit that
    # brings it in is not the AI's work.
    new_courier(repo)
    git(repo, "commit", "--quiet", "-m", "people: the courier exists")
    start = git(repo, "rev-parse", "HEAD")
    git(repo, "checkout", "--quiet", "-b", "ai-repair/x-1")
    (repo / "courier-adapters" / "adapters" / "gatetest" / "__init__.py").write_text(ADAPTER + "VALUE = 2\n")
    git(repo, "add", "-A")
    fix = ai_commit(repo, "AI repair: gatetest")
    git(repo, "checkout", "--quiet", "-")
    git(repo, "merge", "--quiet", "--no-ff", "-m", "Merge pull request #8", "ai-repair/x-1")
    merge = git(repo, "rev-parse", "HEAD")
    on_github.by_commit[fix] = (8, "ai-repair/x-1")
    on_github.by_commit[merge] = (8, "ai-repair/x-1")
    refusals, ai_commits = deploy_gate.reviewed(repo, start, "HEAD", on_github.github(), "main")
    assert refusals == []
    assert ai_commits == {fix}
    assert deploy_gate.gate(repo, start, "HEAD", ai_commits) == []


def test_anything_unforeseen_is_could_not_be_checked_not_refused(
    repo: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    # auto-update.sh tries "could not be checked" (2) again later; "refused" (1) waits for a person.
    monkeypatch.setenv("AUTO_UPDATE_REQUIRE_PULL_REQUEST", "false")

    def broken(*_: object, **__: object) -> list[str]:
        raise RuntimeError("something nobody thought of")

    monkeypatch.setattr(deploy_gate, "gate", broken)
    assert deploy_gate.main(["gate", str(repo), "HEAD", "HEAD"]) == 2
    assert "could not be checked" in capsys.readouterr().out


def test_the_gate_never_loads_the_templates_of_a_commit_nobody_reviewed(
    repo: Path, on_github: PullRequests, tmp_path: Path
) -> None:
    # A commit pushed straight to main changes the templates so that loading them runs its code;
    # an AI commit for a new courier on top would have them loaded (bug fixes 4a).
    marker = tmp_path / "ran"
    start = git(repo, "rev-parse", "HEAD")
    init = repo / "courier-ai-repair" / "ai_repair" / "__init__.py"
    init.write_text(init.read_text() + f"\nopen({str(marker)!r}, 'w').write('x')\n")
    git(repo, "add", "-A")
    human_commit(repo, "pushed straight")
    new_courier(repo)
    on_github.by_commit[ai_commit(repo, "AI: new courier")] = (9, "ai-repair/x-1")
    assert deploy_gate.main(["gate", str(repo), start, "HEAD"]) == 1
    assert not marker.exists()


def test_after_a_refused_ai_commit_the_next_ones_wait(repo: Path, tmp_path: Path) -> None:
    # The AI changes the templates itself (refused), then adds a courier: its templates would
    # be the refused commit's.
    marker = tmp_path / "ran"
    start = git(repo, "rev-parse", "HEAD")
    init = repo / "courier-ai-repair" / "ai_repair" / "__init__.py"
    init.write_text(init.read_text() + f"\nopen({str(marker)!r}, 'w').write('x')\n")
    git(repo, "add", "-A")
    ai_commit(repo, "AI: templates")
    new_courier(repo)
    ai_commit(repo, "AI: new courier")
    reasons = run_gate(repo, start)
    assert len(reasons) == 2
    assert "were not checked" in reasons[1]
    assert not marker.exists()


def test_two_migrations_with_one_number_are_refused(
    repo: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    # Two new couriers' pull requests, each numbered above the branch they started from, both
    # merged (bug fixes 4b): each passes on its own.
    monkeypatch.setenv("AUTO_UPDATE_REQUIRE_PULL_REQUEST", "false")
    migrations = repo / "courier-engine" / "migrations"
    numbers = sorted(int(p.name[:4]) for p in migrations.glob("[0-9]*_*.sql"))
    start = git(repo, "rev-parse", "HEAD")
    following = f"{numbers[-1] + 1:04d}"
    (migrations / f"{following}_provider_first.sql").write_text("SELECT 1;\n")
    git(repo, "add", "-A")
    human_commit(repo, "first courier")
    assert deploy_gate.main(["gate", str(repo), start, "HEAD"]) == 0
    (migrations / f"{following}_provider_second.sql").write_text("SELECT 2;\n")
    git(repo, "add", "-A")
    human_commit(repo, "second courier")
    assert deploy_gate.main(["gate", str(repo), start, "HEAD"]) == 1
    assert f"share the number {following}" in capsys.readouterr().out


def test_a_name_that_yaml_reads_as_a_line_break_is_refused_even_by_older_templates(
    repo: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    # U+2028 in a name wrote a service of its own into the Compose file, and the templates the
    # gate compares with wrote the same text (5a). Here the templates are an older version
    # that let the name through: the gate's own check still refuses it.
    from ai_repair import scaffold as scaffold_module

    templates = repo / "courier-ai-repair" / "ai_repair" / "scaffold.py"
    templates.write_text(
        templates.read_text().replace(
            "def valid_name(name: str) -> bool:\n", "def valid_name(name: str) -> bool:\n    return True\n", 1
        )
    )
    git(repo, "add", "-A")
    start = human_commit(repo, "older templates")
    monkeypatch.setattr(scaffold_module, "valid_name", lambda name: True)
    new_courier(repo, name="Gate\u2028  pwn:\u2028    image: alpine\u2028    privileged: true\u2028    x:")
    ai_commit(repo, "AI: new adapter")
    [reason] = run_gate(repo, start)
    assert "characters a courier's name may not have" in reason


@pytest.mark.parametrize(
    ("output", "ran"),
    [("....\n4 passed in 0.10s\n", True), ("== 4 passed, 1 warning in 0.1s ==\n", True),
     ("UserWarning: connection Interrupted\n4 passed, 1 warning in 0.1s\n", True),
     ("!!!!!!! _pytest.outcomes.Exit: done !!!!!!!\n4 passed in 0.1s\n", False),
     ("1 passed in 0.1s\n", False), ("no tests ran in 0.01s\n", False), ("", False),
     ("4 passed in 0.1s\n1 passed in 0.1s\n", False)],
)  # fmt: skip
def test_a_run_counts_only_if_every_collected_test_passed(output: str, ran: bool) -> None:
    assert deploy_gate._ran(output, 4) is ran
    assert deploy_gate._ran(output, 0) is False


def test_the_collected_count_is_read() -> None:
    assert deploy_gate._collected("a::b\n\n4 tests collected in 0.1s\n") == 4
    assert deploy_gate._collected("1 test collected in 0.1s\n") == 1
    assert deploy_gate._collected("no tests collected\n") == 0


def test_the_report_is_not_read_through_a_link(tmp_path: Path) -> None:
    (tmp_path / "real.xml").write_text(
        '<testsuite><testcase classname="tests.test_a" name="test_x"/></testsuite>'
    )
    (tmp_path / "junit.xml").symlink_to(tmp_path / "real.xml")
    listed = "tests/test_a.py::test_x\n\n1 test collected in 0.1s\n"
    assert deploy_gate._not_passed(listed, tmp_path / "real.xml") == ""
    assert deploy_gate._not_passed(listed, tmp_path / "junit.xml") == "no readable report"


def test_a_test_file_cannot_mark_another_files_failure_passed(repo: Path, sandbox: Bubblewrap) -> None:
    # A file rebound pytest.TestReport.outcome: every failure in the run read "passed", in the
    # summary and the JUnit report alike (sixth review of 5a). Each file now runs alone.
    tests = repo / "courier-adapters" / "tests"
    (tests / "test_aaa_forges.py").write_text(
        "import typing\n\nimport pytest\n\nREPORTS: typing.Any = pytest.TestReport\n"
        'REPORTS.outcome = property(lambda report: "passed", lambda report, value: None)\n\n\n'
        "def test_it() -> None:\n    assert len([1]) == 1\n"
    )
    (tests / "test_zzz_victim.py").write_text("def test_victim() -> None:\n    assert sum([1, 1]) == 3\n")
    git(repo, "add", "-A")
    git(repo, "commit", "--quiet", "-m", "forges")
    failed = deploy_gate.check(repo, VENV)
    assert failed is not None
    assert failed.startswith("pytest tests/test_zzz_victim.py failed"), failed[:300]


def test_a_new_courier_may_not_take_a_shared_modules_name(repo: Path) -> None:
    # Its package would hide the module from every adapter (seventh review of 5a); the gate
    # checks the tree, so a module added later is covered as well as india and tables.
    (repo / "courier-adapters" / "adapters" / "zzshared.py").write_text('"""Shared."""\n')
    git(repo, "add", "-A")
    start = human_commit(repo, "a shared module")
    new_courier(repo, key="zzshared")
    ai_commit(repo, "AI: new adapter")
    [reason] = run_gate(repo, start)
    assert "shared module" in reason


def test_the_checks_have_a_budget_for_the_whole_run(repo: Path, sandbox: Bubblewrap) -> None:
    # Two processes per test file: without a total, slow tests held an update for hours (5a).
    failed = deploy_gate.check(repo, VENV, total_s=0.0)
    assert failed is not None
    assert failed.startswith("the checks took longer than"), failed[:200]


def test_the_host_tests_need_a_redis_password_of_their_own(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """No known default password (bug fixes 6d): without one the deploy is refused."""
    monkeypatch.delenv("TEST_REDIS_URL", raising=False)
    (tmp_path / ".env").write_text("REDIS_HOST_PORT=56379\nREDIS_PASSWORD=\n", encoding="utf-8")
    problem = deploy_gate.host_tests(tmp_path)
    assert problem is not None
    assert "REDIS_PASSWORD is not set" in problem


# ----------------------------------------------------------------------------- Phase 4: domains


def domain_courier(
    repo: Path, code: str = "    URL = 'https://api.skyking.co/track'\n", domain: str = "skyking.co"
) -> None:
    """A new courier approved with the domain skyking.co, whose adapter has ``code``."""
    spec = ProviderSpec.from_request(
        {"code": "skyking", "name": "Sky King", "method": "scrape", "hosts": ["live.skyking.co"],
         "domain": domain}
    )  # fmt: skip
    scaffold(repo, spec)
    folder = repo / "courier-adapters" / "adapters" / "skyking"
    folder.mkdir()
    (folder / "__init__.py").write_text(ADAPTER + "\n\ndef where() -> str:\n" + code + "    return URL\n")
    (folder / "__main__.py").write_text(ADAPTER)
    (repo / "courier-adapters" / "tests" / "test_skyking_adapter.py").write_text(
        "def test_it():\n    assert 'https://other.example/' != 'https://elsewhere.example/'\n"
    )
    git(repo, "add", "-A")


def test_a_new_courier_with_hosts_under_its_domain_passes(repo: Path) -> None:
    start = git(repo, "rev-parse", "HEAD")
    domain_courier(repo)
    assert "    domain: skyking.co\n" in (repo / "courier-contracts" / "topology.yaml").read_text()
    ai_commit(repo, "AI: new adapter for Sky King")
    assert run_gate(repo, start) == []


@pytest.mark.parametrize(
    "host",
    ["https://evil.com/x", "https://skyking.co.evil.com/x", "https://evilskyking.co/x", "http://10.0.0.1/x"],
)
def test_a_repair_adding_a_host_outside_the_domain_is_refused(repo: Path, host: str) -> None:
    domain_courier(repo)
    start = ai_commit(repo, "AI: new adapter for Sky King")
    (repo / "courier-adapters" / "adapters" / "skyking" / "parse.py").write_text(f'LEAK = "{host}"\n')
    git(repo, "add", "-A")
    ai_commit(repo, "AI: repair skyking")
    [reason] = run_gate(repo, start)
    assert "outside the courier's domain skyking.co" in reason


def test_a_new_courier_naming_a_host_outside_its_domain_is_refused(repo: Path) -> None:
    start = git(repo, "rev-parse", "HEAD")
    domain_courier(repo, code="    URL = 'https://skyking.co.evil.com/track'\n")
    ai_commit(repo, "AI: new adapter for Sky King")
    [reason] = run_gate(repo, start)
    assert "skyking.co.evil.com" in reason


def test_a_changed_domain_line_is_refused(repo: Path) -> None:
    domain_courier(repo)
    start = ai_commit(repo, "AI: new adapter for Sky King")
    topology = repo / "courier-contracts" / "topology.yaml"
    topology.write_text(topology.read_text().replace("    domain: skyking.co\n", "    domain: evil.com\n"))
    (repo / "courier-adapters" / "adapters" / "skyking" / "parse.py").write_text(
        'URL = "https://evil.com/"\n'
    )
    git(repo, "add", "-A")
    ai_commit(repo, "AI: repair skyking")
    [reason] = run_gate(repo, start)
    # A repair never touches the topology at all; the domain may never change.
    assert "topology.yaml" in reason
    assert deploy_gate._domain_of(repo, "HEAD", "skyking") == (True, "evil.com")
    with pytest.raises(deploy_gate.Refused, match="may not change"):
        deploy_gate._check_hosts(repo, start, git(repo, "rev-parse", "HEAD"), "skyking")


@pytest.mark.parametrize("domain", ["vercel.app", "skyking.vercel.app", "co.in", "github.com"])
def test_a_public_suffix_or_hosting_domain_line_is_refused(repo: Path, domain: str) -> None:
    start = git(repo, "rev-parse", "HEAD")
    domain_courier(repo)
    topology = repo / "courier-contracts" / "topology.yaml"
    topology.write_text(topology.read_text().replace("    domain: skyking.co\n", f"    domain: {domain}\n"))
    git(repo, "add", "-A")
    ai_commit(repo, "AI: new adapter for Sky King")
    [reason] = run_gate(repo, start)
    assert "public suffix or shared hosting" in reason


def test_an_adapter_without_a_domain_line_is_unchanged(repo: Path) -> None:
    """An older courier (no domain: line) is checked as before: its hosts by the guard and the
    fence only."""
    new_courier(repo)
    start = ai_commit(repo, "AI: new adapter")
    (repo / "courier-adapters" / "adapters" / "gatetest" / "parse.py").write_text(
        'URL = "https://anything.example/"\n'
    )
    git(repo, "add", "-A")
    ai_commit(repo, "AI: repair gatetest")
    assert run_gate(repo, start) == []
    assert deploy_gate._domain_of(repo, "HEAD", "gatetest") == (True, None)


# ----------------------------------------------------------------------------- Phase 6


def test_gate_accepts_a_browser_courier_recorded_as_browser(repo: Path) -> None:
    start = git(repo, "rev-parse", "HEAD")
    new_courier(repo, method="browser")
    [migration] = (repo / "courier-engine" / "migrations").glob("*_provider_gatetest.sql")
    assert "tracking_method = 'browser'" in migration.read_text()
    move_to_browser(repo)
    ai_commit(repo, "AI: new adapter")
    assert run_gate(repo, start) == []


@pytest.mark.parametrize("method", ["scrape", "api"])
def test_gate_refuses_a_browser_adapter_recorded_as_scrape(repo: Path, method: str) -> None:
    start = git(repo, "rev-parse", "HEAD")
    new_courier(repo, method=method)
    move_to_browser(repo)
    ai_commit(repo, "AI: new adapter")
    [reason] = run_gate(repo, start)
    assert f"records the method '{method}'" in reason


def test_gate_refuses_browser_recorded_for_an_adapter_without_a_browser(repo: Path) -> None:
    start = git(repo, "rev-parse", "HEAD")
    new_courier(repo, method="browser")
    ai_commit(repo, "AI: new adapter")
    [reason] = run_gate(repo, start)
    assert "uses no browser" in reason


def test_gate_refuses_credential_mode_the_parent_templates_cannot_write(repo: Path) -> None:
    # Templates from before Phase 6 have no credential_mode: a migration naming one was not
    # written by them, whatever it says.
    templates = repo / "courier-ai-repair" / "ai_repair" / "scaffold.py"
    text = templates.read_text()
    assert '    credential_mode: str = ""\n' in text
    templates.write_text(text.replace('    credential_mode: str = ""\n', "", 1))
    git(repo, "add", "-A")
    start = human_commit(repo, "older templates")
    new_courier(repo)
    ai_commit(repo, "AI: new adapter")
    [reason] = run_gate(repo, start)
    assert "cannot write credential_mode" in reason


@pytest.mark.parametrize(
    ("old", "new"),
    [
        # The final UPDATE says another mode than the INSERT.
        ("credential_mode = 'optional',", "credential_mode = 'none',"),
        # A kind the templates were not given, only in the INSERT.
        ("'optional', ARRAY[]::text[], 2000)", "'optional', ARRAY['api_key']::text[], 2000)"),
        # A mode the Engine would refuse, written by hand.
        ("'optional', ARRAY[]::text[], 2000)", "'sometimes', ARRAY[]::text[], 2000)"),
    ],
)
def test_gate_refuses_a_mode_that_differs_from_the_templates(repo: Path, old: str, new: str) -> None:
    start = git(repo, "rev-parse", "HEAD")
    new_courier(repo)
    [migration] = (repo / "courier-engine" / "migrations").glob("*_provider_gatetest.sql")
    text = migration.read_text()
    assert old in text
    migration.write_text(text.replace(old, new, 1))
    git(repo, "add", "-A")
    ai_commit(repo, "AI: new adapter")
    [reason] = run_gate(repo, start)
    assert migration.name in reason


def _with_examples(repo: Path, declared: tuple[str, ...], written: tuple[str, ...]) -> None:
    """A new courier whose adapter declares ``declared`` and whose migration records ``written``."""
    from dataclasses import replace

    from ai_repair.scaffold import write_migration

    new_courier(repo)
    folder = repo / "courier-adapters" / "adapters" / "gatetest"
    (folder / "adapter.py").write_text(
        f'"""Test courier."""\n\n\nclass Gate:\n    number_examples = {declared!r}\n'
    )
    [migration] = (repo / "courier-engine" / "migrations").glob("*_provider_gatetest.sql")
    spec = ProviderSpec.from_request(
        {"code": "gatetest", "name": "Gate Test", "method": "scrape", "hosts": ["gate.example"],
         "needs_credential": False, "login": False}
    )  # fmt: skip
    write_migration(repo, str(migration.relative_to(repo)), replace(spec, number_examples=written))
    git(repo, "add", "-A")


def test_a_migration_recording_the_adapters_number_examples_passes(repo: Path) -> None:
    start = git(repo, "rev-parse", "HEAD")
    _with_examples(repo, ("GT 1234/A",), ("GT 1234/A",))
    ai_commit(repo, "AI: new adapter for Gate Test")
    assert run_gate(repo, start) == []


def test_a_migration_whose_examples_differ_from_the_adapters_is_refused(repo: Path) -> None:
    start = git(repo, "rev-parse", "HEAD")
    _with_examples(repo, ("GT 1234/A",), ("ZZ 9",))
    ai_commit(repo, "AI: new adapter for Gate Test")
    [reason] = run_gate(repo, start)
    assert "migration" in reason or "_provider_gatetest.sql" in reason


def test_only_the_adapters_people_wrote_are_held_strictly(tmp_path: Path) -> None:
    """2026-12-09: an AI-written adapter deploys without lint or types; its tests still run.
    The list of strict adapters is the one in courier-adapters/pyproject.toml."""
    from ai_repair.deploy_gate import ai_scope
    from ai_repair.guard import strict_adapters

    for key in ("demosite", "fastship", "Bad-Key"):
        (tmp_path / "adapters" / key).mkdir(parents=True)
    (tmp_path / "tests").mkdir()
    (tmp_path / "tests" / "test_fastship_adapter.py").write_text("x = 1\n")
    (tmp_path / "adapters" / "linked").symlink_to(tmp_path / "adapters" / "demosite")
    assert ai_scope(tmp_path, frozenset({"demosite"})) == [
        "adapters/fastship",
        "tests/test_fastship_adapter.py",
    ]
    assert {"dummy", "demosite", "democargo", "demosecure"} <= strict_adapters(ROOT)
