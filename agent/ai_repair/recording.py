"""DAF Phase 6 (M13, spec 12 §3): the recorded agentic run.

The agent never holds the browser: every browser action goes through the toolbox, and the
toolbox records it here before and after it acts (the recording driver). The log is written by
the tool that performs the action, so the agent cannot skip it. One bundle format serves first
runs, approved explorations and every later recovery (a repair):

    <work dir>/recordings/<recId>/
      bundle.json                 purpose, outcome, counts, sanitiser result, file digests, G1
      actions.jsonl               one intent line BEFORE each action, one effect line after
      observations/<n>.json       a sanitised page skeleton: structure, never values
      network.jsonl               the page's requests, masked, each tagged with its action
      human-inputs.jsonl          what a person was asked: kind and time, never the answer
      timings.json                per-action durations
      procedure.md                the agent's procedure, written during the run (§3.5)
      agent-session.json          steps and tokens, counted by this service (not the model)

Guardrails (§3.2), enforced by :meth:`Recorder.intent` (a refused action is not performed):

- every action needs a ``why``;
- a typed value is a reference (``{{login.x}}``, ``{{answer.x}}``, ``{{captured.x}}``, or one
  of the task's own tracking numbers, recorded as ``param:tracking_number``), never another
  literal;
- an irreversible action (a person's answer submitted, or one the agent declares) happens at
  most once per counter: the second is refused.

The sanitiser fails closed: a bundle file in which a value of the deny list (logins, answers,
captured values, the task's numbers) survives is not written, and the bundle is refused.

Bundles stay on this machine (the work dir), never in the repository.
"""

from __future__ import annotations

import contextlib
import hashlib
import json
import re
import time
from collections.abc import Callable, Iterable, Iterator, Mapping, Sequence
from dataclasses import dataclass, field
from datetime import UTC, datetime
from html.parser import HTMLParser
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

DRIVER_VERSION = "1.0.0"
SANITISER_VERSION = "1"
#: Browser actions the recording driver performs (and records).
DRIVER_ACTIONS = frozenset({"open_page", "click", "type", "select", "look", "http", "wait_for", "download"})
#: The actions that click: after a typed answer or login, each of them may submit it.
_SUBMITS = frozenset({"click", "download"})
#: The only actions a script-writer without live access may take in the toolbox (§5.1): the
#: adapter's own files. Anything else could reach the courier or a person.
SYNTHESIS_ACTIONS = frozenset({"list_files", "read_file", "write_file", "edit_file"})
#: §3.5: the fixed headings of procedure.md, in order.
PROCEDURE_HEADINGS = (
    "Goal",
    "Preconditions",
    "Inputs",
    "Steps",
    "Human inputs",
    "Irreversible actions",
    "Variations observed",
    "What went wrong and how I recovered",
    "Things I did NOT try, and why",
    "How I validated the result",
    "Open questions for the owner",
)
G1_CRITERIA = (
    "clean_success_per_request_type",
    "every_action_has_why_and_expect",
    "irreversible_intent_before_effect",
    "observation_at_every_page_change",
    "network_v2_covers_run",
    "procedure_lint",
    "sanitiser_zero_hits",
    "usage_from_host",
)
_PLACEHOLDER = re.compile(r"\{\{(login|answer|captured)\.[A-Za-z0-9_]{1,40}\}\}")
_MAX_WHY = 500
_MAX_TEXT = 300
#: Text kept in a skeleton: labels of interactive controls, short and without digits.
_MAX_LABEL = 40
_MASK = ":x"


def recordings_dir(work_dir: Path) -> Path:
    """Where bundles are kept: beside the work dir, never in it (a task leaves its work dir
    empty) and never in the repository."""
    return work_dir.with_name(work_dir.name + "-recordings")


class RecordingRefused(Exception):
    """An action, a note or a bundle the recording driver refuses (nothing was done)."""


def _now() -> str:
    return datetime.now(UTC).isoformat(timespec="milliseconds").replace("+00:00", "Z")


def _masked_part(part: str) -> str:
    if len(part) > 24 or any(c.isdigit() for c in part) or any(c in part for c in "@%;=~+,:"):
        return _MASK
    return part


def url_template(url: str) -> str:
    """The address without values: scheme, host and the path with every value-like part
    masked; no query or fragment."""
    try:
        parts = urlsplit(str(url))
    except ValueError:
        return "<unreadable>"
    if parts.scheme not in ("http", "https") or not parts.hostname:
        return "<none>"
    path = "/".join(_masked_part(p) for p in parts.path.split("/"))[:200] or "/"
    return f"{parts.scheme}://{parts.hostname.lower()}{path}"


def network_line(
    seq: int, action_seq: int | None, method: str, url: str, status: int | None
) -> dict[str, Any]:
    line: dict[str, Any] = {
        "v": 2,
        "seq": seq,
        "actionSeq": action_seq,
        "method": str(method).upper()[:10],
        "url": url_template(url),
    }
    if action_seq is None:
        line["reason"] = "before_first_action"
    if isinstance(status, int) and 100 <= status <= 599:
        line["status"] = status
    return line


def _label(text: str) -> str | None:
    text = " ".join(text.split())
    if not text or len(text) > _MAX_LABEL or any(c.isdigit() for c in text) or "@" in text:
        return None
    return text


class _Skeleton(HTMLParser):
    """Forms, controls, links and buttons of a page; every value blanked, text reduced to
    shapes, only short control labels kept."""

    _CONTROLS = frozenset({"input", "select", "textarea", "button"})

    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.forms: list[dict[str, Any]] = []
        self.loose: list[dict[str, Any]] = []
        self.frames: list[dict[str, str]] = []
        self.vocabulary: list[str] = []
        self.shape = {"numbers": 0, "words": 0}
        self._skip = 0
        self._open: list[dict[str, Any]] = []  # an open button or link, collecting its text
        self._form: dict[str, Any] | None = None

    def _controls(self) -> list[dict[str, Any]]:
        return self._form["controls"] if self._form is not None else self.loose

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        a = {k: (v or "") for k, v in attrs}
        if tag in ("script", "style", "noscript", "template"):
            self._skip += 1
            return
        if tag == "form":
            self._form = {
                "tag": "form",
                "name": _label(a.get("name") or a.get("id") or "") or "<form>",
                "controls": [],
            }
            self.forms.append(self._form)
        elif tag in ("iframe", "frame"):
            self.frames.append({"name": _label(a.get("name") or "") or "<frame>"})
        elif tag == "input":
            kind = (a.get("type") or "text").lower()[:20]
            name = _label(a.get("name") or a.get("id") or "") or "<field>"
            control: dict[str, Any] = {"tag": "input", "type": kind, "name": name}
            control["value"] = "<omitted>" if kind == "hidden" else "<blank>"
            if kind in ("submit", "button") and (label := _label(a.get("value") or "")):
                control["label"] = label
                self._vocab(label)
            if (placeholder := _label(a.get("placeholder") or "")) is not None:
                control["placeholder"] = placeholder
                self._vocab(placeholder)
            self._controls().append(control)
        elif tag in ("select", "textarea"):
            self._controls().append(
                {
                    "tag": tag,
                    "name": _label(a.get("name") or a.get("id") or "") or "<field>",
                    "value": "<blank>",
                }
            )
        elif tag in ("button", "a"):
            entry: dict[str, Any] = {"tag": tag, "role": "button" if tag == "button" else "link", "text": []}
            if tag == "a":
                entry["href"] = (
                    url_template(a.get("href") or "")
                    if (a.get("href") or "").startswith("http")
                    else "<relative>"
                )
            self._open.append(entry)

    def _vocab(self, text: str) -> None:
        if text not in self.vocabulary and len(self.vocabulary) < 200:
            self.vocabulary.append(text)

    def handle_endtag(self, tag: str) -> None:
        if tag in ("script", "style", "noscript", "template"):
            self._skip = max(0, self._skip - 1)
            return
        if tag == "form":
            self._form = None
        elif tag in ("button", "a") and self._open and self._open[-1]["tag"] == tag:
            entry = self._open.pop()
            name = _label(" ".join(entry.pop("text")))
            entry["name"] = name or "<unnamed>"
            if name:
                self._vocab(name)
            if len(self._controls()) < 300:
                self._controls().append(entry)

    def handle_data(self, data: str) -> None:
        if self._skip:
            return
        if self._open:
            self._open[-1]["text"].append(data)
        for token in data.split():
            if any(c.isdigit() for c in token):
                self.shape["numbers"] += 1
            else:
                self.shape["words"] += 1


def _digest(value: Any) -> str:
    raw = json.dumps(value, sort_keys=True, separators=(",", ":")).encode()
    return "sd_" + hashlib.sha256(raw).hexdigest()[:8]


def sanitise_page(n: int, html: str, url: str, deny: Iterable[str]) -> dict[str, Any]:
    """Observation ``n`` of a page: its skeleton, never a value. Refuses (fails closed) when a
    deny-listed value would survive."""
    parser = _Skeleton()
    try:
        parser.feed(html[:2_000_000])
        parser.close()
    except Exception:  # a broken page is a page without structure, never a crash
        parser = _Skeleton()
    skeleton = [*parser.forms, *([{"tag": "body", "controls": parser.loose}] if parser.loose else [])]
    template = url_template(url)
    observation = {
        "obs": n,
        "at": _now(),
        "urlTemplate": template,
        "pageKey": _digest([template, skeleton])[3:],
        "structureDigest": _digest(skeleton),
        "skeleton": skeleton,
        "frames": parser.frames or [{"name": "main"}],
        "uiVocabulary": parser.vocabulary,
        "textShape": parser.shape,
    }
    check_clean(json.dumps(observation), deny, what=f"observation {n}")
    return observation


def _forms(value: str) -> set[str]:
    """A value as it may appear in a file: raw, and JSON-escaped (ASCII or not)."""
    return {
        value.lower(),
        json.dumps(value)[1:-1].lower(),
        json.dumps(value, ensure_ascii=False)[1:-1].lower(),
    }


def check_clean(text: str, deny: Iterable[str], *, what: str) -> None:
    """Refuses ``text`` when a deny-listed value (4 characters or more: a shorter one would
    match ordinary words everywhere) appears in it, raw or JSON-escaped."""
    lowered = text.lower()
    for value in deny:
        if len(value) >= 4 and any(form in lowered for form in _forms(value)):
            raise RecordingRefused(f"{what}: a value that must never be recorded survived the sanitiser")


def value_ref(text: str, numbers: Sequence[str]) -> str:
    """What a typed text is recorded as: placeholders as they are, one of the task's numbers
    as ``param:tracking_number``. Any other literal is refused (§3.2)."""
    stripped = text.strip()
    if text == "":
        return "literal:empty"  # clearing a field
    if stripped and _PLACEHOLDER.sub("", stripped).strip() == "":
        return stripped
    if stripped and stripped in numbers:
        return "param:tracking_number"
    raise RecordingRefused(
        "type only a reference: {{login.<field>}}, {{answer.<name>}}, {{captured.<name>}} or one "
        "of the task's tracking numbers; another literal value is not typed in a recorded run"
    )


@dataclass
class _Open:
    seq: int
    kind: str
    started: float
    #: The irreversible counters this action took, and what it disarmed (given back when it was
    #: not done).
    counters: tuple[str, ...] = ()
    armed: tuple[str | None, frozenset[str]] = (None, frozenset())


@dataclass
class Recorder:
    """One recording. ``deny``: values never to be recorded (logins, answers, captured values,
    the task's numbers); ``numbers``: the task's tracking numbers (typed by reference)."""

    root: Path
    task_id: str
    purpose: str = "first_run"
    deny: list[str] = field(default_factory=list)
    numbers: list[str] = field(default_factory=list)
    clock: Callable[[], float] = time.monotonic
    rec_id: str = ""
    actions: list[dict[str, Any]] = field(default_factory=list)
    observations: dict[int, dict[str, Any]] = field(default_factory=dict)
    network: list[dict[str, Any]] = field(default_factory=list)
    human_inputs: list[dict[str, Any]] = field(default_factory=list)
    procedure: dict[str, list[str]] = field(default_factory=dict)
    _seq: int = 0
    _obs: int = 0
    _net_seq: int = 0
    _open: _Open | None = None
    _counters: set[str] = field(default_factory=set)
    _armed_answer: str | None = None
    #: How many answers people have given so far: each answer is its own irreversible submit
    #: (a fresh CAPTCHA after a wrong one is submitted again, once).
    answer_instance: int = 0
    _started: float = 0.0
    #: Observations and network lines the sanitiser refused to keep (fail closed).
    blocked: int = 0
    #: The login fields typed and not submitted yet: the next click submits them (each at most
    #: once a recording; a site may ask for the name and the password on two pages).
    _armed_login: frozenset[str] = frozenset()
    #: The burst the next actions belong to (§3.1 ``plan_burst``); None outside one.
    burst: str | None = None
    _bursts: int = 0

    def __post_init__(self) -> None:
        if not self.rec_id:
            self.rec_id = (
                f"rec_{int(time.time() * 1000):x}_{hashlib.sha256(str(id(self)).encode()).hexdigest()[:6]}"
            )
        self._started = self.clock()
        # Observation 0: nothing open yet (the first action's "before").
        self.observations[0] = {"obs": 0, "at": _now(), "urlTemplate": "<none>", "pageKey": "blank",
                                "structureDigest": _digest([]), "skeleton": [], "frames": [],
                                "uiVocabulary": [], "textShape": {"numbers": 0, "words": 0}}  # fmt: skip

    # ------------------------------------------------------------------ the driver

    def _mono(self) -> int:
        return int((self.clock() - self._started) * 1000)

    def intent(
        self,
        kind: str,
        *,
        why: str,
        expect: Sequence[str] = (),
        target: str | None = None,
        typed: str | None = None,
        irreversible: bool = False,
        counter: str | None = None,
        submits_answer: str | None = None,
    ) -> int:
        """Records an action BEFORE it is done; refuses one the guardrails forbid. Returns its
        sequence number, to give to :meth:`effect`."""
        if self._open is not None:
            raise RecordingRefused("the previous action has no effect line yet")
        why = " ".join(str(why or "").split())
        if not why:
            raise RecordingRefused('every action needs a "why": what you expect it to do and why this step')
        _lint_identifiers(why, self.deny)
        for text in (*expect, *([target] if target else [])):
            _lint_identifiers(str(text), self.deny)
        ref = value_ref(typed, self.numbers) if typed is not None else None
        if kind == "type" and ref and ref.startswith("{{answer."):
            # Typing a person's answer arms its submit: the next click (a download clicks too)
            # is irreversible.
            self._armed_answer = ref.removeprefix("{{answer.").split("}}")[0]
        if kind == "type" and ref and ref.startswith("{{login."):
            # Typing the login arms its submit too (12 §3.2 guardrail 2: one login a recording;
            # a second could lock the account).
            self._armed_login |= {ref.removeprefix("{{login.").split("}}")[0]}
        armed = (self._armed_answer, self._armed_login)
        keys: list[str] = []
        if submits_answer is not None:
            # An answer sent by a request or an address is its submit too.
            irreversible = True
            keys = [f"answer:{submits_answer}#{self.answer_instance}"]
        elif kind in _SUBMITS and (self._armed_answer is not None or self._armed_login):
            irreversible = True
            if self._armed_answer is not None:
                keys.append(f"answer:{self._armed_answer}#{self.answer_instance}")
            keys += [f"login:{name}" for name in sorted(self._armed_login)]
        if irreversible:
            counter = (
                counter
                or "+".join(keys)
                or f"{kind}:{' '.join((target or '').lower().replace(chr(39), chr(34)).split())[:80]}"
            )
            keys = keys or [counter]
            # One new value among them (the password on a second page, the code after a wrong
            # one) makes it another submit; nothing new makes it a repeated one.
            if all(key in self._counters for key in keys):
                raise RecordingRefused(
                    f"an irreversible action ({counter}) happens at most once in a recording; "
                    "it was done already: stop and say what you saw instead of repeating it "
                    "(to do something else, open its page with open_page)"
                )
        self._seq += 1
        line: dict[str, Any] = {
            "v": 1, "seq": self._seq, "phase": "intent", "at": _now(), "monoMs": self._mono(),
            "actor": "agent", "kind": kind,
            "target": {"selectors": [target[:_MAX_TEXT]]} if target else None,
            "valueRef": ref, "why": why[:_MAX_WHY],
            "expect": [str(e)[:80] for e in expect][:5] or ["page_changes"],
            "irreversible": irreversible, "guard": {"counter": counter if irreversible else None},
            "preObs": self._obs, "burstId": self.burst,
        }  # fmt: skip
        try:
            check_clean(json.dumps(line), self.deny, what=f"action {self._seq}")
        except RecordingRefused:
            self._seq -= 1
            raise
        taken = tuple(key for key in keys if key not in self._counters) if irreversible else ()
        self._counters.update(taken)
        if irreversible and kind in _SUBMITS:
            # Only now: a refused click leaves the page filled, and the next click is refused too.
            self._armed_answer, self._armed_login = None, frozenset()
        self.actions.append(line)
        self._open = _Open(self._seq, kind, self.clock(), taken, armed)
        return self._seq

    def effect(
        self,
        seq: int,
        *,
        outcome: str,
        html: str | None = None,
        url: str | None = None,
        requests: Iterable[tuple[str, str, int | None]] = (),
        not_done: bool = True,
        download: Mapping[str, Any] | None = None,
    ) -> None:
        """Records what the action did: its outcome, the page after (a new observation when the
        page is open), and the page's new requests tagged with this action. ``not_done``: an
        action that did not end ``ok`` surely had no effect; False when that is unclear (a click
        the browser reported an error for), and an irreversible one then stays used up (§3.2).
        ``download``: the kind, size and digest of a downloaded file."""
        if self._open is None or self._open.seq != seq:
            raise RecordingRefused("an effect line needs its intent")
        started = self._open.started
        if self._open.kind in _SUBMITS and outcome != "ok" and not_done:
            # Nothing was clicked: what was typed is still there to be submitted.
            self._armed_answer, self._armed_login = self._open.armed
        if outcome != "ok" and not_done:
            # Not done (refused, or it failed): the irreversible step may still be taken once.
            self._counters.difference_update(self._open.counters)
        elif self._open.kind == "open_page" and outcome == "ok":
            # Another page: nothing typed is left on it.
            self._armed_answer, self._armed_login = None, frozenset()
        self._open = None
        before = self.observations[self._obs]["pageKey"]
        page_blocked = False
        if html is not None and url is not None:
            try:
                observation = sanitise_page(self._obs + 1, html, url, self.deny)
            except RecordingRefused:
                # Fails closed: the page is not kept (the action still has its effect line,
                # marked, so gate G1 sees the page change it has no observation of).
                self.blocked += 1
                page_blocked = True
            else:
                self._obs += 1
                self.observations[self._obs] = observation
        first = self._net_seq + 1
        for method, address, status in requests:
            line = network_line(self._net_seq + 1, seq, method, address, status)
            try:
                check_clean(json.dumps(line), self.deny, what="a network line")
            except RecordingRefused:
                self.blocked += 1
                continue
            self._net_seq += 1
            self.network.append(line)
        after = self.observations[self._obs]
        self.actions.append({
            "v": 1, "seq": seq, "phase": "effect", "at": _now(), "monoMs": self._mono(),
            "outcome": outcome if outcome in ("ok", "refused", "error") else "error",
            "durMs": int((self.clock() - started) * 1000),
            "postObs": self._obs, "pageKeyAfter": after["pageKey"],
            "pageChanged": after["pageKey"] != before,
            "networkSeq": [first, self._net_seq] if self._net_seq >= first else [],
            **({"observationBlocked": True} if page_blocked else {}),
            "evidence": {
                "structureDigest": after["structureDigest"],
                **({"download": dict(download)} if download else {}),
            },
        })  # fmt: skip

    @contextlib.contextmanager
    def in_burst(self) -> Iterator[None]:
        """The actions recorded inside belong to one burst."""
        self._bursts += 1
        self.burst = f"b{self._bursts}"
        try:
            yield
        finally:
            self.burst = None

    def note(self, text: str) -> None:
        """A free-text note (§3.1 ``note``): linted for identifiers."""
        text = " ".join(str(text or "").split())[:_MAX_WHY]
        if not text:
            raise RecordingRefused("a note needs text")
        _lint_identifiers(text, self.deny)
        self._seq += 1
        line = {"v": 1, "seq": self._seq, "phase": "note", "at": _now(), "monoMs": self._mono()}
        self.actions.append({**line, "actor": "agent", "kind": "note", "why": text})

    def write_procedure(self, section: str, text: str) -> None:
        """Adds to one section of procedure.md, during the run (§3.5)."""
        match = next((h for h in PROCEDURE_HEADINGS if h.lower() == str(section).strip().lower()), None)
        if match is None:
            raise RecordingRefused(f"the procedure's sections are: {', '.join(PROCEDURE_HEADINGS)}")
        text = str(text or "").strip()[:4000]
        if not text:
            raise RecordingRefused("a procedure section needs text")
        _lint_identifiers(text, self.deny)
        self.procedure.setdefault(match, []).append(text)

    def asked(self, kind: str, *, answered: bool = True) -> None:
        """A person was asked (``ask_human``): kind, time and whether they answered, never the
        answer."""
        self.human_inputs.append({"v": 1, "at": _now(), "monoMs": self._mono(), "kind": str(kind)[:20],
                                  "afterAction": self._seq, "answered": answered})  # fmt: skip

    # ------------------------------------------------------------------ the bundle

    def procedure_text(self) -> str:
        lines = [f"# {self.task_id} procedure (recording {self.rec_id})", ""]
        for heading in PROCEDURE_HEADINGS:
            lines += [f"## {heading}", *(self.procedure.get(heading) or []), ""]
        return "\n".join(lines)

    def files(self, *, outcome: str, usage: Mapping[str, Any] | None) -> dict[str, Any]:
        """The bundle's files, as the sample shows them (JSONL files as lists of lines)."""
        files: dict[str, Any] = {
            "actions.jsonl": list(self.actions),
            "network.jsonl": list(self.network),
            "human-inputs.jsonl": list(self.human_inputs),
            "timings.json": {
                "totalMs": self._mono(),
                "actions": [
                    {"seq": a["seq"], "durMs": a["durMs"]} for a in self.actions if a["phase"] == "effect"
                ],
            },
            "procedure.md": self.procedure_text(),
            "agent-session.json": (
                {"usageSource": "host", **{k: v for k, v in usage.items() if isinstance(v, (int, str))}}
                if usage
                else {"usageSource": "missing"}
            ),
        }
        for n, observation in self.observations.items():
            files[f"observations/{n}.json"] = observation
        counts = {
            "actions": sum(1 for a in self.actions if a["phase"] == "intent"),
            "observations": len(self.observations),
            "networkEvents": len(self.network),
            "humanInputs": len(self.human_inputs),
            "irreversible": len(self._counters),
            # The time the actions themselves took (no model, no person): what a supervised
            # run's stage is compared with at G4 (12 §7.3).
            "systemMs": sum(a["durMs"] for a in self.actions if a["phase"] == "effect"),
        }
        files["bundle.json"] = {
            "schemaVersion": 1,
            "recId": self.rec_id,
            "taskId": self.task_id,
            "purpose": self.purpose,
            "outcome": outcome,
            "driverVersion": DRIVER_VERSION,
            # Every page or line the sanitiser refused is a deny-list hit (G1 needs none).
            "sanitiser": {
                "version": SANITISER_VERSION,
                "denyListHits": self.blocked,
                "blockedLines": self.blocked,
            },
            "counts": counts,
        }
        return files

    def close(
        self, root: Path | None = None, *, outcome: str, usage: Mapping[str, Any] | None = None
    ) -> dict[str, Any]:
        """Writes the bundle under ``root/<recId>`` (default ``self.root``) and returns its
        ``bundle.json``, with the G1 result. Refused (nothing written) when a deny-listed value
        survives anywhere."""
        if self._open is not None:
            seq = self._open.seq
            self.effect(seq, outcome="error")
        files = self.files(outcome=outcome, usage=usage)
        rendered: dict[str, bytes] = {}
        for name, content in files.items():
            if name == "bundle.json":
                continue
            rendered[name] = render(name, content)
            check_clean(rendered[name].decode(), self.deny, what=name)
        bundle: dict[str, Any] = files["bundle.json"]
        bundle["g1"] = lint_bundle(files)
        bundle["files"] = [
            {"name": name, "sha256": "sha256:" + hashlib.sha256(data).hexdigest()[:12], "bytes": len(data)}
            for name, data in sorted(rendered.items())
        ]
        folder = (root or self.root) / self.rec_id
        folder.mkdir(parents=True, exist_ok=True)
        (folder / "observations").mkdir(exist_ok=True)
        for name, data in rendered.items():
            (folder / name).write_bytes(data)
        (folder / "bundle.json").write_text(json.dumps(bundle, indent=1))
        return bundle


def render(name: str, content: Any) -> bytes:
    if name.endswith(".jsonl"):
        return "".join(json.dumps(line, sort_keys=True) + "\n" for line in content).encode()
    if name.endswith(".md"):
        return str(content).encode()
    return json.dumps(content, indent=1, sort_keys=True).encode()


_EMAIL = re.compile(r"[^\s@]+@[^\s@]+\.[a-z]{2,}", re.IGNORECASE)
_LONG_DIGITS = re.compile(r"\d{6,}")


def _lint_identifiers(text: str, deny: Iterable[str]) -> None:
    """Notes and the procedure name things, never identify them: no deny-listed value, no
    e-mail address, no run of six or more digits."""
    check_clean(text, deny, what="the text")
    if _EMAIL.search(text) or _LONG_DIGITS.search(text):
        raise RecordingRefused("write names and steps, never an identifier (an e-mail, a number)")


def lint_text(text: str) -> None:
    """Refuses text that identifies instead of naming: an e-mail or a run of 6+ digits."""
    _lint_identifiers(text, ())


def lint_procedure(text: str) -> list[str]:
    """§3.5: the fixed headings, in order, each with something under it."""
    problems: list[str] = []
    headings = [line[3:].split("(")[0].strip() for line in text.splitlines() if line.startswith("## ")]
    if headings != list(PROCEDURE_HEADINGS):
        problems.append("the headings are not the fixed ones in order")
    body: dict[str, str] = {}
    current: str | None = None
    for line in text.splitlines():
        if line.startswith("## "):
            current = line[3:].split("(")[0].strip()
            body[current] = ""
        elif current is not None:
            body[current] += line.strip()
    problems += [f'"{h}" is empty' for h in PROCEDURE_HEADINGS if h in body and not body[h]]
    # The title names the recording (its id); the rest names things, never identifies them.
    content = "\n".join(line for line in text.splitlines() if not line.startswith("# "))
    if _EMAIL.search(content) or _LONG_DIGITS.search(content):
        problems.append("an identifier (an e-mail or a long number) in the procedure")
    return problems


def lint_bundle(files: Mapping[str, Any]) -> dict[str, Any]:
    """Gate G1 (§3.4) over a bundle's files (as :meth:`Recorder.files` gives them, or the
    spec's sample). Each criterion passes or fails; G1 passes when all do."""
    bundle = files.get("bundle.json") or {}
    actions = [a for a in files.get("actions.jsonl") or [] if isinstance(a, dict)]
    intents = {a["seq"]: a for a in actions if a.get("phase") == "intent"}
    effects = {a["seq"]: a for a in actions if a.get("phase") == "effect"}
    observations = {k for k in files if k.startswith("observations/") and k.endswith(".json")}

    counted = (bundle.get("counts") or {}).get("observations")
    partial = isinstance(counted, int) and counted > len(observations)

    def has_obs(n: Any) -> bool:
        # A bundle that shows only some observations (the spec's sample, its counts say more)
        # names the rest by number; a recorder bundle keeps them all.
        return isinstance(n, int) and (partial or f"observations/{n}.json" in observations)

    why_expect = all(
        str(a.get("why") or "").strip() and a.get("expect") and isinstance(a.get("preObs"), int)
        for a in intents.values()
    ) and all(isinstance(e.get("postObs"), int) for e in effects.values())
    ordered = all(
        seq in intents and actions.index(intents[seq]) < actions.index(effects[seq]) for seq in effects
    ) and all(seq in effects for seq, a in intents.items() if a.get("irreversible"))
    page_changes = all(
        has_obs(e.get("postObs")) and not e.get("observationBlocked")
        for e in effects.values()
        if e.get("pageChanged", True) or e.get("observationBlocked")
    )
    lines = [line for line in files.get("network.jsonl") or [] if isinstance(line, dict)]
    requests = {line.get("seq") for line in lines if line.get("actionSeq") is not None}
    network = len(lines) == len(files.get("network.jsonl") or []) and all(
        line.get("v") == 2
        and (line.get("actionSeq") is not None or line.get("reason")
             # A response line belongs to its request's action.
             or (line.get("phase") == "response" and line.get("reqId") in requests))
        for line in lines
    )  # fmt: skip
    procedure = files.get("procedure.md")
    excerpt = files.get("procedure.md (excerpt)")
    if isinstance(procedure, str):
        procedure_ok = not lint_procedure(procedure)
    elif isinstance(excerpt, list):
        # An excerpt (the spec's sample): its headings are fixed ones, in order.
        shown = [str(x)[3:].strip() for x in excerpt if str(x).startswith("## ")]
        order = [PROCEDURE_HEADINGS.index(h) for h in shown if h in PROCEDURE_HEADINGS]
        procedure_ok = bool(shown) and len(order) == len(shown) and order == sorted(order)
    else:
        procedure_ok = False
    sanitiser = (bundle.get("sanitiser") or {}).get("denyListHits") == 0
    session = files.get("agent-session.json")
    usage = not isinstance(session, dict) or session.get("usageSource", "host") != "missing"
    results = {
        "clean_success_per_request_type": bundle.get("outcome") == "success",
        "every_action_has_why_and_expect": bool(intents) and why_expect,
        "irreversible_intent_before_effect": ordered,
        "observation_at_every_page_change": page_changes,
        "network_v2_covers_run": network,
        "procedure_lint": procedure_ok,
        "sanitiser_zero_hits": sanitiser,
        "usage_from_host": usage,
    }
    return {
        "passed": all(results.values()),
        "criteria": [{"name": name, "pass": results[name]} for name in G1_CRITERIA],
    }


def replay(
    actions: Iterable[Mapping[str, Any]], driver: Callable[[str, str | None, str | None], None]
) -> list[tuple[str, str | None, str | None]]:
    """The bundle replay harness (§7.1): drives ``driver(kind, selector, valueRef)`` with the
    recorded intents, in their order, and returns the sequence it drove."""
    done: list[tuple[str, str | None, str | None]] = []
    for line in actions:
        if line.get("phase") != "intent":
            continue
        target = line.get("target") or {}
        selector = (target.get("selectors") or [None])[0] if isinstance(target, dict) else None
        step = (str(line.get("kind")), selector, line.get("valueRef"))
        driver(*step)
        done.append(step)
    return done
