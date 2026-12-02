"""The automatic update's gate and sandboxed check (ai_repair/deploy_gate.py)."""

from __future__ import annotations

import os
import shutil
import subprocess
from pathlib import Path

import pytest

from ai_repair import deploy_gate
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


def new_courier(repo: Path, key: str = "gatetest", login: bool = False) -> None:
    """What the repair service writes for a new courier, without committing it."""
    spec = ProviderSpec.from_request(
        {"code": key, "name": "Gate Test", "method": "scrape", "hosts": ["gate.example"],
         "needs_credential": login}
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
    assert failed.startswith("pytest failed")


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


def test_the_check_fails_on_a_skipped_test(repo: Path, sandbox: Bubblewrap) -> None:
    (repo / "courier-adapters" / "tests" / "test_zz_skips.py").write_text(
        'import pytest\n\n\ndef test_skips() -> None:\n    pytest.skip("not here")\n'
    )
    git(repo, "add", "-A")
    git(repo, "commit", "--quiet", "-m", "skips")
    failed = deploy_gate.check(repo, VENV)
    assert failed is not None
    assert failed.startswith("pytest skipped tests")
