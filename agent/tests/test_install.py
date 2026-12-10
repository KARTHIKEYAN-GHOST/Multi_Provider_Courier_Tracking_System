"""./install.sh, run twice in a throwaway checkout with a stand-in ``docker`` (a script first in
PATH that plays Docker, Compose, the registry, RabbitMQ, Redis and the Engine's admin commands).

What it must hold to: a second run changes nothing (.env, the images, the workers' accounts and
tokens), no secret is ever printed, the first platform admin is made once and its key is shown
once and stored nowhere, and it never runs sudo or removes anything.

The automatic update's user service (Phase 8.1) is set up against stand-in ``systemctl`` and
``loginctl`` scripts and a throwaway HOME: the tests never touch this machine's real systemd.
"""

from __future__ import annotations

import os
import re
import shutil
import stat
import subprocess
from pathlib import Path

import pytest

from .conftest import ROOT

INFRA = ROOT / "infrastructure"
SCRIPTS = (
    "make-env.sh",
    "images.sh",
    "worker-accounts.sh",
    "worker-tokens.sh",
    "deployed-ok.sh",
    "install-cli.sh",
)
#: A stand-in for the committed .env.example (the real one is not read by tests): example
#: values that must all be replaced, and a key of the owner's that must not spread.
TEMPLATE = """\
POSTGRES_USER=courier
POSTGRES_PASSWORD=dev_postgres_password
POSTGRES_DB=courier
POSTGRES_TEST_DB=courier_test
POSTGRES_HOST_PORT=55432
DATABASE_URL=postgres://courier:dev_postgres_password@localhost:55432/courier
RABBITMQ_VHOST=courier
RABBITMQ_ADMIN_USER=admin
RABBITMQ_ADMIN_PASSWORD=dev_admin_password
RABBITMQ_ENGINE_USER=engine
RABBITMQ_ENGINE_PASSWORD=dev_engine_password
RABBITMQ_HOST_PORT=55672
RABBITMQ_MGMT_HOST_PORT=55673
ENGINE_AMQP_URL=amqp://engine:dev_engine_password@localhost:55672/courier
REDIS_PASSWORD=dev_redis_password
ENGINE_DB_USER=courier_engine
ENGINE_DB_PASSWORD=dev_engine_db_password
CREDENTIAL_MASTER_KEY=
ENGINE_REPAIR_TOKEN=
ENABLE_DUMMY_PROVIDER=true
OPENROUTER_API_KEY=sk-or-owners-own-key
"""

DOCKER = r"""#!/usr/bin/env bash
# The stand-in docker. State in $STATE; every call in $STATE/calls.
echo "docker $*" >>"$STATE/calls"
case "$1" in
    info) exit 0 ;;
    manifest|pull) exit 0 ;;
    image) echo "sha256-of-${!#}"; exit 0 ;;
    ps) echo id1; exit 0 ;;
    inspect) echo "/courier-engine-1 running 0 0 healthy unless-stopped engine"; exit 0 ;;
    compose) shift ;;
    *) echo "stand-in docker: unexpected $*" >&2; exit 9 ;;
esac
if [ "$1 $2" = "version --short" ]; then cat "$STATE/compose-version"; exit 0; fi
while [ $# -gt 0 ]; do
    case "$1" in
        --env-file|-f|-p|--profile) shift 2 ;;
        *) break ;;
    esac
done
sub=$1; shift
case "$sub" in
    pull|up|run) exit 0 ;;
    config) printf 'postgres\nengine\n'; exit 0 ;;
    exec) ;;
    *) echo "stand-in compose: unexpected $sub $*" >&2; exit 9 ;;
esac
[ "$1" = -T ] && shift
[ "$1" = -e ] && shift 2
service=$1; shift
case "$service $*" in
    "redis redis-cli --no-auth-warning ACL LOAD") echo OK ;;
    "rabbitmq rabbitmqctl -q list_users"*) cat "$STATE/broker-users" 2>/dev/null || true ;;
    "rabbitmq rabbitmqctl -q add_user "*) cat >/dev/null; echo "$4" >>"$STATE/broker-users" ;;
    "rabbitmq rabbitmqctl -q authenticate_user "*|"rabbitmq rabbitmqctl -q change_password "*)
        cat >/dev/null; echo "$4" >>"$STATE/passwords-checked" ;;
    "rabbitmq "*) ;;
    "engine courier-engine admin list-users") cat "$STATE/users" 2>/dev/null || true ;;
    "engine courier-engine admin create-user --email "*" --admin")
        echo "$5 admin - active" >>"$STATE/users"
        key="ck_$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')"
        echo "$key" >>"$STATE/api-keys"
        printf 'user_id: 1\napi_key: %s\nStore this key now. It cannot be shown again.\n' "$key" ;;
    "engine courier-engine admin create-worker-token "*)
        token="wt_$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')"
        echo "$token" >>"$STATE/worker-tokens"
        echo "worker_token: $token" ;;
    *) echo "stand-in compose: unexpected exec $service $*" >&2; exit 9 ;;
esac
"""


#: The stand-in systemctl: records every call; "$STATE/no-user-manager" makes it act as if this
#: user had no systemd user manager.
SYSTEMCTL = r"""#!/usr/bin/env bash
echo "systemctl $*" >>"$STATE/systemctl"
if [ "$1 $2" = "--user show-environment" ] && [ -e "$STATE/no-user-manager" ]; then
    echo "Failed to connect to bus" >&2; exit 1
fi
exit 0
"""

#: The stand-in loginctl: lingering as "$STATE/linger" says (yes when the file is missing).
LOGINCTL = r"""#!/usr/bin/env bash
echo "loginctl $*" >>"$STATE/loginctl"
printf 'Linger=%s\n' "$(cat "$STATE/linger" 2>/dev/null || echo yes)"
"""


class Server:
    def __init__(self, tmp: Path, folder: str = "server") -> None:
        self.repo = tmp / folder
        self.state = tmp / "state"
        self.bin = tmp / "bin"
        # Where the user service goes: a throwaway HOME, never the real one.
        self.home = tmp / "home"
        for folder_path in (self.repo / "infrastructure" / "lib", self.state, self.bin, self.home):
            folder_path.mkdir(parents=True)
        shutil.copy(ROOT / "install.sh", self.repo)
        shutil.copy(ROOT / "courier", self.repo)
        for script in SCRIPTS:
            shutil.copy(INFRA / script, self.repo / "infrastructure")
        shutil.copy(INFRA / "lib" / "dotenv.sh", self.repo / "infrastructure" / "lib")
        shutil.copy(INFRA / "docker-compose.yml", self.repo / "infrastructure")
        (self.repo / ".env.example").write_text(TEMPLATE)
        (self.repo / ".gitignore").write_text(
            ".env\ninfrastructure/images.env\ninfrastructure/worker-accounts/\ninfrastructure/worker-tokens/\n"
        )
        for command in (
            ["init", "--quiet", "-b", "main"],
            ["add", "-A"],
            ["commit", "--quiet", "-m", "start"],
            ["remote", "add", "origin", "git@github.com:Owner/Repo.git"],
        ):
            subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@example.com", *command],
                           cwd=self.repo, check=True, capture_output=True)  # fmt: skip
        (self.bin / "docker").write_text(DOCKER)
        (self.bin / "sudo").write_text(f'#!/bin/sh\necho "sudo $*" >>"{self.state}/sudo"\nexit 1\n')
        (self.bin / "systemctl").write_text(SYSTEMCTL)
        (self.bin / "loginctl").write_text(LOGINCTL)
        for shim in ("docker", "sudo", "systemctl", "loginctl"):
            (self.bin / shim).chmod(0o755)
        (self.state / "compose-version").write_text("2.29.1\n")

    def install(self, *arguments: str, path: str | None = None) -> subprocess.CompletedProcess[str]:
        env = {
            **os.environ,
            "PATH": path or f"{self.bin}:{os.environ['PATH']}",
            "STATE": str(self.state),
            "HOME": str(self.home),
            "USER": "owner",
            "DEPLOY_WATCH_S": "0",
            "COURIER_IMAGE_POLL_S": "0",
        }
        for leaked in ("COURIER_IMAGES", "COURIER_ADMIN_EMAIL", "COMPOSE", "DOCKER", "XDG_CONFIG_HOME",
                       "COURIER_NO_SERVICE"):  # fmt: skip
            env.pop(leaked, None)
        return subprocess.run(["./install.sh", *arguments], cwd=self.repo, env=env,
                              capture_output=True, text=True, timeout=120)  # fmt: skip

    def files(self) -> dict[str, bytes]:
        """Every file of the checkout but .git, with its content."""
        return {
            str(path.relative_to(self.repo)): path.read_bytes()
            for path in sorted(self.repo.rglob("*"))
            if path.is_file() and ".git" not in path.relative_to(self.repo).parts
        }

    @property
    def unit(self) -> Path:
        return self.home / ".config" / "systemd" / "user" / "courier-auto-update.service"

    def lines(self, name: str) -> list[str]:
        path = self.state / name
        return path.read_text().split() if path.exists() else []


@pytest.fixture
def server(tmp_path: Path) -> Server:
    return Server(tmp_path)


def secrets_of(env: str) -> list[str]:
    """The values in .env that are secret: passwords, keys, tokens and URLs that carry one."""
    found = []
    for line in env.splitlines():
        key, _, value = line.partition("=")
        if value and re.search(r"PASSWORD|SECRET|TOKEN|_KEY$|_URL$", key):
            found.append(value)
            found.extend(re.findall(r"://[^:/@]+:([^@]+)@", value))
    return found


def test_install_twice_keeps_env_and_everything_else_and_prints_no_secret(server: Server) -> None:
    first = server.install("--admin-email", "owner@example.com")
    assert first.returncode == 0, first.stdout + first.stderr
    env_file = server.repo / ".env"
    assert stat.S_IMODE(env_file.stat().st_mode) == 0o600
    env = env_file.read_text()
    assert "ENABLE_DUMMY_PROVIDER=false" in env.splitlines(), "a server offers no test courier"
    assert "sk-or-owners-own-key" not in env, "no key of the template spreads"
    assert re.search(r"^CREDENTIAL_MASTER_KEY=[0-9a-f]{64}$", env, re.MULTILINE)
    images = (server.repo / "infrastructure" / "images.env").read_text()
    sha = subprocess.run(["git", "rev-parse", "HEAD"], cwd=server.repo, capture_output=True, text=True).stdout
    assert f"COURIER_ENGINE_TAG={sha.strip()}" in images
    assert "COURIER_IMAGES=ghcr.io/owner/repo" in images
    [key] = server.lines("api-keys")
    assert first.stdout.count(key) == 1, "the admin's API key is shown once"
    before = server.files()

    second = server.install("--admin-email", "owner@example.com")
    assert second.returncode == 0, second.stdout + second.stderr
    assert server.files() == before, "a second run changes no file: .env, images, accounts, tokens"
    assert server.lines("api-keys") == [key], "no second admin"
    assert "admin exists already" in second.stdout

    secrets = secrets_of(env) + server.lines("worker-tokens")
    for folder in ("worker-accounts", "worker-tokens"):
        for path in (server.repo / "infrastructure" / folder).glob("*.env"):
            assert stat.S_IMODE(path.stat().st_mode) == 0o600, path
            secrets += secrets_of(path.read_text())
    assert len(secrets) > 10
    for output in (first.stdout + first.stderr, second.stdout + second.stderr):
        for secret in secrets:
            assert secret not in output
    assert key not in second.stdout + second.stderr
    assert all(key.encode() not in content for content in server.files().values()), (
        "the key is stored nowhere"
    )

    calls = server.lines("calls")
    assert not (server.state / "sudo").exists(), "it never runs sudo"
    assert "down" not in calls
    assert "rm" not in calls
    assert "--build" not in calls, "nothing is built on a server"
    assert server.lines("passwords-checked"), "existing broker accounts are checked, not changed"
    assert "change_password" not in (server.state / "calls").read_text()


def test_without_an_admin_email_it_says_how_to_make_the_first_admin(server: Server) -> None:
    done = server.install()
    assert done.returncode == 1
    assert "./install.sh --admin-email" in done.stdout
    assert server.lines("api-keys") == []
    assert (server.repo / ".env").exists(), "everything else is in place"


def test_an_existing_env_is_never_overwritten(server: Server) -> None:
    mine = TEMPLATE.replace("dev_redis_password", "my-own-redis-password-1234").replace(
        "CREDENTIAL_MASTER_KEY=", "CREDENTIAL_MASTER_KEY=" + "ab" * 32
    )
    (server.repo / ".env").write_text(mine)
    done = server.install("--admin-email", "owner@example.com")
    assert done.returncode == 0, done.stdout + done.stderr
    assert (server.repo / ".env").read_text() == mine
    assert "my-own-redis-password-1234" not in done.stdout + done.stderr


@pytest.mark.parametrize("arguments", [[], ["--server"]])
def test_make_env_leaves_an_existing_env_alone(server: Server, arguments: list[str]) -> None:
    # Every make target runs it (make env), and the install when .env is missing.
    (server.repo / ".env").write_text("REDIS_PASSWORD=my-own-redis-password-1234\n")
    done = subprocess.run(["infrastructure/make-env.sh", *arguments], cwd=server.repo,
                          capture_output=True, text=True, timeout=60)  # fmt: skip
    assert done.returncode == 0, done.stdout + done.stderr
    assert (server.repo / ".env").read_text() == "REDIS_PASSWORD=my-own-redis-password-1234\n"
    assert sorted(path.name for path in server.repo.glob(".env*")) == [".env", ".env.example"]


@pytest.mark.parametrize("version", ["2.20.3", "v2.23.0", "1.29.2"])
def test_a_compose_too_old_for_the_compose_file_is_refused_before_anything(
    server: Server, version: str
) -> None:
    (server.state / "compose-version").write_text(version + "\n")
    done = server.install("--admin-email", "owner@example.com")
    assert done.returncode == 1
    assert "too old" in done.stderr
    assert not (server.repo / ".env").exists()


@pytest.mark.parametrize("email", ["not-an-email", "a@b", "x@example.com; rm -rf ~"])
def test_a_malformed_admin_email_is_refused(server: Server, email: str) -> None:
    done = server.install("--admin-email", email)
    assert done.returncode == 1
    assert not (server.repo / ".env").exists()


# ------------------------------------------------------------- which images make runs

SHA = "a" * 40


def make_dry_run(tmp_path: Path, *arguments: str) -> list[str]:
    """The Compose commands `make -n` would run, in a checkout whose make deploy recorded the
    published images (infrastructure/images.env exists)."""
    (tmp_path / "infrastructure").mkdir(exist_ok=True)
    shutil.copy(ROOT / "Makefile", tmp_path / "Makefile")
    (tmp_path / "infrastructure" / "images.env").write_text("COURIER_IMAGES=ghcr.io/owner/repo\n")
    env = {
        k: v
        for k, v in os.environ.items()
        if k not in ("USE_PUBLISHED", "COURIER_BUILD_LOCALLY", "MAKEFLAGS")
    }
    done = subprocess.run(
        ["make", "-n", *arguments, "DOCKER=docker", f"COURIER_TAG={SHA}"],
        cwd=tmp_path,
        env=env,
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert done.returncode == 0, done.stdout + done.stderr
    return [line for line in done.stdout.splitlines() if "compose" in line and " up " in line]


@pytest.mark.parametrize("target", ["up", "up-test", "up-ai", "check-ai"])
def test_make_targets_other_than_deploy_build_the_working_tree_even_with_published_images(
    tmp_path: Path, target: str
) -> None:
    ups = make_dry_run(tmp_path, target)
    assert ups
    assert not any("images.env" in line or "--no-build" in line for line in ups), ups
    assert any("--build" in line for line in ups)


def test_make_deploy_runs_the_published_images_and_builds_nothing(tmp_path: Path) -> None:
    ups = [line for line in make_dry_run(tmp_path, "deploy") if "postgres rabbitmq redis" not in line]
    assert ups
    assert all("--env-file infrastructure/images.env" in line and "--no-build" in line for line in ups), ups


def test_make_deploy_building_locally_builds_the_working_tree(tmp_path: Path) -> None:
    ups = make_dry_run(tmp_path, "deploy", "COURIER_BUILD_LOCALLY=true")
    assert ups
    assert not any("images.env" in line or "--no-build" in line for line in ups), ups


# ------------------------------------------------------------- the automatic update service


def test_the_unit_file_names_this_checkouts_auto_update_and_is_started_as_a_user_service(
    server: Server,
) -> None:
    done = server.install("--admin-email", "owner@example.com")
    assert done.returncode == 0, done.stdout + done.stderr
    unit = server.unit.read_text()
    repo = str(server.repo)
    assert f"WorkingDirectory={repo}\n" in unit
    assert f'ExecStart="{repo}/infrastructure/auto-update.sh"\n' in unit
    assert "Restart=on-failure" in unit
    assert "WantedBy=default.target" in unit
    assert stat.S_IMODE(server.unit.stat().st_mode) == 0o600, "written under umask 077"
    calls = (server.state / "systemctl").read_text()
    assert "systemctl --user daemon-reload" in calls
    assert "systemctl --user enable --now courier-auto-update.service" in calls
    assert all(" --user " in f" {line} " for line in calls.splitlines()), "never the system manager"
    assert "systemctl --user start|stop|status courier-auto-update" in done.stdout
    assert "journalctl --user -u courier-auto-update -f" in done.stdout
    assert "enable-linger" not in done.stdout, "lingering is on: nothing to ask"
    assert not (server.state / "sudo").exists(), "it never runs sudo"

    again = server.install("--admin-email", "owner@example.com")
    assert again.returncode == 0, again.stdout + again.stderr
    assert server.unit.read_text() == unit
    assert not server.unit.with_suffix(".service.new").exists(), "its own unit is not seen as changed"


def test_an_existing_different_unit_is_not_overwritten(server: Server) -> None:
    server.unit.parent.mkdir(parents=True)
    mine = "[Service]\nExecStart=/opt/my-own-updater\n"
    server.unit.write_text(mine)
    done = server.install("--admin-email", "owner@example.com")
    assert done.returncode == 0, done.stdout + done.stderr
    assert server.unit.read_text() == mine
    new = server.unit.parent / "courier-auto-update.service.new"
    assert "auto-update.sh" in new.read_text()
    assert ".service.new" in done.stdout
    calls = (server.state / "systemctl").read_text()
    assert "enable" not in calls, "the owner's own unit is not started over"
    assert "restart" not in calls


def test_lingering_off_prints_the_one_enable_linger_line(server: Server) -> None:
    (server.state / "linger").write_text("no\n")
    done = server.install("--admin-email", "owner@example.com")
    assert done.returncode == 0, done.stdout + done.stderr
    lines = [line for line in done.stdout.splitlines() if "enable-linger" in line]
    assert lines == [
        "install: Run once so it keeps running after you log out: sudo loginctl enable-linger owner"
    ]
    assert not (server.state / "sudo").exists(), "printed, never run"


def test_no_user_manager_prints_the_manual_commands_and_the_install_goes_on(server: Server) -> None:
    (server.state / "no-user-manager").touch()
    done = server.install("--admin-email", "owner@example.com")
    assert done.returncode == 0, done.stdout + done.stderr
    assert "no systemd user manager" in done.stdout
    assert "make auto-update" in done.stdout
    assert not server.unit.exists()
    assert "enable" not in (server.state / "systemctl").read_text()
    assert server.lines("api-keys"), "the first admin is still made"


def test_the_service_step_is_skipped_when_asked(server: Server) -> None:
    env_done = subprocess.run(
        ["./install.sh", "--admin-email", "owner@example.com"],
        cwd=server.repo,
        env={
            **os.environ,
            "PATH": f"{server.bin}:{os.environ['PATH']}",
            "STATE": str(server.state),
            "HOME": str(server.home),
            "DEPLOY_WATCH_S": "0",
            "COURIER_IMAGE_POLL_S": "0",
            "COURIER_NO_SERVICE": "1",
        },
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert env_done.returncode == 0, env_done.stdout + env_done.stderr
    assert "COURIER_NO_SERVICE=1" in env_done.stdout
    assert not (server.state / "systemctl").exists()
    assert not server.unit.exists()


def test_as_root_no_service_is_set_up(server: Server) -> None:
    """Hostile: a user service of root would run merged code with every right on the machine."""
    real_id = shutil.which("id")
    assert real_id
    (server.bin / "id").write_text(
        f'#!/bin/sh\n[ "$1" = -u ] && {{ echo 0; exit 0; }}\nexec {real_id} "$@"\n'
    )
    (server.bin / "id").chmod(0o755)
    done = server.install("--admin-email", "owner@example.com")
    assert done.returncode == 0, done.stdout + done.stderr
    assert "runs as root" in done.stdout
    assert not server.unit.exists()
    assert not (server.state / "systemctl").exists()


@pytest.mark.parametrize("folder", ["ser\nver", "ser%ver", 'ser"ver', "ser$ver"])
def test_a_path_with_a_newline_or_a_unit_specifier_is_refused(tmp_path: Path, folder: str) -> None:
    """Hostile: the path is written into the unit file; a newline there would add a line of the
    path's own choosing (an ExecStartPre=, say)."""
    server = Server(tmp_path, folder)
    done = server.install("--admin-email", "owner@example.com")
    assert done.returncode == 0, done.stdout + done.stderr
    assert "cannot carry" in done.stdout
    assert not server.unit.exists()
    assert "enable" not in (server.state / "systemctl").read_text()


# ----------------------------------------------------------------------------- the command-line tool


def test_install_links_the_command_line_tool_into_local_bin_without_sudo(server: Server) -> None:
    done = server.install("--admin-email", "owner@example.com")
    assert done.returncode == 0, done.stdout + done.stderr
    link = server.home / ".local" / "bin" / "courier"
    assert link.is_symlink()
    assert os.readlink(link) == str(server.repo / "courier"), "it follows the checkout"
    assert not (server.state / "sudo").exists(), "no sudo"
    assert "sudo install" not in done.stdout
    # The test's PATH lacks the throwaway HOME's ~/.local/bin: the user is told how to add it.
    assert f"{server.home}/.local/bin is not on your PATH yet" in done.stdout
    assert 'export PATH="$HOME/.local/bin:$PATH"' in done.stdout
    # The hints name the tool as it is now called: courier, not ./courier.
    assert "courier login" in done.stdout
    assert "./courier login" not in done.stdout
    again = server.install("--admin-email", "owner@example.com")
    assert again.returncode == 0, again.stdout + again.stderr
    assert "already points to this checkout's courier" in again.stdout
    assert os.readlink(link) == str(server.repo / "courier")


def test_with_local_bin_on_the_path_the_tool_runs_by_its_name(server: Server) -> None:
    local_bin = server.home / ".local" / "bin"
    path = f"{server.bin}:{local_bin}:{os.environ['PATH']}"
    done = server.install("--admin-email", "owner@example.com", path=path)
    assert done.returncode == 0, done.stdout + done.stderr
    assert "is not on your PATH" not in done.stdout
    assert "try it: courier help" in done.stdout
    helped = subprocess.run(["courier", "help"], env={**os.environ, "PATH": path, "HOME": str(server.home)},
                            capture_output=True, text=True, timeout=30)  # fmt: skip
    assert helped.returncode == 0, helped.stderr
    assert "courier track" in helped.stdout


def test_a_courier_in_local_bin_that_is_not_the_link_is_kept(server: Server) -> None:
    local_bin = server.home / ".local" / "bin"
    local_bin.mkdir(parents=True)
    mine = local_bin / "courier"
    mine.write_text("#!/bin/sh\necho somebody else's tool\n")
    done = server.install("--admin-email", "owner@example.com")
    assert done.returncode == 0, done.stdout + done.stderr
    assert not mine.is_symlink()
    assert mine.read_text() == "#!/bin/sh\necho somebody else's tool\n"
    assert "is not this checkout's courier: kept as it is" in done.stdout
    assert "./courier login" in done.stdout, "the hints name the tool as it can be called"


def test_local_bin_that_is_a_file_is_said_plainly_and_the_hints_use_the_checkouts_tool(
    server: Server,
) -> None:
    local = server.home / ".local"
    local.mkdir(parents=True)
    (local / "bin").write_text("not a folder\n")
    done = server.install("--admin-email", "owner@example.com")
    assert done.returncode == 0, done.stdout + done.stderr
    assert f"{local / 'bin'} exists and is not a folder; nothing was linked" in done.stdout
    assert "the command-line tool was not linked" in done.stdout
    assert "./courier login" in done.stdout
    assert (local / "bin").read_text() == "not a folder\n"


def test_make_install_cli_links_the_tool_by_itself(tmp_path: Path) -> None:
    home = tmp_path / "home"
    home.mkdir()
    env = {**os.environ, "HOME": str(home), "PATH": "/usr/bin:/bin"}
    done = subprocess.run(["make", "--no-print-directory", "-C", str(ROOT), "install-cli"], env=env,
                          capture_output=True, text=True, timeout=60)  # fmt: skip
    assert done.returncode == 0, done.stdout + done.stderr
    assert os.readlink(home / ".local" / "bin" / "courier") == str(ROOT / "courier")
    assert "is not on your PATH yet" in done.stdout
