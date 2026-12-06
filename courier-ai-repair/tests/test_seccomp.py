"""S2b: the seccomp filter, the browser inside bubblewrap, the service kept to itself, and the
container's seccomp profile."""

from __future__ import annotations

import glob
import json
import os
import re
import struct
import subprocess
import sys
import time
from pathlib import Path

import pytest

from ai_repair import seccomp
from ai_repair.agent.browser import Browser, BrowserUnavailable
from ai_repair.agent.net import Net
from ai_repair.sandbox import Bubblewrap

from .conftest import ROOT, VENV

HEADERS = {
    "x86_64": Path("/usr/include/x86_64-linux-gnu/asm/unistd_64.h"),
    "aarch64": Path("/usr/include/asm-generic/unistd.h"),
}


# ------------------------------------------------------------------ the filter itself


@pytest.mark.parametrize("machine", ["x86_64", "aarch64"])
def test_the_syscall_numbers_are_the_kernels(machine: str) -> None:
    header = HEADERS[machine]
    if not header.exists():
        pytest.skip(f"{header} is not installed here")
    text = header.read_text()
    found = {m.group(1): int(m.group(2)) for m in re.finditer(r"#define __NR(?:3264)?_(\w+)\s+(\d+)", text)}
    for name, number in seccomp.NUMBERS[machine].items():
        assert found[name] == number, name


def decide(program: bytes, arch: int, number: int, arg0: int = 0) -> int:
    """Runs the classic BPF program on one call, as the kernel would."""
    data = struct.pack("=iIQ6Q", number, arch, 0, arg0, 0, 0, 0, 0, 0)
    ops = [struct.unpack("=HBBI", program[i : i + 8]) for i in range(0, len(program), 8)]
    accumulator, pc = 0, 0
    while True:
        code, jt, jf, k = ops[pc]
        if code == 0x20:
            accumulator = int(struct.unpack_from("=I", data, k)[0])
            pc += 1
        elif code == 0x06:
            return int(k)
        else:
            hit = {0x15: accumulator == k, 0x35: accumulator >= k, 0x45: bool(accumulator & k)}[code]
            pc += 1 + (jt if hit else jf)


ALLOW, EPERM, ENOSYS, KILL = 0x7FFF0000, 0x00050001, 0x00050026, 0x80000000


@pytest.mark.parametrize("machine", ["x86_64", "aarch64"])
def test_the_filter_decides_as_described(machine: str) -> None:
    program, numbers = seccomp.program(machine), seccomp.NUMBERS[machine]
    arch = {"x86_64": 0xC000003E, "aarch64": 0xC00000B7}[machine]
    assert decide(program, arch, 0) == ALLOW, "an ordinary call (read / io_setup)"
    for name in (
        "keyctl",
        "bpf",
        "io_uring_setup",
        "userfaultfd",
        "ptrace",
        "unshare",
        "mount",
        "init_module",
    ):
        assert decide(program, arch, numbers[name]) == EPERM, name
    assert decide(program, arch, numbers["clone3"]) == ENOSYS, "the C library then uses clone"
    threads = 0x003D0F00  # CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | ...
    assert decide(program, arch, numbers["clone"], threads) == ALLOW
    assert decide(program, arch, numbers["clone"], 0x10000000) == EPERM, "CLONE_NEWUSER"
    assert decide(program, arch, numbers["clone"], 0x20000000 | 17) == EPERM, "CLONE_NEWPID"
    assert decide(program, 0x40000003, 0) == KILL, "a call of another architecture (i386)"
    if machine == "x86_64":
        assert decide(program, arch, 0x40000000 | 250) == KILL, "the x32 interface"


def test_an_unknown_architecture_has_no_filter() -> None:
    with pytest.raises(seccomp.SeccompUnavailable):
        seccomp.program("riscv64")


# ------------------------------------------------------------------ inside the sandbox

PROBE = """
import ctypes, os, subprocess, threading
libc = ctypes.CDLL(None, use_errno=True)
def call(number, *args):
    result = libc.syscall(number, *args)
    return "allowed" if result >= 0 else os.strerror(ctypes.get_errno())
numbers = {numbers}
for name in ("keyctl", "io_uring_setup", "bpf", "userfaultfd", "ptrace", "perf_event_open"):
    print(name, call(numbers[name], 0, 0, 0, 0, 0))
try:
    os.unshare(os.CLONE_NEWUSER)
    print("unshare allowed")
except OSError as error:
    print("unshare", error.strerror)
thread = threading.Thread(target=lambda: None); thread.start(); thread.join()
print("thread ok")
print("subprocess", subprocess.run(["/usr/bin/true"]).returncode)
"""


def test_the_sandbox_refuses_those_calls_and_still_runs_programs(sandbox: Bubblewrap, tmp_path: Path) -> None:
    import platform

    code = PROBE.format(numbers=seccomp.NUMBERS[platform.machine()])
    done = sandbox.run([str(VENV / "bin" / "python"), "-c", code], repo=tmp_path, cwd=tmp_path, timeout_s=60)
    assert done.ok, done.output
    lines = dict(line.split(" ", 1) for line in done.output.splitlines())
    for name in ("keyctl", "io_uring_setup", "bpf", "userfaultfd", "ptrace", "perf_event_open", "unshare"):
        assert lines[name] == "Operation not permitted", (name, lines[name])
    assert lines["thread"] == "ok"
    assert lines["subprocess"] == "0"


# ------------------------------------------------------------------ the service and the browser


def test_the_service_keeps_its_environment_to_itself() -> None:
    """Another process of the same user cannot read it (the tokens are there)."""
    code = (
        "import sys, time\nsys.path.insert(0, sys.argv[1])\n"
        "from ai_repair.sandbox import keep_to_itself\nprint(keep_to_itself(), flush=True)\ntime.sleep(30)"
    )
    child = subprocess.Popen(
        [sys.executable, "-c", code, str(ROOT / "courier-ai-repair")],
        env={**os.environ, "SOME_TOKEN": "secret-value"}, stdout=subprocess.PIPE, text=True,
    )  # fmt: skip
    try:
        assert child.stdout is not None
        assert child.stdout.readline().strip() == "True"
        with pytest.raises(PermissionError):
            Path(f"/proc/{child.pid}/environ").read_bytes()
    finally:
        child.kill()
        child.wait()


def _chromium_processes() -> list[dict[str, str]]:
    found = []
    for status in glob.glob("/proc/[0-9]*/status"):
        try:
            text = Path(status).read_text()
        except OSError:
            continue
        fields = dict(line.split(":\t", 1) for line in text.splitlines() if ":\t" in line)
        if fields.get("Name", "").strip() == "chrome-headless" and not fields["State"].startswith("Z"):
            found.append({k: v.strip() for k, v in fields.items()})
    return found


def test_the_browser_runs_filtered_in_a_namespace_of_its_own() -> None:
    before = {p["Pid"] for p in _chromium_processes()}
    browser = Browser(Net(set()))
    try:
        try:
            page = browser._start()
        except BrowserUnavailable as error:
            pytest.skip(str(error))
        page.set_content(
            "<p id=x>page</p><script>document.getElementById('x').textContent += ' with js'</script>"
        )
        assert page.inner_text("p") == "page with js"
        ours = [p for p in _chromium_processes() if p["Pid"] not in before]
        assert ours, "the browser's processes were found"
        for process in ours:
            assert process["Seccomp"] == "2", "under a seccomp filter"
            assert len(process["NSpid"].split()) >= 2, "in a PID namespace of its own"
    finally:
        browser.close()
    time.sleep(0.5)
    assert not [p for p in _chromium_processes() if p["Pid"] not in before], "nothing left running"


# ------------------------------------------------------------------ the container's profile


def test_the_containers_profile_is_dockers_plus_what_bubblewrap_needs(tmp_path: Path) -> None:
    folder = ROOT / "infrastructure" / "seccomp"
    default = json.loads((folder / "docker-default.json").read_text())
    profile = json.loads((folder / "ai-repair.json").read_text())
    assert profile["defaultAction"] == default["defaultAction"] == "SCMP_ACT_ERRNO"
    added = [entry for entry in profile["syscalls"] if entry not in default["syscalls"]]
    removed = [entry for entry in default["syscalls"] if entry not in profile["syscalls"]]
    assert [entry["names"] for entry in added] == [["clone", "unshare", "mount", "umount2", "pivot_root"]]
    assert all(entry["names"] == ["clone"] and entry.get("args") for entry in removed)
    allowed = {
        n
        for e in profile["syscalls"]
        if e["action"] == "SCMP_ACT_ALLOW" and not e.get("includes")
        for n in e["names"]
    }
    for refused in ("keyctl", "bpf", "io_uring_setup", "userfaultfd", "kexec_load", "init_module", "setns"):
        assert refused not in allowed, refused
    # The committed profile is what the script writes.
    written = tmp_path / "profile.json"
    subprocess.run([sys.executable, str(folder / "make_ai_profile.py"), str(written)], check=True)
    assert json.loads(written.read_text()) == profile


def test_the_browser_workers_copy_of_the_filter_is_the_same() -> None:
    """The adapter SDK keeps a copy for its browser (Review_1 part 3d): the two must not part."""
    ours = Path(__file__).parents[1] / "ai_repair" / "seccomp.py"
    theirs = Path(__file__).parents[2] / "courier-adapters" / "courier_adapter_sdk" / "seccomp.py"
    assert ours.read_text() == theirs.read_text(), "keep the two copies the same"
