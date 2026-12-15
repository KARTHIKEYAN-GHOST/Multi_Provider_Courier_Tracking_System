"""The agent's loop: ask the model for one action, do it, show the result, repeat.

The conversation is kept short on purpose: every step sends it whole again, so what it
holds is paid for at every step (a SkyKing build of 2026-12-08 used 1.56M tokens). The
task's long parts (the reference files, a recorded answer) are shown in full only for the
first few steps and then replaced by a pointer to read them again. Only the last exchange is
shown whole; in the two before it a long result is cut to its beginning and a long reply (a
file written) becomes a line, and older ones are a line each: the action without its long
arguments, the agent's own note, and the start of the result. Beyond the latest eight, older
exchanges are summed up in one message, eight at a time: a short line each (the action, what it
acted on, the start of its note and of its result's first line), so a long task's steps no
longer grow by a thousand characters each (2026-12-09: 80 steps sent 2.1M tokens). Each message
is shortened the same way whenever it is shown, so the start of the conversation stays the same
from step to step, the summary changing once per eight steps (a supplier's prompt cache can
reuse it).
"""

from __future__ import annotations

import json
import re
import urllib.parse
from collections.abc import Callable
from typing import Any, Protocol

import structlog

from ..llm import ModelError
from .actions import Action, BadAction, parse_action

log = structlog.get_logger()

#: How many of the latest exchanges are kept: the last one whole, the ones before it cut.
_KEEP_RECENT = 3
#: A result of the second or third latest exchange keeps this much of its beginning.
_RECENT_RESULT = 2_500
#: An older exchange: the start of its result, its action's arguments, and the agent's note.
_OLD_RESULT = 300
_OLD_ARGUMENT = 160
_NOTE = 400
#: Old exchanges shown as a line each, at most; the ones before are summed up, this many at a
#: time, each in a short line: what it acted on and the first line of its result, cut.
_OLD_LINES = 8
_SUMMARY_BLOCK = 8
_SUMMARY_TARGET = 100
_SUMMARY_RESULT = 60
_SUMMARY_NOTE = 200
#: The arguments that say what an action acted on, in the order they are looked for.
_TARGETS = ("path", "url", "name", "selector", "from", "in", "n", "kind")
#: The task is shown with its long parts for this many steps, then in brief.
_TASK_FULL_STEPS = 3
#: What one step's result may add to the conversation at most.
_MAX_RESULT = 24_000
_MAX_REPLY = 60_000
_SILENT_STEPS = 3  # this many steps in a row without an answer: the model cannot be used now
#: Steps added when the work is still improving at the limit (the trial read more numbers).
_EXTENSION = 20
#: Steps added once when the limit comes while the checks failed only on ruff or mypy
#: (2026-12-09: Delhivery's third build ended at step 80 with three mypy errors left).
_LINT_EXTENSION = 10
#: Repeated near-identical finds (the same text in the same place, nothing changed since) are
#: answered from the earlier result without counting a step, this many times per task
#: (2026-12-09: Delhivery's builds made some 40 finds, many the same).
_FREE_REPEATS = 5
#: After this many finds in a row the agent is told to act; after ``_FIND_LIMIT`` in a row a
#: further find is refused until it does something else.
_FIND_NUDGE = 5
_FIND_LIMIT = 8
#: Actions after which a find may give another result: the page or the last answer changed.
_CHANGES_SOURCES = frozenset(
    {
        "open_page",
        "click",
        "type",
        "select",
        "look",
        "http",
        "http_part",
        "wait_for",
        "download",
        "plan_burst",
    }
)
_UNTRUSTED_OPEN, _UNTRUSTED_CLOSE = "<<<UNTRUSTED DATA:", "<<<END OF UNTRUSTED DATA>>>"


def _logged_target(action: Any) -> str:
    """What an action acted on, for the log (2026-12-09: the log named the action only, so
    repeated reads could not be told apart): a file's path or a kept page's name as it is; an
    address as its host and path only (no query), with every run of four or more digits shown
    as "#", so neither a tracking number nor a value sent ends up in the log."""
    shown = ""
    path, name, url = (action.args.get(arg) for arg in ("path", "name", "url"))
    if action.name in ("read_file", "write_file", "edit_file") and isinstance(path, str):
        shown = path
    elif action.name in ("read_local", "save_page", "write_fixture") and isinstance(name, str):
        shown = name
    elif action.name in ("open_page", "http", "read_doc") and isinstance(url, str):
        try:
            parts = urllib.parse.urlsplit(url.strip())
            shown = f"{parts.hostname or ''}{parts.path}"
        except ValueError:
            return "(an address that is not valid)"
    return re.sub(r"\d{4,}", "#", re.sub(r"[^\w./{}:-]", "?", shown))[:200]


def _find_key(action: Any) -> tuple[str, str, int] | None:
    """What makes two finds the same: where, the text (case, spaces and quotes aside) and how
    much is shown around it. None for anything that is not a find."""
    if action.name != "find":
        return None
    where = str(action.args.get("in", "")).strip().lower()
    text = " ".join(str(action.args.get("text", "")).lower().split()).strip("\"'` ")
    around = action.args.get("around", 120)
    return where, text, around if isinstance(around, int) else 120


class AgentGaveUp(Exception):
    """The steps ran out before the work passed its checks. The text holds no secret."""


class Model(Protocol):
    name: str

    def complete(self, system: str, messages: list[dict[str, str]]) -> str: ...


def _cut(text: str, limit: int, marker: str) -> str:
    """The beginning of ``text``; an untrusted block cut open is closed again, so what
    follows is never read as part of it."""
    if len(text) <= limit:
        return text
    head = text[:limit]
    if head.rfind(_UNTRUSTED_OPEN) > head.rfind(_UNTRUSTED_CLOSE):
        head += "\n" + _UNTRUSTED_CLOSE
    return head + marker


def _action_line(reply: str) -> str:
    """An old reply as one line: the action with its long arguments replaced by their size,
    and the agent's own note whole (bounded)."""
    try:
        action = parse_action(reply)
    except BadAction:
        return _cut(reply, _OLD_ARGUMENT, " [...]")
    shown: dict[str, Any] = {"action": action.name}
    for name, value in action.args.items():
        if name == "note" and isinstance(value, str):
            shown[name] = value[:_NOTE]
            continue
        text = value if isinstance(value, str) else json.dumps(value, ensure_ascii=False)
        shown[name] = value if len(text) <= _OLD_ARGUMENT else f"[{len(text)} characters]"
    return json.dumps(shown, ensure_ascii=False)


def _target(action: Any) -> str:
    """What an action acted on (a file, an address, a kept page), cut short; "" for none."""
    for name in _TARGETS:
        value = action.args.get(name)
        if isinstance(value, str | int) and not isinstance(value, bool) and str(value).strip():
            return str(value)[:_SUMMARY_TARGET]
    return ""


def _summary_line(number: int, reply: str, result: str) -> str:
    """One old exchange in a short line: the action, what it acted on, the agent's note, and
    the first line of the result. A courier's data is never repeated here: a result that starts
    with an untrusted block is named by that block's title only."""
    try:
        action = parse_action(reply)
    except BadAction:
        return f"{number}. (a reply that was not a usable action)"
    line = f"{number}. {action.name}"
    target = _target(action)
    if target:
        line += f" {json.dumps(target, ensure_ascii=False)}"
    first = result.strip().split("\n", 1)[0]
    if first.startswith(_UNTRUSTED_OPEN):
        first = "(the courier's data: " + first[len(_UNTRUSTED_OPEN) :].strip(" >")[:60] + ")"
    elif _UNTRUSTED_OPEN in first or _UNTRUSTED_CLOSE in first:
        first = first.split("<<<", 1)[0].strip() + " (...)"
    if first:
        line += " -> " + first[:_SUMMARY_RESULT] + (" [...]" if len(first) > _SUMMARY_RESULT else "")
    note = action.args.get("note")
    if isinstance(note, str) and note.strip():
        line += " | note: " + note.strip()[:_SUMMARY_NOTE]
    return line


def _summed_up(old: list[dict[str, str]]) -> tuple[list[dict[str, str]], list[dict[str, str]]]:
    """The old exchanges beyond the latest ``_OLD_LINES``, summed up in whole blocks of
    ``_SUMMARY_BLOCK`` (so the summary changes once per block), and the rest. The summary is
    the agent's own turn followed by a short user turn, so the turns still alternate and the
    agent's words never read as the task's."""
    pairs = len(old) // 2
    if pairs <= _OLD_LINES:
        return [], old
    folded = -(-(pairs - _OLD_LINES) // _SUMMARY_BLOCK) * _SUMMARY_BLOCK
    lines = [_summary_line(n + 1, old[2 * n]["content"], old[2 * n + 1]["content"]) for n in range(folded)]
    summary = [
        {
            "role": "assistant",
            "content": f"My first {folded} steps, summed up (with the start of my notes):\n"
            + "\n".join(lines),
        },
        {"role": "user", "content": "(Go on. Repeat an action to see its result again.)"},
    ]
    return summary, old[2 * folded :]


def _shortened(
    messages: list[dict[str, str]], *, brief: str | None = None, step: int = 1
) -> list[dict[str, str]]:
    """The conversation as it is sent: the task (in brief after the first steps), the oldest
    exchanges summed up, the next ones as one line each, the two before the last cut, the last
    one whole."""
    task = messages[0]
    if brief is not None and step > _TASK_FULL_STEPS:
        task = {**task, "content": brief}
    tail = messages[1:]
    keep = 2 * _KEEP_RECENT
    old, recent = tail[:-keep] if len(tail) > keep else [], tail[-keep:]
    summary, old = _summed_up(old)
    shown = [task, *summary]
    for message in old:
        if message["role"] == "assistant":
            shown.append({**message, "content": _action_line(message["content"])})
        else:
            marker = "\n[... shortened: repeat the action to see it again ...]"
            shown.append({**message, "content": _cut(message["content"], _OLD_RESULT, marker)})
    for at, message in enumerate(recent):
        if at < len(recent) - 2 and len(message["content"]) > _RECENT_RESULT:
            if message["role"] == "assistant":
                # A file it wrote two steps ago: read_file shows it again.
                message = {**message, "content": _action_line(message["content"])}
            else:
                message = {**message, "content": _cut(message["content"], _RECENT_RESULT, "\n[... cut ...]")}
        shown.append(message)
    return shown


def sent_size(system: str, messages: list[dict[str, str]]) -> int:
    """Characters one step sends to the model. Claude counts about 2.5 characters per token
    for this mix of code, JSON and English (2026-12-09: 77,618 characters were 29,617 tokens),
    not the four often assumed."""
    return len(system) + sum(len(message["content"]) for message in messages)


class Tools(Protocol):
    """What the loop needs of a session's actions (``Toolbox``, or the script-writer's)."""

    summary: str

    def run(self, action: Action) -> tuple[str, bool]: ...


#: Steps between two questions whether the work is still wanted.
_GO_ON_EVERY = 5


class Agent:
    """``max_steps``: the steps the agent has. ``ceiling``: at most this many when the work is
    still improving at the limit (``improving``, asked once at the limit: true when a trial
    run since the last such question read more numbers than the one before); 20 steps are
    added each time, never beyond the ceiling."""

    def __init__(
        self,
        model: Model,
        system: str,
        *,
        max_steps: int = 80,
        ceiling: int | None = None,
        improving: Callable[[], bool] | None = None,
        only_lint_left: Callable[[], bool] | None = None,
        go_on: Callable[[], None] | None = None,
    ) -> None:
        self._model, self._system, self._max_steps = model, system, max_steps
        self._ceiling = max(max_steps, ceiling if ceiling is not None else max_steps)
        self._improving = improving or (lambda: False)
        #: Asked once at the limit (2026-12-09): whether the checks last failed only on ruff or
        #: mypy; then ``_LINT_EXTENSION`` steps are added, once, beyond any ceiling.
        self._only_lint_left = only_lint_left or (lambda: False)
        #: Asked every ``_GO_ON_EVERY`` steps; raises when the work is wanted no more.
        self._go_on = go_on or (lambda: None)
        self.used = model.name
        self.steps = 0
        #: Characters sent at each step (the measure of what a task costs).
        self.sent: list[int] = []

    def run(self, task: str, tools: Tools, *, label: str = "", brief: str | None = None) -> str:
        """Works on the task until ``finish`` is accepted. Returns the summary. ``brief``: the
        task without its long parts, sent after the first steps."""
        messages = [{"role": "user", "content": task}]
        last = "no step was made"
        silent = 0
        limit = self._max_steps
        step = 0
        lint_extended = False
        #: Finds since the sources last changed: their key -> (the step, the result).
        found: dict[tuple[str, str, int], tuple[int, str]] = {}
        finds_in_a_row = 0
        free_repeats = 0
        while step < limit:
            step += 1
            self.steps = step
            if step % _GO_ON_EVERY == 0:
                self._go_on()
            shown = _shortened(messages, brief=brief, step=step)
            self.sent.append(sent_size(self._system, shown))
            try:
                reply = self._model.complete(self._system, shown)
            except ModelError as error:
                if not error.retryable:
                    raise
                last = f"the model gave no usable answer: {error}"
                log.info(
                    "agent_step", adapter=label, step=step, action="(no answer)", reason=str(error)[:200]
                )
                silent += 1
                if silent >= _SILENT_STEPS:
                    # Waiting longer only keeps the adapter's lookups on hold: give the task back.
                    raise AgentGaveUp(
                        f"the model gave no answer {silent} times in a row (after {step} steps); "
                        f"the last reason: {str(error)[:500]}"
                    ) from None
                continue
            silent = 0
            self.used = str(getattr(self._model, "last_model", self._model.name))
            target = ""
            try:
                action = parse_action(reply)
                target = _logged_target(action)
                name = action.name
                key = _find_key(action)
                repeated = found.get(key) if key is not None else None
                if key is not None and finds_in_a_row >= _FIND_LIMIT:
                    result, done = (
                        f"Refused: {finds_in_a_row} finds in a row. You know enough to act: make the "
                        "data request with http, or write the adapter and its test and run_checks. "
                        "find works again after any other action.",
                        False,
                    )
                elif repeated is not None:
                    # The same search, nothing changed since: the earlier result again, with a
                    # hint, and (a few times per task) without counting a step.
                    earlier, before = repeated
                    # Hidden again: a value captured or answered since is hidden in it too.
                    hide = getattr(tools, "hide", None)
                    before = hide(before) if callable(hide) else before
                    result, done = (
                        f"(The same find as at step {earlier}, and nothing changed since: the same "
                        f"result. Do not search again; act on it.)\n{before}",
                        False,
                    )
                    if free_repeats < _FREE_REPEATS:
                        free_repeats += 1
                        limit += 1
                else:
                    result, done = tools.run(action)
                    if key is not None:
                        found[key] = (step, result)
                if key is not None:
                    finds_in_a_row += 1
                    if _FIND_NUDGE <= finds_in_a_row < _FIND_LIMIT:
                        result += (
                            f"\n\n({finds_in_a_row} finds in a row. Stop searching and act on what you "
                            "found: try the data request with http, or write the adapter.)"
                        )
                else:
                    finds_in_a_row = 0
                    if name in _CHANGES_SOURCES:
                        found.clear()
            except BadAction as error:
                name, done = "(unusable)", False
                result = (
                    f"That was not a usable action: {error}. Answer with exactly one JSON object, "
                    'for example {"action": "list_files"}.'
                )
            usage = getattr(self._model, "usage", None)
            log.info(
                "agent_step", adapter=label, step=step, action=name, target=target, model=self.used,
                sent_chars=self.sent[-1], tokens=getattr(usage, "total", None),
                probe_sent=getattr(tools, "probed", None),
            )  # fmt: skip
            if done:
                return tools.summary
            last = f"{name}: {result[:600]}"
            stalled = getattr(tools, "stalled", None)
            if stalled:
                # The same failure several checks in a row (Toolbox._checked): more steps would
                # only spend tokens on it (2026-12-09).
                raise AgentGaveUp(
                    f"stalled after {step} steps: the checks failed the same way several times in "
                    f"a row ({stalled}); the last report: {result[:1000]}"
                )
            if step == limit and limit < self._ceiling and self._improving():
                limit = min(limit + _EXTENSION, self._ceiling)
                log.info("agent_steps_extended", adapter=label, steps=limit)
                result += (
                    f"\n\n(The trial reads more numbers than before: you get {limit - step} more "
                    "steps. Get the checks to pass and use finish.)"
                )
            if step == limit and not lint_extended and self._only_lint_left():
                # Only ruff or mypy stood between the work and its tests: a few steps fix that.
                lint_extended = True
                limit += _LINT_EXTENSION
                log.info("agent_steps_extended", adapter=label, steps=limit, reason="only_lint_left")
                result += (
                    f"\n\n(Only ruff or mypy failed last time: you get {_LINT_EXTENSION} more steps. "
                    "Fix exactly those lines with edit_file, run_checks, then finish.)"
                )
            left = limit - step
            if left in (10, 5, 2):
                result += f"\n\n({left} steps are left. Get the checks to pass and use finish.)"
            messages += [
                {"role": "assistant", "content": reply[:_MAX_REPLY]},
                {"role": "user", "content": result[:_MAX_RESULT]},
            ]
        raise AgentGaveUp(f"not finished after {limit} steps; the last step was {last[:1000]}")
