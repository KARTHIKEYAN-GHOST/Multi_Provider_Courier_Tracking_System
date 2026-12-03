"""Decides whether code proposed by the AI model may enter the repository.

The model's answer is untrusted: the provider answer it was shown may have contained text
written to mislead it. Nothing here asks the model for anything; these are fixed rules,
applied to the proposed files before a single one of them is written or executed.

Rules, in short:
  * only the adapter's own files and its one test file may be proposed;
  * only an approved list of modules may be imported;
  * nothing that executes text, opens files, starts programs or reaches into Python's
    internals may be used;
  * of an imported module only its public names, never a module it imported itself
    (``typing.sys``) and never by assignment; nothing that evaluates text as code;
  * an adapter makes its requests with ``ctx.http()`` only, never with a client of its own:
    the worker's fence (courier_adapter_sdk/fence.py) applies to those, so an address the
    code puts together at run time is still held to the approved hosts;
  * every web address written in the code must belong to the provider's approved hosts;
  * environment variables may be read only if they are named after the adapter.

This is defence in depth, not a proof: see docs/phase-9.md for what it does not catch.
"""

from __future__ import annotations

import ast
import importlib
import ipaddress
import re
import sys
import types
from dataclasses import dataclass

ADAPTERS = "courier-adapters/adapters"
TESTS = "courier-adapters/tests"
MAX_FILES = 8
MAX_FILE_CHARS = 60_000
_KEY = re.compile(r"^[a-z][a-z0-9]{0,29}$")
_MODULE_FILE = re.compile(r"^[a-z_][a-z0-9_]{0,40}\.py$")
_URL = re.compile(r"[a-zA-Z][a-zA-Z0-9+.-]*://([^/\s\"\'<>?#]*)")

_ADAPTER_IMPORTS = frozenset(
    {"__future__", "os", "re", "typing", "datetime", "json", "dataclasses", "httpx", "bs4",
     "courier_adapter_sdk", "courier_adapter_sdk.http", "courier_adapter_sdk.contracts",
     "courier_adapter_sdk.credentials", "adapters.india", "adapters.tables"}
)  # fmt: skip
_TEST_IMPORTS = _ADAPTER_IMPORTS | {"pytest", "base64", "pathlib", "urllib.parse", "tests.adapter_support"}
_BANNED_NAMES = frozenset(
    {"eval", "exec", "compile", "__import__", "open", "globals", "locals", "vars", "getattr", "setattr",
     "delattr", "breakpoint", "input", "memoryview", "__builtins__", "__loader__", "__spec__",
     # help() imports any module by name (pydoc).
     "help"}
)  # fmt: skip
#: The only names with double underscores code may use (``__build_class__`` and the like are
#: Python's machinery). Bug fixes 4b.
_DUNDER_NAMES = frozenset({"__name__", "__file__", "__all__", "__doc__"})
#: Attributes that lead into the interpreter: a generator's or coroutine's frame
#: (``gi_frame``, ``cr_frame``, ``ag_frame``), a frame's builtins and globals (``f_builtins``,
#: ``f_globals``, ``f_back``), a traceback's frame (``tb_frame``) and code objects (``co_*``).
#: From a frame's builtins any module can be imported, so these count as banned like
#: ``__class__`` (bug fixes 4b).
_INTERPRETER_ATTRIBUTE = re.compile(r"^(f|gi|cr|ag|tb|co)_[a-z]")
#: Modules an existing test file may import that a new or changed test file does not get by
#: that: they start programs, open connections or files, or reach the interpreter.
_NOT_INHERITED = frozenset(
    {"subprocess", "socket", "ctypes", "importlib", "os", "sys", "builtins", "inspect", "types", "gc",
     "pickle", "marshal", "shutil", "tempfile", "io", "multiprocessing", "pty", "signal", "runpy",
     "code", "codeop", "mmap", "fcntl", "resource", "pydoc", "traceback",
     "concurrent", "concurrent.futures", "http.server", "urllib.request", "ssl", "select", "selectors"}
)  # fmt: skip
_BANNED_ATTRIBUTES = frozenset(
    {"write_text", "write_bytes", "unlink", "rmdir", "rmtree", "chmod", "symlink_to", "hardlink_to",
     "touch", "mkdir", "rename", "system", "popen", "spawn", "fork", "kill", "putenv", "environb",
     "open", "walk", "glob", "rglob", "iterdir", "home", "expanduser",
     # typing.ForwardRef.evaluate (Python 3.14) runs text as code, like _evaluate.
     "evaluate",
     # asyncio and its event loop: programs, sockets and threads (bug fixes 4b).
     "create_subprocess_exec", "create_subprocess_shell", "subprocess_exec", "subprocess_shell",
     "open_connection", "open_unix_connection", "start_server", "start_unix_server",
     "create_connection", "create_server", "create_unix_connection", "create_unix_server",
     "create_datagram_endpoint", "connect_read_pipe", "connect_write_pipe", "sock_connect",
     "run_in_executor", "to_thread", "set_default_executor",
     # threading: a trace or profile function is handed every frame.
     "settrace", "setprofile", "settrace_all_threads", "setprofile_all_threads"}
)  # fmt: skip
#: Modules the guard imports itself to see what they hold (all of them harmless to import).
_LOOK_INSIDE = frozenset(
    {"os", "re", "typing", "datetime", "json", "dataclasses", "base64", "pathlib", "urllib.parse", "httpx"}
)
#: Names that are modules, for packages the guard cannot import (bs4, the SDK, adapters).
_MODULE_NAMES = frozenset(sys.stdlib_module_names) | {
    "httpx", "httpcore", "h11", "h2", "anyio", "sniffio", "certifi", "idna", "bs4", "soupsieve",
    "courier_adapter_sdk", "adapters", "tests", "pytest", "structlog", "pydantic", "aio_pika",
    "aiormq", "redis", "yaml", "jsonschema", "referencing", "playwright",
    # bs4's and the SDK's own modules
    "element", "builder", "dammit", "formatter", "filter", "css", "diagnose", "exceptions",
    "http", "contracts", "credentials", "context", "fence", "worker", "runner", "sessions",
    "testing", "topology", "interventions", "errors", "base", "config", "adapter", "parser",
    "india", "tables", "adapter_support",
    # the SDK's contracts package
    "envelope", "job", "result", "intervention",
}  # fmt: skip
#: What a type annotation may be made of. Without ``from __future__ import annotations`` Python
#: runs annotations, so one with a call (``x: httpx.AsyncClient().get(url)``) would run code
#: the rules below let pass in annotations (bug fixes 4b).
_ANNOTATION_PARTS = (
    ast.Name, ast.Attribute, ast.Subscript, ast.Constant, ast.Tuple, ast.List, ast.BinOp, ast.BitOr,
    ast.expr_context,
)  # fmt: skip
#: Public names that evaluate text as code, or build classes from text.
_EVALUATING = frozenset(
    {("typing", "get_type_hints"), ("typing", "ForwardRef"), ("typing", "evaluate_forward_ref"),
     ("typing", "get_overloads"), ("dataclasses", "make_dataclass")}
)  # fmt: skip
#: Copies every field of an object into a dict or tuple, private ones too (the context's
#: ``_resolver``): today the copy fails on a lock the logger holds, which is no rule (bug fixes 4b).
_COPYING_FIELDS = frozenset({("dataclasses", "asdict"), ("dataclasses", "astuple")})
#: What would let an adapter send requests around the worker's fence.
_OWN_CLIENTS = frozenset(
    {("httpx", name) for name in ("AsyncClient", "Client", "HTTPTransport", "AsyncHTTPTransport",
     "MockTransport", "WSGITransport", "ASGITransport", "request", "get", "post", "put", "patch",
     "delete", "head", "options", "stream")}
    | {("courier_adapter_sdk.http", "new_client"), ("courier_adapter_sdk", "new_client")}
)  # fmt: skip
#: Hosts a test may name besides the provider's own: reserved names that lead nowhere.
_TEST_ONLY_HOSTS = ("example", "example.com", "example.org", "example.net", "test", "invalid", "localhost")


#: Objects hold modules under public names (bs4's ``soup.css.api.cm.re.enum.bltns`` is the
#: builtins module), so no attribute may be named like a standard module, nor like a builtin
#: that opens a door (``.eval``). Except names that are ordinary methods too (``response.json()``,
#: ``ctx.http()``, ``loop.time()``, ``soup.select()``, ``tag.string``, ``dict.copy()``) and
#: lead to harmless modules (bug fixes 4b).
_MODULE_ATTRIBUTES = frozenset(sys.stdlib_module_names) - {
    "http", "time", "json", "re", "string", "select", "copy", "token", "abc", "datetime"
} | {"bltns"} | {
    # The packages an adapter may import and the SDK's modules: one file's imports are
    # attributes of its module (``parser.http.fence``), so they are not reached that way.
    "httpx", "httpcore", "h11", "anyio", "sniffio", "certifi", "idna", "bs4", "soupsieve",
    "structlog", "pytest", "courier_adapter_sdk", "adapters", "india", "tables", "fence",
    "new_client", "base", "config", "context", "contracts", "errors",
    "interventions", "runner", "sessions", "testing", "topology", "worker", "adapter_support",
}  # fmt: skip
#: Attribute names that are module names too but may be used (ordinary methods): they still
#: may not be imported from the adapter's own files (``from .parser import http``).
#: (``ctx.credentials()``: the SDK's credentials module is an allowed import anyway.)
_METHOD_LIKE_MODULES = frozenset(
    {"http", "time", "json", "re", "string", "select", "copy", "token", "abc", "datetime", "credentials"}
)
_BUILTIN_ATTRIBUTES = frozenset(
    {"eval", "exec", "globals", "locals", "vars", "getattr", "setattr", "delattr", "breakpoint",
     "memoryview", "help",
     # http.client, reached through the http module: connections the fence does not see.
     "HTTPConnection", "HTTPSConnection", "urlopen"}
)  # fmt: skip


def _attribute_refused(name: str) -> bool:
    """Whether code may not read or write attribute ``name`` of anything."""
    return (
        name.startswith("__")
        or name in _BANNED_ATTRIBUTES
        or name in _MODULE_ATTRIBUTES
        or name in _BUILTIN_ATTRIBUTES
        or bool(_INTERPRETER_ATTRIBUTE.match(name))
    )


#: Private names of what an adapter can reach: the SDK's objects (the fence, the context's
#: credential resolver), httpx's and httpcore's clients, transports and answers, and typing's
#: ForwardRef (whose ``_evaluate`` runs text as code). None may be used, not even on ``self``:
#: a method can be called with any object as ``self`` (``Helper.peek(client)``).
#: tests/test_guard.py checks that the list still covers those objects. ``_transport`` is not
#: in it: the adapters name their own transport so, and through a client it leads only to the
#: SDK's fenced transport, whose own private names are listed (bug fixes 4b).
_PRIVATE_OF_OTHERS = frozenset(
    {"_CookieCompatRequest", "_CookieCompatResponse", "_leads_inside", "_MutableMapping__marker", "_abc_impl",
     "_accept", "_aead", "_assign_requests_to_connections", "_auth", "_base_url", "_build_auth",
     "_build_redirect_request", "_build_request_auth", "_call_adapter", "_cipher", "_client", "_clock",
     "_close", "_close_connections", "_close_quietly", "_closing", "_connections", "_content",
     "_cookies", "_decoder", "_deeper_than", "_default_encoding", "_defaults", "_done",
     "_encoded_size", "_encoding", "_enforce_trailing_slash", "_envelope", "_evaluate", "_event_hooks",
     "_exchange", "_execute", "_exit", "_exit_process", "_failed_fields", "_fence", "_fields",
     "_finished", "_format", "_format_timestamp", "_get_content_decoder", "_get_proxy_map",
     "_hard_exit", "_headers", "_http1", "_http2", "_identity", "_init_proxy_transport",
     "_init_transport", "_inner", "_installed", "_keepalive_expiry", "_keys", "_lease",
     "_lease_lifetime_s", "_leases", "_list", "_local", "_local_address", "_main", "_mark_reported",
     "_max_connections", "_max_keepalive_connections", "_merge_cookies", "_merge_headers",
     "_merge_queryparams", "_merge_url", "_message", "_mounts", "_named", "_network_backend",
     "_num_bytes_downloaded", "_optional_thread_lock", "_ordered", "_outcome_rules", "_params",
     "_parse_job", "_parse_timestamp", "_pause", "_pool", "_post", "_prefix", "_prepare", "_producer",
     "_proxy", "_publish_intervention", "_publish_result", "_publish_started", "_redirect_headers",
     "_redirect_method", "_redirect_stream", "_redirect_url", "_redis", "_release_lease", "_reopen",
     "_reopening", "_reported", "_request", "_requests", "_resolver", "_retries", "_run",
     "_send_handling_auth", "_send_handling_redirects", "_send_single_request", "_session",
     "_sessions", "_set_timeout", "_sleep_or_stop", "_slots", "_socket_options", "_ssl_context",
     "_stack", "_state", "_stopping", "_take_lease", "_tasks", "_timeout", "_timeout_s",
     "_transport_for_url", "_trust_env", "_uds", "_unreachable", "_uri_reference", "_used", "_user",
     "_without_lone_surrogates"}
)  # fmt: skip


_SELF_MATCHING = frozenset(
    {"bool", "bytearray", "bytes", "dict", "float", "frozenset", "int", "list", "set", "str", "tuple"}
)


def _check_private_use(tree: ast.AST, path: str, kind: str) -> None:
    """A private attribute (``x._name``) only as ``self._name`` inside a method, of a name this
    file gives itself (``self._name = ...``, ``def _name``), never one of ``_PRIVATE_OF_OTHERS``;
    and ``self`` names nothing but a method's own object (bug fixes 4b). A test may also call
    ``ctx._close``. Without this, ``typing.get_args(...)[0]._evaluate(...)`` ran any code and
    ``ctx.http()._transport._fence.trusted.add(...)`` opened the fence."""
    methods_self: set[int] = set()
    own: set[str] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.ClassDef):
            for item in node.body:
                if isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef)):
                    if item.name.startswith("_"):
                        own.add(item.name)
                    static = any(
                        isinstance(d, ast.Name) and d.id in ("staticmethod", "classmethod")
                        for d in item.decorator_list
                    )
                    first = [*item.args.posonlyargs, *item.args.args][:1]
                    if first and first[0].arg == "self" and not static:
                        methods_self.add(id(first[0]))
                elif isinstance(item, (ast.Assign, ast.AnnAssign)):
                    targets = item.targets if isinstance(item, ast.Assign) else [item.target]
                    own |= {t.id for t in targets if isinstance(t, ast.Name) and t.id.startswith("_")}
        elif (
            isinstance(node, ast.Attribute)
            and isinstance(node.ctx, ast.Store)
            and isinstance(node.value, ast.Name)
            and node.value.id == "self"
        ):
            own.add(node.attr)
    for node in ast.walk(tree):
        where = f"{path}:{getattr(node, 'lineno', '?')}"
        bound: list[str] = []
        if isinstance(node, ast.arg) and id(node) not in methods_self:
            bound = [node.arg]
        elif isinstance(node, ast.Name) and not isinstance(node.ctx, ast.Load):
            bound = [node.id]
        elif isinstance(node, ast.alias):
            bound = [node.asname or node.name.split(".")[0]]
        elif isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
            bound = [node.name]
        elif isinstance(node, (ast.ExceptHandler, ast.MatchAs, ast.MatchStar)):
            bound = [node.name or ""]
        elif isinstance(node, ast.MatchMapping):
            bound = [node.rest or ""]
        elif type(node).__name__ in ("TypeVar", "ParamSpec", "TypeVarTuple"):
            bound = [str(getattr(node, "name", ""))]
        if "self" in bound:
            raise Rejected(f"{where}: 'self' names a method's own object only (its first parameter)")
        if isinstance(node, ast.Attribute) and node.attr.startswith("_"):
            on_self = isinstance(node.value, ast.Name) and node.value.id == "self"
            if kind == "test" and node.attr == "_close":
                continue
            if not on_self or node.attr not in own or node.attr in _PRIVATE_OF_OTHERS:
                raise Rejected(f"{where}: '.{node.attr}' may not be used (a private name: only self's own)")


class Rejected(Exception):
    """The proposal breaks a rule. The text says which, and is safe to show the model."""


@dataclass(frozen=True)
class ProposedFile:
    path: str
    content: str


#: Adapters the AI may never change. ``dummy`` is started by the SDK's broker tests, which the
#: automatic update runs on the deploy host with the Engine's RabbitMQ account
#: (``deploy_gate.HOST_TESTS``); code the AI wrote must never run there.
PROTECTED = frozenset({"dummy"})


def valid_key(key: str) -> bool:
    return bool(_KEY.match(key))


def test_paths(key: str) -> tuple[str, str]:
    """The adapter's test file, and the file that collects tests added by repairs."""
    return f"{TESTS}/test_{key}_adapter.py", f"{TESTS}/test_{key}_repairs.py"


def kind_of(path: str, key: str) -> str | None:
    """``"adapter"``, ``"test"`` or ``None`` when the model may not write this path."""
    if path in test_paths(key):
        return "test"
    prefix = f"{ADAPTERS}/{key}/"
    if path.startswith(prefix) and _MODULE_FILE.match(path[len(prefix) :]):
        return "adapter"
    return None


#: How the worker's fence reads the hosts of a file: a copy of courier_adapter_sdk.fence._ORIGIN
#: (tests/test_guard.py checks it is the same), and the reading of a fence from before it skipped
#: a user part. Whatever either finds must be approved too, so the guard and the fence never
#: disagree on what a file names (bug fixes 4b).
FENCE_ORIGIN = re.compile(r"https?://(?:[^/?#@\s\"'<>]*@)?([A-Za-z0-9.-]+|\[[0-9a-fA-F:]+\])(?::(\d{1,5}))?")
_OLDER_FENCE_ORIGIN = re.compile(r"https?://([A-Za-z0-9.-]+|\[[0-9a-fA-F:]+\])(?::(\d{1,5}))?")


def _host_of(authority: str) -> str:
    """``host:port`` or ``[v6]:port`` -> the host, lower-case, without brackets."""
    if authority.startswith("["):
        return authority[1:].split("]", 1)[0].lower()
    return authority.split(":")[0].lower()


def hosts_in(source: str) -> set[str]:
    """Hosts of the web addresses written in a piece of code, as either reading takes them."""
    after_user = {_host_of(authority.rsplit("@", 1)[-1]) for authority in _URL.findall(source)}
    as_the_fence = {host.lower().strip("[]") for host, _ in FENCE_ORIGIN.findall(source)}
    as_the_fence |= {host.lower().strip("[]") for host, _ in _OLDER_FENCE_ORIGIN.findall(source)}
    return (after_user | as_the_fence) - {""}


def _module_allowed(module: str, allowed: frozenset[str], key: str, kind: str) -> bool:
    if kind == "test" and (module == f"adapters.{key}" or module.startswith(f"adapters.{key}.")):
        return True
    # Exact names only: allowing a package must not allow everything inside it.
    return module in allowed


_NAT64 = (ipaddress.ip_network("64:ff9b::/96"), ipaddress.ip_network("64:ff9b:1::/48"))
_COMPATIBLE = ipaddress.ip_network("::/96")


def _local(host: str) -> bool:
    """As the fence decides it (courier_adapter_sdk.fence._local and _leads_inside): a name or
    address inside (localhost, a private address, an IPv4 one written as IPv6 …)."""
    if host == "localhost" or host.endswith((".localhost", ".local", ".internal")):
        return True
    try:
        address = ipaddress.ip_address(host)
    except ValueError:
        return False
    if isinstance(address, ipaddress.IPv6Address):
        embedded = address.ipv4_mapped or address.sixtofour or (address.teredo[1] if address.teredo else None)
        if embedded is None and (any(address in net for net in _NAT64) or address in _COMPATIBLE):
            embedded = ipaddress.IPv4Address(int(address) & 0xFFFFFFFF)
        if embedded is not None and (not embedded.is_global or not address.is_global):
            return True
    return not address.is_global


def local_origins_in(source: str) -> set[tuple[str, int | None]]:
    """(host, port) of the addresses inside that a text names, as either fence reading takes
    them. The fence lets a local address through only on the port written with it, so it is
    the pair that must be approved, not the host (bug fixes 4b)."""
    pairs = FENCE_ORIGIN.findall(source) + _OLDER_FENCE_ORIGIN.findall(source)
    return {
        (host.lower().strip("[]"), int(port) if port else None)
        for host, port in pairs
        if _local(host.lower().strip("[]"))
    }


def _host_allowed(host: str, allowed: set[str], kind: str) -> bool:
    if host in allowed:
        return True
    return kind == "test" and (host in _TEST_ONLY_HOSTS or host.endswith((".example", ".test", ".invalid")))


def _is_module(module: str, name: str) -> bool:
    """Whether ``module.name`` is itself a module (``typing.sys``: yes)."""
    if module in _LOOK_INSIDE:
        try:
            return isinstance(getattr(importlib.import_module(module), name, None), types.ModuleType)
        except ImportError:
            pass
    return name in _MODULE_NAMES


def _annotation_nodes(tree: ast.AST) -> set[int]:
    """The ids of every node inside a type annotation: naming a class there calls nothing."""
    roots: list[ast.expr] = []
    for node in ast.walk(tree):
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            arguments = node.args
            every = [*arguments.posonlyargs, *arguments.args, *arguments.kwonlyargs]
            every += [a for a in (arguments.vararg, arguments.kwarg) if a is not None]
            roots += [a.annotation for a in every if a.annotation is not None]
            if node.returns is not None:
                roots.append(node.returns)
        elif isinstance(node, ast.AnnAssign):
            roots.append(node.annotation)
    return {id(inner) for root in roots for inner in ast.walk(root)}


def _check_module_use(tree: ast.AST, path: str, allowed: frozenset[str], kind: str) -> None:
    """Of an imported module, only its public names; no module it holds, unless that module may
    be imported itself; nothing that evaluates text; nothing assigned to it; and an adapter
    makes no HTTP client of its own."""
    modules: dict[str, str] = {}  # local name -> module
    names: dict[str, tuple[str, str]] = {}  # local name -> (module, name) taken from it
    for node in ast.walk(tree):
        where = f"{path}:{getattr(node, 'lineno', '?')}"
        if isinstance(node, ast.Import):
            for alias in node.names:
                if alias.asname:
                    modules[alias.asname] = alias.name
                else:
                    modules[alias.name.split(".")[0]] = alias.name.split(".")[0]
        elif isinstance(node, ast.ImportFrom) and node.level == 0 and node.module:
            for alias in node.names:
                if alias.name == "*":
                    raise Rejected(f"{where}: 'import *' may not be used")
                if alias.name.startswith("_") and node.module != "__future__":
                    raise Rejected(f"{where}: '{alias.name}' is private to {node.module}")
                dotted = f"{node.module}.{alias.name}"
                local = alias.asname or alias.name
                if dotted in allowed:
                    modules[local] = dotted
                elif _is_module(node.module, alias.name):
                    raise Rejected(
                        f"{where}: '{alias.name}' is a module; it may not be taken from {node.module}"
                    )
                elif (node.module, alias.name) in _EVALUATING:
                    raise Rejected(f"{where}: '{alias.name}' evaluates text as code")
                elif kind == "adapter" and alias.name == "new_client":
                    raise Rejected(f"{where}: an adapter makes its requests with ctx.http(), not new_client")
                else:
                    names[local] = (node.module, alias.name)

    def module_of(node: ast.expr) -> str | None:
        if isinstance(node, ast.Name):
            return modules.get(node.id)
        if isinstance(node, ast.Attribute):
            base = module_of(node.value)
            if base is not None and f"{base}.{node.attr}" in allowed:
                return f"{base}.{node.attr}"
        return None

    def root(node: ast.expr) -> ast.expr:
        while isinstance(node, (ast.Attribute, ast.Subscript, ast.Call)):
            node = node.func if isinstance(node, ast.Call) else node.value
        return node

    in_annotation = _annotation_nodes(tree)
    for node in ast.walk(tree):
        if id(node) in in_annotation and (
            not isinstance(node, _ANNOTATION_PARTS)
            or (isinstance(node, ast.BinOp) and not isinstance(node.op, ast.BitOr))
        ):
            raise Rejected(
                f"{path}:{getattr(node, 'lineno', '?')}: a type annotation names types only "
                f"(no {type(node).__name__.lower()} in it)"
            )
    attribute_bases = {id(node.value) for node in ast.walk(tree) if isinstance(node, ast.Attribute)}
    for node in ast.walk(tree):
        where = f"{path}:{getattr(node, 'lineno', '?')}"
        if (
            isinstance(node, ast.Name)
            and node.id in modules
            and isinstance(node.ctx, ast.Load)
            and id(node) not in attribute_bases
            and id(node) not in in_annotation
        ):
            # Under another name (h = httpx, f(httpx), [httpx]) no rule here would see it.
            raise Rejected(f"{where}: the module '{node.id}' may only be used as {node.id}.<name>")
        if isinstance(node, (ast.Attribute, ast.Subscript)) and not isinstance(node.ctx, ast.Load):
            # Patching a library (httpx.AsyncClient.send = ...) changes what the SDK relies on.
            base = root(node)
            if isinstance(base, ast.Name) and (base.id in modules or base.id in names):
                raise Rejected(f"{where}: nothing may be assigned to or deleted from what {base.id} holds")
        used: tuple[str, str] | None = None
        if isinstance(node, ast.Attribute) and (module := module_of(node.value)) is not None:
            if not isinstance(node.ctx, ast.Load):
                raise Rejected(f"{where}: nothing may be assigned to or deleted from {module}")
            if node.attr.startswith("_"):
                raise Rejected(f"{where}: '{module}.{node.attr}' is private")
            if f"{module}.{node.attr}" not in allowed and _is_module(module, node.attr):
                raise Rejected(f"{where}: '{module}.{node.attr}' is a module that may not be used")
            used = (module, node.attr)
        elif isinstance(node, ast.Name) and node.id in names:
            used = names[node.id]
        if used is None:
            continue
        if used in _EVALUATING:
            raise Rejected(f"{where}: '{used[0]}.{used[1]}' evaluates text as code")
        if used in _COPYING_FIELDS:
            raise Rejected(f"{where}: '{used[0]}.{used[1]}' reads private fields; name the fields you need")
        if kind == "adapter" and used in _OWN_CLIENTS and id(node) not in in_annotation:
            raise Rejected(
                f"{where}: an adapter makes its requests with ctx.http(), not with {used[0]}.{used[1]}"
            )


def imported_modules(source: str) -> frozenset[str]:
    """Absolute module names a piece of code imports ("" when it cannot be parsed)."""
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return frozenset()
    names: set[str] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            names.update(alias.name for alias in node.names)
        elif isinstance(node, ast.ImportFrom) and node.level == 0 and node.module:
            names.add(node.module)
    return frozenset(names)


def imported_modules_of_parts(before: dict[str, str], key: str) -> frozenset[str]:
    """What the adapter's existing test files import."""
    found: frozenset[str] = frozenset()
    for path in test_paths(key):
        found |= imported_modules(before.get(path, ""))
    return found


def check_python(
    file: ProposedFile,
    key: str,
    allowed_hosts: set[str],
    *,
    previous: str | None = None,
    allowed_origins: set[tuple[str, int | None]] | None = None,
) -> None:
    """Raises ``Rejected`` unless the file keeps every rule.

    ``previous`` is the file's current content, if it exists. What that version already
    imports, and the hosts it already names, were written or accepted by a person and stay
    allowed in this file; everything else in the new version must keep the rules.
    """
    kind = kind_of(file.path, key)
    if kind is None:
        raise Rejected(f"{file.path}: only the adapter's own files and its test file may be written")
    if len(file.content) > MAX_FILE_CHARS:
        raise Rejected(f"{file.path}: larger than {MAX_FILE_CHARS} characters")
    try:
        tree = ast.parse(file.content)
    except SyntaxError as error:
        raise Rejected(f"{file.path}: not valid Python (line {error.lineno})") from None
    imports = _TEST_IMPORTS if kind == "test" else _ADAPTER_IMPORTS
    if previous is not None:
        # "os" is never widened this way: its use is checked name by name below.
        imports = imports | (imported_modules(previous) - _NOT_INHERITED)
        allowed_hosts = allowed_hosts | hosts_in(previous)
    env_prefix = key.upper() + "_"
    # The worker's fence takes its hosts from the file's whole text, comments included
    # (Fence.for_adapter): an address in a comment would be let through it (bug fixes 4b).
    for host in sorted(hosts_in(file.content)):
        if not _host_allowed(host, allowed_hosts, kind):
            raise Rejected(f"{file.path}: the address of host '{host}' is not an approved host")
    if kind == "adapter":
        # An approved local host is not every port on it: 127.0.0.1:8090 is not 127.0.0.1:6379.
        approved = {(h.lower().strip("[]"), p) for h, p in allowed_origins or set()}
        approved |= local_origins_in(previous or "")
        for host, port in sorted(local_origins_in(file.content) - approved, key=str):
            shown = f"{host}:{port}" if port else host
            raise Rejected(
                f"{file.path}: the address {shown} is inside; only the ports already named may be used"
            )

    # The only permitted use of the name "os" is as the start of "os.environ".
    os_in_environ = {
        id(node.value)
        for node in ast.walk(tree)
        if isinstance(node, ast.Attribute) and isinstance(node.value, ast.Name) and node.attr == "environ"
    }

    _check_module_use(tree, file.path, imports, kind)
    _check_private_use(tree, file.path, kind)
    for node in ast.walk(tree):
        where = f"{file.path}:{getattr(node, 'lineno', '?')}"
        if kind == "adapter" and isinstance(node, ast.Attribute) and node.attr in ("format", "format_map"):
            # "{0._resolver}".format(ctx) reads attributes the guard does not see. f-strings are
            # checked like any other code.
            raise Rejected(f"{where}: str.format may not be used in an adapter; write an f-string")
        if kind == "adapter" and isinstance(node, ast.Name) and node.id == "type":
            # type(client)(...) would make a client the fence does not know of.
            raise Rejected(f"{where}: 'type' may not be used in an adapter")
        if isinstance(node, ast.Import):
            for alias in node.names:
                if not _module_allowed(alias.name, imports, key, kind):
                    raise Rejected(f"{where}: module '{alias.name}' may not be imported")
                if alias.name == "os" and alias.asname:
                    raise Rejected(f"{where}: 'os' may not be imported under another name")
        elif isinstance(node, ast.ImportFrom):
            if node.level == 0:
                if not _module_allowed(node.module or "", imports, key, kind):
                    raise Rejected(f"{where}: module '{node.module}' may not be imported")
                if node.module == "os" or (node.module or "").startswith("os."):
                    raise Rejected(f"{where}: write 'import os'; nothing may be imported from it")
            elif any(
                alias.name in _MODULE_ATTRIBUTES or alias.name in _METHOD_LIKE_MODULES for alias in node.names
            ):
                # What another file of the adapter imported is an attribute of its module.
                raise Rejected(f"{where}: a module may not be taken from the adapter's own files")
            elif kind == "adapter":
                # ``.parser`` is the adapter's own package; ``..india`` / ``..tables`` are shared.
                shared = node.module in ("india", "tables") if node.level == 2 else node.level == 1
                if not shared:
                    raise Rejected(f"{where}: only the adapter's own modules, ..india and ..tables")
            elif node.level != 1 or node.module != "adapter_support":
                raise Rejected(f"{where}: a test may import .adapter_support only, besides the adapter")
        elif isinstance(node, ast.Name) and (
            node.id in _BANNED_NAMES or (node.id.startswith("__") and node.id not in _DUNDER_NAMES)
        ):
            raise Rejected(f"{where}: '{node.id}' may not be used")
        elif isinstance(node, ast.Name) and node.id == "os" and id(node) not in os_in_environ:
            raise Rejected(f"{where}: of 'os' only os.environ.get may be used")
        elif isinstance(node, ast.Attribute):
            if _attribute_refused(node.attr):
                raise Rejected(f"{where}: '.{node.attr}' may not be used")
        elif isinstance(node, ast.MatchClass):
            # ``case object(gi_frame=frame)`` reads an attribute without a dot.
            for name in node.kwd_attrs:
                if _attribute_refused(name) or name.startswith("_"):
                    raise Rejected(f"{where}: '{name}' may not be read, in a pattern either")
            # ``case JobContext(_, …, resolver)`` reads attributes by position (__match_args__),
            # private ones too; only a builtin type's pattern (``str(x)``) is itself.
            if node.patterns and not (isinstance(node.cls, ast.Name) and node.cls.id in _SELF_MATCHING):
                raise Rejected(
                    f"{where}: a class pattern names what it reads ({ast.unparse(node.cls)}(field=x))"
                )
        elif isinstance(node, ast.Constant) and isinstance(node.value, (str, bytes)):
            text = node.value if isinstance(node.value, str) else node.value.decode("latin-1")
            for host in hosts_in(text):
                if not _host_allowed(host, allowed_hosts, kind):
                    raise Rejected(f"{where}: the address of host '{host}' is not an approved host")
        elif isinstance(node, (ast.Global, ast.Nonlocal)):
            raise Rejected(f"{where}: global and nonlocal may not be used")

    # os.environ may only be read, and only variables named after this adapter.
    for node in ast.walk(tree):
        if isinstance(node, ast.Attribute) and node.attr == "environ":
            ok = False
            for parent in ast.walk(tree):
                if (
                    isinstance(parent, ast.Call)
                    and isinstance(parent.func, ast.Attribute)
                    and parent.func.attr == "get"
                    and parent.func.value is node
                    and parent.args
                    and isinstance(parent.args[0], ast.Constant)
                    and isinstance(parent.args[0].value, str)
                    and parent.args[0].value.startswith(env_prefix)
                ):
                    ok = True
            if not ok:
                raise Rejected(
                    f"{file.path}:{node.lineno}: environment variables may only be read with "
                    f"os.environ.get('{env_prefix}...')"
                )


def _class_constant(source: str, name: str) -> str | None:
    """The text assigned to ``name`` in a class body of the module, e.g. ``version``."""
    for node in ast.walk(ast.parse(source)):
        if isinstance(node, ast.ClassDef):
            for item in node.body:
                target: ast.expr | None = None
                if isinstance(item, ast.AnnAssign):
                    target = item.target
                elif isinstance(item, ast.Assign) and len(item.targets) == 1:
                    target = item.targets[0]
                value = getattr(item, "value", None)
                if (
                    isinstance(target, ast.Name)
                    and target.id == name
                    and isinstance(value, ast.Constant)
                    and isinstance(value.value, str)
                ):
                    return value.value
    return None


def adapter_version(source: str) -> str | None:
    return _class_constant(source, "version")


def test_names(source: str) -> set[str]:
    return {
        node.name
        for node in ast.walk(ast.parse(source))
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.name.startswith("test_")
    }


def check_proposal(
    files: list[ProposedFile],
    key: str,
    allowed_hosts: set[str],
    *,
    before: dict[str, str],
    fixtures: list[str],
    origins: set[tuple[str, int | None]] | None = None,
) -> None:
    """Checks a whole proposal. ``before`` holds the current content of the adapter's files
    (empty for a new adapter); ``fixtures`` are file names the test file must use; ``origins``
    the (host, port) pairs approved besides those (a new courier's own address)."""
    if not valid_key(key):
        raise Rejected("the adapter key is not valid")
    if not files:
        raise Rejected("no files were proposed")
    if len(files) > MAX_FILES:
        raise Rejected(f"more than {MAX_FILES} files were proposed")
    paths = [file.path for file in files]
    if len(set(paths)) != len(paths):
        raise Rejected("a file was proposed twice")
    # A new test file of an adapter inherits what the adapter's existing tests already use.
    existing_tests = "\n".join(before.get(path, "") for path in test_paths(key))
    named = set().union(
        *(local_origins_in(text) for path, text in before.items() if path.startswith(ADAPTERS))
    )
    for file in files:
        previous = before.get(file.path)
        if previous is None and existing_tests.strip() and kind_of(file.path, key) == "test":
            previous = (
                "\n".join(f"import {name}" for name in sorted(imported_modules_of_parts(before, key)))
                + "\n"
                + "\n".join(f'"http://{host}/"' for host in sorted(hosts_in(existing_tests)))
            )
        check_python(file, key, allowed_hosts, previous=previous, allowed_origins=named | (origins or set()))

    after = {**before, **{file.path: file.content for file in files}}
    adapter_path = f"{ADAPTERS}/{key}/adapter.py"
    for needed in (adapter_path, f"{ADAPTERS}/{key}/__init__.py", f"{ADAPTERS}/{key}/__main__.py"):
        if needed not in after:
            raise Rejected(f"{needed} is missing")
    if not any(path in after for path in test_paths(key)):
        raise Rejected(f"{test_paths(key)[0]} is missing")
    adapter = after[adapter_path]
    if _class_constant(adapter, "key") != key:
        raise Rejected(f'{adapter_path}: the adapter class must have key = "{key}"')
    version = adapter_version(adapter)
    if version is None or not re.match(r"^\d+\.\d+\.\d+$", version):
        raise Rejected(f"{adapter_path}: the adapter class must have a version like 0.1.0")
    if adapter_path in before and adapter_version(before[adapter_path]) == version:
        raise Rejected(f"{adapter_path}: the version must be raised (it is still {version})")
    if "keep_evidence(" not in adapter:
        raise Rejected(f"{adapter_path}: call ctx.keep_evidence(response) before reading the answer")

    # The adapter's tests, in one or both of its test files, counted together.
    count = sum(len(test_names(after.get(path, ""))) for path in test_paths(key))
    count_before = sum(len(test_names(before.get(path, ""))) for path in test_paths(key))
    if count < max(3, count_before):
        raise Rejected(
            f"the adapter has {count} tests; it had {count_before} and needs at least "
            f"{max(3, count_before)} (fewer tests than before, or fewer than three)"
        )
    # An existing test file may be corrected (a test that expected the old failure has to
    # change, and may get a truer name) but never thinned out.
    for path in test_paths(key):
        had, has = len(test_names(before.get(path, ""))), len(test_names(after.get(path, "")))
        if has < had:
            raise Rejected(f"{path} had {had} tests and would have {has}: existing tests were removed")
    # The fixture's name must be in a string of the tests, not only in a comment (bug fixes 4b).
    strings = [
        node.value
        for path in test_paths(key)
        for node in ast.walk(ast.parse(after.get(path, "")))
        if isinstance(node, ast.Constant) and isinstance(node.value, str)
    ]
    for name in fixtures:
        # By its name without the ending too: test files often have a helper that adds it.
        if not any(name.rsplit(".", 1)[0] in text for text in strings):
            raise Rejected(f"the tests must test the adapter against the fixture file {name}")
