"""What the automatic update checks on the deploy host, so that code the AI wrote never runs
there outside the sandbox (``infrastructure/auto-update.sh``).

``gate``   Before new commits are merged, two checks.

           First (S4): every new commit, whoever made it, must have reached the branch through
           a pull request that was merged on GitHub, and not by the AI service's own account
           (``AUTO_UPDATE_AI_LOGIN``). The AI service only opens pull requests; a person
           reviews and merges them. A commit pushed straight to the branch waits for
           ``auto-update.sh --approve COMMIT``. ``AUTO_UPDATE_REQUIRE_PULL_REQUEST=false`` switches
           this check off (for a repository that is not on GitHub).

           ``AUTO_UPDATE_AI_LOGIN`` must be set while the check is on (bug fixes 2, item 12):
           the GitHub login of the AI service's token, or ``same-as-owner`` when that token is
           the owner's own account. Then a merge by the AI cannot be told from the owner's;
           the gate says so on every run, and the protection rests on the service never
           merging and on GitHub's branch protection. Unset or malformed: exit 4, nothing is
           pulled.

           Then every commit the AI repair service made may change
           only what the service is allowed to change. That is one adapter's modules, its two
           test files and its fixtures; for a new courier also the three scaffolded files (its
           queues, its worker service, its migration), and for a new task its two files in
           ``tasks/`` in place of the migration, exactly as the templates write them.
           The templates are taken from the commit before (trusted: written by a person, or
           an AI commit that passed this gate and could not change them). A refused commit is
           never merged, so nothing of it reaches this folder.

``check``  After merging, before deploying: the adapters' checks (ruff, mypy, pytest) run in
           the bubblewrap sandbox, on an export of the tracked files only. No network, an empty
           environment, no ``.env``, no worker tokens, no ``.git``: a test written by the AI
           can read nothing secret and reach nothing.

``host-tests`` The SDK's tests that need the running RabbitMQ and Redis, or start the
           browser in bubblewrap of its own, on the host. They are written by people and
           import nothing the AI may change (see ``HOST_TESTS``).
           A skipped test counts as a failure.

    python -m ai_repair.deploy_gate gate  <repo> <from> <to>
    python -m ai_repair.deploy_gate check <repo>
    python -m ai_repair.deploy_gate host-tests <repo>

Exit status 0: allowed / passed; 1: refused / failed (the reasons are printed); 2: could not
be checked (counts as refused); 3: GitHub could not be asked (``gate``: try again later).
"""

from __future__ import annotations

import dataclasses
import importlib.util
import os
import re
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
import types
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from xml.etree import ElementTree

import yaml

from . import psl, taskspec
from .github import GitHub, GitHubError, repo_of
from .guard import (
    ADAPTERS,
    PROTECTED,
    TESTS,
    encoding_problem,
    hosts_in,
    kind_of,
    local_origins_in,
    strict_adapters,
    uses_browser,
    valid_key,
)
from .guard import _local as _local_host
from .sandbox import Bubblewrap, SandboxUnavailable, python_roots
from .scaffold import adapter_number_examples, valid_name

#: How the AI repair service signs its commits (``Settings.ai_repair_git_email``), and the
#: line every one of its commit messages ends with. Either marks a commit as the AI's.
AI_EMAIL = os.environ.get("AUTO_UPDATE_AI_EMAIL", "courier-ai-repair@users.noreply.github.com")
_TRAILER = re.compile(r"^Repair-Task: ", re.MULTILINE)

TOPOLOGY = "contracts/topology.yaml"
COMPOSE = "infrastructure/docker-compose.yml"
MIGRATIONS = "engine/migrations"
_FIXTURE = re.compile(r"^[a-z0-9][a-z0-9_]{0,59}\.(html|json|txt|xml)$")
_UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
_SERVICE_NAME = r"  # (?P<name>.+) \(adapter written by the AI repair service\)\. Started only on request\.\n"
_ROW = re.compile(
    r"VALUES \('[0-9a-f-]{36}', '(?P<code>[a-z0-9]+)', '(?P<name>[^']*)', '(?P<method>api|scrape|browser)'"
)
#: Phase 6: the credential mode and kinds the templates write after ``requires_credential``.
_MODE = re.compile(
    r", (?:true|false),\n\s+'(?P<mode>none|optional|required)', "
    r"(?P<kinds>ARRAY\[(?:'[a-z_]+'(?:, '[a-z_]+')*)?\]::text\[\]), 2000\)"
)
#: A regular file. Not executable, not a symbolic link, not a submodule.
_PLAIN = "100644"
#: The one file ``make check-ai-push`` writes to show that pushing works. Text, never run.
SELF_CHECK = "workers/adapters/demosite/push_check.txt"
#: The SDK's tests that need the running RabbitMQ (with the Engine's account from .env) or
#: Redis, or start the browser inside bubblewrap of its own (Review_1 part 3d: needs Playwright's
#: Chromium, make setup-browser). They cannot run in the sandbox, so they run on the host
#: (``host_tests``). The AI may
#: change none of them, nor anything they import: the SDK, ``tests/conftest.py`` and the
#: ``dummy`` adapter (``guard.PROTECTED``) are all outside what the gate lets it change.
HOST_TESTS = (
    "tests/test_worker_integration.py",
    "tests/test_sessions.py",
    "tests/test_resume_lease.py",
    "tests/test_browser_contained.py",
)


class Refused(Exception):
    """A commit the AI made changes something it may not."""


def _git(repo: Path, *arguments: str) -> str:
    return subprocess.run(["git", *arguments], cwd=repo, capture_output=True, text=True, check=True).stdout


def _show_bytes(repo: Path, commit: str, path: str) -> bytes | None:
    done = subprocess.run(["git", "show", f"{commit}:{path}"], cwd=repo, capture_output=True, check=False)
    return done.stdout if done.returncode == 0 else None


def _show(repo: Path, commit: str, path: str) -> str | None:
    done = subprocess.run(
        ["git", "show", f"{commit}:{path}"], cwd=repo, capture_output=True, text=True, check=False
    )
    return done.stdout if done.returncode == 0 else None


# ---------------------------------------------------------------------------------- the gate


@dataclass(frozen=True)
class Change:
    status: str  # A, M or D
    mode: str  # the new mode ("000000" when deleted)
    path: str


def changes(repo: Path, parent: str, commit: str) -> list[Change]:
    raw = _git(repo, "diff-tree", "-r", "-z", "--no-renames", "--no-commit-id", "--raw", parent, commit)
    parts = raw.split("\0")
    found = []
    for i in range(0, len(parts) - 1, 2):
        meta, path = parts[i], parts[i + 1]
        if not meta:
            continue
        fields = meta.lstrip(":").split()
        found.append(Change(status=fields[4][0], mode=fields[1], path=path))
    return found


def is_ai(repo: Path, commit: str) -> bool:
    author, committer, message = _git(repo, "show", "-s", "--format=%ae%x00%ce%x00%B", commit).split("\0", 2)
    return AI_EMAIL in (author, committer) or bool(_TRAILER.search(message))


def _key_of(path: str) -> str | None:
    """The adapter a path belongs to, if it is an adapter's module, test or fixture."""
    for prefix in (f"{ADAPTERS}/", f"{TESTS}/fixtures/"):
        if path.startswith(prefix):
            rest = path[len(prefix) :].split("/", 1)
            return rest[0] if len(rest) == 2 else None
    match = re.match(rf"^{re.escape(TESTS)}/test_([a-z][a-z0-9]*)_(adapter|repairs)\.py$", path)
    return match.group(1) if match else None


def _templates(repo: Path, commit: str, workdir: Path) -> types.ModuleType:
    """The scaffold module as it was at ``commit``, loaded under a name of its own."""
    folder = workdir / commit
    # The contracts too: the templates read the public suffix list beside them (psl.py).
    archive = subprocess.run(
        ["git", "archive", "--format=tar", commit, "agent/ai_repair", "contracts"],
        cwd=repo, capture_output=True, check=False,
    )  # fmt: skip
    if archive.returncode != 0:
        raise Refused("the commit before it has no templates to compare with")
    folder.mkdir(parents=True)
    tar = folder / "ai_repair.tar"
    tar.write_bytes(archive.stdout)
    with tarfile.open(tar) as bundle:
        bundle.extractall(folder, filter="data")
    package = folder / "agent" / "ai_repair"
    name = f"_templates_{commit[:12]}"
    for loaded in [m for m in sys.modules if m == name or m.startswith(f"{name}.")]:
        # Loaded earlier from a folder that is gone by now.
        del sys.modules[loaded]
    spec = importlib.util.spec_from_file_location(
        name, package / "__init__.py", submodule_search_locations=[str(package)]
    )
    if spec is None or spec.loader is None:
        raise Refused("the templates could not be loaded")
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return importlib.import_module(f"{name}.scaffold")


#: The three ways the Engine can ask for a courier's login (``ProviderSpec.from_request``):
#: none; required for every lookup (``needs_credential``); or one only some organizations
#: have (``login`` without ``needs_credential``: the worker gets the Engine's address and
#: token, but the provider does not require a credential). The scaffold writes each of them
#: differently, and the gate accepts the files only if they are exactly one of them.
_LOGINS: tuple[dict[str, bool], ...] = ({}, {"needs_credential": True}, {"login": True})


def _spec(
    templates: types.ModuleType,
    key: str,
    name: str,
    method: str,
    login: dict[str, bool],
    mode: str | None = None,
    kinds: tuple[str, ...] = (),
) -> object:
    """The spec the templates make of what the commit's files say. ``mode`` and ``kinds``
    (Phase 6) only for templates that know them: the caller refuses them otherwise."""
    request: dict[str, object] = {
        "code": key, "name": name, "method": method, "hosts": ["gate.invalid"], "notes": "", **login
    }  # fmt: skip
    if mode is not None:
        request["credential_mode"] = mode
    spec = templates.ProviderSpec.from_request(request)
    if mode is not None:
        spec = dataclasses.replace(spec, credential_kinds=kinds)
    return spec


def _knows_credential_mode(templates: types.ModuleType) -> bool:
    """Whether the templates before the commit write a credential mode (Phase 6)."""
    return _knows_field(templates, "credential_mode")


def _knows_field(templates: types.ModuleType, field: str) -> bool:
    """Whether the templates before the commit know ``field`` of a provider spec."""
    return dataclasses.is_dataclass(templates.ProviderSpec) and any(
        f.name == field for f in dataclasses.fields(templates.ProviderSpec)
    )


#: The image line of a worker the AI wrote, by this checkout's rules whatever the templates
#: before it wrote: the image every worker shares (the Compose file's x-worker-image, or
#: x-browser-worker-image for an adapter with ``uses_browser = True``), which CI publishes and
#: the server pulls. A worker with an image of its own would be built on the server, or fail
#: to start there (a pull request begun before the images were published wrote one).
_WORKER_IMAGE = {False: "    image: *worker-image\n", True: "    image: *browser-worker-image\n"}


def _in_browser(repo: Path, commit: str, key: str) -> bool:
    return uses_browser(_show(repo, commit, f"{ADAPTERS}/{key}/adapter.py") or "")


def _on_browser_image(templates: types.ModuleType, text: str, key: str) -> str:
    """``text`` with the worker of ``key`` moved to the browser image, as the AI repair service
    does for an adapter that uses a browser (service._browser_worker), by the templates before."""
    move = getattr(templates, "use_browser_worker", None)
    if move is None:
        raise Refused(f"{COMPOSE}: the templates before it cannot move a worker to the browser image")
    try:
        moved = move(text, key)
    except Exception as error:
        raise Refused(
            f"{COMPOSE}: the templates refuse to move '{key}' to the browser image: {error}"
        ) from None
    return text if moved is None else str(moved)


def _check_worker_image(text: str, key: str, in_browser: bool) -> None:
    start = text.find(f"\n  adapter-{key}:\n")
    if start < 0:
        raise Refused(f"{COMPOSE}: no worker service for '{key}'")
    following = re.search(r"\n  [a-z#]|\n\S", text[start + 1 :])
    block = text[start : start + 1 + following.start() if following else len(text)]
    images = [line + "\n" for line in block.splitlines() if line.lstrip().startswith("image:")]
    if images != [_WORKER_IMAGE[in_browser]]:
        wanted = _WORKER_IMAGE[in_browser].strip()
        raise Refused(
            f"{COMPOSE}: the worker of '{key}' must use the shared image ({wanted}); "
            "a pull request from before the published images: let the AI build it again"
        )


def _topology_of(templates: types.ModuleType, text: str, key: str, domain: str | None) -> str:
    """What the templates before the commit write into the topology. Templates from before
    Phase 4 take no domain: a commit naming one is then compared with what they cannot write,
    and refused."""
    if domain is None:
        return str(templates._topology(text, key))
    try:
        return str(templates._topology(text, key, domain))
    except TypeError:
        raise Refused(f"{TOPOLOGY}: the templates before it cannot write a domain for '{key}'") from None


def _check_scaffold(
    repo: Path, parent: str, commit: str, key: str, scaffolded: dict[str, Change], workdir: Path
) -> None:
    """The three files of a new courier must be exactly what the templates write."""
    migrations = [path for path in scaffolded if path.startswith(f"{MIGRATIONS}/")]
    if set(scaffolded) != {TOPOLOGY, COMPOSE, *migrations} or len(migrations) != 1:
        raise Refused("a new courier changes its queues, its worker service and one migration, all three")
    migration = migrations[0]
    number = re.fullmatch(rf"{MIGRATIONS}/(\d{{4}})_provider_{key}\.sql", migration)
    if scaffolded[migration].status != "A" or number is None:
        raise Refused(f"{migration}: not a new migration named NNNN_provider_{key}.sql")
    earlier = [
        int(path.rsplit("/", 1)[-1][:4])
        for path in _git(repo, "ls-tree", "--name-only", parent, f"{MIGRATIONS}/").split()
        if re.match(r".*/\d{4}_", path)
    ]
    if earlier and int(number.group(1)) <= max(earlier):
        raise Refused(f"{migration}: its number is not above every earlier migration")

    templates = _templates(repo, parent, workdir)
    before = {path: _show(repo, parent, path) or "" for path in (TOPOLOGY, COMPOSE)}
    after = {path: _show(repo, commit, path) or "" for path in (TOPOLOGY, COMPOSE, migration)}

    _, domain = _domain_of(repo, commit, key)
    if domain is not None and not psl.acceptable_domain(domain):
        raise Refused(
            f"{TOPOLOGY}: '{domain}' is a public suffix or shared hosting, not a courier's own domain"
        )
    if after[TOPOLOGY] != _topology_of(templates, before[TOPOLOGY], key, domain):
        raise Refused(f"{TOPOLOGY}: not what the template writes for '{key}'")

    named = re.search(_SERVICE_NAME + rf"  adapter-{key}:\n", after[COMPOSE])
    row = _ROW.search(after[migration])
    if named is None or row is None or row.group("code") != key:
        raise Refused(f"the worker service or the migration of '{key}' is not in the template's form")
    name, method = named.group("name"), row.group("method")
    # Phase 6: the mode and kinds the trial proved, as the templates write them; templates from
    # before cannot write them, and then nothing may.
    moded = _MODE.search(after[migration])
    knows_mode = _knows_credential_mode(templates)
    if moded is not None and not knows_mode:
        raise Refused(f"{migration}: the templates before it cannot write credential_mode")
    if knows_mode and moded is None:
        raise Refused(f"{migration}: no credential_mode in the template's form")
    mode = moded.group("mode") if moded is not None else None
    kinds = tuple(re.findall(r"'([a-z_]+)'", moded.group("kinds"))) if moded is not None else ()
    # Checked by this checkout's rules, not only by the templates being compared: the parent's
    # scaffold wrote a name with U+2028 that YAML takes as a line break (5a).
    if not valid_name(name):
        raise Refused(f"{COMPOSE}: the name of '{key}' has characters a courier's name may not have")
    # Compose and migration must both come from the same one of the three (bug fixes 9, M11):
    # a login only some organizations have shares its worker service with a required one.
    # An adapter that uses a browser has its worker on the browser image (Review_1 part 3d):
    # the service moves it there after the scaffold, and so does this comparison.
    in_browser = _in_browser(repo, commit, key)
    # What the migration records must be what the adapter does (Phase 6): a browser adapter
    # recorded as scrape went to a worker without a browser.
    if (method == "browser") != in_browser:
        raise Refused(
            f"{migration}: records the method '{method}', but the adapter "
            + ("uses a browser (record it as browser)" if in_browser else "uses no browser")
        )
    compose_matched = False
    # Phase 7: the number examples the migration records must be those the adapter declares,
    # read by this checkout's rules (an edited migration is refused like any other change).
    examples = adapter_number_examples(_show(repo, commit, f"{ADAPTERS}/{key}/adapter.py") or "")
    knows_examples = _knows_field(templates, "number_examples")
    for login in _LOGINS:
        try:
            spec = _spec(templates, key, name, method, login, mode, kinds)
            if knows_examples:
                spec = dataclasses.replace(spec, number_examples=examples)  # type: ignore[type-var]
        except Exception as error:
            raise Refused(f"the templates refuse the courier '{key}': {type(error).__name__}") from None
        written = templates._compose(before[COMPOSE], spec)
        if in_browser:
            written = _on_browser_image(templates, written, key)
        if written != after[COMPOSE]:
            continue
        _check_worker_image(after[COMPOSE], key, in_browser)
        compose_matched = True
        written = _UUID.sub("<id>", templates._migration(spec))
        if _UUID.sub("<id>", after[migration]) == written:
            return
    if compose_matched:
        raise Refused(f"{migration}: not what the template writes for '{key}'")
    raise Refused(f"{COMPOSE}: not what the template writes for '{key}'")


def _check_task_scaffold(
    repo: Path, parent: str, commit: str, key: str, scaffolded: dict[str, Change], workdir: Path
) -> None:
    """The four files of a new task (DAF Phase 14) must be exactly what the templates write from
    the spec its two files say. A task has no migration: nothing here may bring SQL."""
    files = taskspec.paths(key)
    if set(scaffolded) != {TOPOLOGY, COMPOSE, *files}:
        raise Refused("a new task adds its two files, its queues and its worker service, and nothing else")
    for path in files:
        if scaffolded[path].status != "A":
            raise Refused(f"{path}: the task exists already; the AI may not change what it promises")
    after = {path: _show(repo, commit, path) or "" for path in scaffolded}
    _, domain = _domain_of(repo, commit, key)
    try:
        # The hosts are in neither file; the adapter's are checked by ``_check_hosts``.
        spec = taskspec.from_files(after[files[0]], after[files[1]], ("www.example.com",))
    except taskspec.BadSpec as error:
        raise Refused(f"{files[0]}: {error}") from None
    if spec.id != key:
        raise Refused(f"{files[0]}: it is the task '{spec.id}', not '{key}'")
    templates = _templates(repo, parent, workdir)
    try:
        written = importlib.import_module(f"{templates.__package__}.taskspec")
    except ImportError:
        raise Refused("the templates before it cannot write a task") from None
    in_browser = _in_browser(repo, commit, key)
    try:
        theirs = written.parse(spec.as_json())
        wanted = {files[0]: written.task_json(theirs)}
        services = {m: written.service_json(theirs, m) for m in taskspec.METHODS}
    except Exception as error:
        raise Refused(f"the templates refuse the task '{key}': {type(error).__name__}") from None
    method = next((m for m, text in services.items() if text == after[files[1]]), None)
    if method is None:
        raise Refused(f"{files[1]}: not what the template writes for '{key}'")
    if (method == "browser") != in_browser:
        raise Refused(
            f"{files[1]}: records the method '{method}', but the adapter "
            + ("uses a browser" if in_browser else "uses no browser")
        )
    before = {path: _show(repo, parent, path) or "" for path in (TOPOLOGY, COMPOSE)}
    wanted[TOPOLOGY] = _topology_of(templates, before[TOPOLOGY], key, domain)
    compose = str(templates._compose(before[COMPOSE], _spec(templates, key, spec.title, "", {})))
    wanted[COMPOSE] = _on_browser_image(templates, compose, key) if in_browser else compose
    for path, text in wanted.items():
        if after[path] != text:
            raise Refused(f"{path}: not what the template writes for '{key}'")
    _check_worker_image(after[COMPOSE], key, in_browser)


def _check_browser_move(repo: Path, parent: str, commit: str, key: str, workdir: Path) -> None:
    """A repair's change to the Compose file: only its worker moved to the browser image, as
    the templates before it move it, and only when the adapter now uses a browser."""
    if not _in_browser(repo, commit, key):
        raise Refused(f"{COMPOSE}: not a file the AI may change for '{key}'")
    templates = _templates(repo, parent, workdir)
    after = _show(repo, commit, COMPOSE) or ""
    if _on_browser_image(templates, _show(repo, parent, COMPOSE) or "", key) != after:
        raise Refused(f"{COMPOSE}: more than moving the worker of '{key}' to the browser image")
    _check_worker_image(after, key, True)


def _domain_of(repo: Path, commit: str, key: str) -> tuple[bool, str | None]:
    """(whether the topology at ``commit`` has the courier's job queue, the ``domain:`` it names).
    A topology that cannot be read, or a domain that is not text, is refused."""
    text = _show(repo, commit, TOPOLOGY)
    if text is None:
        return False, None
    try:
        queues = yaml.safe_load(text).get("queues") or []
    except (yaml.YAMLError, AttributeError):
        raise Refused(f"{TOPOLOGY}: cannot be read") from None
    for queue in queues:
        if isinstance(queue, dict) and queue.get("name") == f"adapter.{key}.jobs":
            domain = queue.get("domain")
            if domain is not None and not isinstance(domain, str):
                raise Refused(f"{TOPOLOGY}: the domain of '{key}' is not a domain name")
            return True, domain
    return False, None


def _check_hosts(repo: Path, parent: str, commit: str, key: str) -> None:
    """Every host the adapter's files name is under the courier's domain (Phase 4), as its
    topology entry names it; a domain that changed, or is a public suffix or shared hosting, is
    refused. The guard checked this when the AI wrote the code; this checks what is merged,
    whatever happened in between. Without a ``domain:`` line, nothing changes (the exact hosts
    of an older courier are checked by the guard and the fence only)."""
    had, before = _domain_of(repo, parent, key)
    _, domain = _domain_of(repo, commit, key)
    if had and before != domain:
        raise Refused(f"{TOPOLOGY}: the domain of '{key}' may not change ({before} -> {domain})")
    if domain is None:
        return
    if not psl.acceptable_domain(domain):
        raise Refused(
            f"{TOPOLOGY}: '{domain}' is a public suffix or shared hosting, not a courier's own domain"
        )
    listed = _git(repo, "ls-tree", "-r", "--name-only", commit, f"{ADAPTERS}/{key}/").split()
    for path in listed:
        if not path.endswith(".py"):
            continue
        text = _show(repo, commit, path) or ""
        # A host inside (a test courier on this machine) only with the port it is named with.
        local = {host for host, port in local_origins_in(text) if port is not None}
        for host in sorted(hosts_in(text)):
            if psl.under(host, domain) or (_local_host(host) and host in local):
                continue
            raise Refused(f"{path}: the host '{host}' is outside the courier's domain {domain}")


def check_commit(repo: Path, commit: str, workdir: Path) -> None:
    """Raises ``Refused`` when an AI commit changes anything it may not."""
    parents = _git(repo, "rev-list", "--parents", "-n", "1", commit).split()[1:]
    if len(parents) != 1:
        raise Refused("the AI repair service never makes merge commits")
    parent = parents[0]
    found = changes(repo, parent, commit)
    if not found:
        return
    if [(c.path, c.status, c.mode) for c in found] in (
        [(SELF_CHECK, "A", _PLAIN)], [(SELF_CHECK, "M", _PLAIN)],
    ):  # fmt: skip
        return
    keys = {key for change in found if (key := _key_of(change.path)) is not None}
    if len(keys) != 1:
        raise Refused(f"it must change exactly one adapter's files, not {sorted(keys) or 'none'}")
    key = keys.pop()
    if not valid_key(key):
        raise Refused(f"'{key}' is not a valid adapter key")
    if _show(repo, parent, f"{ADAPTERS}/{key}.py") is not None:
        # A package adapters/<key>/ would hide this shared module from every adapter (5a).
        raise Refused(f"'{key}' is the name of the shared module {ADAPTERS}/{key}.py")
    if key in PROTECTED:
        raise Refused(f"the '{key}' adapter is maintained by people; the AI may not change it")
    new = _show(repo, parent, f"{ADAPTERS}/{key}/__init__.py") is None
    scaffolded: dict[str, Change] = {}
    moved = False
    for change in found:
        if change.status not in "AMD":
            raise Refused(f"{change.path}: unexpected kind of change {change.status}")
        if change.status != "D" and change.mode != _PLAIN:
            raise Refused(f"{change.path}: only plain files (mode {_PLAIN}), not mode {change.mode}")
        if kind_of(change.path, key) is not None:
            # The file as Python will read it (bug fixes 6a): an encoding line such as utf-7
            # hides code from the guard and from a person reading the pull request.
            data = _show_bytes(repo, commit, change.path) if change.status != "D" else None
            if data is not None and (problem := encoding_problem(data)) is not None:
                raise Refused(f"{change.path}: {problem}")
            continue
        prefix = f"{TESTS}/fixtures/{key}/"
        if change.path.startswith(prefix) and _FIXTURE.match(change.path[len(prefix) :]):
            continue
        if (
            new
            and change.status != "D"
            and (
                change.path in (TOPOLOGY, COMPOSE, *taskspec.paths(key))
                or change.path.startswith(f"{MIGRATIONS}/")
            )
        ):
            scaffolded[change.path] = change
            continue
        if not new and change.path == COMPOSE and change.status == "M":
            # A repair whose adapter now uses a browser moves its worker to the browser image
            # (service._browser_worker): checked below, nothing else in the file may change.
            moved = True
            continue
        raise Refused(f"{change.path}: not a file the AI may change for '{key}'")
    if moved:
        _check_browser_move(repo, parent, commit, key, workdir)
    if scaffolded or new:
        if not new:
            raise Refused("only a new courier comes with queues, a worker service and a migration")
        if any(path in scaffolded for path in taskspec.paths(key)):
            _check_task_scaffold(repo, parent, commit, key, scaffolded, workdir)
        else:
            _check_scaffold(repo, parent, commit, key, scaffolded, workdir)
    # New courier or repair: the hosts its code names stay within its domain.
    _check_hosts(repo, parent, commit, key)


def duplicate_migrations(repo: Path, commit: str) -> list[str]:
    """Migrations at ``commit`` that share their number with another (bug fixes 4b). Two pull
    requests for new couriers, each numbered above the branch they started from, can both be
    merged; each passes on its own, and the Engine then has two migrations of one version."""
    by_number: dict[str, list[str]] = {}
    for path in _git(repo, "ls-tree", "--name-only", commit, f"{MIGRATIONS}/").splitlines():
        name = path.rsplit("/", 1)[-1]
        if re.match(r"^\d{4}_.*\.sql$", name):
            by_number.setdefault(name[:4], []).append(name)
    return [
        f"migrations {', '.join(sorted(names))} share the number {number}: renumber the newer one"
        for number, names in sorted(by_number.items())
        if len(names) > 1
    ]


def _subject(repo: Path, commit: str) -> str:
    return f"{commit[:12]} ({_git(repo, 'show', '-s', '--format=%s', commit).strip()[:80]})"


def gate(repo: Path, start: str, end: str, also_ai: frozenset[str] | set[str] = frozenset()) -> list[str]:
    """The reasons the commits after ``start`` up to ``end`` may not be deployed (none: fine).
    ``also_ai``: commits known to be the AI's work from the pull request they came in by, even
    if a squash merge left neither the AI's address nor its trailer on them (bug fixes 4a)."""
    refusals = []
    with tempfile.TemporaryDirectory(prefix="deploy-gate-") as work:
        commits = _git(repo, "rev-list", "--reverse", f"{start}..{end}").split()
        for index, commit in enumerate(commits):
            if commit not in also_ai and not is_ai(repo, commit):
                continue
            try:
                check_commit(repo, commit, Path(work))
            except Refused as reason:
                refusals.append(f"{_subject(repo, commit)}: {reason}")
            except Exception as error:  # e.g. the templates refuse: a key that has queues already
                refusals.append(f"{_subject(repo, commit)}: could not be checked ({error})")
            if refusals:
                # A later commit's templates come from the commit before it: after a refused
                # one they are no longer trusted, and loading them would run its code here
                # (bug fixes 4a).
                if index < len(commits) - 1:
                    refusals.append(
                        "the commits after it were not checked: their templates would come from it"
                    )
                break
    return refusals


def not_merged(repo: Path, start: str, end: str, github: GitHub, base: str, ai_login: str = "") -> list[str]:
    """S4: the commits after ``start`` up to ``end`` that did not reach ``base`` through a pull
    request merged by someone other than the AI service's account. Raises ``GitHubError``
    when GitHub cannot be asked."""
    return reviewed(repo, start, end, github, base, ai_login)[0]


#: The AI repair service's branches (``Settings.ai_repair_branch_prefix``).
AI_BRANCH_PREFIX = "ai-repair/"


def reviewed(
    repo: Path, start: str, end: str, github: GitHub, base: str, ai_login: str = "",
    ai_branch_prefix: str = AI_BRANCH_PREFIX,
) -> tuple[list[str], set[str]]:  # fmt: skip
    """``not_merged``, and the commits that came in by a pull request from one of the AI's
    branches: the AI's work whoever's name a squash merge put on them (bug fixes 4a). A merge
    commit is left out: it carries the AI's commits, which are checked one by one."""
    refusals = []
    ai_commits: set[str] = set()
    for commit in _git(repo, "rev-list", "--reverse", f"{start}..{end}").split():
        merged = github.merged_pull_request(commit, base)
        if (
            merged is not None
            and ai_branch_prefix
            and merged.head.startswith(ai_branch_prefix)
            and len(_git(repo, "rev-list", "--parents", "-n", "1", commit).split()) == 2
        ):
            ai_commits.add(commit)
        if merged is None:
            refusals.append(f"{_subject(repo, commit)}: not part of a pull request merged into {base}")
        elif ai_login.strip() and merged.merged_by.lower() == ai_login.strip().lower():
            refusals.append(
                f"{_subject(repo, commit)}: pull request #{merged.number} was merged by the AI "
                f"service's own account ({merged.merged_by}), not by a person"
            )
    return refusals, ai_commits


def _github_for(repo: Path) -> tuple[GitHub, str, str] | None:
    """The GitHub repository this checkout follows, the branch and the AI's account, from the
    environment or ``.env``; ``None`` when the check is switched off."""
    settings = {**_dotenv(repo), **{k: v for k, v in os.environ.items() if k.startswith("AUTO_UPDATE_")}}
    if settings.get("AUTO_UPDATE_REQUIRE_PULL_REQUEST", "true").strip().lower() in ("false", "0", "no"):
        return None
    slug = settings.get("AUTO_UPDATE_GITHUB_REPO") or _git(repo, "remote", "get-url", "origin").strip()
    github = GitHub(
        repo_of(slug),
        settings.get("AUTO_UPDATE_GITHUB_TOKEN", ""),
        api_url=settings.get("AUTO_UPDATE_GITHUB_API_URL", "https://api.github.com"),
    )
    # Trimmed once, here: the value that is checked is the value that is compared (a login
    # with a stray space from the environment would pass the check and match no merge).
    return (
        github,
        settings.get("AUTO_UPDATE_BRANCH", "main"),
        settings.get("AUTO_UPDATE_AI_LOGIN", "").strip(),
    )


def ai_branch_prefix(repo: Path) -> str:
    """The AI service's branch prefix, as the service itself reads it (``.env`` or the
    environment), so the two cannot disagree."""
    settings = {**_dotenv(repo), **os.environ}
    return (settings.get("AI_REPAIR_BRANCH_PREFIX") or "").strip() or AI_BRANCH_PREFIX


# --------------------------------------------------------------------------------- the check


#: What a new courier's commit changes besides its adapter, and still leaves the other adapters'
#: checks as they were: the test files that read it run too.
_TOPOLOGY = "contracts/topology.yaml"
#: What runs the checks: when it changed, every adapter is checked again.
#: The Compose file is not read by the checks; every new courier adds its worker to it.
_CHECKERS = (
    "agent/ai_repair",
    "agent/pyproject.toml",
    "agent/uv.lock",
    "infrastructure",
    ":(exclude)infrastructure/docker-compose.yml",
    "Makefile",
)


def only_adapter(repo: Path, since: str | None) -> tuple[str, bool] | None:
    """The one adapter that changed since commit ``since`` (the commit deployed last), and
    whether the topology changed too; ``None`` when anything else in the adapters' or the
    contracts' folders changed, or ``since`` is not known: then everything is checked.

    The owner's choice (2026-12-06): a merged pull request of one adapter waited ~4 minutes for
    every adapter's checks. The other adapters, the SDK and the lock file are unchanged since a
    deploy whose checks passed, so their results are too."""
    if not since or not re.fullmatch(r"[0-9a-f]{7,64}", since):
        return None
    if subprocess.run(
        ["git", "merge-base", "--is-ancestor", since, "HEAD"], cwd=repo, capture_output=True
    ).returncode:
        return None
    try:
        # The checks themselves changed (their rules, the sandbox, the update): everything is
        # judged by them again (second review).
        if _git(repo, "diff", "--name-only", "--no-renames", since, "HEAD", "--", *_CHECKERS).strip():
            return None
        changed = _git(
            repo,
            "diff",
            "--name-only",
            "--no-renames",
            "-z",
            since,
            "HEAD",
            "--",
            "workers",
            "contracts",
        )
    except subprocess.CalledProcessError:
        return None
    keys, topology = set(), False
    for path in filter(None, changed.split("\0")):
        if path == _TOPOLOGY:
            topology = True
            continue
        key = _key_of(path)
        if key is None or not re.fullmatch(r"[a-z][a-z0-9_]{0,49}", key):
            return None
        keys.add(key)
    return (keys.pop(), topology) if len(keys) == 1 else None


def _files_of(adapters: Path, key: str, topology: bool) -> list[str]:
    """The test files of adapter ``key`` (and those reading the topology when it changed)."""
    chosen = []
    for path in sorted((adapters / "tests").rglob("test_*.py")):
        relative = path.relative_to(adapters).as_posix()
        text = path.read_text(errors="replace")
        if (
            _key_of(f"{TESTS}/{relative.removeprefix('tests/')}") == key
            or f"adapters.{key}" in text
            or f"adapters/{key}" in text
            or (topology and "topology" in text)
        ):
            chosen.append(relative)
    return chosen


def ai_scope(adapters: Path, strict: frozenset[str]) -> list[str]:
    """The AI-written adapters' packages and their test files that exist, relative to
    workers/: every adapter package not in ``strict`` (workers/lint_scope.py
    says the same for make test-adapters)."""
    found: list[str] = []
    folder = adapters / "adapters"
    for package in sorted(folder.iterdir()) if folder.is_dir() else []:
        key = package.name
        if not package.is_dir() or package.is_symlink() or not valid_key(key) or key in strict:
            continue
        found.append(f"adapters/{key}")
        for kind in ("adapter", "repairs"):
            test = f"tests/test_{key}_{kind}.py"
            if (adapters / test).is_file():
                found.append(test)
    return found


def _within(target: str, paths: list[str]) -> bool:
    return any(target == path or target.startswith(path + "/") for path in paths)


def check(
    repo: Path,
    venv: Path | None = None,
    timeout_s: float = 900.0,
    total_s: float = 3600.0,
    *,
    since: str | None = None,
) -> str | None:
    """The adapters' checks in the sandbox. What failed, or ``None``. Only one adapter's when
    nothing else changed since commit ``since`` (``only_adapter``).

    ``venv`` holds ruff, mypy and pytest (default: ``workers/.venv``). It is mounted
    read-only; the AI cannot change it, since it is built from the lock file it may not touch.
    """
    narrow = only_adapter(repo, since)
    venv = (venv or repo / "workers" / ".venv").resolve()
    if not (venv / "bin" / "python").exists():
        return f"{venv} is missing (run: cd workers && uv sync)"
    sandbox = Bubblewrap(readonly=python_roots(venv))
    with (
        tempfile.TemporaryDirectory(prefix="deploy-check-") as work,
        tempfile.TemporaryDirectory(prefix="deploy-report-") as reports,
    ):
        export = Path(work)
        # The tracked files only: nothing untracked (.env, worker tokens, logs) and no .git.
        archive = subprocess.run(
            ["git", "archive", "--format=tar", "HEAD", "workers", "contracts"],
            cwd=repo, capture_output=True, check=True,
        )  # fmt: skip
        (export / "tree.tar").write_bytes(archive.stdout)
        with tarfile.open(export / "tree.tar") as bundle:
            bundle.extractall(export, filter="data")
        (export / "tree.tar").unlink()
        python = str(venv / "bin" / "python")
        adapters = export / "workers"
        # Each test file is two processes now: the whole run has a budget too, so slow tests
        # cannot hold an update for hours (eighth review of 5a).
        deadline = time.monotonic() + total_s

        def limit() -> float:
            return min(timeout_s, deadline - time.monotonic())

        targets, files = ["."], None
        if narrow is not None:
            key, topology = narrow
            files = [f for f in _files_of(adapters, key, topology) if f not in HOST_TESTS]
            if (adapters / "adapters" / key).is_dir():
                # An AI-written adapter may have no tests at all (2026-12-09): its own checks.
                targets = [f"adapters/{key}", *files]
                print(f"only the {key} adapter changed since {since[:12] if since else ''}: its checks only")
            else:
                files = None
        # ruff and mypy hold the SDK and the adapters people wrote; for an AI-written adapter
        # they only warn (2026-12-09). The list is the commit's own pyproject.toml, which no AI
        # commit may change (check_commit).
        warned = ai_scope(adapters, strict_adapters(export))
        strict = [t for t in targets if t == "." or not _within(t, warned)]
        relaxed = [t for t in (warned if targets == ["."] else targets) if _within(t, warned)]
        exclude = ",".join(warned)
        excluded = "|".join(f"^{re.escape(path)}(/|$)" for path in warned)
        steps: list[tuple[str, list[str]]] = []
        if strict:
            steps = [
                ("ruff format", ["-m", "ruff", "format", "--check", "--no-cache",
                                 *(["--extend-exclude", exclude] if exclude else []), *strict]),
                ("ruff check", ["-m", "ruff", "check", "--no-cache", "--output-format", "concise",
                                *(["--extend-exclude", exclude] if exclude else []), *strict]),
                ("mypy", ["-m", "mypy", "--cache-dir", "/tmp/mypy",
                          *(["--exclude", excluded] if excluded else []),
                          *(strict if files is not None else [])]),
            ]  # fmt: skip
        for name, arguments in steps:
            if (left := limit()) <= 0:
                return f"the checks took longer than {total_s:.0f} s"
            done = sandbox.run([python, *arguments], repo=export, cwd=adapters, timeout_s=left)
            if not done.ok:
                return f"{name} failed:\n{done.output[-8000:]}"
        for name, arguments in (
            ("ruff check", ["-m", "ruff", "check", "--no-cache", "--output-format", "concise", *relaxed]),
            ("mypy", ["-m", "mypy", "--cache-dir", "/tmp/mypy", *relaxed]),
        ):
            if not relaxed or (left := limit()) <= 0:
                break
            done = sandbox.run([python, *arguments], repo=export, cwd=adapters, timeout_s=left)
            if not done.ok:
                print(f"warning (an AI-written adapter, not a failure): {name}:\n{done.output[-3000:]}")
        # Each test file in a pytest of its own (fifth and sixth reviews of 5a): tests share
        # their process with pytest, which writes their results, and a test file that reached
        # pytest's objects marked the failures of other files passed. Now a file can at most
        # misreport its own tests; every other file is judged by a pytest it never ran in. The
        # files are found here, not by a pytest a test file could have changed.
        if files is None:
            files = sorted(
                path.relative_to(adapters).as_posix() for path in (adapters / "tests").rglob("test_*.py")
            )
        for number, path in enumerate(file for file in files if file not in HOST_TESTS):
            if limit() <= 0:
                return f"the checks took longer than {total_s:.0f} s"
            if failed := _check_file(sandbox, python, export, adapters, Path(reports), number, path, limit):
                return failed
    return None


def _check_file(
    sandbox: Bubblewrap,
    python: str,
    export: Path,
    adapters: Path,
    reports: Path,
    number: int,
    path: str,
    limit: Callable[[], float],
) -> str | None:
    """Collect, then run, one test file, each in its own sandboxed pytest; every test it
    collected must pass exactly once in the run's JUnit report."""
    common = ["-m", "pytest", "-p", "no:cacheprovider", "--no-header"]
    listed = sandbox.run(
        [python, *common, "--collect-only", path], repo=export, cwd=adapters, timeout_s=max(limit(), 1.0)
    )
    if not listed.ok:
        return f"pytest --collect-only {path} failed:\n{listed.output[-8000:]}"
    collected = _collected(listed.output)
    junit = reports / f"{number}.xml"
    done = sandbox.run(
        [python, *common, "-rs", f"--junitxml={junit}", path], repo=export, cwd=adapters,
        timeout_s=max(limit(), 1.0),
        report=reports,
    )  # fmt: skip
    if not done.ok:
        return f"pytest {path} failed:\n{done.output[-8000:]}"
    # xfailed and xpassed too: a test marked to fail may fail without counting (5a).
    if re.search(r"\d+ (skipped|xfailed|xpassed)", done.output):
        # Every test must run; a skipped one would check the deployment by less.
        return f"pytest skipped tests in {path}:\n{done.output[-8000:]}"
    if not _ran(done.output, collected):
        # pytest.exit(returncode=0), or a test emptying the session's list of tests, ended the
        # run early with success (5a).
        return f"pytest did not run every test it collected in {path} ({collected}):\n{done.output[-8000:]}"
    if missing := _not_passed(listed.output, junit):
        # The text can be forged (a line printed after pytest's summary) and the count kept
        # while tests are swapped for repeats of one: pytest's own report names each.
        return f"pytest's report does not show every collected test in {path} passed: {missing}"
    return None


def _dotenv(repo: Path) -> dict[str, str]:
    path = repo / ".env"
    if not path.exists():
        return {}
    values = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        key, sep, value = line.partition("=")
        if sep and not key.lstrip().startswith("#"):
            values[key.strip()] = value.strip()
    return values


def host_tests(repo: Path, timeout_s: float = 600.0) -> str | None:
    """The SDK's host tests (broker, Redis, the contained browser). What failed, or ``None``.

    Every one of them must run: a test that is skipped (no RabbitMQ, no Redis, no topology, no
    browser)
    counts as a failure, so a deployment is never checked by less than the whole suite.
    """
    venv = repo / "workers" / ".venv"
    environment = dict(os.environ)
    if "TEST_REDIS_URL" not in environment:
        settings = _dotenv(repo)
        password = settings.get("REDIS_PASSWORD")
        if not password:  # no known default (bug fixes 6d)
            return "REDIS_PASSWORD is not set in .env: the session store tests cannot run"
        port = settings.get("REDIS_HOST_PORT") or "56379"
        environment["TEST_REDIS_URL"] = f"redis://:{password}@127.0.0.1:{port}/0"
    listed = subprocess.run(
        [str(venv / "bin" / "python"), "-m", "pytest", "--collect-only", "-p", "no:cacheprovider",
         "--no-header", *HOST_TESTS],
        cwd=repo / "workers", env=environment, capture_output=True, text=True,
        timeout=timeout_s, check=False,
    )  # fmt: skip
    if listed.returncode != 0:
        return f"the host tests could not be collected:\n{(listed.stdout + listed.stderr)[-8000:]}"
    collected = _collected(listed.stdout)
    done = subprocess.run(
        [str(venv / "bin" / "python"), "-m", "pytest", "-p", "no:cacheprovider", "--no-header",
         "-rs", *HOST_TESTS],
        cwd=repo / "workers", env=environment, capture_output=True, text=True,
        timeout=timeout_s, check=False,
    )  # fmt: skip
    output = (done.stdout + done.stderr)[-8000:]
    if done.returncode != 0:
        return f"the host tests failed:\n{output}"
    if re.search(r"\d+ (skipped|xfailed|xpassed)", output):
        return (
            "some host tests were skipped (is RabbitMQ / Redis running? make up-deps; "
            f"is the browser installed? make setup-browser):\n{output}"
        )
    if not _ran(output, collected):
        return f"the host tests did not all run ({collected} collected):\n{output}"
    return None


_REPORT_BYTES = 50 * 1024**2


def _not_passed(listed: str, junit: Path) -> str:
    """What is wrong in pytest's JUnit report against the tests ``--collect-only`` listed: a test
    missing, run twice or not passed. Empty if each listed test passed exactly once."""
    expected = {_junit_name(line.strip()) for line in listed.splitlines() if ".py::" in line}
    try:
        # Not through a link, and only a plain file of a sane size: the folder was writable
        # from inside the sandbox.
        descriptor = os.open(junit, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(descriptor, "rb") as report:
            if not stat.S_ISREG(os.fstat(report.fileno()).st_mode):
                return "no readable report"
            data = report.read(_REPORT_BYTES + 1)
        if len(data) > _REPORT_BYTES:
            return "the report is too large"
        cases = ElementTree.fromstring(data).iter("testcase")
    except (OSError, ElementTree.ParseError):
        return "no readable report"
    seen: set[tuple[str, str]] = set()
    for case in cases:
        key = (case.get("classname", ""), case.get("name", ""))
        if key in seen:
            return f"{key[0]}::{key[1]} ran twice"
        seen.add(key)
        if any(child.tag in ("failure", "error", "skipped") for child in case):
            return f"{key[0]}::{key[1]} did not pass"
    if not expected or seen != expected:
        lost = sorted(expected - seen)[:5]
        extra = sorted(seen - expected)[:5]
        return f"not run: {lost}; not collected: {extra}"
    return ""


def _junit_name(nodeid: str) -> tuple[str, str]:
    """(classname, name) as pytest's JUnit XML writes a test of this node id."""
    # As pytest's junitxml.mangle_test_address: parameters (after "[") may hold "::".
    path, bracket, parameters = nodeid.partition("[")
    names = path.split("::")
    names[0] = re.sub(r"\.py$", "", names[0].replace("/", "."))
    return ".".join(names[:-1]), names[-1] + bracket + parameters


def _collected(output: str) -> int:
    """How many tests ``pytest --collect-only`` found (0 if it does not say)."""
    found = re.findall(r"^(\d+) tests? collected\b", output, re.MULTILINE)
    return int(found[-1]) if found else 0


def _ran(output: str, collected: int) -> bool:
    """pytest's last summary line says every collected test passed, and pytest itself did not
    report the run interrupted. Text a test writes is captured; the count is what a test cannot
    change: a run cut short (pytest.exit, emptying the session's items) passes fewer."""
    summaries = re.findall(r"^=*\s*(\d+) passed\b[^\n]*$", output, re.MULTILINE)
    interrupted = re.search(r"^!{3,} .*!{3,}$", output, re.MULTILINE)
    return collected > 0 and bool(summaries) and int(summaries[-1]) == collected and not interrupted


SAME_AS_OWNER = "same-as-owner"
_LOGIN = re.compile(r"^[A-Za-z0-9](?:[A-Za-z0-9-]{0,37}[A-Za-z0-9])?(?:\[bot\])?$")


def ai_login_problem(ai_login: str) -> str | None:
    """Why ``AUTO_UPDATE_AI_LOGIN`` cannot be used, or ``None``."""
    if not ai_login.strip():
        return (
            "AUTO_UPDATE_AI_LOGIN is not set. Set it to the GitHub login of the AI repair service's "
            f"token, or to {SAME_AS_OWNER} if that token is your own account (docs/safety.md)"
        )
    if ai_login.strip().lower() != SAME_AS_OWNER and not _LOGIN.match(ai_login.strip()):
        return f"AUTO_UPDATE_AI_LOGIN is not a GitHub login (or {SAME_AS_OWNER})"
    return None


def main(arguments: list[str]) -> int:
    try:
        return _main(arguments)
    except Exception as error:  # anything unforeseen is "could not be checked"
        # Not "refused" (1): auto-update.sh tries a check that could not run again later,
        # while a refusal waits for a person (bug fixes 4a).
        print(f"the commits could not be checked: {type(error).__name__}: {str(error)[:300]}")
        return 2


def _main(arguments: list[str]) -> int:
    if len(arguments) == 4 and arguments[0] == "gate":
        repo = Path(arguments[1]).resolve()
        ai_commits: set[str] = set()
        try:
            following = _github_for(repo)
            if following is None:
                print("NOTE pull requests are not checked (AUTO_UPDATE_REQUIRE_PULL_REQUEST=false)")
                refusals: list[str] = []
            else:
                github, base, ai_login = following
                problem = ai_login_problem(ai_login)
                if problem is not None:
                    github.close()
                    print(f"NOT CONFIGURED {problem}")
                    return 4
                if ai_login.strip().lower() == SAME_AS_OWNER:
                    print(
                        "WARNING the AI repair service uses your own GitHub account: a pull request it "
                        "merged itself cannot be told from one you merged. Keep main protected (pull "
                        "requests required, 'Do not allow bypassing the above settings' on) and give "
                        "the service its own account when you can (docs/safety.md)."
                    )
                    ai_login = ""
                try:
                    refusals, ai_commits = reviewed(
                        repo, arguments[2], arguments[3], github, base, ai_login, ai_branch_prefix(repo)
                    )
                finally:
                    github.close()
                if not refusals:
                    print(f"every new commit came through a pull request merged into {base}")
            if refusals:
                # The content check loads the templates of the commit before each AI commit: a
                # commit nobody reviewed could run its code here. Checked once every commit
                # came through a merged pull request (bug fixes 4a).
                print("NOTE the AI's commits were not checked: that loads code of the commits before")
                print("     them, and not every commit came through a merged pull request")
            else:
                refusals = gate(repo, arguments[2], arguments[3], ai_commits)
            refusals += duplicate_migrations(repo, arguments[3])
        except GitHubError as error:
            print(f"GitHub could not be asked about the new commits: {error}")
            return 3
        except (subprocess.CalledProcessError, OSError) as error:
            print(f"the commits could not be checked: {error}")
            return 2
        for reason in refusals:
            print(f"REFUSED {reason}")
        if not refusals:
            print("every commit of the AI repair service changes only what it may")
        return 1 if refusals else 0
    if len(arguments) == 2 and arguments[0] == "check":
        try:
            # The commit deployed last, from the automatic update (unset: everything is checked).
            failed = check(Path(arguments[1]).resolve(), since=os.environ.get("DEPLOY_CHECK_SINCE"))
        except SandboxUnavailable as error:
            print(f"the checks need the bubblewrap sandbox, which is not available here: {error}")
            return 2
        except (subprocess.CalledProcessError, OSError, tarfile.TarError) as error:
            print(f"the checks could not be run: {error}")
            return 2
        print(failed or "the adapters' checks passed in the sandbox")
        return 1 if failed else 0
    if len(arguments) == 2 and arguments[0] == "host-tests":
        try:
            failed = host_tests(Path(arguments[1]).resolve())
        except (subprocess.SubprocessError, OSError) as error:
            print(f"the host tests could not be run: {error}")
            return 2
        print(failed or "the host tests passed, none skipped")
        return 1 if failed else 0
    print(__doc__)
    return 2


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
