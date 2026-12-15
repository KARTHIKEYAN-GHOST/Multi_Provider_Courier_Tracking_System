"""Network journal v2 (DAF Phase 7, M14; spec 13 §5): one line per request and per answer of a
lookup, without a single value.

A request line names its fields (query, form or JSON body), each with the value's per-run
fingerprint (``value_fp.RunKey``: comparable inside this run only, unlinkable across runs) and
its shape (kind and length, never the value). An answer line names the JSON keys and hidden form
inputs it carried, fingerprinted the same way, so the miner can tell which later parameter came
from which earlier answer (parameter provenance, spec 14 §4.2). Addresses are templates: host,
and the path with value-like parts replaced (``{n}`` for numbers, ``{x}`` for other values); no
query, fragment, header or cookie value. Deny-listed fields (logins, codes, names, account
shapes) are ``h:REDACTED``.

Sent with every result (``metrics.journal``, at most ``MAX_LINES``), with the run's own
parameters fingerprinted by the same key (``metrics.run_params``). Recording never fails a
lookup.
"""

from __future__ import annotations

import hashlib
import json
import re
from typing import Any
from urllib.parse import parse_qsl, urlsplit

from .value_fp import RunKey

MAX_LINES = 100
MAX_FIELDS = 60
#: The most run parameters and fixed values of a result (the contract's limit).
MAX_PARAMS = 20
_INITIATORS = frozenset({"http", "xhr", "fetch", "document", "form", "nav", "script"})
_NAME = re.compile(r"^[A-Za-z0-9_.\[\]:-]{1,64}$")
_HIDDEN = re.compile(r"<input\b[^<>]{0,4096}>", re.IGNORECASE)
_ATTR = re.compile(r"""\b(name|value|type)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))""", re.IGNORECASE)


def shape(value: str) -> str:
    """The value's kind and length: ``s:<kind>:<length>``."""
    if value == "":
        return "s:empty:0"
    if value.isdigit():
        kind = "digits"
    elif value.isalpha():
        kind = "alpha"
    elif value.isalnum():
        kind = "alnum"
    else:
        kind = "mixed"
    return f"s:{kind}:{min(len(value), 9999)}"


#: Second-level labels under which a registered domain has three labels (example.co.in).
_SECOND_LEVEL = frozenset({"co", "com", "net", "org", "gov", "ac", "edu", "nic", "res", "ind", "gen", "firm"})


#: A path part with a dot is kept only as a file name with a known extension.
_FILE = re.compile(r"[a-z0-9_-]+\.(html?|php|aspx?|jsp|json|xml|pdf|js|css|png|jpe?g|gif|svg|txt|csv|do|cgi)")


def _holds(text: str, values: frozenset[str]) -> bool:
    """Whether ``text`` holds one of the run's own values (of 4 characters or more)."""
    lowered = text.lower()
    return any(len(v) >= 4 and v.lower() in lowered for v in values)


def _part(part: str, values: frozenset[str] = frozenset()) -> str:
    if part.isdigit():
        return "{n}"
    if (
        len(part) > 24
        or any(c.isdigit() for c in part)
        or not re.fullmatch(r"[A-Za-z0-9_.-]*", part)
        # A dot only in a file name (index.html); a name like john.smith is a value.
        or ("." in part and not _FILE.fullmatch(part))
        # Six capitals or more look like a code or a name, not a path word.
        or re.search(r"[A-Z]{6}", part)
        or _holds(part, values)
    ):
        return "{x}"
    return part


def registered_domain(host: str) -> str:
    """The host's registered domain, by a short rule (portal.example.co.in -> example.co.in)."""
    labels = host.lower().split(".")
    if len(labels) >= 3 and len(labels[-1]) == 2 and labels[-2] in _SECOND_LEVEL:
        return ".".join(labels[-3:])
    return ".".join(labels[-2:])


def template(url: str, values: frozenset[str] = frozenset()) -> tuple[str, str] | None:
    """``(host, path template)`` of an http(s) address, or None."""
    try:
        parts = urlsplit(str(url))
        host = (parts.hostname or "").lower()
    except (ValueError, TypeError):
        return None
    if parts.scheme.lower() not in ("http", "https") or not host:
        return None
    path = "/".join(_part(p, values) for p in parts.path.split("/"))[:200] or "/"
    return host, path


def _name(name: str, values: frozenset[str] = frozenset()) -> str | None:
    """A field's name as recorded, or None when it may be a value itself (a long digit run, or
    the run's own number in it)."""
    name = str(name)[:64]
    if not _NAME.match(name) or re.search(r"\d{6}", name) or _holds(name, values):
        return None
    return name


def _scalar(value: Any) -> str | None:
    if isinstance(value, bool) or value is None:
        return None
    if isinstance(value, (str, int, float)):
        return str(value)
    return None


def _leaves(name: str, value: Any, depth: int = 0) -> list[tuple[str, str | None]]:
    """Every value a JSON body sends, by its way there (``a.b``, ``a[]``); None for one too deep."""
    if isinstance(value, (dict, list)) and value:
        if depth >= 5:
            return [(name, None)]
        inner = (
            [(f"{name}.{k}" if name else str(k), v) for k, v in value.items()]
            if isinstance(value, dict)
            else [(f"{name}[]", v) for v in value[: MAX_FIELDS + 1]]
        )
        return [leaf for k, v in inner for leaf in _leaves(k, v, depth + 1)]
    if isinstance(value, bool):
        return [(name, "true" if value else "false")]
    return [(name, "" if value is None or isinstance(value, (dict, list)) else str(value))]


class JournalV2:
    """One lookup's v2 journal. ``own_hosts`` are the courier's own domains: a request to another
    is third party (its fields are not recorded). Without them, the domain of the run's first
    request is the courier's."""

    def __init__(self, key: RunKey | None = None, own_hosts: tuple[str, ...] = ()) -> None:
        self._key = key or RunKey()
        self._own = tuple(h.lower() for h in own_hosts)
        self._lines: list[dict[str, Any]] = []
        self._seq = 0
        self._params: dict[str, str] = {}
        #: The run parameters' values (in memory for the run only; see ``param``).
        self._param_values: set[str] = set()
        #: Fixed values the adapter declares (``constant``): they stand in its code.
        self._constant_values: set[str] = set()
        #: The step running now (``JobContext.step``): its requests are attributed to it.
        self.stage, self.step = "lookup", "main"

    # ------------------------------------------------------------------ helpers

    def _fp(self, field: str, value: str) -> str:
        try:
            return self._key.fingerprint(
                field, value, run_parameter=value in self._param_values or value in self._constant_values
            )
        except RuntimeError:
            return "h:REDACTED"

    def _third_party(self, host: str) -> bool:
        if not self._own:
            self._own = (registered_domain(host),)
        return not any(host == own or host.endswith("." + own) for own in self._own)

    def _add(self, line: dict[str, Any]) -> None:
        self._lines.append(line)
        del self._lines[:-MAX_LINES]

    def _fields(self, pairs: list[tuple[str, str, str]]) -> list[dict[str, str]]:
        out: list[dict[str, str]] = []
        values = frozenset(self._param_values)
        for where, name, value in pairs[:MAX_FIELDS]:
            safe = _name(name, values)
            if safe is None:
                continue
            out.append({"name": safe, "in": where, "fp": self._fp(name, value), "shape": shape(value)})
        return out

    # ------------------------------------------------------------------ recording

    def param(self, name: str, value: str) -> None:
        """A run parameter (the tracking number), fingerprinted by the run's key."""
        safe = _name(name)
        if safe is not None and value:
            self._param_values.add(str(value))
            self._params[safe] = self._fp(safe, str(value))

    def constant(self, name: str, value: str) -> None:
        """A fixed value a step sends (DAF Phase 16): what equals it is explained by the code."""
        safe = _name(f"config.{name}")
        if safe is not None and value and (safe in self._params or len(self._params) < MAX_PARAMS):
            self._constant_values.add(str(value))
            self._params[safe] = self._fp(safe, str(value))

    def request(
        self, method: str, url: str, *, content_type: str = "", body: bytes | None = None,
        initiator: str = "http", at: tuple[str, str] | None = None,
    ) -> int | None:  # fmt: skip
        """Notes a request; returns its id (for the answer), or None if not an http(s) one. ``at``:
        the stage and step it was sent in, when that is not the one running now."""
        try:
            where = template(url, frozenset(self._param_values))
            if where is None:
                return None
            host, path = where
            self._seq += 1
            third = self._third_party(host)
            pairs: list[tuple[str, str, str]] = []
            unread = False
            if not third:
                pairs += [("query", k, v) for k, v in parse_qsl(urlsplit(url).query, keep_blank_values=True)]
                kind = content_type.split(";")[0].strip().lower()
                if body and "x-www-form-urlencoded" in kind:
                    pairs += [
                        ("body", k, v)
                        for k, v in parse_qsl(body.decode("utf-8", "replace"), keep_blank_values=True)
                    ]
                elif body and "json" in kind:
                    try:
                        data = json.loads(body.decode("utf-8", "replace"))
                        sent = _leaves("", data) if data not in ({}, []) else []
                    except (ValueError, RecursionError):
                        sent, unread = [], True
                    unread = unread or any(v is None for _, v in sent)
                    pairs += [("json", k, v) for k, v in sent if v is not None]
                elif body:
                    unread = True
            fields = self._fields(pairs)
            if unread or len(fields) < len(pairs):
                # Something was sent that has no line of its own: the request is not explained
                # (never a value: what stands for it is the same for every request).
                unknown = {"name": "body.unread", "in": "body", "shape": "s:mixed:1",
                           "fp": self._key.fingerprint("body.unread", "\0unread")}  # fmt: skip
                fields = [*fields[: MAX_FIELDS - 1], unknown]
            names = sorted({f["name"] for f in fields})
            self._add({
                "v": 2, "seq": self._seq, "phase": "request", "req_id": self._seq,
                "stage": at[0] if at else self.stage, "step": at[1] if at else self.step,
                "method": str(method).upper()[:10], "origin": host, "path_template": path,
                "initiator": initiator if initiator in _INITIATORS else "other",
                "third_party": third,
                "content_type": re.sub(r"[^a-z0-9.+/-]", "", content_type.split(";")[0].lower())[:80] or None,
                "fields": fields,
                "shape_digest": "fn:" + hashlib.sha256("\n".join(names).encode()).hexdigest()[:8],
                # Rounded up to whole KiB: an exact size could tell a sent login's length.
                "req_bytes": -(-len(body) // 1024) * 1024 if body else 0,
            })  # fmt: skip
            return self._seq
        except Exception:  # never fails a lookup
            return None

    def response(
        self, req_id: int | None, status: int | None, *, content_type: str = "", body: bytes | None = None,
        download: bool = False, dur_ms: float | None = None, resp_bytes: int | None = None,
    ) -> None:  # fmt: skip
        """Notes the answer to request ``req_id``: JSON keys and hidden inputs, fingerprinted;
        how long it took and how big it was, when known (DAF Phase 11, spec 13 §5)."""
        if req_id is None:
            return
        try:
            kind = content_type.split(";")[0].strip().lower()
            carried = self._carried_fields(req_id, kind, body)
            self._seq += 1
            line: dict[str, Any] = {
                "v": 2, "seq": self._seq, "phase": "response", "req_id": req_id,
                "status": status if isinstance(status, int) and 100 <= status <= 599 else None,
                "content_type": re.sub(r"[^a-z0-9.+/-]", "", kind)[:80] or None,
                "download": bool(download),
                "fields": carried,
            }  # fmt: skip
            if isinstance(dur_ms, (int, float)) and not isinstance(dur_ms, bool) and dur_ms >= 0:
                line["dur_ms"] = min(int(dur_ms), 3_600_000)
            if isinstance(resp_bytes, int) and not isinstance(resp_bytes, bool) and resp_bytes >= 0:
                line["resp_bytes"] = resp_bytes
            self._add(line)
        except Exception:
            return

    def response_body(self, req_id: int, content_type: str, body: bytes) -> None:
        """What the answer to ``req_id`` carried, when it is read only after the answer was noted
        (a page's answers, DAF Phase 16). The answer keeps its place among the requests."""
        try:
            kind = content_type.split(";")[0].strip().lower()
            line = next(
                (x for x in self._lines if x.get("req_id") == req_id and x["phase"] == "response"), None
            )
            if line is not None:
                line["fields"] = self._carried_fields(req_id, kind, body)
        except Exception:
            return

    def _carried_fields(self, req_id: int, kind: str, body: bytes | None) -> list[dict[str, str]]:
        """The JSON keys and hidden inputs of an answer of the site's own, fingerprinted."""
        request = next(
            (x for x in self._lines if x.get("req_id") == req_id and x["phase"] == "request"), None
        )
        if not body or request is None or request["third_party"]:
            return []
        keys: list[tuple[str, str, str]] = []
        text = body[:1_000_000].decode("utf-8", "replace")
        if "json" in kind:
            data = json.loads(text)
            if isinstance(data, dict):
                keys += [("json", str(k), s) for k, v in data.items() if (s := _scalar(v)) is not None]
        elif "html" in kind:
            for tag in _HIDDEN.findall(text):
                attrs = {
                    m.group(1).lower(): next(g for g in m.groups()[1:] if g is not None)
                    for m in _ATTR.finditer(tag)
                }
                if attrs.get("type", "").lower() == "hidden" and attrs.get("name"):
                    keys.append(("hidden", attrs["name"], attrs.get("value", "")))
        return [{k: v for k, v in f.items() if k != "shape"} for f in self._fields(keys)]

    def lines(self) -> list[dict[str, Any]]:
        return list(self._lines)

    def run_params(self) -> dict[str, str]:
        return dict(self._params)

    def close(self) -> None:
        self._param_values.clear()
        self._constant_values.clear()
        self._key.close()
