"""infrastructure/rotate-master-key.sh (DAF Phase 18) in a throwaway checkout, with a stand-in for
Compose: the three settings change together, no key is printed, and the old one goes only when the
running Engine says that nothing needs it."""

from __future__ import annotations

import re
import shutil
import stat
import subprocess
from pathlib import Path

import pytest

from .conftest import ROOT

OLD = "ab" * 32
ENV = f"""\
# settings
POSTGRES_PASSWORD="kept as it is"
CREDENTIAL_MASTER_KEY={OLD}
# CREDENTIAL_KEY_VERSION=1
LAST=kept
"""


@pytest.fixture
def checkout(tmp_path: Path) -> Path:
    (tmp_path / "infrastructure" / "lib").mkdir(parents=True)
    for name in ("rotate-master-key.sh", "lib/dotenv.sh"):
        shutil.copy(ROOT / "infrastructure" / name, tmp_path / "infrastructure" / name)
    (tmp_path / ".env").write_text(ENV)
    (tmp_path / ".env").chmod(0o600)
    return tmp_path


def run(where: Path, *args: str, compose: str = "false") -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["bash", str(where / "infrastructure" / "rotate-master-key.sh"), *args],
        capture_output=True,
        text=True,
        timeout=30,
        env={"PATH": "/usr/bin:/bin", "COMPOSE": compose},
    )


def settings(where: Path) -> dict[str, str]:
    lines = (where / ".env").read_text().splitlines()
    return dict(line.split("=", 1) for line in lines if "=" in line and not line.startswith("#"))


def test_the_key_is_changed_and_the_old_one_removed_when_nothing_needs_it(checkout: Path) -> None:
    done = run(checkout)
    assert done.returncode == 0, done.stderr
    now = settings(checkout)
    new = now["CREDENTIAL_MASTER_KEY"]
    assert re.fullmatch(r"[0-9a-f]{64}", new)
    assert new != OLD
    assert (now["CREDENTIAL_MASTER_KEY_PREVIOUS"], now["CREDENTIAL_KEY_VERSION"]) == (OLD, "2")
    assert (now["POSTGRES_PASSWORD"], now["LAST"]) == ('"kept as it is"', "kept")
    assert stat.S_IMODE((checkout / ".env").stat().st_mode) == 0o600
    assert [p.name for p in checkout.iterdir() if p.name.startswith(".env")] == [".env"]

    # A second one would lose the first old key while it is still needed.
    before = (checkout / ".env").read_text()
    again = run(checkout)
    assert again.returncode == 1
    assert "already under way" in again.stderr

    # The Engine is not up, not restarted yet, or still needs the old key: nothing changes.
    asks = checkout / "compose"
    for body in ("exit 1", 'case "$*" in *check-secrets*) exit 1 ;; esac'):
        asks.write_text(f"#!/bin/sh\n{body}\n")
        asks.chmod(0o755)
        refused = run(checkout, "--finish", compose=str(asks))
        assert refused.returncode == 1, refused.stdout
        assert (checkout / ".env").read_text() == before
    asks.write_text("#!/bin/sh\nexit 0\n")
    finished = run(checkout, "--finish", compose=str(asks))
    assert finished.returncode == 0, finished.stderr
    now = settings(checkout)
    assert (now["CREDENTIAL_MASTER_KEY_PREVIOUS"], now["CREDENTIAL_MASTER_KEY"]) == ("", new)
    for shown in (done, again, finished):
        assert OLD not in shown.stdout + shown.stderr
        assert new not in shown.stdout + shown.stderr


def test_the_engine_is_asked_for_the_settings_it_really_runs_with(checkout: Path) -> None:
    """The stand-in runs the question in the Engine's surroundings, as ``exec`` would."""
    assert run(checkout).returncode == 0
    asks = checkout / "compose"
    for previous, version, good in ((OLD, "2", True), ("", "1", False), (OLD, "1", False)):
        asks.write_text(
            "#!/bin/bash\nshift 3\n"
            f'export CREDENTIAL_MASTER_KEY_PREVIOUS="{previous}" CREDENTIAL_KEY_VERSION={version}\n'
            '[ "$1" = courier-engine ] && exit 1\nexec "$@"\n'
        )
        asks.chmod(0o755)
        refused = run(checkout, "--finish", compose=str(asks))
        assert refused.returncode == 1
        assert ("old key stays" in refused.stderr) is good, refused.stderr


def test_nothing_is_done_without_a_key_to_change(checkout: Path) -> None:
    for key in ("", "short"):
        (checkout / ".env").write_text(f"CREDENTIAL_MASTER_KEY={key}\n")
        refused = run(checkout)
        assert refused.returncode == 1
        assert (checkout / ".env").read_text() == f"CREDENTIAL_MASTER_KEY={key}\n"
