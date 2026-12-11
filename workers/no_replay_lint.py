"""The no-replay lint (DAF v3 milestone M3, spec 02 §5): an adapter never repeats a request
the courier may already have acted on.

Refused in an adapter's code:

* ``.reload(...)``, ``.go_back(...)``, ``.go_forward(...)`` (or the same through ``getattr``,
  or a script calling ``location.reload`` or ``history.back/forward/go``): each sends a
  page's request again, a form's POST included;
* ``.goto(<the current address>)``: going to an address read from ``.url`` (the page's own,
  or a name given one in the same function) loads the page that answered a submission again.

Best effort: it reads the code as written. ``importlib.reload`` is not a page.

A lookup that must look again starts from its first page. The deploy gate refuses the same
calls in an AI-written adapter (agent/ai_repair/guard.py, ``_check_no_replay``).

    python no_replay_lint.py [path ...]    # default: adapters/; exit 1 on a finding
"""

from __future__ import annotations

import ast
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent


_REPLAYING = frozenset({"reload", "go_back", "go_forward"})
_SCRIPT_REPLAYS = ("location.reload", "history.back", "history.forward", "history.go(")


def _reads_url(node: ast.AST, tainted: set[str]) -> bool:
    for inner in ast.walk(node):
        if isinstance(inner, ast.Attribute) and inner.attr == "url":
            return True
        if isinstance(inner, ast.Name) and inner.id in tainted:
            return True
    return False


def _scopes(tree: ast.AST) -> list[ast.AST]:
    """The module and each function: names are followed within one of them."""
    return [tree] + [
        n for n in ast.walk(tree) if isinstance(n, (ast.FunctionDef, ast.AsyncFunctionDef, ast.Lambda))
    ]


def _own_nodes(scope: ast.AST) -> list[ast.AST]:
    """The nodes of ``scope`` outside the functions nested in it."""
    found: list[ast.AST] = []
    stack = list(ast.iter_child_nodes(scope))
    while stack:
        node = stack.pop()
        found.append(node)
        if not isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.Lambda)):
            stack.extend(ast.iter_child_nodes(node))
    return found


def _tainted_names(nodes: list[ast.AST]) -> set[str]:
    """Names given a value read from ``.url``, directly or through another such name."""
    tainted: set[str] = set()
    while True:
        before = len(tainted)
        for node in nodes:
            targets: list[ast.expr] = []
            value: ast.AST | None = None
            if isinstance(node, ast.Assign):
                targets, value = list(node.targets), node.value
            elif isinstance(node, (ast.AnnAssign, ast.AugAssign, ast.NamedExpr)):
                targets, value = [node.target], node.value
            if value is None or not _reads_url(value, tainted):
                continue
            for target in targets:
                for name in ast.walk(target):
                    if isinstance(name, ast.Name):
                        tainted.add(name.id)
        if len(tainted) == before:
            return tainted


def _text(node: ast.AST) -> str:
    return "".join(
        n.value for n in ast.walk(node) if isinstance(n, ast.Constant) and isinstance(n.value, str)
    )


def problems(source: str, path: str) -> list[str]:
    """Every refused call in ``source``, as ``path:line: reason``. Best effort: it reads the
    code as written and does not follow values across functions or modules."""
    tree = ast.parse(source)
    found: list[str] = []
    for scope in _scopes(tree):
        nodes = _own_nodes(scope)
        tainted = _tainted_names(nodes)
        for node in nodes:
            if not isinstance(node, ast.Call):
                continue
            where = f"{path}:{node.lineno}"
            func = node.func
            if isinstance(func, ast.Name) and func.id == "getattr" and len(node.args) >= 2:
                name = node.args[1]
                if isinstance(name, ast.Constant) and name.value in _REPLAYING:
                    found.append(f"{where}: {name.value} sends a request again; start from the first page")
                continue
            if not isinstance(func, ast.Attribute):
                continue
            if func.attr in _REPLAYING:
                if (
                    func.attr == "reload"
                    and isinstance(func.value, ast.Name)
                    and func.value.id == "importlib"
                ):
                    continue
                found.append(f"{where}: {func.attr} sends a request again; start from the first page")
            elif func.attr in ("evaluate", "evaluate_handle", "add_init_script") and any(
                marker in _text(arg) for arg in node.args for marker in _SCRIPT_REPLAYS
            ):
                found.append(f"{where}: the script sends a request again; start from the first page")
            elif func.attr == "goto":
                target = (
                    node.args[0]
                    if node.args
                    else next((k.value for k in node.keywords if k.arg == "url"), None)
                )
                if target is not None and _reads_url(target, tainted):
                    found.append(
                        f"{where}: going to the current address loads the answer to a submission again; "
                        "start from the first page"
                    )
    return sorted(set(found), key=lambda line: (line.split(":")[0], int(line.split(":")[1])))


def main(arguments: list[str]) -> int:
    roots = [Path(a) for a in arguments] or [HERE / "adapters"]
    found: list[str] = []
    for root in roots:
        files = [root] if root.is_file() else sorted(root.rglob("*.py"))
        for file in files:
            found += problems(file.read_text(encoding="utf-8"), str(file))
    for line in found:
        print(line)
    return 1 if found else 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
