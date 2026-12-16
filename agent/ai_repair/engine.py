"""The repair service's only link to the Engine: claim a task, ask a person while working on it
(Review_1 part 2), report its outcome."""

from __future__ import annotations

import json
import re
import urllib.parse
from dataclasses import dataclass, field
from datetime import datetime
from typing import Any

import httpx
import structlog

log = structlog.get_logger()

_UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")


class EngineUnavailable(Exception):
    """The Engine could not be reached or refused the token."""


@dataclass(frozen=True)
class Sample:
    """A provider answer the adapter could not read. Untrusted content."""

    id: str
    adapter_version: str
    error_class: str
    error_message: str
    tracking_number: str
    content_type: str
    body: Any
    #: Phase 6: timeout, moved or session_expired; a timeout or an ended session comes
    #: without an answer (``content_type`` empty, ``body`` None).
    signal: str | None = None


#: A number's kind as the Engine stores it ("LR", "AWB", "DOCKET" ...): anything else is dropped.
_NUMBER_TYPE = re.compile(r"[A-Z]{2,12}")


def _number_type(value: object) -> str | None:
    return value if isinstance(value, str) and _NUMBER_TYPE.fullmatch(value) else None


@dataclass(frozen=True)
class TrialNumber:
    """A tracking number the finished adapter looks up once before it is published."""

    tracking_number: str
    #: "found": the adapter read it before; "failed": a repair's sample failed on it (Phase
    #: 8.5); "any": a user waits for it; "requester": the same, for a site the system chose
    #: (Phase 9: its events prove the site) or one the operator or a platform admin set
    #: (2026-12-09); its events are shown to the user at once.
    expect: str
    events: int
    #: The kind the user said the number is ("LR", "AWB" ...; 2026-12-10), None when not said:
    #: a courier may track each kind apart (Delhivery's LRN is not an AWB).
    number_type: str | None = None


@dataclass(frozen=True)
class Handoff:
    """An open handoff the agent is woken for (DAF Phase 9, 03 §2.3). Engine words only."""

    key: str
    code: str
    capabilities: tuple[str, ...]
    wake: str
    #: The fix brief the Engine's monitor attached (DAF Phase 10): identifiers, codes,
    #: digests and counts; the agent reads it first.
    brief: dict[str, Any] = field(default_factory=dict)


@dataclass(frozen=True)
class Task:
    id: str
    kind: str  # "repair", "new_provider" or "discover" (find a courier's site, Phase 1)
    adapter_key: str
    adapter_version: str | None
    attempts: int
    request: dict[str, Any]
    samples: list[Sample] = field(default_factory=list)
    trial_numbers: list[TrialNumber] = field(default_factory=list)
    #: This claim's token: the Engine takes the result and hands out the login only with it
    #: (bug fixes 2, item 9). Never logged.
    claim_token: str = field(default="", repr=False)
    #: The most tokens the task may use: what is left of the day's caps (Review_1 part 3b).
    #: None: no cap.
    token_budget: int | None = None
    #: The courier's open handoffs (DAF Phase 9): what stopped and the wake text of each.
    handoffs: list[Handoff] = field(default_factory=list)


@dataclass(frozen=True)
class Wording:
    """A courier's status wording no mapping covers (Review_1 part 3c). Courier text."""

    provider_code: str
    provider_name: str
    raw_status: str
    events: int


@dataclass(frozen=True)
class MappingBatch:
    wordings: list[Wording]
    #: The most tokens the batch may use.
    token_budget: int


@dataclass(frozen=True)
class AwaitingReview:
    id: str
    adapter_key: str
    commit_sha: str
    #: When the task was published (None from an Engine that does not say).
    published_at: datetime | None = None
    #: "repair" or "new_provider" ("" from an Engine that does not say): a new courier's
    #: closed pull request is rebuilt once from its review (Phase 9, 0b).
    kind: str = ""
    #: The person withdrew the task they asked for (DAF Phase 14): nobody wants it merged.
    withdrawn: bool = False


_CODE = re.compile(r"^[A-Z][A-Z0-9_]{0,63}$")
_CAPABILITIES = frozenset({"inspect", "finish", "propose_change", "reconcile"})


def _handoffs(raw: Any) -> list[Handoff]:
    """The Engine's handoff briefs; anything malformed is left out (at most 20)."""
    out: list[Handoff] = []
    for h in raw if isinstance(raw, list) else []:
        if not isinstance(h, dict) or not _CODE.match(str(h.get("code", ""))):
            continue
        caps = tuple(c for c in h.get("capabilities") or [] if c in _CAPABILITIES)
        raw_brief = h.get("brief")
        brief: dict[str, Any] = raw_brief if isinstance(raw_brief, dict) else {}
        if len(json.dumps(brief)) > 8000:
            brief = {}
        out.append(
            Handoff(str(h.get("key", ""))[:80], str(h["code"]), caps, str(h.get("wake", ""))[:2000], brief)
        )
    return out[:20]


def _budget(value: Any) -> int | None:
    """A task's token budget: a whole number at least 0, or None (no cap, or not said)."""
    if isinstance(value, int) and not isinstance(value, bool):
        return max(value, 0)
    return None


def _time(value: Any) -> datetime | None:
    """An RFC 3339 time from the Engine, or None."""
    if not isinstance(value, str):
        return None
    try:
        parsed = datetime.fromisoformat(value)
    except ValueError:
        return None
    return parsed if parsed.tzinfo is not None else None


class QuestionRefused(Exception):
    """The Engine did not take a question of the agent (too many, not valid, the claim is
    gone). The text holds no secret and is shown to the model."""


@dataclass(frozen=True)
class Question:
    """A question to a person the Engine took (Review_1 part 2)."""

    id: str
    #: When the Engine stops waiting for the answer (None if it did not say).
    expires_at: datetime | None = None


#: What the Engine says about a question.
_QUESTION_STATES = frozenset({"pending", "answered", "expired", "closed"})


def _error(response: httpx.Response) -> str:
    """The Engine's error code (``{"error": {"code": ...}}``), or ""."""
    try:
        body = response.json()
    except ValueError:
        return ""
    error = body.get("error") if isinstance(body, dict) else None
    code = error.get("code") if isinstance(error, dict) else None
    return code[:60] if isinstance(code, str) and code.replace("_", "").isalnum() else ""


class TaskQuestions:
    """The questions of one task (``agent.tools.Asker``)."""

    def __init__(self, engine: EngineClient, task: Task) -> None:
        self._engine, self._task = engine, task

    def ask(self, question: dict[str, Any]) -> Question:
        return self._engine.ask_person(self._task, question)

    def answer(self, question_id: str) -> dict[str, Any]:
        return self._engine.question_answer(self._task, question_id)


class DraftGone(Exception):
    """The Engine takes no draft for this task any more."""


def _problem(response: httpx.Response) -> str:
    """The Engine's reason for refusing a body, as one line."""
    try:
        data = response.json()
    except ValueError:
        data = None
    error = data.get("error") if isinstance(data, dict) else None
    said = error.get("message") if isinstance(error, dict) else error
    if not isinstance(said, str) or not said.strip():
        return f"the Engine refused it (HTTP {response.status_code})"
    return " ".join(said.split())[:1500]


class EngineClient:
    def __init__(self, base_url: str, token: str, transport: httpx.BaseTransport | None = None) -> None:
        self._client = httpx.Client(
            base_url=base_url.rstrip("/"),
            headers={"Authorization": f"Bearer {token}"},
            timeout=20.0,
            transport=transport,
        )

    def _post(
        self, path: str, body: dict[str, Any] | None = None, *, claim_token: str | None = None
    ) -> httpx.Response:
        return self._request("POST", path, body, claim_token=claim_token)

    def _request(
        self, method: str, path: str, body: dict[str, Any] | None = None, *, claim_token: str | None = None
    ) -> httpx.Response:
        headers = {"X-Claim-Token": claim_token} if claim_token else None
        try:
            response = self._client.request(method, path, json=body, headers=headers)
        except httpx.HTTPError as error:
            # Only the kind of failure: the exception text can contain the address.
            raise EngineUnavailable(f"the Engine could not be reached ({type(error).__name__})") from None
        if response.status_code in (401, 403):
            raise EngineUnavailable("the Engine refused the repair token")
        if response.status_code >= 500:
            raise EngineUnavailable(f"the Engine answered HTTP {response.status_code}")
        return response

    def claim(self) -> Task | None:
        """The next task, or ``None`` when there is nothing to do."""
        response = self._post("/internal/v1/repairs/claim")
        if response.status_code == 204:
            return None
        if response.status_code != 200:
            raise EngineUnavailable(f"unexpected answer to a claim (HTTP {response.status_code})")
        try:
            return self._task(response.json())
        except (ValueError, KeyError, TypeError, AttributeError) as error:
            # An answer that cannot be read ended the service, again at every later claim of
            # the task; now it is reported, and the service goes on (bug fixes 4b).
            raise EngineUnavailable(
                f"the answer to a claim could not be read ({type(error).__name__})"
            ) from None

    @staticmethod
    def _task(data: Any) -> Task:
        if not isinstance(data, dict):
            raise TypeError("not an object")
        samples = [
            Sample(
                id=str(s["id"]),
                adapter_version=str(s["adapter_version"]),
                error_class=str(s["error_class"]),
                error_message=str(s["error_message"]),
                tracking_number=str(s["tracking_number"]),
                content_type=str(s.get("content_type") or ""),
                body=s.get("body"),
                signal=s["signal"] if s.get("signal") in ("timeout", "moved", "session_expired") else None,
            )
            for s in data.get("samples", [])
        ]
        return Task(
            id=str(data["id"]),
            claim_token=str(data.get("claim_token") or ""),
            kind=str(data["kind"]),
            adapter_key=str(data["adapter_key"]),
            adapter_version=data.get("adapter_version"),
            attempts=int(data.get("attempts", 1)),
            request=dict(data.get("request") or {}),
            samples=samples,
            token_budget=_budget(data.get("token_budget")),
            handoffs=_handoffs(data.get("handoffs")),
            trial_numbers=[
                TrialNumber(
                    tracking_number=str(n["tracking_number"]),
                    # "failed" (Phase 8.5): a repair's sample failed on it; "requester" (Phase
                    # 9): a user's number that proves a site the system chose; anything
                    # unknown is a number to look up, whatever the courier answers.
                    expect=str(n["expect"]) if n.get("expect") in ("found", "failed", "requester") else "any",
                    events=int(n.get("events") or 0),
                    number_type=_number_type(n.get("number_type")),
                )
                for n in data.get("trial_numbers", [])
                if isinstance(n, dict) and n.get("tracking_number")
            ],
        )

    def login(self, task: Task) -> dict[str, str] | None:
        """The courier's login for a task being worked on, or ``None``. Kept only in memory."""
        response = self._post(f"/internal/v1/repairs/{task.id}/login", claim_token=task.claim_token)
        if response.status_code in (204, 404):
            return None
        if response.status_code != 200:
            raise EngineUnavailable(f"unexpected answer to a login request (HTTP {response.status_code})")
        login = response.json().get("login")
        if not isinstance(login, dict):
            return None
        return {str(k): str(v) for k, v in login.items() if isinstance(v, (str, int))}

    def link(self, task: Task) -> str | None:
        """The whole link behind a task (Phase 6): an admin's tracking address with its hidden
        query, or the link a requester gave. Kept only in memory, never logged."""
        response = self._post(f"/internal/v1/repairs/{task.id}/link", claim_token=task.claim_token)
        if response.status_code in (204, 404):
            return None
        if response.status_code != 200:
            raise EngineUnavailable(f"unexpected answer to a link request (HTTP {response.status_code})")
        link = response.json().get("link")
        return link if isinstance(link, str) and link.startswith(("https://", "http://")) else None

    def ask_person(self, task: Task, question: dict[str, Any]) -> Question:
        """Asks a person on behalf of a task being built or repaired: a one-time code, a
        CAPTCHA, or a login (``kind``, ``prompt``, and ``fields``, ``response_format`` or
        ``image``). Raises ``QuestionRefused`` when the Engine does not take it."""
        response = self._post(
            f"/internal/v1/repairs/{task.id}/questions", question, claim_token=task.claim_token
        )
        if response.status_code == 201:
            try:
                body = response.json()
                question_id = str(body["id"])
            except (ValueError, KeyError, TypeError, AttributeError):
                raise EngineUnavailable("the answer to a question could not be read") from None
            # It becomes part of an address: a UUID, nothing else.
            if not _UUID.fullmatch(question_id):
                raise EngineUnavailable("the Engine named a question with an id that is not a UUID")
            return Question(question_id, _time(body.get("expires_at")))
        if response.status_code == 404:
            raise QuestionRefused("the task is no longer being worked on under this claim")
        code = _error(response)
        if response.status_code == 409 and code == "too_many_questions":
            raise QuestionRefused("at most 3 questions may be asked per task")
        if response.status_code in (409, 422):
            raise QuestionRefused(f"the Engine refused the question ({code or response.status_code})")
        raise EngineUnavailable(f"unexpected answer to a question (HTTP {response.status_code})")

    def question_answer(self, task: Task, question_id: str) -> dict[str, Any]:
        """``{"status": "pending" | "expired" | "closed"}`` or ``{"status": "answered",
        "response": <text>}`` / ``{"status": "answered", "answer": {...}}``. An answer is
        handed out once. It is never logged: the caller keeps it in memory only."""
        response = self._post(
            f"/internal/v1/repairs/{task.id}/questions/{question_id}/answer", claim_token=task.claim_token
        )
        if response.status_code == 404:
            return {"status": "closed"}
        if response.status_code != 200:
            raise EngineUnavailable(f"unexpected answer about a question (HTTP {response.status_code})")
        try:
            body = response.json()
        except ValueError:
            body = None
        status = body.get("status") if isinstance(body, dict) else None
        if status not in _QUESTION_STATES or not isinstance(body, dict):
            raise EngineUnavailable("the state of a question could not be read")
        if status != "answered":
            return {"status": status}
        text, named = body.get("response"), body.get("answer")
        if isinstance(text, str) and text and named is None:
            return {"status": status, "response": text}
        if (
            isinstance(named, dict)
            and text is None
            and all(isinstance(k, str) and isinstance(v, str) for k, v in named.items())
        ):
            return {"status": status, "answer": dict(named)}
        raise EngineUnavailable("an answer to a question could not be read")

    def mappings_wanted(self) -> MappingBatch | None:
        """Unmapped wordings to propose statuses for, or None (none, or no tokens left)."""
        response = self._post("/internal/v1/status-mappings/wanted")
        if response.status_code == 204:
            return None
        if response.status_code != 200:
            raise EngineUnavailable(f"the Engine did not hand out wordings: {_error(response)}")
        try:
            data = response.json()
            wordings = [
                Wording(
                    provider_code=str(w["provider_code"]),
                    provider_name=str(w.get("provider_name") or w["provider_code"]),
                    raw_status=str(w["raw_status"]),
                    events=int(w.get("events") or 0),
                )
                for w in data["wordings"]
            ]
            budget = _budget(data.get("token_budget"))
        except (ValueError, KeyError, TypeError) as error:
            raise EngineUnavailable(
                f"the Engine's wordings could not be read ({type(error).__name__})"
            ) from None
        if not wordings or not budget:
            return None
        return MappingBatch(wordings, budget)

    def mappings_proposed(
        self, model: str, input_tokens: int, output_tokens: int, proposals: list[dict[str, Any]]
    ) -> None:
        """Sends what the model proposes, with the tokens it used (counted for the platform)."""
        cap = 100_000_000
        response = self._post(
            "/internal/v1/status-mappings/proposals",
            {
                "model": model.replace("\x00", "")[:200],
                "input_tokens": min(max(input_tokens, 0), cap),
                "output_tokens": min(max(output_tokens, 0), cap),
                "proposals": proposals,
            },
        )
        if response.status_code != 200:
            raise EngineUnavailable(f"the Engine did not take the proposals: {_error(response)}")

    def usage(
        self,
        task: Task,
        input_tokens: int,
        output_tokens: int,
        *,
        model: str | None = None,
        cache_read: int | None = None,
        cache_write: int | None = None,
    ) -> None:
        """Reports the tokens a task used (Review_1 part 3b), before its result: the Engine
        counts them against the day's caps and keeps them as the task's agent session, with
        the model and the cached part of the input when known. Nothing to report: nothing is
        sent."""
        if input_tokens <= 0 and output_tokens <= 0:
            return
        cap = 100_000_000
        body: dict[str, Any] = {
            "input_tokens": min(input_tokens, cap),
            "output_tokens": min(output_tokens, cap),
        }
        if model:
            body["model"] = model
        # The cached tokens are part of the input: never more than it, together.
        left = body["input_tokens"]
        for key, value in (("cache_read_tokens", cache_read), ("cache_write_tokens", cache_write)):
            if value is not None:
                body[key] = max(0, min(value, left))
                left -= body[key]
        response = self._post(f"/internal/v1/repairs/{task.id}/usage", body, claim_token=task.claim_token)
        if response.status_code != 204:
            raise EngineUnavailable(f"the Engine did not take the task's usage: {_error(response)}")

    def recording(self, task: Task, bundle: dict[str, Any]) -> dict[str, Any] | None:
        """DAF Phase 6 (M13): the G1 summary of a recorded run (never a value; the bundle stays
        on this machine). The Engine decides G1 again from the criteria. None: the courier has no
        lifecycle, or the claim ended."""
        counts = {k: v for k, v in (bundle.get("counts") or {}).items() if isinstance(v, int) and v >= 0}
        body: dict[str, Any] = {
            "recId": bundle["recId"],
            "purpose": bundle["purpose"],
            "outcome": bundle["outcome"],
            "criteria": [{"name": c["name"], "pass": bool(c["pass"])} for c in bundle["g1"]["criteria"]],
            "counts": counts,
        }
        response = self._post(f"/internal/v1/repairs/{task.id}/recording", body, claim_token=task.claim_token)
        if response.status_code == 204:
            return None
        if response.status_code != 200:
            raise EngineUnavailable(f"the Engine did not take the recording: {_error(response)}")
        answer = response.json()
        return answer if isinstance(answer, dict) else None

    def synthesis(self, task: Task, rec_id: str, report: dict[str, Any]) -> bool | None:
        """DAF Phase 12: the counts of the script-writer's coverage map for a recording of this
        task, and the paths it suspects. Whether the map is complete, as the Engine decides it;
        None: the claim ended or the courier has no lifecycle."""
        response = self._post(
            f"/internal/v1/repairs/{task.id}/synthesis",
            {"recId": rec_id, **report},
            claim_token=task.claim_token,
        )
        if response.status_code == 204:
            return None
        if response.status_code != 200:
            raise EngineUnavailable(f"the Engine did not take the coverage map: {_error(response)}")
        return response.json().get("passed") is True

    def published(
        self,
        task: Task,
        commit_sha: str,
        summary: str,
        *,
        proven: bool = False,
        record: dict[str, Any] | None = None,
    ) -> None:
        # The Engine refuses a NUL (PostgreSQL stores none); the text may come from a courier's
        # page or the sandbox (bug fixes 4c2b).
        body: dict[str, Any] = {
            "status": "published",
            "commit_sha": commit_sha,
            "summary": summary.replace("\x00", ""),
        }
        if proven:
            # Phase 9: the trial proved the site the system chose with a requester's own number;
            # only this marks it proven (sent only when true, as an older Engine knows no such
            # field).
            body["proven"] = True
        if record is not None:
            # DAF Phase 10: the repair record (13 record 9).
            body["record"] = record
        self._finish(task, body)

    def query(self, task: Task, preset: str, args: dict[str, Any]) -> dict[str, Any]:
        """DAF Phase 10 (03 §9.2): one read-only query preset about this courier. A refusal is
        returned as ``{"error": ...}`` for the agent to read; never raises for one."""
        try:
            response = self._post(
                f"/internal/v1/repairs/{task.id}/query",
                {"preset": preset, "args": args},
                claim_token=task.claim_token,
            )
        except EngineUnavailable:
            return {"error": "the Engine could not be reached"}
        if response.status_code == 200:
            answer = response.json()
            return answer if isinstance(answer, dict) else {"error": "not an object"}
        if response.status_code in (404, 422):
            return {"error": _error(response)[:300]}
        return {"error": f"HTTP {response.status_code}"}

    def failed(
        self,
        task: Task,
        reason: str,
        *,
        login_refused: bool = False,
        login_missing: bool = False,
        dry_run: bool = False,
        proof: str | None = None,
        proof_numbers: list[str] | None = None,
        site_not_trusted: bool = False,
        needs_login: list[str] | None = None,
        needs_host: str | None = None,
        no_online_tracking: str | None = None,
        courier_unreachable: bool = False,
        bot_wall: bool = False,
        token_cap: bool = False,
        network_unreachable: bool = False,
        stalled: str | None = None,
    ) -> None:
        body: dict[str, Any] = {"status": "failed", "reason": reason.replace("\x00", "")[:2000]}
        if stalled:
            # 2026-12-09: no trial passed, and the checks last failed this way. Two such builds
            # in a row for the same site end the courier's round instead of a third at once.
            body["stalled"] = stalled
        if network_unreachable:
            # 2026-12-09: nothing answered, not even the reference hosts. The Engine uses no
            # try and asks again in a few minutes; nothing else of the report is taken.
            body["network_unreachable"] = True
        if token_cap:
            # The day's AI token cap stopped the work: the Engine does not count the try.
            body["token_cap"] = True
        if courier_unreachable:
            # Phase 9, A17: the site did not answer the probe; the try is not counted.
            body["courier_unreachable"] = True
        if bot_wall:
            # A19: a bot-protection page for every number users wait for.
            body["bot_wall"] = True
        if login_refused:
            body["login_refused"] = True
        if login_missing:
            body["login_missing"] = True
        if proof:
            # Phase 9: the proof of a site the system chose failed (site_answers_anything,
            # no_events: the next candidate is tried; number_unknown: the site is kept and the
            # numbers are marked unknown there). Ignored for a site a person approved.
            body["proof"] = proof
            if proof_numbers:
                body["proof_numbers"] = [str(n)[:100] for n in proof_numbers[:10]]
        if site_not_trusted:
            # A courier reached only with a login, on a site not confirmed well enough to send
            # one to it (Phase 9): it fails plainly; nobody's login is sent.
            body["site_not_trusted"] = True
        if needs_login:
            # Kinds only, never a value (Phase 6): the build pauses for a login of these kinds.
            body["needs_login"] = {"kinds": sorted({str(k) for k in needs_login})}
        if needs_host:
            body["needs_host"] = needs_host
        if no_online_tracking:
            # Phase 7.1: no_own_site, no_tracking_on_site (the search) or agent (the AI). The
            # Engine marks the courier and looks again after weeks; a repair's is ignored.
            body["no_online_tracking"] = {"kind": no_online_tracking}
        if dry_run:
            # Shown by the Engine as a dry run, not as a failed repair (audit 2026-12-04 M16).
            body["dry_run"] = True
        self._finish(task, body)

    def discovered(self, task: Task, candidates: list[tuple[str, dict[str, Any]]]) -> str | None:
        """Reports the candidate sites a discovery task found, best first (Phase 9). None:
        taken (the Engine checks them, chooses one and builds it) or the claim is gone;
        otherwise why the Engine refused them, to be reported as the task's failure."""
        response = self._post(
            f"/internal/v1/repairs/{task.id}/found",
            {
                "candidates": [
                    {"url": url.replace("\x00", ""), "evidence": evidence} for url, evidence in candidates[:5]
                ]
            },
            claim_token=task.claim_token,
        )
        if response.status_code == 204:
            return None
        if response.status_code == 404:
            log.warning("result_not_accepted_claim_gone", task=task.id)
            return None
        if response.status_code == 422:
            try:
                problem = str(response.json()["error"]["message"])[:300]
            except (ValueError, KeyError, TypeError):
                problem = "refused"
            return f"the Engine refused the sites found: {problem}"
        raise EngineUnavailable(f"unexpected answer to a found site (HTTP {response.status_code})")

    def first_result(
        self, task: Task, tracking_number: str, result: dict[str, Any], *, early: bool = False
    ) -> bool:
        """The events the trial read for a requester's own number, shown to the user at once
        (Phase 9, 0b). ``result``: the SDK's own contract objects (``events``, ``shipment``).
        Returns whether the Engine stored them; a refusal is logged, never fatal (the user then
        waits for the deployed adapter, as before)."""
        body = {
            "tracking_number": tracking_number,
            "events": result.get("events") or [],
            "shipment": result.get("shipment"),
        }
        if early:
            # 2026-12-09: read while the site was explored, before the adapter was proven: shown
            # only to the requesting party, removed if the proof fails, replaced by the trial's.
            body["early"] = True
            body.pop("shipment")
        response = self._post(
            f"/internal/v1/repairs/{task.id}/first-result", body, claim_token=task.claim_token
        )
        if response.status_code == 204:
            return True
        log.warning("first_result_not_taken", task=task.id, status=response.status_code)
        return False

    def draft(self, task: Task, body: dict[str, Any]) -> str | None:
        """Hands in the draft of a task somebody asked for (DAF Phase 14): ``{"spec",
        "task_json", "service_json"}``, or ``{"not_possible": reason}``. None when it was taken,
        otherwise what is wrong with it, for the model. Raises ``DraftGone`` when the Engine
        takes nothing for this task any more (the person cancelled it)."""
        response = self._post(f"/internal/v1/repairs/{task.id}/draft", body, claim_token=task.claim_token)
        if response.status_code == 204:
            return None
        if response.status_code == 404:
            raise DraftGone("the request was cancelled")
        if response.status_code == 409:
            return "id: a task of this name exists already; choose another one"
        if response.status_code in (400, 413, 422):
            return _problem(response)
        raise EngineUnavailable(f"unexpected answer to a draft (HTTP {response.status_code})")

    def trial_result(
        self, task: Task, request: str, result: dict[str, Any], files: list[dict[str, Any]]
    ) -> list[str] | None:
        """The problems with the shape of a trial's result (none: it is right, and the person
        sees it at once). None: the Engine takes no result for this task any more."""
        response = self._post(
            f"/internal/v1/repairs/{task.id}/trial-result",
            {
                "request": request,
                "result": result,
                **({"files": files} if files else {}),
            },
            claim_token=task.claim_token,
        )
        if response.status_code == 404:
            return None
        if response.status_code in (400, 413, 422):
            return [_problem(response)]
        if response.status_code != 200:
            raise EngineUnavailable(f"unexpected answer to a trial's result (HTTP {response.status_code})")
        found = response.json().get("problems")
        return [str(one)[:500] for one in found] if isinstance(found, list) else []

    def example_file(self, task: Task, file: str) -> tuple[str, bytes] | None:
        """A file among the examples this task is tried with (DAF Phase 15): its name and
        content. None when it is there no more."""
        response = self._request(
            "GET",
            f"/internal/v1/repairs/{task.id}/files/{urllib.parse.quote(file, safe='')}",
            claim_token=task.claim_token,
        )
        if response.status_code == 404:
            return None
        if response.status_code != 200:
            raise EngineUnavailable(f"unexpected answer to a file (HTTP {response.status_code})")
        coded = response.headers.get("content-disposition", "").partition("filename*=UTF-8''")[2]
        return urllib.parse.unquote(coded.partition(";")[0].strip()) or "file", response.content

    def withdrawn(self, task: Task) -> bool:
        """Whether the person withdrew the request this task works on (DAF Phase 14). An Engine
        that cannot be reached for the moment has not said so."""
        try:
            response = self._request("GET", f"/internal/v1/repairs/{task.id}/withdrawn")
        except EngineUnavailable:
            return False
        return response.status_code == 200 and response.json().get("withdrawn") is True

    def finished_lookups(self, task: Task, results: list[dict[str, Any]]) -> int:
        """DAF Phase 4 (M9): what the repair's candidate fix read for the courier's stopped
        lookups. Returns how many handoffs the Engine finished (0: none open for these numbers,
        or refused; logged, never fatal)."""
        response = self._post(
            f"/internal/v1/repairs/{task.id}/finished-lookups",
            {"results": results},
            claim_token=task.claim_token,
        )
        if response.status_code == 200:
            finished = response.json().get("finished")
            return finished if isinstance(finished, int) else 0
        if response.status_code != 404:
            log.warning("finished_lookups_not_taken", task=task.id, status=response.status_code)
        return 0

    def awaiting_review(self) -> list[AwaitingReview]:
        """The published tasks whose pull request is not merged yet, with the commit each
        proposed (bug fixes 3b)."""
        response = self._request("GET", "/internal/v1/repairs/awaiting-review")
        if response.status_code != 200:
            raise EngineUnavailable(f"unexpected answer to a list of reviews (HTTP {response.status_code})")
        items = response.json().get("items", [])
        return [
            AwaitingReview(
                str(item["id"]),
                str(item["adapter_key"]),
                str(item["commit_sha"]),
                _time(item.get("published_at")),
                str(item.get("kind") or ""),
                item.get("withdrawn") is True,
            )
            for item in items
            if isinstance(item, dict) and item.get("id") and item.get("commit_sha")
        ]

    def merged(self, task_id: str, commit_sha: str) -> bool:
        """The pull request that proposed ``commit_sha`` for a published task was merged (bug
        fixes 2, items 3 and 4): the Engine lets the held lookups start once the fix is
        deployed. False when the Engine has no such unmerged published task (told already) or
        refuses the commit as not the task's (bug fixes 3b)."""
        response = self._post(f"/internal/v1/repairs/{task_id}/merged", {"commit_sha": commit_sha})
        return self._reported(response, "a merged pull request")

    def not_merged(self, task_id: str, pull_request: str, commit_sha: str, review_notes: str = "") -> bool:
        """The pull request that proposed ``commit_sha`` for a published task was closed
        without being merged (S4): the task failed after all. ``review_notes``: what the
        repository's owner or a writer said on it (Phase 9, 0b): a new courier is rebuilt once
        from them. False when the Engine has no such published task (told already) or refuses
        the commit as not the task's."""
        body: dict[str, Any] = {
            "reason": f"the pull request was closed without being merged: {pull_request}"[:2000],
            "commit_sha": commit_sha,
        }
        if review_notes:
            body["review_notes"] = review_notes.replace("\x00", "")[:4000]
        response = self._post(f"/internal/v1/repairs/{task_id}/not-merged", body)
        return self._reported(response, "a closed pull request")

    def never_linked(self, task_id: str, commit_sha: str, days: int) -> bool:
        """GitHub has linked no pull request to ``commit_sha`` for ``days`` days since the task
        was published (bug fixes 6c): nobody can review it, and it held its courier's lookups
        for good. The task ends like one whose pull request was closed."""
        response = self._post(
            f"/internal/v1/repairs/{task_id}/not-merged",
            {
                "reason": f"no pull request on GitHub proposes this commit {days} days after its publication",
                "commit_sha": commit_sha,
                "unlinked": True,
            },
        )
        return self._reported(response, "a closed pull request")

    @staticmethod
    def _reported(response: httpx.Response, what: str) -> bool:
        if response.status_code == 409:
            log.warning("pull_request_report_refused", what=what, reason="not the task's commit")
            return False
        if response.status_code not in (204, 404):
            raise EngineUnavailable(f"unexpected answer to {what} (HTTP {response.status_code})")
        return response.status_code == 204

    def _finish(self, task: Task, body: dict[str, Any]) -> None:
        response = self._post(f"/internal/v1/repairs/{task.id}/result", body, claim_token=task.claim_token)
        if response.status_code == 404:
            # The claim is gone (it expired, or another claim took the task): the result is
            # dropped. An operator should see that (bug fixes 9, L40); the task id only.
            log.warning("result_not_accepted_claim_gone", task=task.id)
            return
        if response.status_code != 204:
            raise EngineUnavailable(f"unexpected answer to a result (HTTP {response.status_code})")

    def close(self) -> None:
        self._client.close()
