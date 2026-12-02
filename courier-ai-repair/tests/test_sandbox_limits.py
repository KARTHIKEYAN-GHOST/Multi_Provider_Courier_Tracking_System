"""The sandbox's limits hold (S2): memory, file size, tmpfs size, processes, open files.

The limits are made small here so that each is reached quickly; the code that applies them is
the same as for real checks.
"""

from __future__ import annotations

import shutil
from pathlib import Path

import pytest

from ai_repair import sandbox as sandbox_module
from ai_repair.sandbox import Bubblewrap

from .conftest import VENV

PYTHON = str(VENV / "bin" / "python")


def inside(box: Bubblewrap, tmp_path: Path, code: str) -> str:
    done = box.run([PYTHON, "-c", code], repo=tmp_path, cwd=tmp_path, timeout_s=120)
    assert done.ok, done.output
    return done.output.strip()


def test_memory_is_limited(sandbox: Bubblewrap, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(sandbox_module, "MEMORY_BYTES", 512 * 1024**2)
    code = (
        "try:\n    x = bytearray(1024**3)\n    print('allocated')\nexcept MemoryError:\n    print('refused')"
    )
    assert inside(sandbox, tmp_path, code) == "refused"


def test_the_size_of_a_written_file_is_limited(
    sandbox: Bubblewrap, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(sandbox_module, "FILE_BYTES", 1024**2)
    code = (
        "try:\n    open('/tmp/big', 'wb').write(b'x' * 2 * 1024**2)\n    print('written')\n"
        "except OSError as error:\n    print('refused', error.errno)"
    )
    assert inside(sandbox, tmp_path, code) == "refused 27"  # EFBIG


def test_tmp_is_small(sandbox: Bubblewrap, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(sandbox_module, "TMPFS_BYTES", {"/tmp": 1024**2, "/home": 1024**2, "/run": 1024**2})
    code = (
        "import os\nfd = os.open('/tmp/a', os.O_WRONLY | os.O_CREAT)\n"
        "try:\n    [os.write(fd, b'x' * 65536) for _ in range(64)]\n    print('written')\n"
        "except OSError as error:\n    print('refused', error.errno)"
    )
    assert inside(sandbox, tmp_path, code) == "refused 28"  # ENOSPC


def test_a_fork_bomb_ends_at_the_process_limit(
    sandbox: Bubblewrap, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(sandbox_module, "MORE_TASKS", 40)
    code = (
        "import threading, time\nstarted = 0\n"
        "try:\n    for _ in range(500):\n"
        "        threading.Thread(target=time.sleep, args=(5,), daemon=True).start()\n"
        "        started += 1\n"
        "except RuntimeError:\n    pass\nprint(started)"
    )
    assert int(inside(sandbox, tmp_path, code)) < 100


def test_open_files_are_limited(sandbox: Bubblewrap, tmp_path: Path) -> None:
    code = (
        "import os\nfds = []\ntry:\n    while True:\n        fds.append(os.open('/dev/null', os.O_RDONLY))\n"
        "except OSError:\n    print(len(fds))"
    )
    assert int(inside(sandbox, tmp_path, code)) <= sandbox_module.OPEN_FILES


def test_no_sandbox_without_limits(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(shutil, "which", lambda name: None if name == "prlimit" else "/x")
    with pytest.raises(sandbox_module.SandboxUnavailable, match="prlimit"):
        sandbox_module.limits()
