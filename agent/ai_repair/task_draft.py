"""The draft of a task somebody asked for (DAF Phase 14): one question to the model, checked
here and by the Engine, asked again with the reason while it is refused. Nothing is opened,
cloned or run; the person reads the draft and decides."""

from __future__ import annotations

import json
import re
from typing import Any, Protocol

from . import task_prompts, taskspec
from .agent.net import Net
from .engine import Task
from .llm import Model

#: Answers of the model per task.
TRIES = 5
#: What a person writes about themselves or one use of the task: an e-mail address, or a run
#: of letters and digits with at least four digits.
_PERSONAL = re.compile(r"[\w.+-]+@[\w-]+\.[\w.]+|[A-Za-z0-9][A-Za-z0-9./-]*\d[A-Za-z0-9./-]*")

_SEPARATORS = re.compile(r"[\s./()+-]+")


class Takes(Protocol):
    """Where the draft goes (the Engine)."""

    def draft(self, task: Task, body: dict[str, Any]) -> str | None: ...


class DraftFailed(Exception):
    """No draft came of it, for a reason that may pass: the task may be tried again."""


def read_answer(reply: str) -> dict[str, Any]:
    """The JSON object of the model's reply, whatever stands around it."""
    at = reply.find("{")
    if at < 0:
        raise taskspec.BadSpec("answer with one JSON object")
    try:
        value, _ = json.JSONDecoder().raw_decode(reply[at:])
    except (ValueError, RecursionError) as error:
        raise taskspec.BadSpec(f"the answer is not valid JSON ({str(error)[:100]})") from None
    assert isinstance(value, dict)
    return value


def personal_in(said: list[str], draft: dict[str, Any], site: str) -> bool:
    """Whether the draft repeats an e-mail address or a number the person wrote."""
    text = json.dumps(draft, ensure_ascii=False).casefold()
    squeezed = _SEPARATORS.sub("", text)
    for found in _PERSONAL.findall("\n".join(said)):
        token = found.casefold().strip("./-")
        personal = "@" in token or sum(c.isdigit() for c in token) >= 4
        if not personal or token in site.casefold():
            continue
        # The same number written with other spaces or dashes is the same number.
        bare = _SEPARATORS.sub("", token)
        if token in text or (len(bare) >= 6 and bare in squeezed):
            return True
    return False


def _text(value: Any) -> str:
    return value if isinstance(value, str) else ""


def make_draft(engine: Takes, model: Model, task: Task) -> str:
    """Drafts the task and hands it in. Returns what came of it, for the log."""
    need, site, comment = (_text(task.request.get(k)) for k in ("need", "site", "comment"))
    if not need.strip():
        raise DraftFailed("the request says nothing")
    asked = task_prompts.draft(need, site or None, comment or None, task.request.get("draft"))
    messages = [{"role": "user", "content": asked}]
    problem = ""
    for _ in range(TRIES):
        reply = model.complete(task_prompts.DRAFT_SYSTEM, messages)
        try:
            refused = _hand_in(engine, task, read_answer(reply), [need, comment], site)
        except taskspec.BadSpec as error:
            refused = str(error)
        if refused is None:
            return "handed in"
        problem = refused
        messages += [
            {"role": "assistant", "content": reply[:40_000]},
            {"role": "user", "content": f"Not taken: {refused}\nAnswer with the whole JSON object again."},
        ]
    raise DraftFailed(f"the draft was refused {TRIES} times: {problem[:500]}")


def _hand_in(engine: Takes, task: Task, answer: dict[str, Any], said: list[str], site: str) -> str | None:
    if "not_possible" in answer:
        reason = " ".join(_text(answer["not_possible"]).split())[:800]
        if not reason:
            return "not_possible: say the reason in plain words"
        return engine.draft(task, {"not_possible": reason})
    spec = taskspec.parse(answer)
    if personal_in(said, answer, site):
        return "it repeats a number or an e-mail address the person wrote: everybody sees the draft"
    net = Net(set(spec.hosts))
    if not all(net.allowed(f"https://{host}/") for host in spec.hosts):
        return "hosts: one of them leads into a private network"
    return engine.draft(
        task,
        {
            "spec": spec.as_json(),
            "task_json": taskspec.task_json(spec),
            "service_json": taskspec.service_json(spec),
        },
    )
