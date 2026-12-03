"""infrastructure/auto-update.sh and infrastructure/deployed-ok.sh, run for real (bug fixes 4a).

auto-update.sh runs in a clone of a throwaway "GitHub" repository. The gate (``uv run …
deploy_gate gate``) is a stand-in ``uv`` that answers with the status a test asks for; the
checks and the deploy are commands that leave a mark. deployed-ok.sh asks a stand-in
``docker``.
"""

from __future__ import annotations

import fcntl
import os
import shutil
import subprocess
from pathlib import Path

import pytest

from .conftest import ROOT

SCRIPT = ROOT / "infrastructure" / "auto-update.sh"
DEPLOYED_OK = ROOT / "infrastructure" / "deployed-ok.sh"


def run(*arguments: str, cwd: Path, env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
    return subprocess.run(arguments, cwd=cwd, env=env, capture_output=True, text=True, timeout=60)


def git(repo: Path, *arguments: str) -> str:
    done = run("git", "-c", "user.name=t", "-c", "user.email=t@example.com", *arguments, cwd=repo)
    assert done.returncode == 0, done.stderr
    return done.stdout.strip()


class Device:
    """A checkout following a throwaway GitHub, with a stand-in gate, checks and deploy."""

    def __init__(self, tmp: Path) -> None:
        self.github = tmp / "github.git"
        self.author = tmp / "author"
        self.here = tmp / "device"
        self.bin = tmp / "bin"
        self.marks = tmp / "marks"
        self.gate_says = tmp / "gate-says"
        self.checks_say = tmp / "checks-say"
        git(tmp, "init", "--quiet", "--bare", "-b", "main", str(self.github))
        git(tmp, "clone", "--quiet", str(self.github), str(self.author))
        (self.author / "infrastructure").mkdir()
        shutil.copy(SCRIPT, self.author / "infrastructure" / "auto-update.sh")
        (self.author / "courier-ai-repair").mkdir()
        (self.author / "courier-ai-repair" / "README").write_text("stand-in\n")
        git(self.author, "add", "-A")
        git(self.author, "commit", "--quiet", "-m", "start")
        git(self.author, "push", "--quiet", "origin", "main")
        git(tmp, "clone", "--quiet", str(self.github), str(self.here))
        self.bin.mkdir()
        # The gate: records what it was asked about and answers with the status asked for.
        uv = self.bin / "uv"
        uv.write_text(
            "#!/usr/bin/env bash\n"
            f'echo "gate $*" >>"{self.marks}"\n'
            # The gate must not hold the update's lock (bug fixes 4a).
            f'if [ -e /proc/$$/fd/9 ]; then echo "gate-holds-the-lock" >>"{self.marks}"; fi\n'
            f'exit "$(cat "{self.gate_says}" 2>/dev/null || echo 0)"\n'
        )
        uv.chmod(0o755)
        self.gate_says.write_text("0")
        self.checks_say.write_text("0")
        self.deploy_says = tmp / "deploy-says"
        self.deploy_says.write_text("0")
        #: A deploy that leaves a process running, as `stack.sh deploy` does with its workers.
        self.deploy_leaves_a_process = False

    def push(self, name: str) -> str:
        (self.author / f"{name}.txt").write_text(name)
        git(self.author, "add", "-A")
        git(self.author, "commit", "--quiet", "-m", name)
        git(self.author, "push", "--quiet", "origin", "main")
        return git(self.author, "rev-parse", "HEAD")

    def update(self, *arguments: str) -> subprocess.CompletedProcess[str]:
        env = {
            **os.environ,
            "PATH": f"{self.bin}:{os.environ['PATH']}",
            "AUTO_UPDATE_CHECK": f'echo check >>"{self.marks}"; exit "$(cat "{self.checks_say}")"',
            "AUTO_UPDATE_DEPLOY": f'echo deploy >>"{self.marks}"; '
            + ("sleep 20 >/dev/null 2>&1 & " if self.deploy_leaves_a_process else "")
            + f'exit "$(cat "{self.deploy_says}")"',
            "AUTO_UPDATE_FETCH_TIMEOUT_S": "30",
        }
        return run("bash", "infrastructure/auto-update.sh", *arguments, cwd=self.here, env=env)

    @property
    def head(self) -> str:
        return git(self.here, "rev-parse", "HEAD")

    def marked(self) -> list[str]:
        found = self.marks.read_text().splitlines() if self.marks.exists() else []
        self.marks.unlink(missing_ok=True)
        return found


@pytest.fixture
def device(tmp_path: Path) -> Device:
    if shutil.which("flock") is None:
        pytest.fail("flock (util-linux) is needed")
    return Device(tmp_path)


def test_a_commit_the_gate_lets_through_is_pulled_checked_and_deployed(device: Device) -> None:
    new = device.push("adapter-fix")
    done = device.update("--once")
    assert done.returncode == 0, done.stdout + done.stderr
    assert device.head == new
    assert [m.split()[0] for m in device.marked()] == ["gate", "check", "deploy"]


def test_approve_takes_what_the_person_was_shown_and_nothing_else(device: Device) -> None:
    start = device.head
    refused = device.push("refused")
    device.gate_says.write_text("1")
    done = device.update("--once")
    assert done.returncode == 1
    assert f"--approve {refused[:12]}" in done.stdout, "the refusal names the commit to approve"
    assert device.head == start
    device.marked()
    assert device.update("--once").returncode == 1
    assert device.marked() == [], "refused already: not asked again"

    approved = device.update("--approve", refused[:12])
    assert approved.returncode == 0, approved.stdout + approved.stderr
    assert device.head == refused
    assert device.marked() == ["check", "deploy"], "the approved commits are not gated again"


@pytest.mark.parametrize("named", [None, "", "abc", "0000000000000", "start"])
def test_approve_needs_the_commit_the_refusal_printed(device: Device, named: str | None) -> None:
    start = device.head
    device.push("refused")
    device.gate_says.write_text("1")
    device.update("--once")
    arguments = ["--approve"] if named is None else ["--approve", start if named == "start" else named]
    done = device.update(*arguments)
    assert done.returncode != 0
    assert device.head == start
    assert "deploy" not in device.marked()


def test_approve_takes_nothing_when_github_moved_on_since_the_refusal(device: Device) -> None:
    # The person reverts the refused commit on GitHub, say. Approving only the refused one would
    # deploy it without its revert; approving both would take what nobody was shown.
    start = device.head
    refused = device.push("refused")
    device.gate_says.write_text("1")
    assert device.update("--once").returncode == 1
    device.marked()

    revert = device.push("revert-of-refused")
    done = device.update("--approve", refused)
    assert done.returncode == 1
    assert "nothing was approved" in done.stdout
    assert device.head == start
    assert device.marked() == []

    # The next look checks all of it again and shows it; that is what gets approved.
    assert device.update("--once").returncode == 1
    assert device.marked() == [
        f"gate run --quiet --frozen python -m ai_repair.deploy_gate gate .. {start} {revert}"
    ]
    assert device.update("--approve", refused).returncode == 1, "no longer what was refused last"
    assert device.update("--approve", revert).returncode == 0
    assert device.head == revert


def test_a_newer_refusal_by_the_loop_is_not_approved_by_the_older_commit(device: Device) -> None:
    # The person read the refusal of B; the loop then refused B..C before they ran --approve B.
    start = device.head
    shown = device.push("B")
    device.gate_says.write_text("1")
    device.update("--once")
    device.push("C, never shown")
    device.update("--once")
    done = device.update("--approve", shown)
    assert done.returncode == 1
    assert "not what was refused last" in done.stdout
    assert device.head == start


def test_approve_takes_nothing_when_the_checkout_moved_back_since_the_refusal(device: Device) -> None:
    # Approving from an older commit would take commits the refusal never showed.
    start = device.head
    device.push("A")
    assert device.update("--once").returncode == 0
    refused = device.push("B")
    device.gate_says.write_text("1")
    device.update("--once")
    git(device.here, "reset", "--quiet", "--hard", start)
    done = device.update("--approve", refused)
    assert done.returncode == 1
    assert "moved since the refusal" in done.stdout
    assert device.head == start


def test_approve_with_nothing_refused_approves_nothing(device: Device) -> None:
    new = device.push("not-looked-at")
    start = device.head
    done = device.update("--approve", new)
    assert done.returncode == 1
    assert "nothing to approve" in done.stdout
    assert device.head == start


def test_a_gate_that_could_not_run_is_tried_again_not_refused(device: Device) -> None:
    new = device.push("fine")
    device.gate_says.write_text("2")
    done = device.update("--once")
    assert done.returncode == 1
    assert "could not be checked" in done.stdout
    assert "REFUSED" not in done.stdout
    device.gate_says.write_text("0")
    assert device.update("--once").returncode == 0
    assert device.head == new, "tried again at the next look, without a person"


@pytest.mark.parametrize("status", ["1", "127"])
def test_only_status_1_is_a_refusal(device: Device, status: str) -> None:
    device.push("x")
    device.gate_says.write_text(status)
    done = device.update("--once")
    assert ("REFUSED" in done.stdout) == (status == "1")
    assert (device.here / ".git" / "courier-auto-update-gate-refused").exists() == (status == "1")


@pytest.mark.parametrize(
    "path",
    ["courier-adapters/adapters/extra.py", "courier-engine/src/x.rs", "infrastructure/x.yml", "Makefile"],
)
def test_nothing_is_pulled_or_deployed_with_local_changes_in_what_is_built(device: Device, path: str) -> None:
    start = device.head
    device.push("new")
    extra = device.here / path
    extra.parent.mkdir(parents=True, exist_ok=True)
    extra.write_text("not committed\n")
    done = device.update("--once")
    assert done.returncode == 1
    assert path in done.stdout
    assert device.head == start
    assert device.marked() == []


def test_a_change_to_a_tracked_file_that_is_built_stops_it_too(device: Device) -> None:
    (device.here / "courier-ai-repair" / "README").write_text("edited here\n")
    device.push("new")
    assert device.update("--once").returncode == 1
    assert device.marked() == []


def test_local_files_outside_what_is_built_do_not_stop_it(device: Device) -> None:
    (device.here / "Review_notes.html").write_text("the owner's own file\n")
    new = device.push("new")
    assert device.update("--once").returncode == 0
    assert device.head == new


def test_one_run_at_a_time(device: Device) -> None:
    start = device.head
    device.push("new")
    with open(device.here / ".git" / "courier-auto-update.lock", "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        done = device.update("--once")
    assert done.returncode == 1
    assert "busy" in done.stdout
    assert device.head == start
    assert device.update("--once").returncode == 0, "free again once the other run ends"


def test_approving_failed_checks_runs_them_again_but_pulls_nothing_new(device: Device) -> None:
    first = device.push("first")
    device.checks_say.write_text("1")
    assert device.update("--once").returncode == 1
    assert device.head == first
    device.marked()
    assert device.update("--once").returncode == 1
    assert device.marked() == [], "failed checks are not run again on their own"

    device.push("newer, not looked at")
    device.checks_say.write_text("0")
    done = device.update("--approve", first)
    assert done.returncode == 0, done.stdout + done.stderr
    assert device.head == first, "the approval is for the checks of what is here"
    assert device.marked() == ["check", "deploy"]


def test_a_process_the_deploy_leaves_running_does_not_hold_the_lock(device: Device) -> None:
    device.deploy_leaves_a_process = True
    device.push("first")
    assert device.update("--once").returncode == 0
    second = device.push("second")
    done = device.update("--once")
    assert done.returncode == 0, done.stdout
    assert device.head == second


def test_a_failed_deploy_is_tried_again_while_github_cannot_be_reached(device: Device) -> None:
    new = device.push("new")
    device.deploy_says.write_text("1")
    assert device.update("--once").returncode == 1
    assert device.head == new
    device.marked()
    device.github.rename(device.github.with_name("gone.git"))
    device.deploy_says.write_text("0")
    done = device.update("--once")
    assert done.returncode == 0, done.stdout
    assert "could not be reached" in done.stdout
    assert device.marked() == ["check", "deploy"]


# ------------------------------------------------------------------------- deployed-ok.sh


def deployed_ok(
    tmp: Path, first: list[str], second: list[str], *services: str, inspect_fails: bool = False
) -> subprocess.CompletedProcess[str]:
    """deployed-ok.sh with a docker that shows ``first``, then ``second`` (one line per
    container: name status exit-code restarts health restart-policy service)."""
    (tmp / "first").write_text("\n".join(first) + "\n")
    (tmp / "second").write_text("\n".join(second) + "\n")
    docker = tmp / "docker"
    docker.write_text(
        "#!/usr/bin/env bash\n"
        'if [ "$1" = ps ]; then echo id1; exit 0; fi\n'
        f'if [ -e "{tmp}/looked" ]; then cat "{tmp}/second"\n'
        f'else touch "{tmp}/looked"; cat "{tmp}/first"; fi\n' + ("exit 1\n" if inspect_fails else "")
    )
    docker.chmod(0o755)
    env = {**os.environ, "DOCKER": str(docker), "DEPLOY_WATCH_S": "0"}
    return run("bash", str(DEPLOYED_OK), "courier", *services, cwd=tmp, env=env)


ENGINE = "/courier-engine-1 running 0 0 healthy unless-stopped engine"
MIGRATE = "/courier-engine-migrate-1 exited 0 0 none no engine-migrate"
WORKER = "/courier-adapter-demosite-1 running 0 0 none unless-stopped adapter-demosite"
AI = "/courier-ai-repair-1 restarting 1 9 none unless-stopped ai-repair"


def test_a_stack_that_stays_up_passes(tmp_path: Path) -> None:
    done = deployed_ok(tmp_path, [ENGINE, MIGRATE, WORKER], [ENGINE, MIGRATE, WORKER])
    assert done.returncode == 0, done.stdout


@pytest.mark.parametrize(
    ("before", "after", "said"),
    [
        (WORKER, WORKER.replace("running 0 0", "running 0 3"), "restarted while it was watched"),
        (WORKER, WORKER.replace("running 0 0", "restarting 1 4"), "keeps restarting"),
        (WORKER.replace("running 0 0", "restarting 1 2"), WORKER.replace("0 0", "0 2"), "keeps restarting"),
        (WORKER, WORKER.replace("running 0", "exited 1"), "stopped"),
        (ENGINE, ENGINE.replace("healthy", "unhealthy"), "unhealthy"),
        (
            MIGRATE.replace("exited 0", "exited 1"),
            MIGRATE.replace("exited 0", "exited 1"),
            "ran once and failed",
        ),
    ],
)
def test_a_container_that_does_not_stay_up_fails_it(
    tmp_path: Path, before: str, after: str, said: str
) -> None:
    done = deployed_ok(tmp_path, [ENGINE, before], [ENGINE, after])
    assert done.returncode == 1
    assert said in done.stdout


def test_no_container_at_all_fails_it(tmp_path: Path) -> None:
    assert deployed_ok(tmp_path, [], []).returncode == 1


def test_only_the_services_deployed_count(tmp_path: Path) -> None:
    # The AI container (another profile) crash-loops: not this deploy's business.
    done = deployed_ok(tmp_path, [ENGINE, WORKER, AI], [ENGINE, WORKER, AI], "engine", "adapter-demosite")
    assert done.returncode == 0, done.stdout
    (tmp_path / "all").mkdir()
    assert deployed_ok(tmp_path / "all", [ENGINE, AI], [ENGINE, AI]).returncode == 1


def test_a_container_that_disappears_while_watched_fails_it(tmp_path: Path) -> None:
    done = deployed_ok(tmp_path, [ENGINE, WORKER], [ENGINE])
    assert done.returncode == 1
    assert "disappeared" in done.stdout


def test_a_container_without_a_service_label_is_not_taken_for_a_service(tmp_path: Path) -> None:
    unlabelled = "/stray-1 restarting 1 5 none no -"
    done = deployed_ok(tmp_path, [ENGINE, unlabelled], [ENGINE, unlabelled], "engine", "no")
    assert done.returncode == 0, done.stdout


def test_an_approve_left_in_the_environment_does_not_approve(device: Device) -> None:
    start = device.head
    device.push("refused")
    device.gate_says.write_text("1")
    os.environ["APPROVE"] = "1"
    try:
        done = device.update("--once")
    finally:
        del os.environ["APPROVE"]
    assert done.returncode == 1
    assert "REFUSED" in done.stdout
    assert device.head == start


def test_a_container_removed_while_it_was_listed_does_not_fail_it(tmp_path: Path) -> None:
    # docker inspect fails for the removed one and still lists the others.
    done = deployed_ok(tmp_path, [ENGINE, WORKER], [ENGINE, WORKER], inspect_fails=True)
    assert done.returncode == 0, done.stdout


# --------------------------------------------------------------------- check-migrations.sh


def test_check_migrations_refuses_two_migrations_with_one_number(tmp_path: Path) -> None:
    repo = tmp_path / "repo"
    (repo / "infrastructure").mkdir(parents=True)
    shutil.copy(ROOT / "infrastructure" / "check-migrations.sh", repo / "infrastructure")
    migrations = repo / "courier-engine" / "migrations"
    migrations.mkdir(parents=True)
    (migrations / "0001_start.sql").write_text("SELECT 1;\n")
    git(tmp_path, "init", "--quiet", "-b", "main", str(repo))
    git(repo, "add", "-A")
    git(repo, "commit", "--quiet", "-m", "start")
    base = git(repo, "rev-parse", "HEAD")
    (migrations / "0002_provider_first.sql").write_text("SELECT 2;\n")
    git(repo, "add", "-A")
    git(repo, "commit", "--quiet", "-m", "first")
    assert run("bash", "infrastructure/check-migrations.sh", base, cwd=repo).returncode == 0
    (migrations / "0002_provider_second.sql").write_text("SELECT 3;\n")
    git(repo, "add", "-A")
    git(repo, "commit", "--quiet", "-m", "second")
    done = run("bash", "infrastructure/check-migrations.sh", base, cwd=repo)
    assert done.returncode == 1
    assert "more than one migration is numbered 0002" in done.stdout
