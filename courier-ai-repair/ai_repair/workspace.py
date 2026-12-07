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
from pathlib import Path

_NETWORK_TRIES = 4
_NETWORK_TROUBLE = re.compile(
    r"Could not resolve host|Failed to connect|Connection timed out|Connection reset|Temporary failure"
    r"|early EOF|unexpected disconnect|remote end hung up|RPC failed"
)


class GitError(Exception):
    """A Git command failed. The text never contains the token."""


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
        return self._git("rev-parse", "HEAD")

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

    def commit(self, paths: list[str], message: str) -> str:
        """Commits exactly these paths. Anything else that changed is an error."""
        unexpected = sorted(set(self.changed()) - set(paths))
        if unexpected:
            raise GitError(f"files changed that are not part of the work: {', '.join(unexpected[:5])}")
        self._git("add", "--", *paths)
        self._git("commit", "--quiet", "--no-verify", "-m", message)
        return self._git("rev-parse", "HEAD")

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
        that exists already is an error."""
        if branch == self._branch or not branch or branch.startswith(("-", "refs/")):
            raise GitError("the work is pushed only to a branch of its own, never to the base branch")
        self._git("push", "--quiet", "origin", f"HEAD:refs/heads/{branch}", remote=True)

    def delete_branch(self, branch: str) -> None:
        """Deletes a branch this service pushed (the self-check's); never the base branch."""
        if branch == self._branch or not branch or branch.startswith(("-", "refs/")):
            raise GitError("the base branch is never deleted")
        self._git("push", "--quiet", "origin", f":refs/heads/{branch}", remote=True)

    def remove(self) -> None:
        shutil.rmtree(self._root, ignore_errors=True)
