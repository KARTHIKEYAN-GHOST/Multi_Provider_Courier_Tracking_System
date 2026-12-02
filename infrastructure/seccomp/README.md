# Seccomp profile of the AI repair container

- `docker-default.json`: Docker's default seccomp profile, unchanged, as published in
  <https://github.com/moby/profiles> (`seccomp/default.json`, fetched 2026-12-02;
  Apache License 2.0, © Docker, Inc. and the moby authors).
- `ai-repair.json`: what the `ai-repair` service in `docker-compose.yml` uses. It is the
  default profile with one rule added, for the calls bubblewrap needs to build its sandbox
  (`clone` with namespace flags, `unshare`, `mount`, `umount2`, `pivot_root`); the default's
  narrower `clone` rule is dropped in favour of it. Everything else the default refuses stays
  refused (keyrings, BPF, io_uring, userfaultfd, kernel modules, ptrace, `setns`, ...).
- `make_ai_profile.py` writes `ai-repair.json` from `docker-default.json`. To take a newer
  default: replace `docker-default.json` and run `python3 infrastructure/seccomp/make_ai_profile.py`.
  `courier-ai-repair/tests/test_seccomp.py` checks that the two differ only by that rule.

Inside the sandbox and the browser the service applies a stricter filter of its own
(`courier-ai-repair/ai_repair/seccomp.py`), which refuses the namespace calls again.
See `docs/safety.md` (S2b).
