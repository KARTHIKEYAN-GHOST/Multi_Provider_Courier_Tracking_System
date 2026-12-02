"""A seccomp filter for what runs untrusted: the AI's code in the sandbox, and the browser.

Seccomp decides which calls into the Linux kernel a process may make. The AI repair service
runs in a container whose own filter has to allow user namespaces (bubblewrap needs them), so
this filter narrows things down again where untrusted code actually runs. It refuses the calls
that tests, Python, ruff, mypy and a browser never need, but that kernel exploits often start
with:

  * reading or steering other processes (``ptrace``, ``process_vm_readv``, ...);
  * kernel keyrings, BPF programs, ``userfaultfd``, ``perf_event_open``, ``io_uring``;
  * new namespaces and mounts (the sandbox is set up before the filter is applied);
  * loading kernel modules, ``kexec``, rebooting, setting the clock, swap, quotas, and other
    administration;
  * any call of a foreign architecture (32-bit calls on a 64-bit machine), which is how
    filters like this one have been got around.

A refused call fails with EPERM (``clone3`` with ENOSYS, so that the C library falls back to
``clone``, which is checked for namespace flags). The filter is built here as a classic BPF
program, so no library is needed: ``bwrap --seccomp FD`` installs it, and it holds for the
process and everything it starts, irrevocably.
"""

from __future__ import annotations

import os
import platform
import struct
import tempfile
from pathlib import Path

# The kernel's syscall numbers (asm/unistd_64.h, asm-generic/unistd.h); the tests compare
# them with the headers where those are installed.
_REFUSED = (
    "ptrace", "process_vm_readv", "process_vm_writev", "kcmp", "pidfd_getfd",
    "keyctl", "add_key", "request_key", "bpf", "userfaultfd", "perf_event_open",
    "io_uring_setup", "io_uring_enter", "io_uring_register",
    "kexec_load", "kexec_file_load", "init_module", "finit_module", "delete_module",
    "unshare", "setns", "mount", "umount2", "pivot_root", "chroot", "move_mount", "open_tree",
    "fsopen", "fsconfig", "fsmount", "fspick", "mount_setattr",
    "acct", "swapon", "swapoff", "reboot", "settimeofday", "clock_settime", "clock_adjtime",
    "adjtimex", "syslog", "quotactl", "quotactl_fd", "name_to_handle_at", "open_by_handle_at",
    "lookup_dcookie", "personality", "vhangup", "fanotify_init",
    "iopl", "ioperm", "uselib", "modify_ldt",
)  # fmt: skip
NUMBERS = {
    "x86_64": {
        "ptrace": 101, "process_vm_readv": 310, "process_vm_writev": 311, "kcmp": 312,
        "pidfd_getfd": 438, "keyctl": 250, "add_key": 248, "request_key": 249, "bpf": 321,
        "userfaultfd": 323, "perf_event_open": 298, "io_uring_setup": 425, "io_uring_enter": 426,
        "io_uring_register": 427, "kexec_load": 246, "kexec_file_load": 320, "init_module": 175,
        "finit_module": 313, "delete_module": 176, "unshare": 272, "setns": 308, "mount": 165,
        "umount2": 166, "pivot_root": 155, "chroot": 161, "move_mount": 429, "open_tree": 428,
        "fsopen": 430, "fsconfig": 431, "fsmount": 432, "fspick": 433, "mount_setattr": 442,
        "acct": 163, "swapon": 167, "swapoff": 168, "reboot": 169, "settimeofday": 164,
        "clock_settime": 227, "clock_adjtime": 305, "adjtimex": 159, "syslog": 103,
        "quotactl": 179, "quotactl_fd": 443, "name_to_handle_at": 303, "open_by_handle_at": 304,
        "lookup_dcookie": 212, "personality": 135, "vhangup": 153, "fanotify_init": 300,
        "iopl": 172, "ioperm": 173, "uselib": 134, "modify_ldt": 154, "clone": 56, "clone3": 435,
    },
    "aarch64": {
        "ptrace": 117, "process_vm_readv": 270, "process_vm_writev": 271, "kcmp": 272,
        "pidfd_getfd": 438, "keyctl": 219, "add_key": 217, "request_key": 218, "bpf": 280,
        "userfaultfd": 282, "perf_event_open": 241, "io_uring_setup": 425, "io_uring_enter": 426,
        "io_uring_register": 427, "kexec_load": 104, "kexec_file_load": 294, "init_module": 105,
        "finit_module": 273, "delete_module": 106, "unshare": 97, "setns": 268, "mount": 40,
        "umount2": 39, "pivot_root": 41, "chroot": 51, "move_mount": 429, "open_tree": 428,
        "fsopen": 430, "fsconfig": 431, "fsmount": 432, "fspick": 433, "mount_setattr": 442,
        "acct": 89, "swapon": 224, "swapoff": 225, "reboot": 142, "settimeofday": 170,
        "clock_settime": 112, "clock_adjtime": 266, "adjtimex": 171, "syslog": 116,
        "quotactl": 60, "quotactl_fd": 443, "name_to_handle_at": 264, "open_by_handle_at": 265,
        "lookup_dcookie": 18, "personality": 92, "vhangup": 58, "fanotify_init": 262,
        "clone": 220, "clone3": 435,
    },
}  # fmt: skip
#: AUDIT_ARCH_* of each architecture (the "arch" field the kernel hands the filter).
_ARCH = {"x86_64": 0xC000003E, "aarch64": 0xC00000B7}
#: Flags of clone() that create namespaces.
_NEW_NAMESPACES = 0x7E020000
#: On x86_64, numbers with this bit are the x32 interface: refused altogether.
_X32 = 0x40000000

_RET_KILL, _RET_ALLOW = 0x80000000, 0x7FFF0000
_RET_EPERM, _RET_ENOSYS = 0x00050000 | 1, 0x00050000 | 38
_LD, _JEQ, _JGE, _JSET, _RET = 0x20, 0x15, 0x35, 0x45, 0x06
# Offsets in struct seccomp_data: the call's number, the architecture, the first argument.
_NR, _ARCH_AT, _ARG0 = 0, 4, 16


class SeccompUnavailable(Exception):
    """No filter for this machine's architecture."""


def _op(code: int, k: int, jt: int = 0, jf: int = 0) -> bytes:
    return struct.pack("=HBBI", code, jt, jf, k)


def program(machine: str | None = None) -> bytes:
    """The filter as a BPF program for ``machine`` (default: this one)."""
    machine = machine or platform.machine()
    if machine not in NUMBERS:
        raise SeccompUnavailable(f"no seccomp filter for the {machine} architecture")
    numbers = NUMBERS[machine]
    ops = [
        _op(_LD, _ARCH_AT),
        _op(_JEQ, _ARCH[machine], jt=1),  # the machine's own calls go on, others are killed
        _op(_RET, _RET_KILL),
        _op(_LD, _NR),
    ]
    if machine == "x86_64":
        ops += [_op(_JGE, _X32, jf=1), _op(_RET, _RET_KILL)]
    for name in _REFUSED:
        if name in numbers:
            ops += [_op(_JEQ, numbers[name], jf=1), _op(_RET, _RET_EPERM)]
    ops += [
        _op(_JEQ, numbers["clone3"], jf=1),
        _op(_RET, _RET_ENOSYS),
        # clone(): refused only when it asks for new namespaces.
        _op(_JEQ, numbers["clone"], jf=3),
        _op(_LD, _ARG0),
        _op(_JSET, _NEW_NAMESPACES, jf=1),
        _op(_RET, _RET_EPERM),
        _op(_RET, _RET_ALLOW),
    ]
    return b"".join(ops)


def write_program(folder: Path | None = None) -> Path:
    """The filter in a file (readable by its owner only), for ``bwrap --seccomp``."""
    descriptor, name = tempfile.mkstemp(prefix="seccomp-", suffix=".bpf", dir=folder)
    with os.fdopen(descriptor, "wb") as file:
        file.write(program())
    return Path(name)
