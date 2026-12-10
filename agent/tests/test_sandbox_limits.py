"""The sandbox's limits hold (S2): memory, file size, tmpfs size, processes, open files.

The limits are made small here so that each is reached quickly; the code that applies them is
the same as for real checks.
"""

from __future__ import annotations

import shutil
import time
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


# ------------------------------------------------------------------ bug fixes 4b


def test_dev_is_read_only_and_its_shm_small(sandbox: Bubblewrap, tmp_path: Path) -> None:
    # bubblewrap's /dev had no size limit: 3.5G of the container's memory.
    code = (
        "import os\n"
        "try:\n    open('/dev/filler', 'wb').write(b'x')\n    print('dev written')\n"
        "except OSError as error:\n    print('dev refused', error.errno)\n"
        "fd = os.open('/dev/shm/a', os.O_WRONLY | os.O_CREAT)\n"
        "try:\n    [os.write(fd, b'x' * 1048576) for _ in range(64)]\n    print('shm written')\n"
        "except OSError as error:\n    print('shm refused', error.errno)\n"
        "print(len(open('/dev/urandom', 'rb').read(4)), open('/dev/null', 'w').write('x'))"
    )
    assert inside(sandbox, tmp_path, code).splitlines() == ["dev refused 30", "shm refused 28", "4 1"]


def test_only_the_end_of_a_long_output_is_kept(
    sandbox: Bubblewrap, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(sandbox_module, "MAX_OUTPUT_BYTES", 10_000)
    code = "import sys\nfor i in range(200_000):\n    sys.stdout.write(f'line {i}\\n')\nprint('the end')"
    output = inside(sandbox, tmp_path, code)
    assert len(output) <= 10_000
    assert output.endswith("the end")


def test_a_run_that_stops_reading_its_answers_ends_at_the_deadline(
    sandbox: Bubblewrap, tmp_path: Path
) -> None:
    # Writing a big answer to a program that never reads it blocked the service for ever.
    code = (
        "import json, sys, time\n"
        "for i in range(3):\n    print(json.dumps({'request': {'n': i}}), flush=True)\n"
        "time.sleep(600)"
    )
    began = time.monotonic()
    run, _ = sandbox.converse(
        [PYTHON, "-c", code], repo=tmp_path, cwd=tmp_path, timeout_s=5,
        answer=lambda request: {"status": 200, "body": "x" * 1_000_000},
    )  # fmt: skip
    assert not run.ok
    assert time.monotonic() - began < 30
    assert "did not finish" in run.output


def test_a_request_that_cannot_be_answered_ends_the_run_and_its_program(
    sandbox: Bubblewrap, tmp_path: Path
) -> None:
    code = "import json, time\nprint(json.dumps({'request': {'bad': 1}}), flush=True)\ntime.sleep(600)"

    def answer(request: dict[str, object]) -> dict[str, object]:
        raise ValueError("malformed")

    began = time.monotonic()
    run, _ = sandbox.converse([PYTHON, "-c", code], repo=tmp_path, cwd=tmp_path, timeout_s=60, answer=answer)
    assert not run.ok
    assert "could not be answered (ValueError)" in run.output
    assert time.monotonic() - began < 30


def test_a_run_that_ends_without_taking_its_answer_counts_by_how_it_ended(
    sandbox: Bubblewrap, tmp_path: Path
) -> None:
    code = (
        "import json\nprint(json.dumps({'request': {}}), flush=True)\n"
        "print(json.dumps({'result': 7}), flush=True)"
    )
    run, result = sandbox.converse(
        [PYTHON, "-c", code], repo=tmp_path, cwd=tmp_path, timeout_s=60,
        answer=lambda request: {"status": 200, "body": "x" * 2_000_000},
    )  # fmt: skip
    assert run.ok, run.output
    assert result == 7
