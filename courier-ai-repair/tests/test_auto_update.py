"""infrastructure/auto-update.sh, images.sh and deployed-ok.sh, run for real (bug fixes 4a).

auto-update.sh runs in a clone of a throwaway "GitHub" repository. The gate (``uv run …
deploy_gate gate``) is a stand-in ``uv`` that answers with the status a test asks for; the
checks and the deploy are commands that leave a mark. The registry CI publishes the images to
(infrastructure/images.sh) and deployed-ok.sh ask a stand-in ``docker``.
"""

from __future__ import annotations

import fcntl
import json
import os
import shutil
import subprocess
from pathlib import Path

import pytest

from .conftest import ROOT

SCRIPT = ROOT / "infrastructure" / "auto-update.sh"
IMAGES = ROOT / "infrastructure" / "images.sh"
DOTENV = ROOT / "infrastructure" / "lib" / "dotenv.sh"
PREFIX = "ghcr.io/owner/repo"
NAMES = ("engine", "adapters", "browser-adapters", "ai-repair")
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
        (self.author / "infrastructure" / "lib").mkdir(parents=True)
        shutil.copy(SCRIPT, self.author / "infrastructure" / "auto-update.sh")
        shutil.copy(IMAGES, self.author / "infrastructure" / "images.sh")
        shutil.copy(DOTENV, self.author / "infrastructure" / "lib" / "dotenv.sh")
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
        # The registry: which images it was asked about; it has them unless told otherwise
        # ("1": none; a number N > 1: they appear at the Nth question).
        self.registry = tmp / "registry"
        self.images_say = tmp / "images-say"
        self.images_say.write_text("0")
        docker = self.bin / "docker"
        docker.write_text(
            "#!/usr/bin/env bash\n"
            'if [ "$1 $2" != "manifest inspect" ]; then echo "unexpected docker $*" >&2; exit 9; fi\n'
            f'echo "$3" >>"{self.registry}"\n'
            f'says=$(cat "{self.images_say}")\n'
            f'asked=$(wc -l <"{self.registry}")\n'
            'if [ "$says" = 0 ] || { [ "$says" -gt 1 ] && [ "$asked" -ge "$says" ]; }; then exit 0; fi\n'
            'echo "manifest unknown" >&2; exit 1\n'
        )
        docker.chmod(0o755)
        self.tags = tmp / "deployed-tags"
        self.wait_s = "2"
        self.build_locally = ""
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

    def update(self, *arguments: str, **extra: str) -> subprocess.CompletedProcess[str]:
        env = {
            **os.environ,
            "PATH": f"{self.bin}:{os.environ['PATH']}",
            "AUTO_UPDATE_CHECK": f'echo check >>"{self.marks}"; exit "$(cat "{self.checks_say}")"',
            "AUTO_UPDATE_DEPLOY": f'echo deploy >>"{self.marks}"; echo "$COURIER_TAG" >>"{self.tags}"; '
            + ("sleep 20 >/dev/null 2>&1 & " if self.deploy_leaves_a_process else "")
            + f'exit "$(cat "{self.deploy_says}")"',
            "AUTO_UPDATE_FETCH_TIMEOUT_S": "30",
            "AUTO_UPDATE_IMAGE_WAIT_S": self.wait_s,
            "COURIER_IMAGE_POLL_S": "1",
            "COURIER_IMAGES": PREFIX,
            "COURIER_BUILD_LOCALLY": self.build_locally,
            **extra,
        }
        return run("bash", "infrastructure/auto-update.sh", *arguments, cwd=self.here, env=env)

    @property
    def head(self) -> str:
        return git(self.here, "rev-parse", "HEAD")

    def asked_registry(self) -> list[str]:
        found = self.registry.read_text().splitlines() if self.registry.exists() else []
        self.registry.unlink(missing_ok=True)
        return found

    @property
    def pending(self) -> str:
        return (self.here / ".git" / "courier-auto-update-pending").read_text().strip()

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


# ------------------------------------------------------------- the images CI publishes


def test_the_deploy_runs_the_published_images_of_the_new_commit(device: Device) -> None:
    new = device.push("new")
    done = device.update("--once")
    assert done.returncode == 0, done.stdout + done.stderr
    assert [m.split()[0] for m in device.marked()] == ["gate", "check", "deploy"]
    assert device.asked_registry() == [f"{PREFIX}-{name}:{new}" for name in NAMES]
    assert device.tags.read_text().split() == [new], "the deploy pulls them by the commit"


def test_images_that_never_appear_deploy_nothing_and_are_looked_for_at_every_later_look(
    device: Device,
) -> None:
    new = device.push("new")
    device.images_say.write_text("1")
    done = device.update("--once")
    assert done.returncode == 1
    assert "NO IMAGES" in done.stdout
    assert "waiting for CI to publish the images" in done.stdout
    assert [m.split()[0] for m in device.marked()] == ["gate", "check"], "nothing deployed"
    assert len(device.asked_registry()) >= 2, "it waited and looked again"
    assert device.pending == f"noimages:{new}"
    assert device.head == new

    # A later look asks once, without waiting and without running the checks again.
    again = device.update("--once")
    assert again.returncode == 1
    assert "NO IMAGES" not in again.stdout
    assert "waiting" not in again.stdout
    assert device.marked() == []
    assert device.asked_registry() == [f"{PREFIX}-engine:{new}"]

    device.images_say.write_text("0")
    assert device.update("--once").returncode == 0
    assert device.marked() == ["deploy"]
    assert device.tags.read_text().split() == [new]
    assert not (device.here / ".git" / "courier-auto-update-pending").exists()


def test_images_published_while_it_waits_are_deployed(device: Device) -> None:
    device.wait_s = "30"
    new = device.push("new")
    device.images_say.write_text("3")  # missing at the first look, there at the third
    done = device.update("--once")
    assert done.returncode == 0, done.stdout + done.stderr
    assert "are published" in done.stdout
    assert device.tags.read_text().split() == [new]


def test_after_giving_up_a_newer_merge_is_deployed_with_its_own_images(device: Device) -> None:
    device.push("ci-failed")
    device.images_say.write_text("1")
    assert device.update("--once").returncode == 1
    device.marked()
    device.images_say.write_text("0")
    newer = device.push("newer")
    assert device.update("--once").returncode == 0
    assert [m.split()[0] for m in device.marked()] == ["gate", "check", "deploy"]
    assert device.tags.read_text().split() == [newer]


def test_building_locally_waits_for_no_image(device: Device) -> None:
    device.build_locally = "true"
    device.images_say.write_text("1")
    new = device.push("new")
    assert device.update("--once").returncode == 0
    assert device.asked_registry() == []
    assert device.head == new
    assert [m.split()[0] for m in device.marked()] == ["gate", "check", "deploy"]


def test_failed_checks_are_not_followed_by_a_wait_for_images(device: Device) -> None:
    device.push("new")
    device.checks_say.write_text("1")
    assert device.update("--once").returncode == 1
    assert device.asked_registry() == []


def test_following_a_branch_ci_publishes_no_images_for_is_refused_at_the_start(device: Device) -> None:
    git(device.here, "checkout", "--quiet", "-b", "live-test")
    git(device.author, "push", "--quiet", "origin", "main:live-test")
    device.push("new")
    git(device.author, "push", "--quiet", "origin", "main:live-test")
    done = device.update("--once", AUTO_UPDATE_BRANCH="live-test")
    assert done.returncode == 2
    assert "COURIER_BUILD_LOCALLY=true" in done.stderr
    assert device.marked() == [], "nothing pulled, checked or deployed"
    assert device.asked_registry() == []


def test_another_branch_built_locally_is_pulled_checked_and_deployed_without_images(device: Device) -> None:
    git(device.here, "checkout", "--quiet", "-b", "live-test")
    device.push("new")
    git(device.author, "push", "--quiet", "origin", "main:live-test")
    device.build_locally = "true"
    done = device.update("--once", AUTO_UPDATE_BRANCH="live-test")
    assert done.returncode == 0, done.stdout + done.stderr
    assert [m.split()[0] for m in device.marked()] == ["gate", "check", "deploy"]
    assert device.asked_registry() == []


def test_the_test_stack_follows_its_branch_building_from_the_checkout(tmp_path: Path) -> None:
    """stack.sh follow (docs/manual-test.md T3) deploys processes, never images: the update it
    starts must not wait for images, which live-test never gets."""
    (tmp_path / "infrastructure" / "test-stack").mkdir(parents=True)
    shutil.copy(
        ROOT / "infrastructure" / "test-stack" / "stack.sh", tmp_path / "infrastructure" / "test-stack"
    )
    seen = tmp_path / "seen"
    stand_in = tmp_path / "infrastructure" / "auto-update.sh"
    stand_in.write_text(
        f'#!/usr/bin/env bash\necho "$COURIER_BUILD_LOCALLY|$AUTO_UPDATE_DEPLOY|$*" >"{seen}"\n'
    )
    stand_in.chmod(0o755)
    env = {**os.environ, "AUTO_UPDATE_BRANCH": "live-test"}
    env.pop("COURIER_BUILD_LOCALLY", None)
    done = run("bash", "infrastructure/test-stack/stack.sh", "follow", "--once", cwd=tmp_path, env=env)
    assert done.returncode == 0, done.stdout + done.stderr
    build_locally, deploy, arguments = seen.read_text().strip().split("|")
    assert build_locally == "true"
    assert deploy.endswith("stack.sh deploy")
    assert arguments == "--once"


class Registry:
    """infrastructure/images.sh in a checkout of its own, with a stand-in docker whose images
    have the ids a test gives them (``ids``: image reference -> id; a reference without an id
    cannot be pulled)."""

    def __init__(self, tmp: Path) -> None:
        self.repo = tmp / "repo"
        (self.repo / "infrastructure" / "lib").mkdir(parents=True)
        shutil.copy(IMAGES, self.repo / "infrastructure" / "images.sh")
        shutil.copy(DOTENV, self.repo / "infrastructure" / "lib" / "dotenv.sh")
        self.ids = tmp / "ids"
        self.ids.write_text("")
        self.docker = tmp / "docker"
        self.docker.write_text(
            "#!/usr/bin/env bash\n"
            "ref=${!#}\n"
            f'id=$(awk -v r="$ref" \'$1 == r {{print $2}}\' "{self.ids}")\n'
            '[ -n "$id" ] || { echo "manifest unknown" >&2; exit 1; }\n'
            'case "$1" in image) echo "$id" ;; esac\n'
        )
        self.docker.chmod(0o755)

    def publish(self, sha: str, **ids: str) -> None:
        with self.ids.open("a") as file:
            for name in NAMES:
                file.write(f"{PREFIX}-{name}:{sha} {ids.get(name.replace('-', '_'), 'sha256:' + sha)}\n")

    def run(self, *arguments: str) -> subprocess.CompletedProcess[str]:
        env = {**os.environ, "DOCKER": str(self.docker), "COURIER_IMAGES": PREFIX}
        return run("bash", "infrastructure/images.sh", *arguments, cwd=self.repo, env=env)

    @property
    def recorded(self) -> dict[str, str]:
        lines = (self.repo / "infrastructure" / "images.env").read_text().splitlines()
        return dict(line.split("=", 1) for line in lines if not line.startswith("#"))


def test_a_service_whose_image_did_not_change_keeps_its_tag(tmp_path: Path) -> None:
    registry = Registry(tmp_path)
    first, second = "a" * 40, "b" * 40
    registry.publish(first)
    assert registry.run("use", first).returncode == 0
    assert registry.recorded == {
        "COURIER_IMAGES": PREFIX,
        "COURIER_ENGINE_TAG": first, "COURIER_ADAPTERS_TAG": first,
        "COURIER_BROWSER_ADAPTERS_TAG": first, "COURIER_AI_REPAIR_TAG": first,
    }  # fmt: skip
    # CI tagged the same engine, browser and AI images again; only the adapters changed.
    registry.publish(
        second, engine=f"sha256:{first}", browser_adapters=f"sha256:{first}", ai_repair=f"sha256:{first}"
    )
    done = registry.run("use", second)
    assert done.returncode == 0, done.stderr
    assert "new: adapters" in done.stdout
    assert registry.recorded["COURIER_ENGINE_TAG"] == first, "the engine is not restarted"
    assert registry.recorded["COURIER_ADAPTERS_TAG"] == second
    assert registry.recorded["COURIER_AI_REPAIR_TAG"] == first

    before = (registry.repo / "infrastructure" / "images.env").stat().st_mtime_ns
    again = registry.run("use", second)
    assert again.returncode == 0
    assert "as before" in again.stdout
    assert (registry.repo / "infrastructure" / "images.env").stat().st_mtime_ns == before


def test_an_image_that_cannot_be_pulled_changes_nothing(tmp_path: Path) -> None:
    registry = Registry(tmp_path)
    first, second = "a" * 40, "c" * 40
    registry.publish(first)
    assert registry.run("use", first).returncode == 0
    recorded = registry.recorded
    with registry.ids.open("a") as file:  # only the engine of the second commit is there
        file.write(f"{PREFIX}-engine:{second} sha256:x\n")
    done = registry.run("use", second)
    assert done.returncode == 1
    assert "nothing was changed" in done.stderr
    assert registry.recorded == recorded
    assert sorted(p.name for p in (registry.repo / "infrastructure").iterdir()) == [
        "images.env",
        "images.sh",
        "lib",
    ]


@pytest.mark.parametrize("sha", ["", "abc", "A" * 40, "a" * 39, "latest", "a" * 40 + "; rm -rf /"])
def test_only_a_full_commit_id_is_looked_for(tmp_path: Path, sha: str) -> None:
    registry = Registry(tmp_path)
    for command in ("exists", "wait", "use"):
        done = registry.run(command, sha)
        assert done.returncode == 1
        assert "full commit id" in done.stderr


def test_a_private_or_unpublished_package_is_explained(tmp_path: Path) -> None:
    registry = Registry(tmp_path)
    registry.docker.write_text("#!/usr/bin/env bash\necho 'denied: denied' >&2\nexit 1\n")
    done = registry.run("exists", "a" * 40)
    assert done.returncode == 1
    assert "docker login ghcr.io" in done.stderr


def test_the_images_address_is_made_from_the_github_address(tmp_path: Path) -> None:
    registry = Registry(tmp_path)
    git(tmp_path, "init", "--quiet", str(registry.repo))
    git(registry.repo, "remote", "add", "origin", "git@github.com:Some-Owner/My_Repo.git")
    env = {**os.environ, "DOCKER": str(registry.docker)}
    env.pop("COURIER_IMAGES", None)
    done = run("bash", "infrastructure/images.sh", "prefix", cwd=registry.repo, env=env)
    assert done.stdout.strip() == "ghcr.io/some-owner/my_repo"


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


# ----------------------------------------------------------------------- publish-images.sh

DIGEST = "sha256:" + "d" * 64


class Publisher:
    """infrastructure/publish-images.sh in a repository of its own, with a stand-in docker whose
    registry has :latest of every image, built from the commit ``built_from``."""

    def __init__(self, tmp: Path) -> None:
        self.repo = tmp / "repo"
        (self.repo / "infrastructure").mkdir(parents=True)
        shutil.copy(ROOT / "infrastructure" / "publish-images.sh", self.repo / "infrastructure")
        for folder in ("courier-engine", "courier-adapters", "courier-ai-repair", "courier-contracts"):
            (self.repo / folder).mkdir()
            (self.repo / folder / "x").write_text("1")
        git(self.repo, "init", "--quiet", "-b", "main")
        git(self.repo, "add", "-A")
        git(self.repo, "commit", "--quiet", "-m", "start")
        self.built_from = git(self.repo, "rev-parse", "HEAD")
        self.calls = tmp / "calls"
        self.bin = tmp / "bin"
        self.bin.mkdir()
        docker = self.bin / "docker"
        docker.write_text(
            "#!/usr/bin/env bash\n"
            f'echo "$*" >>"{self.calls}"\n'
            'case "$*" in\n'
            f"    *'.Manifest'*:latest) echo '{{\"digest\": \"{DIGEST}\"}}' ;;\n"
            f'    *.Image*@{DIGEST}) cat "{tmp / "image.json"}" ;;\n'
            "esac\n"
        )
        docker.chmod(0o755)
        label = {"org.opencontainers.image.revision": self.built_from}
        (tmp / "image.json").write_text(json.dumps({"config": {"Labels": label}}))

    def publish(self, **extra: str) -> list[str]:
        sha = git(self.repo, "rev-parse", "HEAD")
        env = {**os.environ, "PATH": f"{self.bin}:{os.environ['PATH']}", **extra}
        if "COURIER_REBUILD" not in extra:
            env.pop("COURIER_REBUILD", None)
        done = run("bash", "infrastructure/publish-images.sh", PREFIX, sha, cwd=self.repo, env=env)
        assert done.returncode == 0, done.stdout + done.stderr
        found = self.calls.read_text().splitlines()
        self.calls.unlink()
        return found


def test_an_unchanged_image_is_tagged_again_from_the_digest_it_was_checked_by(tmp_path: Path) -> None:
    publisher = Publisher(tmp_path)
    (publisher.repo / "courier-engine" / "x").write_text("2")
    git(publisher.repo, "commit", "--quiet", "-am", "engine")
    sha = git(publisher.repo, "rev-parse", "HEAD")
    calls = publisher.publish()
    creates = [c for c in calls if c.startswith("buildx imagetools create")]
    builds = [c for c in calls if c.startswith("buildx build")]
    # Not from :latest, which could have moved since its label was read.
    assert creates == [
        f"buildx imagetools create --tag {PREFIX}-{n}:{sha} {PREFIX}-{n}@{DIGEST}" for n in NAMES[1:]
    ]
    assert len(builds) == 1
    assert f"{PREFIX}-engine:{sha}" in builds[0]


def test_the_weekly_rebuild_builds_every_image_from_fresh_bases_as_latest_only(tmp_path: Path) -> None:
    publisher = Publisher(tmp_path)
    sha = publisher.built_from
    calls = publisher.publish(COURIER_REBUILD="true")
    builds = [c for c in calls if c.startswith("buildx build")]
    assert len(builds) == len(NAMES)
    assert not any("imagetools create" in c for c in calls)
    for build in builds:
        assert build.startswith("buildx build --pull ")
        assert ":latest" in build
        assert f":{sha}" not in build.replace(f"revision={sha}", ""), "a commit's tag is never rebuilt"
