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
  * of the environment only the adapter's own address may be read: ``<KEY>_BASE_URL``;
  * a test may not skip itself, mark itself to fail, end the run or use pytest's own objects.

How the work is structured (tests, fixtures, version, keep_evidence, number_examples) is not
a rule since 2026-12-09: ``structure_notes`` says it for the review, nothing is refused for it.

This is defence in depth, not a proof: see docs/phase-9.md for what it does not catch.
"""

from __future__ import annotations

import ast
import codecs
import contextlib
import importlib
import io
import ipaddress
import itertools
import math
import re
import sys
import tokenize
import tomllib
import types
import warnings
from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path

from . import psl

ADAPTERS = "workers/adapters"
TESTS = "workers/tests"
MAX_FILES = 8
MAX_FILE_CHARS = 60_000
_KEY = re.compile(r"^[a-z][a-z0-9]{0,29}$")
_MODULE_FILE = re.compile(r"^[a-z_][a-z0-9_]{0,40}\.py$")
_URL = re.compile(r"[a-zA-Z][a-zA-Z0-9+.-]*://([^/\s\"\'<>?#]*)")

#: The SDK's session key for a paused lookup's browser state (courier_adapter_sdk.sessions).
BROWSER_STATE_KEY = "_browser_state"
_ADAPTER_IMPORTS = frozenset(
    {"__future__", "os", "re", "typing", "datetime", "json", "dataclasses", "httpx", "bs4",
     "courier_adapter_sdk", "courier_adapter_sdk.http", "courier_adapter_sdk.contracts",
     "courier_adapter_sdk.credentials", "adapters.india", "adapters.tables",
     # Phase 8.3: ``Field`` for ``relogin_fields`` (the package exports the same names).
     "courier_adapter_sdk.interventions",
     # Phase 9 (A3 + A4): ``event``, ``undated_event`` and ``read_when`` read couriers' dates.
     "courier_adapter_sdk.dates"}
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
     "settrace", "setprofile", "settrace_all_threads", "setprofile_all_threads",
     # Playwright: a browser of one's own, outside the worker's fence and bubblewrap, or a page
     # script of one's own (Review_1 3d; adapters get a narrow Page, these are a second wall).
     "browser_type", "launch", "launch_persistent_context", "connect_over_cdp", "new_context",
     "new_cdp_session", "add_init_script", "expose_function", "expose_binding", "route_from_har",
     "eval_on_selector", "eval_on_selector_all", "wait_for_function", "set_extra_http_headers",
     "contexts", "pages", "unroute"}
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
    "india", "tables", "adapter_support", "dates", "botwall",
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
    "botwall",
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
    # DAF Phase 17: the worker's checks of itself.
    {"_about_this_worker", "_after_preflight", "_checked_once", "_environment", "_files_digest", "_finds",
     "_packages_digest", "_preflight", "_run_suite", "_start_page_of", "_suite_browser", "_suite_fence",
     "_suite_messages", "_suite_program", "_tell_engine", "_wanted", "_NEVER", "_browser_version",
     "_kill_browser", "_parent_of", "_own_browser", "_plain", "_read_page", "_structure_of"} |
    # DAF Phase 18: the stored login a worker gives when a task asks for a sign-in.
    {"_adapter_has_login", "_again_while_away", "_as_saved", "_fetch_login", "_login_given",
     "_person_signed_in", "_resolver_refused", "_stored_answer", "_with_stored_login",
     "_SIGN_IN_ROOM", "_sign_in_so_far"} |
    # DAF Phase 13: general tasks and the claim that keeps one from being begun twice.
    {"_finish", "_given", "_hand_over"} |  # DAF Phase 15: the files of a run
    # DAF Phase 16: the page's answers (Playwright's own objects) and the journal's evidence.
    {"_RUNG", "_adapter_code", "_budget_ms", "_by_hand_only", "_ends_at", "_leaves", "_not_from_the_page",
     "_on_rung", "_carried_fields", "_constant_values", "_in_page_answer", "_page_answers",
     "_past_return", "_reading_answers", "_run_candidate"} |
    {"_as_result", "_begin_once", "_once", "_scalar_inputs", "_too_deep", "_too_late"} |
    # DAF Phase 7: the journal v2 and the transport steps (an adapter that wrote them could
    # forge the miner's evidence or a probe's report).
    {"_add", "_bytes", "_fp", "_holds", "_journal_answer", "_journal_v2", "_key", "_lines", "_ms",
     "_name", "_note_attempt", "_own", "_param_values", "_part", "_precheck", "_scalar", "_seq",
     "_telemetry", "_third_party", "_transport_attempts", "_variant"} |
    # Review_1 part 3: the browser (its Playwright page, browser and driver lead out of the
    # fence: Playwright's own requests are sent by its driver, outside bubblewrap) and the
    # hiding of shipment details.
    {"_browser", "_lock", "_op", "_page", "_playwright", "_quoted", "_refuse", "_refused",
     "_started", "_stop", "_work", "_hidden", "_hide_location", "_at_once", "_send"} |
    # Review_1 part 2: saved logins (their store, key and digest: another organization's
    # signed-in state must stay out of an adapter's reach), relogin and login challenges.
    {"_asking_for_fields", "_checked_login", "_credential_ref", "_digest_of_login",
     "_fields_match_the_kind", "_forget_saved_login", "_login_digest", "_login_key", "_logins",
     "_name_key", "_raise_relogin", "_relogin_if_ended", "_resolved_digest", "_saved_log",
     "_saved_login_store", "_store_unreachable", "_stored_name", "_typed_by_person"} |
    # Audit 2026-12-04: the SDK's new evidence check, slot waiters, worker id check and call
    # spacing.
    {"_last_call_at", "_sendable", "_spaced", "_spacing", "_waiting", "_worker_id_fits"} |
    # Phase 6: the context's watch on moved addresses (an adapter must not fake a move).
    {"_moved_note", "_observe"} |
    # Phase 7: the SDK's tracking-number check.
    {"_forbidden", "_tracking_number"} |
    # DAF Phase 1: a run's value-fingerprint key (an adapter that read it could link a value
    # across runs) and its helpers.
    {"_run_fp_key", "_fp_words"} |
    # DAF Phase 3: the sign-out the SDK runs once (an adapter must not run it again or mark it
    # done) and the network journal (an adapter must not forge or read its lines).
    {"_cleanup_at_end", "_cleanup_before_result", "_journal_browser", "_journal_lines",
     "_logout_hook", "_masked_part", "_sign_out_once", "_sign_out_done", "_keep_session",
     "_cleanup_result", "_network_journal"} |
    # Phase 9 (A3 + A4, A19): the SDK's date reader and bot-wall check (the vendor markers
    # are lower-case words in its text).
    {"_date_is_a_whole_minute", "_exact_is_left_out", "_find_date", "_find_time", "_make",
     "_nearest_year", "_read", "_settings", "_time", "_twelve", "_without", "_year",
     "_incapsula_resource", "_pxcaptcha"} |
    # Phase 8.4: the browser state a paused lookup keeps (an adapter must not forge or read
    # it: cookies of another site planted for the resume) and its filter.
    {"_browser_state", "_browser_state_in", "_browser_contexts", "_browser_state_for_pause",
     "_under", "_cookie", "_origin", "_hosts", "_filtered_state", "_fits"} |
    # Bug fixes 6b: the login the context keeps and hides, and the size limit's parts.
    {"_broken", "_capped_coding", "_fit_after_hiding", "_hide_cloudflare", "_hide_event", "_hide_tail",
     "_cleanup_failed", "_ordinary_word_or_number",
     "_login_character_pattern", "_login_forms", "_login_hider", "_login_known", "_login_regex",
     "_login_unknown", "_login_value_pattern", "_login_values", "_named_entities", "_too_large",
     "_written_forms",
     "_CookieCompatRequest", "_CookieCompatResponse", "_leads_inside", "_MutableMapping__marker", "_abc_impl",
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


#: The shared modules beside the adapters' packages. A courier keyed "india" made the package
#: adapters/india/, which Python takes before adapters/india.py: every adapter importing
#: ..india got the AI's code (seventh review of 5a). The Engine refuses these keys too.
RESERVED_KEYS = frozenset({"india", "tables"})


#: Where the list of adapters people wrote is kept (``strict_adapters``).
ADAPTERS_PYPROJECT = "workers/pyproject.toml"


def strict_adapters(repo: Path) -> frozenset[str]:
    """The adapters people wrote and keep: ``[tool.courier-checks] strict-adapters`` of
    workers/pyproject.toml (a file the AI may never change, see deploy_gate). Their
    ruff, mypy --strict and tests stay required everywhere; every other adapter is written by
    the AI repair service, and for it those are notes (2026-12-09). An unreadable list counts
    as none (every adapter then judged as the AI's: their tests still run in CI)."""
    try:
        data = tomllib.loads((repo / ADAPTERS_PYPROJECT).read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError):
        return frozenset()
    listed = data.get("tool", {}).get("courier-checks", {}).get("strict-adapters", [])
    if not isinstance(listed, list):
        return frozenset()
    return frozenset(name for name in listed if isinstance(name, str) and _KEY.match(name))


def valid_key(key: str) -> bool:
    return bool(_KEY.match(key)) and key not in RESERVED_KEYS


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


#: A host name as the domain rule accepts it: plain labels, no wildcard, no placeholder.
_PLAIN_HOST = re.compile(r"(?=.{1,253}$)[a-z0-9-]{1,63}(\.[a-z0-9-]{1,63})+")


def _host_allowed(host: str, allowed: set[str], kind: str, domain: str | None = None) -> bool:
    if host in allowed:
        return True
    if kind == "test" and (host in _TEST_ONLY_HOSTS or host.endswith((".example", ".test", ".invalid"))):
        return True
    # Under the courier's approved domain (Phase 4): any host written out in full. A wildcard
    # (*.skyking.co) or a name inside is never one: the fence reads literal hosts only.
    return (
        domain is not None
        and _PLAIN_HOST.fullmatch(host) is not None
        and not _local(host)
        and psl.under(host, domain)
    )


#: The authority of an address written in code, up to where its path starts.
_AUTHORITY = re.compile(r"https?://([^/?#\s\"'<>]*)", re.IGNORECASE)


def _computed_host(text: str) -> bool:
    """Whether an address names its host with a wildcard or a placeholder (``*``, ``{}``,
    ``%s``): a host decided at run time, which no rule can check before it runs."""
    return any(any(c in authority for c in "*{}%") for authority in _AUTHORITY.findall(text))


def _check_computed_hosts(tree: ast.AST, path: str) -> None:
    """Refuses an address whose host is built at run time (Phase 4): an f-string with a value
    inside the host, a host ending in ``+`` (``"https://" + name``), or a wildcard. Only hosts
    written out in full can be checked against the courier's domain."""
    for node in ast.walk(tree):
        where = f"{path}:{getattr(node, 'lineno', '?')}"
        if isinstance(node, ast.JoinedStr):
            text = "".join(
                str(part.value) if isinstance(part, ast.Constant) else "{}" for part in node.values
            )
            if _computed_host(text):
                raise Rejected(f"{where}: an address's host must be written out in full, not computed")
        elif isinstance(node, ast.BinOp) and isinstance(node.op, (ast.Add, ast.Mod)):
            left, right = node.left, node.right
            # "https://api.skyking.co" + "/track" is a host written out; + name is not.
            path_follows = (
                isinstance(node.op, ast.Add)
                and isinstance(right, ast.Constant)
                and isinstance(right.value, str)
                and right.value.startswith(("/", "?", "#"))
            )
            if (
                isinstance(left, ast.Constant)
                and isinstance(left.value, str)
                and not path_follows
                and (
                    re.fullmatch(r"https?://[^/?#]*", left.value, re.IGNORECASE) or _computed_host(left.value)
                )
            ):
                raise Rejected(f"{where}: an address's host must be written out in full, not computed")
        elif isinstance(node, ast.Constant) and isinstance(node.value, str) and _computed_host(node.value):
            raise Rejected(f"{where}: an address's host must be written out in full, not a wildcard")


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
    relative = {
        alias.asname or alias.name
        for node in ast.walk(tree)
        if isinstance(node, ast.ImportFrom) and node.level > 0
        for alias in node.names
    }
    imported = _imported_aliases(tree, set(modules) | set(names) | relative)
    methods = {
        node.name: {
            item.name for item in node.body if isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef))
        }
        for node in ast.walk(tree)
        if isinstance(node, ast.ClassDef)
    }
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
            # Through another name (R = pytest.TestReport; R.outcome = ...) the rule above saw
            # nothing: a test file marked every failure passed (sixth review of 5a). So an
            # attribute is set only on self, and an item never in what came from an import,
            # however it was renamed.
            if isinstance(node, ast.Attribute) and not (
                isinstance(node.value, ast.Name) and node.value.id == "self"
            ):
                raise Rejected(f"{where}: attributes are set only as self.<name> = ... in a method")
            if isinstance(node, ast.Subscript) and isinstance(base, ast.Name) and base.id in imported:
                raise Rejected(f"{where}: items are set only in what this file made, not in {base.id}")
        if (
            isinstance(node, ast.Attribute)
            and isinstance(node.value, ast.Name)
            and node.attr in methods.get(node.value.id, ())
        ):
            # Class.method(anything) makes anything its self: a method setting self.x would
            # set it on a library's class.
            raise Rejected(f"{where}: methods are called on an object, not through {node.value.id}")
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


def _imported_aliases(tree: ast.AST, imported: set[str]) -> set[str]:
    """The imported names and every name bound, by assignment or as a loop variable, to what
    may be one of their objects (T = india.TABLE; for t in [india.TABLE]), transitively. A
    call's result is not counted: data = parse(page) is the adapter's own."""
    found = set(imported)

    def uses(value: ast.AST | None) -> bool:
        """Whether the value can be an imported object itself (a call's result is new)."""
        if isinstance(value, ast.Name):
            return value.id in found
        if isinstance(value, (ast.Attribute, ast.Subscript, ast.Starred, ast.NamedExpr)):
            return uses(value.value)
        if isinstance(value, (ast.List, ast.Tuple, ast.Set)):
            return any(uses(element) for element in value.elts)
        if isinstance(value, ast.Dict):
            return any(uses(element) for element in value.values)
        if isinstance(value, ast.IfExp):
            return uses(value.body) or uses(value.orelse)
        if isinstance(value, ast.BoolOp):
            return any(uses(element) for element in value.values)
        return False

    while True:
        before = len(found)
        for node in ast.walk(tree):
            pairs: list[tuple[ast.AST, ast.AST | None]] = []
            if isinstance(node, ast.Assign):
                pairs = [(target, node.value) for target in node.targets]
            elif isinstance(node, (ast.AnnAssign, ast.AugAssign, ast.NamedExpr)):
                pairs = [(node.target, node.value)]
            elif isinstance(node, (ast.For, ast.AsyncFor, ast.comprehension)):
                pairs = [(node.target, node.iter)]
            elif isinstance(node, (ast.With, ast.AsyncWith)):
                pairs = [(item.optional_vars, item.context_expr) for item in node.items if item.optional_vars]
            for target, value in pairs:
                if uses(value):
                    found.update(part.id for part in ast.walk(target) if isinstance(part, ast.Name))
        if len(found) == before:
            return found


def encoding_problem(data: bytes) -> str | None:
    """Why Python would not read ``data`` as the UTF-8 text the checks read, if it would not
    (bug fixes 6a). Every check parses the text; Python, importing the file, follows a
    ``# coding:`` line: with ``utf-7`` a line the checks see as a comment, ``# +AAo-import
    socket``, is code. Only plain UTF-8 is accepted: no other declared encoding, no byte order
    mark."""
    if data.startswith(codecs.BOM_UTF8):
        return "it starts with a byte order mark"
    try:
        data.decode("utf-8")
    except UnicodeDecodeError:
        return "it is not UTF-8"
    try:
        declared = tokenize.detect_encoding(io.BytesIO(data).readline)[0]
    except SyntaxError:
        return "it declares an encoding Python does not know"
    if codecs.lookup(declared).name != "utf-8":  # "utf8" and "UTF_8" are UTF-8 too
        return f"it declares the encoding {declared}; only UTF-8 is allowed"
    # What decides: Python's own reading of the bytes must be the text the checks read.
    # tokenize splits lines on LF only, Python on a lone CR too: "\r# coding: utf-7" passed
    # the lines above and was read as UTF-7 (found in review).
    if _syntax(data) != _syntax(data.decode("utf-8")):
        return "Python reads it in another encoding than the UTF-8 text checked (an encoding line?)"
    return None


def _syntax(source: str | bytes) -> str | None:
    """The syntax tree Python makes of ``source`` (bytes: decoded as Python decodes a file)."""
    with warnings.catch_warnings():
        warnings.simplefilter("ignore")  # an odd escape in a string is the guard's to judge
        try:
            return ast.dump(ast.parse(source))
        except (SyntaxError, ValueError):
            return None


#: Request headers whose values are the same for every request and no one's key (Phase 5).
_STANDARD_HEADERS = frozenset({
    "accept", "accept-language", "accept-encoding", "content-type", "user-agent", "referer", "origin",
    "x-requested-with", "cache-control", "pragma", "soapaction",
})  # fmt: skip
#: A run of characters a key is written in (base64, base64url, hex).
_KEY_RUN = re.compile(r"[A-Za-z0-9+/=_-]{24,}")
_HEX_RUN = re.compile(r"[0-9a-fA-F]{32,}")
_UUID = re.compile(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")
_ADDRESS_START = re.compile(r"[a-zA-Z][a-zA-Z0-9+.-]*://[^/?#\s\"'<>]*")
#: What makes a test's literal look invented, not copied from a courier.
_INVENTED_WORDS = ("fake", "test", "example", "invented", "dummy", "xxxx")
_LITERAL_HEADER = (
    "{where}: the value of header '{name}' is written into the code; fetch it from the courier on "
    "every lookup (or read it with ctx.credentials())"
)
_LITERAL_KEY = (
    "{where}: a literal that looks like a key or token is written into the code; fetch it from the "
    "courier on every lookup (or read it with ctx.credentials())"
)


def _entropy(text: str) -> float:
    counts: dict[str, int] = {}
    for char in text:
        counts[char] = counts.get(char, 0) + 1
    return -sum(n / len(text) * math.log2(n / len(text)) for n in counts.values())


def _jumps(letters: list[str]) -> int:
    """How often a run turns from a lower-case letter to a capital, or between a letter and a
    digit. A random key does at about four characters in ten; words written together
    (ConsignmentMTrack_WebSite_AuthNew) only where a word starts, two in ten at most."""
    count = 0
    for a, b in itertools.pairwise(letters):
        if (a.islower() and b.isupper()) or (a.isdigit() != b.isdigit()):
            count += 1
    return count


def _secret_like(text: str) -> bool:
    """Whether a literal holds a run that looks like a key: 24 characters or more of base64
    with high entropy, mixing cases and digits as random text does (``_jumps``), or 32 hex
    digits with six letters among them. An address's scheme and host are not measured.
    Shannon entropy alone also takes long names for keys (4.4 bits per character for SkyKing's
    own ConsignmentMTrack_WebSite_AuthNew)."""
    text = _ADDRESS_START.sub("/", text)
    for run in _KEY_RUN.findall(text):
        letters = [char for char in run if char.isascii() and char.isalnum()]
        classes = {char.islower() for char in letters if char.isalpha()} | {
            "digit" for char in letters if char.isdigit()
        }
        if (
            len(letters) >= 24
            and _entropy(run) >= 3.5
            and len(classes) >= 2
            and _jumps(letters) >= 0.3 * (len(letters) - 1)
        ):
            return True
    for run in _HEX_RUN.findall(text.replace("-", "")):
        if sum(char in "abcdefABCDEF" for char in run) >= 6:
            return True
    return False


def _form_field_name(text: str) -> bool:
    """An ASP.NET form field's or button's name (ctl00$Main$txtNo, __VIEWSTATE): the names are
    the page's machinery the adapter posts; their values are read from the page."""
    return "$" in text or "ctl00" in text or re.fullmatch(r"__[A-Z]+", text) is not None


def _header_dicts(tree: ast.AST) -> list[ast.Dict]:
    """Dicts that are a request's headers: ``headers={...}``, ``x.headers.update({...})`` and a
    name assigned ``{...}`` that a call then passes as ``headers=name`` (in the same function)."""
    found: list[ast.Dict] = []
    scopes: list[ast.AST] = [
        tree,
        *(n for n in ast.walk(tree) if isinstance(n, (ast.FunctionDef, ast.AsyncFunctionDef))),
    ]
    for scope in scopes:
        assigned: dict[str, list[ast.Dict]] = {}
        passed: set[str] = set()
        for node in ast.walk(scope):
            if isinstance(node, ast.Assign) and isinstance(node.value, ast.Dict):
                for target in node.targets:
                    if isinstance(target, ast.Name):
                        assigned.setdefault(target.id, []).append(node.value)
            elif isinstance(node, ast.AnnAssign) and isinstance(node.value, ast.Dict):
                if isinstance(node.target, ast.Name):
                    assigned.setdefault(node.target.id, []).append(node.value)
            elif isinstance(node, ast.Call):
                for keyword in node.keywords:
                    if keyword.arg == "headers":
                        if isinstance(keyword.value, ast.Dict):
                            found.append(keyword.value)
                        elif isinstance(keyword.value, ast.Name):
                            passed.add(keyword.value.id)
                func = node.func
                if (
                    isinstance(func, ast.Attribute)
                    and func.attr == "update"
                    and isinstance(func.value, ast.Attribute)
                    and func.value.attr == "headers"
                    and node.args
                    and isinstance(node.args[0], ast.Dict)
                ):
                    found.append(node.args[0])
        for name in passed:
            found += assigned.get(name, [])
    return found


def _constant_text(node: ast.AST | None) -> str | None:
    """The text of a literal: a string, or an f-string of constants only."""
    if isinstance(node, ast.Constant) and isinstance(node.value, str):
        return node.value
    if isinstance(node, ast.JoinedStr) and all(isinstance(part, ast.Constant) for part in node.values):
        return "".join(str(part.value) for part in node.values if isinstance(part, ast.Constant))
    return None


def _check_literal_secrets(tree: ast.AST, path: str, kind: str, previous: str | None) -> None:
    """No key is written into an adapter (Phase 5): a courier's key header gets a value the
    adapter fetches on every lookup (keys expire, and the repository is public), and no
    literal looks like a key. A test may hold invented-looking keys. What the file held before
    was accepted by a person and stays."""
    kept: set[str] = set()
    if previous is not None:
        with contextlib.suppress(SyntaxError, ValueError):
            kept = {
                node.value
                for node in ast.walk(ast.parse(previous))
                if isinstance(node, ast.Constant) and isinstance(node.value, str)
            }

    def refused_value(text: str) -> bool:
        if text in kept:
            return False
        if kind == "test":
            return _secret_like(text) and not any(word in text.lower() for word in _INVENTED_WORDS)
        return True

    pairs: list[tuple[ast.AST, ast.AST | None, ast.AST]] = []
    for headers in _header_dicts(tree):
        pairs += [
            (key, value, headers) for key, value in zip(headers.keys, headers.values, strict=False) if key
        ]
    for node in ast.walk(tree):
        if isinstance(node, ast.Assign):
            for target in node.targets:
                if (
                    isinstance(target, ast.Subscript)
                    and isinstance(target.value, ast.Attribute)
                    and target.value.attr == "headers"
                ):
                    pairs.append((target.slice, node.value, node))
    for key, value, at in pairs:
        name = _constant_text(key)
        if name is None or name.lower() in _STANDARD_HEADERS:
            continue
        text = _constant_text(value)
        if text is not None and refused_value(text):
            where = f"{path}:{getattr(value, 'lineno', getattr(at, 'lineno', '?'))}"
            raise Rejected(_LITERAL_HEADER.format(where=where, name=name))

    # Literals that look like a key, anywhere. A UUID-shaped form id as a dict's key or value is
    # the page's machinery (an ASP.NET or Salesforce form), not a secret.
    in_dicts: set[int] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Dict):
            in_dicts |= {id(part) for part in (*node.keys, *node.values) if part is not None}
    for node in ast.walk(tree):
        if not (isinstance(node, ast.Constant) and isinstance(node.value, str)):
            continue
        text = node.value
        if text in kept or not _secret_like(text):
            continue
        if _UUID.fullmatch(text) and id(node) in in_dicts:
            continue
        if _form_field_name(text):
            continue
        if kind == "test" and any(word in text.lower() for word in _INVENTED_WORDS):
            continue
        raise Rejected(_LITERAL_KEY.format(where=f"{path}:{getattr(node, 'lineno', '?')}"))


#: Calls that send a request to an address given as their first argument or ``url=``.
_REQUEST_CALLS = frozenset({"get", "post", "put", "patch", "request", "stream", "goto", "open_page"})
_QUOTERS = frozenset({"quote", "quote_plus"})
RAW_NUMBER_IN_URL = (
    "put the number in params=, data= or json=, or quote it with urllib.parse.quote(number, safe='')"
)


def _quoting_import(node: ast.ImportFrom) -> bool:
    """``from urllib.parse import quote, quote_plus``: text functions only (never the module,
    whose package leads to urllib.request), under their own names."""
    return node.module == "urllib.parse" and all(
        alias.name in _QUOTERS and alias.asname is None for alias in node.names
    )


#: Names that are an address or a part of one, never a tracking number, whatever words they
#: hold: TRACKING_URL, self.tracking_base, api_host, page_number (review of Phase 7.3: these
#: were refused although the number went in params=).
_NOT_A_NUMBER = re.compile(r"(?:url|urls|uri|base|host|hosts|path|endpoint|prefix|api)$|^page", re.IGNORECASE)


def _number_word(name: str) -> bool:
    """Whether a name says it holds a tracking number (not an address, not a constant)."""
    if name.isupper() or _NOT_A_NUMBER.search(name.strip("_")):
        return False
    low = name.lower()
    return "number" in low or "tracking" in low


def _names_a_number(node: ast.AST, tainted: frozenset[str] = frozenset()) -> bool:
    """Whether ``node`` is the tracking number as text, unquoted: ``request.tracking_number`` (or
    any name saying it is one), a job payload's ``["tracking_number"]``, a local name assigned
    from one (``tainted``, whatever it is called: awb, ref, n), the number changed by one of its
    own methods (``.strip()``, ``.upper()``) or ``str()``, or text built from any of these. A
    number passed to some other function (``parse(page, number)``) gives something else, and
    ``quote(number, safe='')`` is the quoted number."""
    if isinstance(node, ast.Name):
        return node.id in tainted or _number_word(node.id)
    if isinstance(node, ast.Attribute):
        return _number_word(node.attr)
    if isinstance(node, ast.Subscript):
        key = node.slice
        named = isinstance(key, ast.Constant) and isinstance(key.value, str) and _number_word(key.value)
        return named or _names_a_number(node.value, tainted)
    if isinstance(node, ast.Call):
        called = node.func
        if isinstance(called, ast.Attribute):
            if called.attr in _QUOTERS:
                return False
            if called.attr == "format":
                values = [*node.args, *(k.value for k in node.keywords)]
                return any(_names_a_number(v, tainted) for v in values)
            return _names_a_number(called.value, tainted)
        if isinstance(called, ast.Name) and called.id == "str" and node.args:
            return _names_a_number(node.args[0], tainted)
        return False
    if isinstance(node, ast.JoinedStr | ast.FormattedValue | ast.BinOp | ast.BoolOp | ast.IfExp | ast.Tuple):
        return any(_names_a_number(child, tainted) for child in ast.iter_child_nodes(node))
    return False


def _assignments(scope: ast.AST) -> list[tuple[list[str], ast.AST]]:
    """(target names, value) of every assignment in a function (or the module)."""
    found: list[tuple[list[str], ast.AST]] = []
    for node in ast.walk(scope):
        if isinstance(node, ast.Assign):
            targets = [n.id for t in node.targets for n in ast.walk(t) if isinstance(n, ast.Name)]
            found.append((targets, node.value))
        elif isinstance(node, ast.AnnAssign | ast.AugAssign) and node.value is not None:
            if isinstance(node.target, ast.Name):
                found.append(([node.target.id], node.value))
        elif isinstance(node, ast.NamedExpr):
            found.append(([node.target.id], node.value))
        elif isinstance(node, ast.For | ast.AsyncFor | ast.comprehension):
            targets = [n.id for n in ast.walk(node.target) if isinstance(n, ast.Name)]
            found.append((targets, node.iter))
    return found


def _tainted_names(scope: ast.AST) -> tuple[frozenset[str], frozenset[str]]:
    """(names holding a tracking number, names holding an address built with one) in a scope,
    followed through assignments until nothing changes."""
    assignments = _assignments(scope)
    tainted: set[str] = set()
    built: set[str] = set()
    changed = True
    while changed:
        changed = False
        frozen = frozenset(tainted)
        for targets, value in assignments:
            if _names_a_number(value, frozen):
                new = set(targets) - tainted
                if new:
                    tainted |= new
                    changed = True
                if _built_address(value) or (isinstance(value, ast.Name) and value.id in built):
                    built |= set(targets)
    return frozenset(tainted), frozenset(built)


def _built_address(node: ast.AST) -> bool:
    """An address made at run time: an f-string, ``+``, ``%`` or ``.format(...)``."""
    if isinstance(node, ast.JoinedStr):
        return True
    if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Add | ast.Mod):
        return True
    return isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute) and node.func.attr == "format"


# The no-replay lint (DAF v3 M3): the same rules as workers/no_replay_lint.py, kept in step
# by agent/tests/test_guard.py (the agent cannot import the workers' package).
_REPLAY_CALLS = frozenset({"reload", "go_back", "go_forward"})
_REPLAY_SCRIPTS = ("location.reload", "history.back", "history.forward", "history.go(")


def _replay_reads_url(node: ast.AST, tainted: set[str]) -> bool:
    for inner in ast.walk(node):
        if isinstance(inner, ast.Attribute) and inner.attr == "url":
            return True
        if isinstance(inner, ast.Name) and inner.id in tainted:
            return True
    return False


def _replay_scopes(tree: ast.AST) -> list[ast.AST]:
    """The module and each function: names are followed within one of them."""
    return [tree] + [
        n for n in ast.walk(tree) if isinstance(n, (ast.FunctionDef, ast.AsyncFunctionDef, ast.Lambda))
    ]


def _replay_own_nodes(scope: ast.AST) -> list[ast.AST]:
    """The nodes of ``scope`` outside the functions nested in it."""
    found: list[ast.AST] = []
    stack = list(ast.iter_child_nodes(scope))
    while stack:
        node = stack.pop()
        found.append(node)
        if not isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.Lambda)):
            stack.extend(ast.iter_child_nodes(node))
    return found


def _replay_tainted_names(nodes: list[ast.AST]) -> set[str]:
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
            if value is None or not _replay_reads_url(value, tainted):
                continue
            for target in targets:
                for name in ast.walk(target):
                    if isinstance(name, ast.Name):
                        tainted.add(name.id)
        if len(tainted) == before:
            return tainted


def _replay_text(node: ast.AST) -> str:
    return "".join(
        n.value for n in ast.walk(node) if isinstance(n, ast.Constant) and isinstance(n.value, str)
    )


def _replay_problems(tree: ast.AST, path: str) -> list[str]:
    """Every refused call in ``source``, as ``path:line: reason``. Best effort: it reads the
    code as written and does not follow values across functions or modules."""
    found: list[str] = []
    for scope in _replay_scopes(tree):
        nodes = _replay_own_nodes(scope)
        tainted = _replay_tainted_names(nodes)
        for node in nodes:
            if not isinstance(node, ast.Call):
                continue
            where = f"{path}:{node.lineno}"
            func = node.func
            if isinstance(func, ast.Name) and func.id == "getattr" and len(node.args) >= 2:
                name = node.args[1]
                if isinstance(name, ast.Constant) and name.value in _REPLAY_CALLS:
                    found.append(f"{where}: {name.value} sends a request again; start from the first page")
                continue
            if not isinstance(func, ast.Attribute):
                continue
            if func.attr in _REPLAY_CALLS:
                if (
                    func.attr == "reload"
                    and isinstance(func.value, ast.Name)
                    and func.value.id == "importlib"
                ):
                    continue
                found.append(f"{where}: {func.attr} sends a request again; start from the first page")
            elif func.attr in ("evaluate", "evaluate_handle", "add_init_script") and any(
                marker in _replay_text(arg) for arg in node.args for marker in _REPLAY_SCRIPTS
            ):
                found.append(f"{where}: the script sends a request again; start from the first page")
            elif func.attr == "goto":
                target = (
                    node.args[0]
                    if node.args
                    else next((k.value for k in node.keywords if k.arg == "url"), None)
                )
                if target is not None and _replay_reads_url(target, tainted):
                    found.append(
                        f"{where}: going to the current address loads the answer to a submission again; "
                        "start from the first page"
                    )
    return sorted(set(found), key=lambda line: (line.split(":")[0], int(line.split(":")[1])))


def _check_no_replay(tree: ast.AST, path: str) -> None:
    """Refuses a reload, going back or forward, or going to the current address: each could
    send a submission again. A lookup that must look again starts from its first page."""
    found = _replay_problems(tree, path)
    if found:
        raise Rejected(found[0])


def _check_raw_number_in_url(tree: ast.AST, path: str) -> None:
    """Refuses a tracking number put into an address unquoted (Phase 7): numbers now hold
    spaces, "#", "/", "?" and "&", which would cut the address or add parameters the courier
    reads differently. The HTTP client's params=/data=/json= or urllib.parse.quote encode it.

    The number is followed through each function's assignments (review of Phase 7.3): an
    address built in a variable first (``url = f"...{awb}"`` then ``get(url)``) and a number
    kept under any name (``awb = request.tracking_number``) are caught; an address constant
    such as TRACKING_URL or self.tracking_base is not a number."""
    scopes = [tree, *(n for n in ast.walk(tree) if isinstance(n, ast.FunctionDef | ast.AsyncFunctionDef))]
    for scope in scopes:
        tainted, built = _tainted_names(scope)
        for node in ast.walk(scope):
            if not isinstance(node, ast.Call) or not isinstance(node.func, ast.Attribute):
                continue
            if node.func.attr not in _REQUEST_CALLS:
                continue
            # request(method, url, ...) takes the address second.
            first = 1 if node.func.attr == "request" else 0
            addresses = list(node.args[first : first + 1])
            addresses += [k.value for k in node.keywords if k.arg == "url"]
            for address in addresses:
                raw = _built_address(address) and _names_a_number(address, tainted)
                if raw or (isinstance(address, ast.Name) and address.id in built):
                    raise Rejected(f"{path}:{node.lineno}: {RAW_NUMBER_IN_URL}")


def _check_step_constants(tree: ast.AST, path: str) -> None:
    """``Step(constants=...)`` says which values of a request stand in the code (DAF Phase 16).
    Anything computed there (a token of the page) would pass as explained when it is not."""
    for node in ast.walk(tree):
        renamed = isinstance(node, ast.alias) and node.name == "Step" and node.asname not in (None, "Step")
        changed = (
            isinstance(node, ast.Attribute)
            and node.attr == "constants"
            and not isinstance(node.ctx, ast.Load)
        )
        value = node.value if isinstance(node, ast.Assign | ast.AnnAssign | ast.NamedExpr) else None
        passed_on = "Step" in (getattr(value, "id", None), getattr(value, "attr", None))
        if renamed or passed_on or changed:
            raise Rejected(f"{path}:{getattr(node, 'lineno', 0)}: Step keeps its name and its constants")
        if not isinstance(node, ast.Call):
            continue
        func = node.func.value if isinstance(node.func, ast.Subscript) else node.func  # Step[dict](...)
        called = func.attr if isinstance(func, ast.Attribute) else getattr(func, "id", "")
        if called != "Step":
            continue
        # Its fourth place is constants too.
        said = [k.value for k in node.keywords if k.arg == "constants"] + node.args[3:4]
        unpacked = any(k.arg is None for k in node.keywords) or any(
            isinstance(a, ast.Starred) for a in node.args
        )
        written = all(
            isinstance(value, ast.Dict)
            and all(
                isinstance(part, ast.Constant) and isinstance(part.value, str)
                for part in [*value.keys, *value.values]
            )
            for value in said
        )
        if unpacked or not written:
            raise Rejected(
                f"{path}:{node.lineno}: Step(constants=...) is written out as fixed texts, "
                '{"lang": "en"}; a value read from the page does not belong there'
            )


def check_python(
    file: ProposedFile,
    key: str,
    allowed_hosts: set[str],
    *,
    previous: str | None = None,
    allowed_origins: set[tuple[str, int | None]] | None = None,
    domain: str | None = None,
) -> None:
    """Raises ``Rejected`` unless the file keeps every rule.

    ``domain``: the courier's approved registrable domain (Phase 4); a host under it written
    out in full is allowed besides ``allowed_hosts``.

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
        problem = encoding_problem(file.content.encode("utf-8"))
    except UnicodeEncodeError:
        problem = "it is not UTF-8"
    if problem is not None:
        raise Rejected(f"{file.path}: {problem}")
    try:
        tree = ast.parse(file.content)
    except SyntaxError as error:
        raise Rejected(f"{file.path}: not valid Python (line {error.lineno})") from None
    imports = _TEST_IMPORTS if kind == "test" else _ADAPTER_IMPORTS
    if previous is not None:
        # "os" is never widened this way: its use is checked name by name below.
        imports = imports | (imported_modules(previous) - _NOT_INHERITED)
        allowed_hosts = allowed_hosts | hosts_in(previous)
    # Only this one: with "<KEY>_" any variable, an adapter keyed "worker" read the worker's
    # token, broker password and session key (WORKER_TOKEN ...; 5a).
    env_name = key.upper() + "_BASE_URL"
    # The worker's fence takes its hosts from the file's whole text, comments included
    # (Fence.for_adapter): an address in a comment would be let through it (bug fixes 4b).
    for host in sorted(hosts_in(file.content)):
        if not _host_allowed(host, allowed_hosts, kind, domain):
            raise Rejected(f"{file.path}: the address of host '{host}' is not an approved host")
    if kind == "adapter":
        # Tests start their own servers on ports chosen at run time; they never reach a courier.
        _check_computed_hosts(tree, file.path)
        _check_raw_number_in_url(tree, file.path)
        _check_step_constants(tree, file.path)
        _check_no_replay(tree, file.path)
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
    _check_literal_secrets(tree, file.path, kind, previous)
    _check_browser_flag(tree, file.path)
    for node in ast.walk(tree):
        where = f"{file.path}:{getattr(node, 'lineno', '?')}"
        if kind == "adapter" and isinstance(node, ast.Attribute) and node.attr in ("format", "format_map"):
            # "{0._resolver}".format(ctx) reads attributes the guard does not see. f-strings are
            # checked like any other code.
            raise Rejected(f"{where}: str.format may not be used in an adapter; write an f-string")
        if (
            isinstance(node, ast.Constant) and isinstance(node.value, str) and BROWSER_STATE_KEY in node.value
        ) or (isinstance(node, ast.keyword) and node.arg == BROWSER_STATE_KEY):
            # Phase 8.4: the worker's key for a paused lookup's browser state, also as text
            # (session["_browser_state"] = ...): an adapter must not forge it.
            raise Rejected(f"{where}: '{BROWSER_STATE_KEY}' is the worker's own; an adapter may not name it")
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
            if node.level == 0 and _quoting_import(node):
                # Phase 7: what encodes a number for an address; plain text functions only.
                pass
            elif node.level == 0:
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
                shared = node.module in RESERVED_KEYS if node.level == 2 else node.level == 1
                if not shared:
                    raise Rejected(f"{where}: only the adapter's own modules, ..india and ..tables")
                if node.level == 2 and any(alias.name.startswith("_") for alias in node.names):
                    # What the shared helpers keep private (a table read by every adapter) is
                    # theirs alone (seventh review of 5a).
                    raise Rejected(f"{where}: a private name of ..{node.module} may not be imported")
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
                if not _host_allowed(host, allowed_hosts, kind, domain):
                    raise Rejected(f"{where}: the address of host '{host}' is not an approved host")
        elif isinstance(node, (ast.Global, ast.Nonlocal)):
            raise Rejected(f"{where}: global and nonlocal may not be used")

    # os.environ may only be read, and only the adapter's own address.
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
                    and parent.args[0].value == env_name
                ):
                    ok = True
            if not ok:
                raise Rejected(
                    f"{file.path}:{node.lineno}: of the environment only "
                    f"os.environ.get('{env_name}') may be read"
                )


#: What would let a test pass without running or without its check holding.
#: exit too: pytest.exit(returncode=0) ends the whole run with success (5a).
_SKIPPING = frozenset({"skip", "skipif", "xfail", "importorskip", "exit"})
#: pytest's items, hooks and plugins: a test that registers a plugin rewrote other tests'
#: results to passed (fifth review of 5a); with these it can neither make items nor reach the
#: plugin manager, the hooks or the options (where the report's path is).
_PYTEST_ITEMS = frozenset({
    "from_parent", "Function", "Item", "pytestconfig", "pluginmanager", "hookimpl", "hookspec",
    "ihook", "register", "option", "getfixturevalue",
})  # fmt: skip


def _check_tests_check(path: str, source: str) -> None:
    """What a test file may never do, wherever its tests run (the deploy gate and CI still run
    the tests that exist): skip a test or mark it to fail, make or change pytest's items, define
    a hook, or take pytest's own objects as fixtures. Whether each test checks something is a
    note (``test_notes``), no longer a rule (2026-12-09: tests are welcome, not required)."""
    tree = ast.parse(source)
    for node in ast.walk(tree):
        if isinstance(node, ast.Attribute) and node.attr in _SKIPPING:
            raise Rejected(f"{path}:{node.lineno}: tests may not be skipped or marked to fail ({node.attr})")
        # Making test items, or code that runs when the interpreter ends (after pytest's
        # summary): ways to swap the tests that run or to print a false summary (5a).
        if (isinstance(node, ast.Attribute) and node.attr in _PYTEST_ITEMS) or (
            isinstance(node, ast.Name) and node.id in _PYTEST_ITEMS
        ):
            raise Rejected(f"{path}:{node.lineno}: tests may not make or change pytest's test items")
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and (
            node.name == "__del__" or node.name.startswith("pytest_")
        ):
            raise Rejected(f"{path}:{node.lineno}: tests may not define {node.name} (a hook or exit code)")
        if isinstance(node, ast.arg) and node.arg in _PYTEST_ITEMS:
            raise Rejected(f"{path}:{node.lineno}: tests may not take the fixture {node.arg}")
        if isinstance(node, ast.ImportFrom) and any(alias.name in _SKIPPING for alias in node.names):
            raise Rejected(f"{path}:{node.lineno}: tests may not be skipped or marked to fail (import)")


def test_notes(path: str, source: str) -> list[str]:
    """Tests of ``source`` that check nothing (no assert on something computed, no
    pytest.raises): a note, never a rejection."""
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return [f"{path} is not valid Python"]
    return [
        f"{path}:{node.lineno}: {node.name} checks nothing (no assert on what the adapter returned)"
        for node in ast.walk(tree)
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef))
        and node.name.startswith("test")
        and not any(_checks(part) for part in _own_body(node))
    ]


def _own_body(function: ast.AST) -> list[ast.AST]:
    """The nodes of a function, not of the functions, classes and lambdas inside it (an assert
    in a function the test never calls checks nothing)."""
    found: list[ast.AST] = []
    pending = list(ast.iter_child_nodes(function))
    while pending:
        node = pending.pop()
        found.append(node)
        if not isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef, ast.Lambda)):
            pending.extend(ast.iter_child_nodes(node))
    return found


def _checks(node: ast.AST) -> bool:
    if isinstance(node, ast.Assert):
        # Not "assert True" or "assert 1 == 1": something the test computed must be in it.
        # Nor a tuple, list, set, dict or f-string: never false, whatever is in it.
        if isinstance(node.test, (ast.Tuple, ast.List, ast.Set, ast.Dict, ast.JoinedStr)):
            return False
        return any(
            isinstance(part, (ast.Name, ast.Attribute, ast.Call, ast.Subscript))
            for part in ast.walk(node.test)
        )
    if isinstance(node, (ast.With, ast.AsyncWith)):
        return any(
            isinstance(item.context_expr, ast.Call)
            and isinstance(item.context_expr.func, ast.Attribute)
            and item.context_expr.func.attr == "raises"
            and isinstance(item.context_expr.func.value, ast.Name)
            and item.context_expr.func.value.id == "pytest"
            for item in node.items
        )
    return False


def _used_strings(tree: ast.AST) -> list[ast.Constant]:
    """The string constants of ``tree`` except docstrings and strings standing alone."""
    # A statement that is only a string, f"page.json" too. A call standing alone uses its
    # strings: parse(fixture("page.json")) inside pytest.raises.
    alone = {
        id(part)
        for node in ast.walk(tree)
        if isinstance(node, ast.Expr) and isinstance(node.value, (ast.Constant, ast.JoinedStr))
        for part in ast.walk(node)
    }
    return [
        node
        for node in ast.walk(tree)
        if isinstance(node, ast.Constant) and isinstance(node.value, str) and id(node) not in alone
    ]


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


def _check_browser_flag(tree: ast.AST, path: str) -> None:
    """``uses_browser`` only as a class's literal ``True`` or ``False``: the service reads it
    from the text (worker image, trial) and the worker at run time; the two must agree."""
    literal: set[int] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.ClassDef):
            for item in node.body:
                target: ast.expr | None = item.target if isinstance(item, ast.AnnAssign) else None
                if isinstance(item, ast.Assign) and len(item.targets) == 1:
                    target = item.targets[0]
                value = getattr(item, "value", None)
                if (
                    isinstance(target, ast.Name)
                    and target.id == "uses_browser"
                    and isinstance(value, ast.Constant)
                    and isinstance(value.value, bool)
                ):
                    literal.add(id(target))
    for node in ast.walk(tree):
        named = (isinstance(node, ast.Name) and node.id == "uses_browser") or (
            isinstance(node, ast.Attribute) and node.attr == "uses_browser"
        )
        if named and isinstance(getattr(node, "ctx", None), (ast.Store, ast.Del)) and id(node) not in literal:
            raise Rejected(f"{path}: 'uses_browser' only as a class line '= True' or '= False'")
        if isinstance(node, ast.Constant) and node.value == "uses_browser":
            raise Rejected(f"{path}: 'uses_browser' only as a class line '= True' or '= False'")


def uses_browser(source: str) -> bool:
    """Whether an adapter class of the module says ``uses_browser = True`` (Review_1 part 3d):
    its worker then runs the browser image, and its trial gets a browser."""
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return False
    for node in ast.walk(tree):
        if isinstance(node, ast.ClassDef):
            for item in node.body:
                target: ast.expr | None = item.target if isinstance(item, ast.AnnAssign) else None
                if isinstance(item, ast.Assign) and len(item.targets) == 1:
                    target = item.targets[0]
                value = getattr(item, "value", None)
                if (
                    isinstance(target, ast.Name)
                    and target.id == "uses_browser"
                    and isinstance(value, ast.Constant)
                    and value.value is True
                ):
                    return True
    return False


def test_names(source: str) -> set[str]:
    return {
        node.name
        for node in ast.walk(ast.parse(source))
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and node.name.startswith("test_")
    }


def _used_by_new_test(after_tests: dict[str, str], before_names: set[str], name: str) -> bool:
    """Whether a test function that is new (its name is in neither test file before) uses
    the fixture ``name``: a string it uses itself holds the whole file name, with its ending,
    or it reads a module-level name whose value does. Docstrings, strings standing alone and
    functions inside the test do not count. Not the name without its ending: "delivered" or
    "sample" is in any test of a status."""
    for source in after_tests.values():
        tree = ast.parse(source)
        holding: set[str] = set()
        for statement in tree.body:
            if isinstance(statement, ast.Assign):
                value, targets = statement.value, statement.targets
            elif isinstance(statement, ast.AnnAssign) and statement.value is not None:
                value, targets = statement.value, [statement.target]
            else:
                continue
            if any(name in str(node.value) for node in _used_strings(value)):
                holding |= {target.id for target in targets if isinstance(target, ast.Name)}
        for node in ast.walk(tree):
            if (
                not isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef))
                or not node.name.startswith("test")
                or node.name in before_names
            ):
                continue
            own = {id(part) for part in _own_body(node)}
            if any(id(text) in own and name in str(text.value) for text in _used_strings(node)):
                return True
            if any(
                isinstance(part, ast.Name) and isinstance(part.ctx, ast.Load) and part.id in holding
                for part in _own_body(node)
            ):
                return True
    return False


def adapter_class_name(source: str, key: str) -> str | None:
    """The name of the class of ``source`` whose ``key`` is ``key`` (the one the worker and the
    trial run), or None."""
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return None
    for node in tree.body:
        if isinstance(node, ast.ClassDef) and _class_constant(ast.unparse(node), "key") == key:
            return node.name
    return None


def check_proposal(
    files: list[ProposedFile],
    key: str,
    allowed_hosts: set[str],
    *,
    before: dict[str, str],
    origins: set[tuple[str, int | None]] | None = None,
    domain: str | None = None,
) -> None:
    """The rules a proposal must keep (2026-12-09: security only; how the work is structured
    is the agent's choice, see ``structure_notes``). ``before`` holds the current content of
    the adapter's files (empty for a new adapter); ``origins`` the (host, port) pairs approved
    besides those (a new courier's own address).

    Every file keeps the code rules (``check_python``); the test files written keep the rules
    of ``_check_tests_check`` (the deploy gate still runs them); and adapter.py has the class
    with ``key = "<key>"`` that the worker and the trial run."""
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
        check_python(
            file,
            key,
            allowed_hosts,
            previous=previous,
            allowed_origins=named | (origins or set()),
            domain=domain,
        )
    # The test files this proposal writes (the others were written or reviewed by people).
    for proposed in files:
        if proposed.path in test_paths(key):
            _check_tests_check(proposed.path, proposed.content)
    after = {**before, **{file.path: file.content for file in files}}
    adapter_path = f"{ADAPTERS}/{key}/adapter.py"
    if adapter_path not in after:
        raise Rejected(f"{adapter_path} is missing: it holds the adapter class")
    if adapter_class_name(after[adapter_path], key) is None:
        raise Rejected(f'{adapter_path}: no adapter class has key = "{key}" (the worker looks for it)')


def structure_notes(
    files: list[ProposedFile],
    key: str,
    *,
    before: dict[str, str],
    fixtures: Sequence[str] = (),
    new_test_fixtures: Sequence[str] = (),
) -> list[str]:
    """What a reviewer may want to know about how the work is structured: no tests, tests
    that check nothing, a version that is not x.y.z or not raised, no keep_evidence, a fixture
    no test reads, number_examples changed by a repair. Never a reason to refuse the work
    (2026-12-09: the owner wants an adapter that fetches the data, however it is built). Only
    fixed words, paths and names: the notes go into the commit message."""
    notes: list[str] = []
    after = {**before, **{file.path: file.content for file in files}}
    adapter_path = f"{ADAPTERS}/{key}/adapter.py"
    adapter = after.get(adapter_path, "")
    try:
        ast.parse(adapter)
    except SyntaxError:
        return [f"{adapter_path} is not valid Python"]
    if adapter_path in before:
        from .scaffold import adapter_number_examples  # scaffold imports this module

        if adapter_number_examples(adapter) != adapter_number_examples(before[adapter_path]):
            notes.append(
                "number_examples changed in a repair: the Engine keeps the examples the courier was "
                "built with"
            )
    version = adapter_version(adapter)
    if version is None or not re.match(r"^\d+\.\d+\.\d+$", version):
        notes.append("the adapter's version is not of the form x.y.z")
    elif adapter_path in before and adapter_version(before[adapter_path]) == version:
        notes.append(f"the adapter's version was not raised (still {version})")
    if "keep_evidence(" not in "\n".join(t for p, t in after.items() if p.startswith(f"{ADAPTERS}/{key}/")):
        notes.append("the adapter keeps no evidence (ctx.keep_evidence) of the answers it reads")
    tests = {path: after[path] for path in test_paths(key) if path in after}
    count = sum(len(_test_names_or_none(text)) for text in tests.values())
    if not count:
        notes.append("the adapter has no tests")
    count_before = sum(len(_test_names_or_none(before.get(path, ""))) for path in test_paths(key))
    if count < count_before:
        notes.append(f"the adapter had {count_before} tests and now has {count}")
    for proposed in files:
        if proposed.path in test_paths(key):
            notes += test_notes(proposed.path, proposed.content)
    strings = []
    for text in tests.values():
        with contextlib.suppress(SyntaxError):
            strings += [str(node.value) for node in _used_strings(ast.parse(text))]
    for name in fixtures:
        if not any(name.rsplit(".", 1)[0] in text for text in strings):
            notes.append(f"no test reads the fixture {name}")
    if new_test_fixtures and tests:
        names_before = set().union(*(_test_names_or_none(before.get(path, "")) for path in test_paths(key)))
        with contextlib.suppress(SyntaxError):
            for name in new_test_fixtures:
                unread = f"no test reads the fixture {name}" in notes
                if not unread and not _used_by_new_test(tests, names_before, name):
                    notes.append(f"no new test reads the invented fixture {name}")
    return notes


def _test_names_or_none(source: str) -> set[str]:
    try:
        return test_names(source)
    except SyntaxError:
        return set()
