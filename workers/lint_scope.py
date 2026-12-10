"""Which adapters ruff and mypy hold strictly, for ``make test-adapters`` (2026-12-09).

``[tool.courier-checks] strict-adapters`` in pyproject.toml lists the adapters people wrote.
Every other adapter package under adapters/ was written by the AI repair service: it and its
two test files (tests/test_<key>_adapter.py, tests/test_<key>_repairs.py) are left out of the
strict ruff and mypy runs, and checked again with warnings only. Their tests still run.

    python lint_scope.py ruff-exclude   # comma-separated, for ruff --extend-exclude
    python lint_scope.py mypy-exclude   # one regular expression, for mypy --exclude
    python lint_scope.py ai-paths       # space-separated, the paths that only warn

Prints nothing when every adapter is a strict one. The deploy gate reads the same list itself
(ai_repair.guard.strict_adapters).
"""

from __future__ import annotations

import re
import sys
import tomllib
from pathlib import Path

HERE = Path(__file__).resolve().parent
_KEY = re.compile(r"[a-z][a-z0-9]{0,29}")


def strict_adapters() -> set[str]:
    data = tomllib.loads((HERE / "pyproject.toml").read_text(encoding="utf-8"))
    listed = data.get("tool", {}).get("courier-checks", {}).get("strict-adapters", [])
    return {name for name in listed if isinstance(name, str)}


def ai_paths() -> list[str]:
    """The AI-written adapters' packages and test files that exist, relative to this folder."""
    strict = strict_adapters()
    found: list[str] = []
    for package in sorted((HERE / "adapters").iterdir()):
        key = package.name
        if not package.is_dir() or not _KEY.fullmatch(key) or key in strict:
            continue
        found.append(f"adapters/{key}")
        for kind in ("adapter", "repairs"):
            test = f"tests/test_{key}_{kind}.py"
            if (HERE / test).is_file():
                found.append(test)
    return found


def main(arguments: list[str]) -> int:
    paths = ai_paths()
    what = arguments[0] if arguments else ""
    if what == "ruff-exclude":
        print(",".join(paths))
    elif what == "mypy-exclude":
        print("|".join(f"^{re.escape(path)}(/|$)" for path in paths))
    elif what == "ai-paths":
        print(" ".join(paths))
    else:
        print(__doc__, file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
