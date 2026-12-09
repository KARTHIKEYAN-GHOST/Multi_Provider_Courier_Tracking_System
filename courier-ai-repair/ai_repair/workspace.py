"""A fresh clone of the repository for one task: read, write, commit, push to a branch of its own.

Git is run with a minimal environment and with hooks switched off, so nothing in the clone
can make Git execute something. The GitHub token is handed to Git through its environment
for the two commands that talk to GitHub; it is never part of an address, a file in the
clone or a command line, and it does not reach the sandbox.
"""

from __future__ import annotations

import base64
import re
import shutil
import subprocess
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path

from .leaks import Leaks

_NETWORK_TRIES = 4
#: What the base branch holds of the adapters: public already (``_add_public``).
_PUBLIC_FOLDERS = ("courier-adapters/adapters", "courier-adapters/tests")
_MAX_PUBLIC_FILE = 1_000_000
_NETWORK_TROUBLE = re.compile(
    r"Could not resolve host|Failed to connect|Connection timed out|Connection reset|Temporary failure"
    r"|early EOF|unexpected disconnect|remote end hung up|RPC failed"
)


class GitError(Exception):
    """A Git command failed. The text never contains the token."""


class LeakRefused(GitError):
    """The work holds real data (see ``leaks``): nothing was committed. The text names the
    place and the kind of data, never the value."""


#: Where the commit's id goes in a pull request's body: the body is checked before the commit
#: exists, and the id (hexadecimal, made by Git) is filled in after.
COMMIT_SLOT = "\x00commit\x00"


@dataclass(frozen=True)
class Cleared:
    """What the choke point let through: the commit, and the only branch, title and body it
    may be proposed with."""

    sha: str
    branch: str
    title: str
    body: str


class Workspace:
    def __init__(
        self, url: str, branch: str, work_dir: Path, *, token: str = "", name: str = "", email: str = ""
    ) -> None:
        self._url, self._branch, self._token = url, branch, token
        self._name, self._email = name, email
        self.network_wait_s = 15.0
        work_dir.mkdir(parents=True, exist_ok=True)
        self._root = Path(tempfile.mkdtemp(prefix="task-", dir=work_dir))
        self.repo = self._root / "repo"
        self._home = self._root / "home"
        self._home.mkdir()
        #: Pages and answers the agent kept (real data): beside the clone, never inside it, so
        #: no commit can take them, and not in the sandbox, which sees only the clone.
        self.scratch = self._root / "scratch"
        self.scratch.mkdir(mode=0o700)
        #: The task's real data, which nothing committed or proposed may hold.
        self.leaks = Leaks()
        self.cleared: Cleared | None = None

    def _git(self, *arguments: str, remote: bool = False, cwd: Path | None = None) -> str:
        environment = {
            "PATH": "/usr/bin:/bin",
            "HOME": str(self._home),
            "GIT_TERMINAL_PROMPT": "0",
            "GIT_CONFIG_NOSYSTEM": "1",
            "LANG": "C.UTF-8",
        }
        if remote and self._token and self._url.startswith("https://"):
            basic = base64.b64encode(f"x-access-token:{self._token}".encode()).decode()
            environment |= {
                "GIT_CONFIG_COUNT": "1",
                "GIT_CONFIG_KEY_0": "http.extraHeader",
                "GIT_CONFIG_VALUE_0": f"Authorization: Basic {basic}",
            }
        command = ["git", "-c", "core.hooksPath=/dev/null", "-c", "protocol.ext.allow=never", *arguments]
        # Talking to GitHub is tried again when the network, not GitHub, is the problem.
        for attempt in range(_NETWORK_TRIES):
            done = subprocess.run(
                command, cwd=cwd or self.repo, env=environment, capture_output=True, text=True,
                errors="replace", timeout=300, check=False, stdin=subprocess.DEVNULL,
            )  # fmt: skip
            if done.returncode == 0 or not remote or not _NETWORK_TROUBLE.search(done.stderr):
                break
            if attempt + 1 < _NETWORK_TRIES:
                if arguments[0] == "clone":
                    shutil.rmtree(self.repo, ignore_errors=True)
                time.sleep(self.network_wait_s)
        if done.returncode != 0:
            detail = (done.stderr or done.stdout).strip().splitlines()[-3:]
            text = " | ".join(detail)
            if self._token:
                text = text.replace(self._token, "[token]")
            raise GitError(f"git {arguments[0]} failed: {text[:400]}")
        return done.stdout if arguments[0] == "status" else done.stdout.strip()

    def clone(self) -> str:
        """Clones the branch and returns the commit it is at."""
        self._git(
            "clone", "--quiet", "--depth", "20", "--branch", self._branch, "--single-branch",
            self._url, str(self.repo), remote=True, cwd=self._root,
        )  # fmt: skip
        self._git("config", "user.name", self._name or "courier-ai-repair")
        self._git("config", "user.email", self._email or "courier-ai-repair@users.noreply.github.com")
        self._git("config", "commit.gpgsign", "false")
        self._add_public()
        return self._git("rev-parse", "HEAD")

    def _add_public(self) -> None:
        """The base branch's adapters and tests, as cloned: public already (``Leaks.add_public``).
        A repair that moves or reformats their code, or an adapter that names a form field
        the agent saw on the page, holds nothing new."""
        listed = self._git("ls-files", "-z", "--", *_PUBLIC_FOLDERS)
        texts: list[str] = []
        for path in listed.split("\0"):
            file = self.repo / path
            if (
                not path
                or self._through_link(path)
                or not file.is_file()
                or file.stat().st_size > _MAX_PUBLIC_FILE
            ):
                continue
            texts.append(file.read_bytes().decode("utf-8", errors="replace"))
        self.leaks.add_public(texts)

    def _through_link(self, path: str) -> bool:
        """Whether any part of ``path`` under the repository is a symbolic link. Checked on
        the path as written: once resolved, no part of it is a link any more (bug fixes 9,
        L38), and a link inside the repository could lead to another adapter's files."""
        current = self.repo
        for part in Path(path).parts:
            current = current / part
            if current.is_symlink():
                return True
        return False

    def read(self, path: str) -> str | None:
        file = self.repo / path
        if self._through_link(path) or not file.is_file():
            return None
        return file.read_text(encoding="utf-8")

    def write(self, path: str, content: str) -> None:
        file = (self.repo / path).resolve()
        if not file.is_relative_to(self.repo.resolve()) or ".git" in Path(path).parts:
            raise GitError("a path outside the repository was refused")
        if self._through_link(path):
            raise GitError("a symbolic link was refused")
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(content, encoding="utf-8")

    def discard(self, path: str, original: str | None) -> None:
        """Puts a file back to its original content, or removes it if it had none."""
        if original is None:
            (self.repo / path).unlink(missing_ok=True)
        else:
            self.write(path, original)

    def changed(self) -> list[str]:
        """Every path that differs from the last commit, including new files."""
        output = self._git("status", "--porcelain", "-z", "--untracked-files=all", "--no-renames")
        # Each entry is two status letters, a space and the path.
        return sorted(entry[3:] for entry in output.split("\0") if entry[3:])

    def _base_branch(self, branch: str) -> bool:
        return branch == self._branch or not branch or branch.startswith(("-", "refs/"))

    def committed(self, path: str) -> str | None:
        """The file as the last commit has it, or ``None`` when it is new."""
        return self._committed(path)

    def _committed(self, path: str) -> str | None:
        """The file as the last commit has it, or ``None`` when it is new."""
        try:
            return self._git("show", f"HEAD:{path}")
        except GitError:
            return None

    def _where(self, text: str) -> tuple[int, str] | None:
        """The first line of ``text`` holding real data and its kind (0 when it lies across
        lines), or ``None``."""
        kind = self.leaks.find(text)
        if kind is None:
            return None
        for number, line in enumerate(text.splitlines(), 1):
            found = self.leaks.find(line)
            if found is not None:
                return number, found
        return 0, kind

    def leak_in(self, path: str) -> str | None:
        """Why the file at ``path`` may not be committed, or ``None``: it holds real data in
        what it adds to the last commit (what was there before is public already), or it is
        reached through a symbolic link. Read as UTF-8 and as Latin-1, so no encoding hides
        a value. The text never holds the value."""
        if self._through_link(path):
            return f"{path} is reached through a symbolic link"
        place = self.leaks.find(path)
        if place is not None:  # the name itself is not shown: it is what holds the data
            return f"a file name holds {place}"
        file = self.repo / path
        if not file.is_file():
            return None
        data = file.read_bytes()
        before = self._committed(path)
        kept = set(before.splitlines()) if before is not None else set()
        for text in {data.decode("utf-8", errors="replace"), data.decode("latin-1")}:
            lines = text.splitlines()
            # Only what is new: unchanged lines are blanked, so line numbers stay right.
            added = "\n".join("" if line in kept else line for line in lines)
            found = self._where(added)
            if found is not None:
                number, kind = found
                return f"{path} {f'line {number}' if number else 'across lines'} holds {kind}"
        return None

    def _check(self, what: str, text: str) -> None:
        kind = self.leaks.find(text.replace("\x00", ""))
        if kind is not None:
            raise LeakRefused(f"{what} holds {kind}: nothing was committed")

    def commit(self, paths: list[str], message: str, *, branch: str, title: str, body: str) -> str:
        """Commits exactly these paths. Anything else that changed is an error.

        The one choke point before GitHub: every file, the message, the branch's name and
        the pull request's title and body are checked against the task's real data
        (``leaks``) first, and on the first find nothing is staged (``LeakRefused``). Only
        the branch, title and body checked here may be used to propose the commit
        (``cleared``); ``COMMIT_SLOT`` in the body becomes the commit's id."""
        unexpected = sorted(set(self.changed()) - set(paths))
        if unexpected:
            raise GitError(f"files changed that are not part of the work: {', '.join(unexpected[:5])}")
        if self._base_branch(branch):
            raise GitError("the work is pushed only to a branch of its own, never to the base branch")
        self.cleared = None
        for path in paths:
            problem = self.leak_in(path)
            if problem is not None:
                raise LeakRefused(f"{problem}: nothing was committed")
        self._check("the commit message", message)
        self._check("the pull request's title", title)
        self._check("the pull request's text", body)
        self._check("the branch name", branch)
        self._git("add", "--", *paths)
        self._git("commit", "--quiet", "--no-verify", "-m", message)
        sha = self._git("rev-parse", "HEAD")
        self.cleared = Cleared(sha, branch, title, body.replace(COMMIT_SLOT, sha))
        return sha

    def check_cleared(self) -> Cleared:
        """The cleared proposal, checked once more just before it leaves (data learnt since
        the commit counts too). Raises ``LeakRefused`` or ``GitError``."""
        if self.cleared is None:
            raise GitError("nothing was cleared to be proposed")
        self._check("the pull request's title", self.cleared.title)
        self._check("the pull request's text", self.cleared.body.replace(self.cleared.sha, ""))
        self._check("the branch name", self.cleared.branch)
        return self.cleared

    def files_on_base_now(self, folder: str, *, open_prefix: str = "") -> list[str]:
        """The file names in ``folder`` on the base branch as it is now on the remote, which may
        have moved since the clone (another pull request merged while this one was built), and
        on every remote branch starting with ``open_prefix`` (this service's pull requests still
        open: they are deleted once merged or closed). The fetch is shallow: afterwards this
        clone's history may be cut to its last commit, which nothing after the commit uses."""
        refs = [f"+refs/heads/{self._branch}:refs/remotes/origin/{self._branch}"]
        if open_prefix:
            refs.append(f"+refs/heads/{open_prefix}*:refs/remotes/origin/{open_prefix}*")
        self._git("fetch", "--quiet", "--depth", "1", "origin", *refs, remote=True)
        heads = self._git("for-each-ref", "--format=%(refname)", "refs/remotes/origin/").splitlines()
        names: set[str] = set()
        for head in heads:
            listed = self._git("ls-tree", "--name-only", head, f"{folder.rstrip('/')}/")
            names.update(line.rsplit("/", 1)[-1] for line in listed.splitlines() if line)
        return sorted(names)

    def rename(self, old: str, new: str) -> None:
        """Moves a new, uncommitted file of the work."""
        source, target = self.repo / old, self.repo / new
        if self._through_link(old) or self._through_link(new) or target.exists():
            raise GitError(f"{old} cannot be moved to {new}")
        source.rename(target)

    def push(self, branch: str) -> None:
        """Pushes the commit to a new branch of its own (S4: a pull request takes it into the
        base branch after a person merges it). Never the base branch, never forced: a branch
        that exists already is an error. Only the branch the commit was cleared for."""
        if self._base_branch(branch):
            raise GitError("the work is pushed only to a branch of its own, never to the base branch")
        if self.cleared is None or branch != self.cleared.branch:
            raise GitError("only the branch the commit was cleared for is pushed")
        self._git("push", "--quiet", "origin", f"HEAD:refs/heads/{branch}", remote=True)

    def delete_branch(self, branch: str) -> None:
        """Deletes a branch this service pushed (the self-check's); never the base branch."""
        if self._base_branch(branch):
            raise GitError("the base branch is never deleted")
        self._git("push", "--quiet", "origin", f":refs/heads/{branch}", remote=True)

    def remove(self) -> None:
        shutil.rmtree(self._root, ignore_errors=True)
