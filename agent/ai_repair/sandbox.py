"""Runs the checks of proposed code where it can do no harm.

Proposed code is executed for the first time when its tests run. That happens inside a
bubblewrap sandbox:

  * no network at all (own network namespace): not the Engine, the database, RabbitMQ,
    Redis or the internet;
  * an empty environment: none of the service's tokens, no ``.env``;
  * the file system is not there, except system libraries, the Python installation and the
    clone, read-only while tests run; ``/tmp`` and ``/home`` are empty and private;
  * a time limit, and the whole process group is killed when it is over;
  * a seccomp filter (``seccomp.py``): no calls into the kernel that tests never need but
    exploits start with (keyrings, BPF, io_uring, ptrace, new namespaces, mounts, ...);
  * limits (``prlimit``): memory per process, the size of a file it writes, open files, no
    core dumps, and a cap on new processes, so a fork bomb ends there; ``/tmp``, ``/home``
    and ``/run`` are small, fixed-size memory file systems.

If bubblewrap is not available the service refuses to run anything. There is no unsafe mode.
"""

from __future__ import annotations

import contextlib
import json
import os
import selectors
import shutil
import signal
import subprocess
import time
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Protocol

from . import seccomp


class SandboxUnavailable(Exception):
    """No sandbox can be built on this machine, so nothing is executed."""


@dataclass(frozen=True)
class Run:
    ok: bool
    output: str


#: What the program in the sandbox asks for (one JSON object), and the answer to give it.
Answer = Callable[[dict[str, Any]], dict[str, Any]]
#: A message line from the sandbox may be this long (a page sent along is base64).
_MAX_LINE = 8_000_000


class Sandbox(Protocol):
    def run(
        self, command: list[str], *, repo: Path, cwd: Path, timeout_s: float, writable: bool = False
    ) -> Run: ...

    def converse(
        self,
        command: list[str],
        *,
        repo: Path,
        cwd: Path,
        timeout_s: float,
        answer: Answer,
        env: dict[str, str] | None = None,
        address_space: int | None = None,
        paused: Callable[[], float] | None = None,
        max_line: int = ...,
    ) -> tuple[Run, Any]: ...


def python_roots(venv: Path) -> list[Path]:
    """The environment and every Python installation directory its interpreter links through."""
    roots, hop = [venv], venv / "bin" / "python"
    for _ in range(10):
        if not hop.is_symlink():
            break
        hop = (hop.parent / os.readlink(hop)).absolute()
        if not hop.is_relative_to(venv):
            roots.append(Path(os.path.normpath(hop)).parents[1])
    return roots


#: Address space of one process: plenty for pytest and mypy, not for eating the machine.
MEMORY_BYTES = 4 * 1024**3
#: The largest file a process inside may write (the formatter writes the clone's files).
FILE_BYTES = 256 * 1024**2
OPEN_FILES = 1024
#: New processes and threads beyond what this user runs already.
MORE_TASKS = 1024
#: Sizes of the private memory file systems.
#: /dev itself is read-only (bubblewrap's --dev made a writable one with no size limit: 3.5G of
#: the container's memory); its /dev/shm is one of these (bug fixes 4b).
TMPFS_BYTES = {"/tmp": 512 * 1024**2, "/home": 64 * 1024**2, "/run": 16 * 1024**2, "/dev/shm": 16 * 1024**2}
#: What is kept of a run's output: the end of it. All of it stayed in memory before, however
#: much a test printed (bug fixes 4b).
MAX_OUTPUT_BYTES = 1024**2


def _tasks_of_this_user() -> int:
    """Processes and threads this user runs now (what the process limit counts)."""
    uid, count = os.getuid(), 0
    for entry in os.scandir("/proc"):
        if entry.name.isdigit():
            try:
                if entry.stat().st_uid == uid:
                    count += len(os.listdir(f"/proc/{entry.name}/task"))
            except OSError:
                continue
    return count


#: The address space of a trial that runs a browser (Review_1 part 3d). Chromium reserves very
#: large regions of address space up front (not memory): under MEMORY_BYTES it cannot start.
#: Only such a trial gets it; the container's own memory limit still holds.
BROWSER_ADDRESS_SPACE_BYTES = 256 * 1024**3


def browser_roots() -> list[Path]:
    """Where Playwright's browsers are installed, if they are: read-only in the sandbox, for
    the trial of an adapter that uses a browser."""
    root = Path(os.environ.get("PLAYWRIGHT_BROWSERS_PATH") or os.path.expanduser("~/.cache/ms-playwright"))
    return [root] if root.is_dir() else []


def limits(memory_bytes: int | None = None) -> list[str]:
    """The ``prlimit`` command that sets the limits for what runs after it. The memory limit is
    ``MEMORY_BYTES`` unless one is given (a browser trial's address space), read when called."""
    program = shutil.which("prlimit")
    if program is None:
        raise SandboxUnavailable("prlimit (util-linux) is not installed")
    return [
        program, f"--as={memory_bytes or MEMORY_BYTES}", f"--fsize={FILE_BYTES}", f"--nofile={OPEN_FILES}",
        "--core=0", f"--nproc={_tasks_of_this_user() + MORE_TASKS}", "--",
    ]  # fmt: skip


def keep_to_itself() -> bool:
    """Makes this process non-dumpable: then no other process of the same user (a browser a
    page took over, code that left its sandbox) may read its memory or ``/proc/<pid>/environ``,
    where the service's tokens are. Returns whether it worked (Linux only)."""
    try:
        import ctypes

        done: int = ctypes.CDLL(None, use_errno=True).prctl(4, 0, 0, 0, 0)  # PR_SET_DUMPABLE
        return done == 0
    except (OSError, AttributeError):
        return False


@contextmanager
def _filter() -> Iterator[int]:
    """The seccomp filter on a pipe, for ``bwrap --seccomp FD`` (it reads it once)."""
    read, write = os.pipe()
    try:
        os.write(write, seccomp.program())
    finally:
        os.close(write)
    try:
        yield read
    finally:
        os.close(read)


class Bubblewrap:
    def __init__(self, readonly: list[Path] | None = None, *, proc: bool | None = None) -> None:
        program = shutil.which("bwrap")
        if program is None:
            raise SandboxUnavailable("bubblewrap (bwrap) is not installed")
        self._program = program
        #: Extra read-only directories: the Python installation the environment points to.
        self._readonly = list(readonly or [])
        base = [program, "--unshare-all", "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
                "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64"]  # fmt: skip

        def works(*extra: str) -> bool:
            probe = subprocess.run(
                [*base, *extra, "/usr/bin/true"], capture_output=True, timeout=20, check=False
            )
            return probe.returncode == 0

        if not works():
            raise SandboxUnavailable("bubblewrap cannot create a sandbox on this machine")
        limits()  # refuses to start without prlimit: there is no sandbox without limits
        try:
            seccomp.program()
        except seccomp.SeccompUnavailable as error:
            raise SandboxUnavailable(str(error)) from None
        #: Inside a container the kernel refuses a new /proc (the container's own is partly
        #: covered). The sandbox then has none at all: the outer /proc is never shown to it.
        self.proc = works("--proc", "/proc") if proc is None else proc

    def _arguments(
        self, repo: Path, cwd: Path, writable: bool, filter_fd: int, report: Path | None = None
    ) -> list[str]:
        arguments = [
            self._program, "--unshare-all", "--die-with-parent", "--new-session", "--clearenv",
            "--ro-bind", "/usr", "/usr", *(("--proc", "/proc") if self.proc else ()), "--dev", "/dev",
            "--remount-ro", "/dev",
        ]  # fmt: skip
        for mount, size in TMPFS_BYTES.items():
            arguments += ["--size", str(size), "--tmpfs", mount]
        for name in ("bin", "sbin", "lib", "lib32", "lib64"):
            path = Path("/") / name
            if path.is_symlink():
                arguments += ["--symlink", os.readlink(path), str(path)]
            elif path.is_dir():
                arguments += ["--ro-bind", str(path), str(path)]
        for path in (Path("/etc/ld.so.cache"), Path("/etc/ld.so.conf"), Path("/etc/ld.so.conf.d")):
            if path.exists():
                arguments += ["--ro-bind", str(path), str(path)]
        for path in self._readonly:
            arguments += ["--ro-bind", str(path), str(path)]
        # Writable only for the formatter. Tests run with the clone read-only.
        arguments += ["--bind" if writable else "--ro-bind", str(repo.resolve()), str(repo.resolve())]
        if report is not None:
            # A folder of its own for a report the caller reads afterwards (pytest's JUnit XML).
            arguments += ["--bind", str(report.resolve()), str(report.resolve())]
        arguments += [
            "--setenv", "PATH", "/usr/bin:/bin", "--setenv", "HOME", "/tmp", "--setenv", "LANG", "C.UTF-8",
            "--setenv", "PYTHONDONTWRITEBYTECODE", "1", "--setenv", "PYTHONHASHSEED", "0",
            "--chdir", str(cwd.resolve()), "--seccomp", str(filter_fd),
        ]  # fmt: skip
        return arguments

    def run(
        self,
        command: list[str],
        *,
        repo: Path,
        cwd: Path,
        timeout_s: float,
        writable: bool = False,
        report: Path | None = None,
    ) -> Run:
        with _filter() as filter_fd:
            process = subprocess.Popen(
                [*limits(), *self._arguments(repo, cwd, writable, filter_fd, report), *command],
                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL,
                env={"PATH": "/usr/bin:/bin"}, start_new_session=True, pass_fds=(filter_fd,),
            )  # fmt: skip
        assert process.stdout is not None
        output = bytearray()
        deadline = time.monotonic() + timeout_s
        try:
            with selectors.DefaultSelector() as selector:
                selector.register(process.stdout, selectors.EVENT_READ)
                while selector.get_map():
                    left = deadline - time.monotonic()
                    if left <= 0:
                        return Run(False, f"the check did not finish within {int(timeout_s)} seconds")
                    for key, _ in selector.select(min(left, 1.0)):
                        data = os.read(key.fd, 65536)
                        if not data:
                            selector.unregister(key.fileobj)
                        output += data
                        del output[:-MAX_OUTPUT_BYTES]
            process.wait(timeout=max(deadline - time.monotonic(), 1.0))
        except subprocess.TimeoutExpired:
            return Run(False, f"the check did not finish within {int(timeout_s)} seconds")
        finally:
            _end(process)
        return Run(process.returncode == 0, output.decode(errors="replace").strip())

    def converse(
        self,
        command: list[str],
        *,
        repo: Path,
        cwd: Path,
        timeout_s: float,
        answer: Answer,
        env: dict[str, str] | None = None,
        address_space: int | None = None,
        paused: Callable[[], float] | None = None,
        max_line: int = _MAX_LINE,
    ) -> tuple[Run, Any]:
        """Runs ``command`` in the sandbox (clone read-only) and talks with it line by line.

        The program writes one JSON object per line: ``{"request": ...}`` is answered with
        ``answer(request)`` on its stdin; ``{"result": ...}`` is what it found. It still has no
        network: whatever it may reach goes through ``answer``. Returns the run (with what it
        wrote to stderr) and the result, or ``None`` if it gave none. ``env``: variables set
        inside (never a secret: the environment stays empty otherwise). ``address_space``: the
        limit instead of MEMORY_BYTES (a browser's trial, BROWSER_ADDRESS_SPACE_BYTES).
        ``paused``: seconds the caller spent waiting on its own account (a person asked for a
        code while the program waits): added to the time limit. ``max_line``: the longest
        message either way (a task's file, DAF Phase 15).
        """
        settings = [part for name, value in (env or {}).items() for part in ("--setenv", name, value)]
        with _filter() as filter_fd:
            process = subprocess.Popen(
                [
                    *limits(address_space),
                    *self._arguments(repo, cwd, False, filter_fd),
                    *settings,
                    *command,
                ],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                env={"PATH": "/usr/bin:/bin"}, start_new_session=True, pass_fds=(filter_fd,),
            )  # fmt: skip
        assert process.stdin is not None
        assert process.stdout is not None
        assert process.stderr is not None
        selector = selectors.DefaultSelector()
        selector.register(process.stdout, selectors.EVENT_READ)
        selector.register(process.stderr, selectors.EVENT_READ)
        deadline = time.monotonic() + timeout_s
        pending, errors, result = b"", bytearray(), None
        # Replies are written as the program takes them: a program that stops reading cannot
        # block the service past the deadline (bug fixes 4b).
        outbox = bytearray()
        os.set_blocking(process.stdin.fileno(), False)

        def stop(why: str) -> tuple[Run, Any]:
            _end(process)
            return Run(False, f"{why}\n{errors.decode(errors='replace')[-5000:]}".strip()), result

        try:
            while selector.get_map():
                left = deadline + (paused() if paused is not None else 0.0) - time.monotonic()
                if left <= 0:
                    return stop(f"the run did not finish within {int(timeout_s)} seconds")
                if outbox and process.stdin.fileno() not in {k.fd for k in selector.get_map().values()}:
                    selector.register(process.stdin, selectors.EVENT_WRITE)
                for key, _ in selector.select(min(left, 1.0)):
                    if key.fileobj is process.stdin:
                        try:
                            written = os.write(key.fd, outbox[:65536])
                        except BrokenPipeError:
                            # The program ended without taking its answer: how it ended counts.
                            outbox.clear()
                            selector.unregister(process.stdin)
                            continue
                        del outbox[:written]
                        if not outbox:
                            selector.unregister(process.stdin)
                        continue
                    data = os.read(key.fd, 65536)
                    if not data:
                        selector.unregister(key.fileobj)
                        continue
                    if key.fileobj is process.stderr:
                        errors += data
                        del errors[:-20_000]
                        continue
                    pending += data
                    if len(pending) > max_line:
                        return stop("the run sent a line that is too long")
                    while b"\n" in pending:
                        line, pending = pending.split(b"\n", 1)
                        try:
                            message = json.loads(line)
                        except ValueError:
                            return stop("the run sent something that is not a message")
                        if isinstance(message, dict) and "request" in message:
                            if not isinstance(message["request"], dict):
                                return stop("the run sent a request that is not one")
                            try:
                                reply = answer(message["request"])
                            except Exception as error:
                                # Never an error that leaves the sandboxed program running.
                                kind = type(error).__name__
                                return stop(f"the run sent a request that could not be answered ({kind})")
                            outbox += json.dumps(reply).encode() + b"\n"
                            if len(outbox) > max_line * 2:
                                return stop("the run does not read its answers")
                        elif isinstance(message, dict) and "result" in message:
                            result = message["result"]
        except (BrokenPipeError, OSError) as error:
            return stop(f"the run stopped talking ({type(error).__name__})")
        except BaseException:
            _end(process)
            raise
        finally:
            selector.close()
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            return stop("the run did not end")
        return Run(process.returncode == 0, errors.decode(errors="replace")[-5000:].strip()), result


def _end(process: subprocess.Popen[bytes]) -> None:
    """Kills the program's whole process group, if it still runs, and reaps it."""
    if process.poll() is None:
        with _quiet():
            os.killpg(process.pid, signal.SIGKILL)
    # Killed above; should it not be gone in ten seconds, the service still goes on.
    with contextlib.suppress(subprocess.TimeoutExpired):
        process.wait(timeout=10)


class _quiet:
    """Ignores a process that is already gone."""

    def __enter__(self) -> None:
        return None

    def __exit__(self, kind: object, value: object, trace: object) -> bool:
        return isinstance(value, ProcessLookupError | PermissionError)
