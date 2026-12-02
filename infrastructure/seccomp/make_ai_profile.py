"""Writes ai-repair.json: Docker's default seccomp profile plus only what bubblewrap needs.

    python3 infrastructure/seccomp/make_ai_profile.py [OUTPUT]   # default: ai-repair.json here

The AI repair container checks generated code in a bubblewrap sandbox, which creates user,
PID and mount namespaces. Docker's default profile allows those calls only to a container
with CAP_SYS_ADMIN, which this one must not have. So the container used to run with no
seccomp profile at all ("unconfined"); this profile is the default one with exactly these
calls allowed in addition, and everything else Docker refuses still refused (keyrings, BPF,
io_uring, userfaultfd, kernel modules, ptrace, ...).

Inside the sandbox the service applies its own, stricter filter (ai_repair/seccomp.py), which
refuses the namespace calls again for the code that runs there.
"""

from __future__ import annotations

import json
import sys
from pathlib import Path

HERE = Path(__file__).parent
#: What bwrap calls to build the sandbox (clone with namespace flags, then the mounts).
FOR_BUBBLEWRAP = ["clone", "unshare", "mount", "umount2", "pivot_root"]


def main(output: Path) -> None:
    profile = json.loads((HERE / "docker-default.json").read_text())
    kept = []
    for entry in profile["syscalls"]:
        # The default allows clone() only without namespace flags (except for CAP_SYS_ADMIN);
        # that rule is replaced by the unconditional one below.
        if entry["names"] == ["clone"] and entry.get("args"):
            continue
        kept.append(entry)
    kept.append(
        {
            "names": FOR_BUBBLEWRAP,
            "action": "SCMP_ACT_ALLOW",
            "comment": "bubblewrap: user, PID and mount namespaces for the sandbox of generated code",
        }
    )
    profile["syscalls"] = kept
    output.write_text(json.dumps(profile, indent=2) + "\n")


if __name__ == "__main__":
    main(Path(sys.argv[1]) if len(sys.argv) > 1 else HERE / "ai-repair.json")
